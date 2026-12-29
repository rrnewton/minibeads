//! The thirteen laws, plus separation, partition, lane, guard, and
//! must-fix regression tests.
//! Every clock reading is injected, so nothing here can flake on a hot machine.

use super::walk::{SectionKind, WalkBudget, WalkLimits};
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
/// A lane the config declares nothing for, and no claim names either.
fn stranger() -> Actor {
    actor("stranger", "digest-stranger")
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
                    extra: Default::default(),
                }],
                outputs: None,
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
    /// A mutation naming the generation the caller believes it holds,
    /// which holder verbs now require instead of stamping the current one.
    fn mg(&self, actor: Actor, seconds: i64, generation: u64) -> Mutation {
        self.m(actor, seconds)
            .expecting(ClaimGeneration(generation))
    }
    /// A mutation as a real holder writes it: it learned the generation
    /// from the claim, and here `show` is where the test reads it back.
    fn held(&self, name: &str, actor: Actor, seconds: i64) -> Mutation {
        let generation = self.store.show(&id(name)).unwrap().claim_generation();
        self.m(actor, seconds).expecting(generation)
    }
    /// The temp directory around the store, standing in for a worktree.
    fn work_root(&self) -> PathBuf {
        self.beads.parent().unwrap().to_path_buf()
    }
    fn write_work(&self, relative: &str, contents: &str) -> PathBuf {
        let path = self.work_root().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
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
        self.evidence_with(
            self.held(name, worker(), 30),
            name,
            evidence_id,
            "note",
            text,
        )
    }
    /// Evidence around a claim, or on work nobody holds yet, is the
    /// coordinator's side of the growing-record door.
    fn coord_evidence(&self, name: &str, evidence_id: &str, text: &str) -> AssignmentView {
        self.evidence_with(self.m(coord(), 30), name, evidence_id, "note", text)
    }
    fn evidence_with(
        &self,
        mutation: Mutation,
        name: &str,
        evidence_id: &str,
        kind: &str,
        text: &str,
    ) -> AssignmentView {
        self.store
            .add_evidence(
                &mutation,
                &id(name),
                Evidence {
                    evidence_id: EvidenceId::parse(evidence_id).unwrap(),
                    kind: EvidenceKind::parse(kind).unwrap(),
                    reference: String::new(),
                    text: text.to_owned(),
                    supersedes: None,
                    extra: Default::default(),
                },
            )
            .unwrap()
    }
    fn deliverable(&self, name: &str, deliverable: &str) -> AssignmentView {
        self.store
            .add_deliverable(
                &self.held(name, worker(), 30),
                &id(name),
                Deliverable {
                    deliverable_id: DeliverableId::parse(deliverable).unwrap(),
                    kind: "code".into(),
                    description: "the thing".into(),
                    heads: vec![DeliverableHead {
                        head: "abc123".into(),
                        note: String::new(),
                        extra: Default::default(),
                    }],
                    extra: Default::default(),
                },
            )
            .unwrap()
    }
    fn finish(&self, name: &str, deliverable: &str) -> ReportOutcome {
        self.store
            .report_finished(
                &self.held(name, worker(), 40),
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
        extra: Default::default(),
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
    // still there after a deserialize/serialize round trip. Nobody holds
    // the assignment yet, so the coordinator writes the note.
    f.coord_evidence("a", "e1", "hello");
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
            &f.m(coord(), 30),
            &id("a"),
            Evidence {
                evidence_id: EvidenceId::parse("e2").unwrap(),
                kind: EvidenceKind::parse("note").unwrap(),
                reference: String::new(),
                text: "x".into(),
                supersedes: None,
                extra: Default::default(),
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
    let m = Mutation::new(OpId::parse("finish-a").unwrap(), worker(), at(40))
        .expecting(ClaimGeneration(1));
    let outcome = f
        .store
        .report_finished(&m, &id("a"), finish_request("d1"))
        .unwrap();
    assert!(outcome.accepted);
    assert!(outcome.projection.starts_with("DONE: a"));
    let before = snapshot(&f.store.root());
    // The retry is the same operation, generation included; only its
    // clock moved, and the fingerprint excludes the clock.
    let retry = Mutation::new(OpId::parse("finish-a").unwrap(), worker(), at(9_999))
        .expecting(ClaimGeneration(1));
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
        .report_finished(&f.mg(worker(), 60, 1), &id("a"), finish_request("d1"))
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
            &f.mg(worker(), 31, 1),
            &id("a"),
            Evidence {
                evidence_id: EvidenceId::parse("e2").unwrap(),
                kind: EvidenceKind::parse("correction").unwrap(),
                reference: String::new(),
                text: "corrected".into(),
                supersedes: Some(EvidenceId::parse("e1").unwrap()),
                extra: Default::default(),
            },
        )
        .unwrap();
    f.deliverable("a", "d1");
    f.store
        .add_deliverable_head(
            &f.mg(worker(), 32, 1),
            &id("a"),
            &DeliverableId::parse("d1").unwrap(),
            DeliverableHead {
                head: "def456".into(),
                note: "rebased".into(),
                extra: Default::default(),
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
    // The fence stayed up across the reopen, so that claim is generation 2.
    f.store.claim(&f.m(worker2(), 70), &id("a"), 3_600).unwrap();
    let outcome = f
        .store
        .report_finished(&f.mg(worker2(), 80, 2), &id("a"), finish_request("d1"))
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
                extra: Default::default(),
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
        extra: Default::default(),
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
    // b waits on an unclosed blocker, so nobody can claim it and the
    // honest evidence is the coordinator's to write.
    f.coord_evidence("b", "e0", "honest evidence");
    let events = f.store.events(None).unwrap();
    // Cyclic, hand-edited with a far-future clock.
    let mut cycle = f.craft(&events[0], "hand-cycle");
    cycle.assignment_id = id("a");
    cycle.recorded_at = at(999_999_999);
    cycle.event = EventKind::DependencyAdded {
        blocker: id("b"),
        extra: Default::default(),
    };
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
            extra: Default::default(),
        },
        backfill_decision: None,
        extra: Default::default(),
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
            extra: Default::default(),
        },
        backfill_decision: None,
        extra: Default::default(),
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
    // The altered evidence doesn't apply. The cycle doesn't quarantine
    // either: nothing says which of its two edges was meant, so both stand
    // and neither assignment can become ready until a coordinator cuts one.
    assert_eq!(f.store.show(&id("b")).unwrap().dependencies, vec![id("a")]);
    assert_eq!(f.store.show(&id("a")).unwrap().dependencies, vec![id("b")]);
    assert!(f.store.ready().unwrap().is_empty());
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
        action: OfflineAction::Claim {
            lease_seconds: 60,
            extra: Default::default(),
        },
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
                extra: Default::default(),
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
            &f.mg(worker(), 30, 1),
            &id("123"),
            Evidence {
                evidence_id: EvidenceId::parse("0042").unwrap(),
                kind: EvidenceKind::parse("note").unwrap(),
                reference: String::new(),
                text: fenced.clone(),
                supersedes: None,
                extra: Default::default(),
            },
        )
        .unwrap();
    f.store
        .add_deliverable(
            &f.mg(worker(), 31, 1),
            &id("123"),
            Deliverable {
                deliverable_id: DeliverableId::parse("7").unwrap(),
                kind: String::new(),
                description: String::new(),
                heads: Vec::new(),
                extra: Default::default(),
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
            extra: Default::default(),
        });
    });
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    // The check measures a real file now, so the declared output exists
    // under the work root before the holder names it.
    f.write_work("ext/minibeads/src/lib.rs", "pub fn thing() {}\n");
    let check = f
        .store
        .check_writable(
            &f.mg(worker(), 25, 1),
            &id("a"),
            &f.work_root(),
            vec!["ext/minibeads/src/lib.rs".into()],
        )
        .unwrap();
    assert!(check.passed, "{check:?}");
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
    f.coord_evidence("a", "e1", "same");
    f.store
        .link_message(
            &f.m(coord(), 21),
            &id("a"),
            LinkedMessage {
                inbox_id: InboxId::parse("inbox-1").unwrap(),
                message_id: MessageId::parse("msg-1").unwrap(),
                purpose: MessagePurpose::Brief,
                extra: Default::default(),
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
    f.coord_evidence("a", "e1", "same");
    f.store
        .link_message(
            &f.m(coord(), 30),
            &id("a"),
            LinkedMessage {
                inbox_id: InboxId::parse("inbox-1").unwrap(),
                message_id: MessageId::parse("msg-1").unwrap(),
                purpose: MessagePurpose::Brief,
                extra: Default::default(),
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
            outputs: None,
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
    // The lagging projection can't hand out a second claim. With a torn
    // event in the journal the refusal comes first and writes nothing: the
    // fold can't see what the torn file holds, so a repair built on it
    // could erase the one readable record of the holder.
    assert!(f.store.claim(&f.m(worker2(), 30), &id("a"), 60).is_err());
    assert!(
        !f.store.root().join("claims/a.json").exists(),
        "a refused mutation repaired the projection around an event it couldn't read"
    );

    // An outbox entry survives until a read-back acknowledges it. The
    // intent names generation 1, because a holder's offline work has to
    // carry the fence it expects to land under; w2 can take that claim
    // later, while w1 still holds a.
    f.store
        .outbox_queue(OfflineIntent {
            schema: OUTBOX_SCHEMA.into(),
            op_id: OpId::parse("queued-1").unwrap(),
            assignment_id: id("ghost"),
            actor: worker2(),
            recorded_at: at(30),
            expected_claim_generation: Some(ClaimGeneration(1)),
            action: OfflineAction::Evidence(Evidence {
                evidence_id: EvidenceId::parse("e1").unwrap(),
                kind: EvidenceKind::parse("note").unwrap(),
                reference: String::new(),
                text: "waits".into(),
                supersedes: None,
                extra: Default::default(),
            }),
            extra: Default::default(),
        })
        .unwrap();
    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.kept.len(), 1);
    assert_eq!(f.store.outbox_list().unwrap().len(), 1);
    // The torn event fences every mutation until a person settles it,
    // because this mb can't know whether a claim sits inside it and it
    // won't reuse the sequence it spent. Reads and the queued intent
    // above stayed available the whole time.
    error_named(
        f.store
            .create(&f.m(coord(), 31), Some(id("ghost")), f.facts()),
        "unreadable-event",
    );
    fs::remove_file(f.store.root().join("records/a/events/evt-torn.json")).unwrap();
    // Once the journal reads again, the next mutation repairs the
    // projection from it, as before.
    f.dispatch("ghost");
    assert!(f.store.root().join("claims/a.json").is_file());
    f.store
        .claim(&f.m(worker2(), 31), &id("ghost"), 3_600)
        .unwrap();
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
            extra: Default::default(),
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
            extra: Default::default(),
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
            &f.mg(worker(), 41, 1),
            &id("manager"),
            WaitingClaim {
                event_id: WaitEventId::parse("child-done-1").unwrap(),
                summary: String::new(),
                extra: Default::default(),
            },
        )
        .unwrap();
    assert_eq!(
        f.store
            .set_state(
                &f.mg(worker(), 42, 1),
                &id("manager"),
                State::Working,
                "event arrived"
            )
            .unwrap()
            .state,
        State::Working
    );
    // Out of set, a `..` path, and over the byte bound are all named. The
    // store measures the real files itself now, so the total it reports
    // is the 500 bytes inside the set and nothing the caller claimed.
    f.write_work("ext/other/x.rs", "pub fn other() {}\n");
    f.write_work("ext/secret", "not an output\n");
    f.write_work("ext/minibeads/src/big.rs", &"x".repeat(500));
    let check = f
        .store
        .check_writable(
            &f.mg(worker(), 43, 1),
            &id("manager"),
            &f.work_root(),
            vec![
                "ext/other/x.rs".into(),
                "ext/minibeads/../secret".into(),
                "ext/minibeads/src/big.rs".into(),
            ],
        )
        .unwrap();
    assert!(!check.passed, "{check:?}");
    assert_eq!(check.byte_total, Some(500));
    for expected in [
        "ext/other/x.rs is outside the declared writable set",
        "ext/minibeads/../secret",
        "500 bytes, over the 100 byte bound",
    ] {
        assert!(
            check.violations.iter().any(|v| v.contains(expected)),
            "{expected:?} isn't named in {:?}",
            check.violations
        );
    }
    f.store
        .claim(&f.m(worker2(), 44), &id("child"), 3_600)
        .unwrap();
    let mut request = finish_request("none");
    request.deliverables = Vec::new();
    request.non_code_output = Some("a report".into());
    assert!(
        f.store
            .report_finished(&f.mg(worker2(), 45, 1), &id("child"), request)
            .unwrap()
            .accepted
    );
    f.write_work("ext/minibeads/src/lib.rs", &"y".repeat(50));
    let check = f
        .store
        .check_writable(
            &f.mg(worker(), 46, 1),
            &id("manager"),
            &f.work_root(),
            vec!["ext/minibeads/src/lib.rs".into()],
        )
        .unwrap();
    assert!(check.passed && check.byte_total == Some(50), "{check:?}");
    // A missing fact is named, and the refused claim stays in history.
    let mut incomplete = finish_request("d1");
    incomplete.handoff_ref = String::new();
    assert!(
        !f.store
            .report_finished(&f.mg(worker(), 47, 1), &id("manager"), incomplete)
            .unwrap()
            .accepted
    );
    f.store
        .report_blocked(
            &f.mg(worker(), 48, 1),
            &id("manager"),
            BlockedClaim {
                actor_needed: "coordinator".into(),
                need: "a decision".into(),
                reachability: Reachability::Unknown,
                timer: None,
                summary: String::new(),
                extra: Default::default(),
            },
        )
        .unwrap();
    f.store
        .release_claim(&f.mg(worker(), 49, 1), &id("manager"), "handing back")
        .unwrap();
    f.store
        .claim(&f.m(worker(), 50), &id("manager"), 3_600)
        .unwrap();
    // The passing check belonged to generation 1. This test used to finish
    // at generation 2 over it anyway, which was the hole itself; the door
    // now names both generations until this holder rechecks its outputs.
    let stale = f.finish("manager", "d1");
    assert!(!stale.accepted, "{}", stale.projection);
    assert!(
        stale.refusals.iter().any(|r| r.starts_with("writable-set")
            && r.contains("claim generation 1")
            && r.contains("generation 2")),
        "{:?}",
        stale.refusals
    );
    let check = f
        .store
        .check_writable(
            &f.mg(worker(), 51, 2),
            &id("manager"),
            &f.work_root(),
            vec!["ext/minibeads/src/lib.rs".into()],
        )
        .unwrap();
    assert!(check.passed, "{check:?}");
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
            &f.mg(worker2(), 63, 1),
            &id("pinned"),
            Deliverable {
                deliverable_id: DeliverableId::parse("d2").unwrap(),
                kind: "code".into(),
                description: String::new(),
                heads: Vec::new(),
                extra: Default::default(),
            },
        )
        .unwrap();
    assert!(
        f.store
            .report_finished(&f.mg(worker2(), 64, 1), &id("pinned"), finish_request("d2"))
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
    f.coord_evidence("a", "e1", "still working");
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
    // Naming the right generation doesn't make w2 the holder.
    let error = f
        .store
        .renew(&f.mg(worker2(), 30, 1), &id("a"), 60)
        .unwrap_err()
        .to_string();
    assert!(error.contains("not-the-holder"), "{error}");
    let renewed = f
        .store
        .renew(&f.mg(worker(), 30, 1), &id("a"), 7_200)
        .unwrap();
    assert_eq!(renewed.active_claim().unwrap().until, Some(at(30 + 7_200)));
    let released = f
        .store
        .release_claim(&f.mg(worker(), 40, 1), &id("a"), "done for now")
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
fn a_claim_fence_names_the_generation_the_claim_hands_out() {
    let f = Fixture::new();
    f.dispatch("a");
    // A lane told it will hold generation 1 passes that 1 to its first
    // claim. The fence used to read it as the generation the assignment was
    // at, so two real lanes were refused as stale on work nobody else held,
    // and the duplicate-and-stale counter crossed on refusals that were
    // never a lost race.
    let claimed = f
        .store
        .claim(&f.mg(worker(), 20, 1), &id("a"), 3_600)
        .unwrap();
    assert_eq!(claimed.claim_generation(), ClaimGeneration(1));
    assert_eq!(f.store.counters(at(100)).unwrap().stale_claim_refusals, 0);

    // The old reading, the generation the assignment was at before the
    // claim, is a number no holder verb ever carries, so it refuses now. The
    // refusal says what a claim would hand out and what to do instead.
    f.dispatch("b");
    let message = error_named(
        f.store.claim(&f.mg(worker2(), 30, 0), &id("b"), 60),
        "stale-claim",
    );
    assert!(message.contains("hand out generation 0"), "{message}");
    assert!(message.contains("would hand out 1"), "{message}");
    assert!(message.contains("omit it"), "{message}");
    assert_eq!(f.store.counters(at(100)).unwrap().stale_claim_refusals, 1);

    // The fence stays exact after a release, where the next claim hands out
    // 2: a caller still holding the 1 it read before the assignment moved
    // is refused, and the caller who read the move is not.
    f.store
        .release_claim(&f.mg(worker(), 40, 1), &id("a"), "done for now")
        .unwrap();
    let message = error_named(
        f.store.claim(&f.mg(worker2(), 50, 1), &id("a"), 60),
        "stale-claim",
    );
    assert!(message.contains("would hand out 2"), "{message}");
    let reclaimed = f
        .store
        .claim(&f.mg(worker2(), 51, 2), &id("a"), 60)
        .unwrap();
    assert_eq!(reclaimed.claim_generation(), ClaimGeneration(2));
    // Leaving the fence off still takes whichever generation comes next.
    let open = f.store.claim(&f.m(worker(), 52), &id("b"), 60).unwrap();
    assert_eq!(open.claim_generation(), ClaimGeneration(1));
}

#[test]
fn a_refused_attempt_names_the_claims_holder_and_keeps_the_caller_apart() {
    let f = Fixture::new();
    f.dispatch("unheld");
    f.working("held"); // test-registry/w1 holds it at generation 1
    f.dispatch("gone");
    f.store
        .abandon(&f.m(coord(), 25), &id("gone"), "not needed")
        .unwrap();

    // Each refusal comes from w2, who holds nothing. The store still records
    // the caller in the event's own `holder` field for these, as it did
    // before the fold stopped trusting it, so this covers old journals too.
    error_named(
        f.store.claim(&f.mg(worker2(), 30, 5), &id("unheld"), 60),
        "stale-claim",
    );
    error_named(
        f.store.claim(&f.mg(worker2(), 31, 5), &id("held"), 60),
        "stale-claim",
    );
    error_named(
        f.store.claim(&f.m(worker2(), 32), &id("held"), 60),
        "duplicate-claim",
    );
    error_named(
        f.store.claim(&f.m(worker2(), 33), &id("gone"), 60),
        "claim-refused",
    );

    let conflicts = f.store.conflicts(at(100)).unwrap();
    let on = |assignment: &str, name: &str| {
        let mut found = conflicts
            .iter()
            .filter(|c| c.assignment_id == Some(id(assignment)) && c.name == name);
        let one = found
            .next()
            .unwrap_or_else(|| panic!("{name} on {assignment}"));
        assert!(found.next().is_none(), "{name} on {assignment} twice");
        one
    };
    let caller = Some(worker2().label());
    let real = Some(worker().label());

    // Unheld work has no holder, and the caller isn't promoted into one.
    for (assignment, name) in [("unheld", "stale-claim"), ("gone", "claim-refused")] {
        let conflict = on(assignment, name);
        assert_eq!(conflict.holder, None, "{name} on {assignment}");
        assert_eq!(conflict.attempted_by, caller, "{name} on {assignment}");
    }
    // Held work names its real holder whatever the refusal was, so the one
    // column means one thing across stale, duplicate, and refused claims.
    for name in ["stale-claim", "duplicate-claim"] {
        let conflict = on("held", name);
        assert_eq!(conflict.holder, real, "{name}");
        assert_eq!(conflict.attempted_by, caller, "{name}");
    }
    // The wire form keeps both names and omits an absent holder.
    let wire = serde_json::to_value(on("unheld", "stale-claim")).unwrap();
    assert!(wire.get("holder").is_none(), "{wire}");
    assert_eq!(wire["attempted_by"], worker2().label());
}

#[test]
fn blocked_waiting_counters_and_prune_report_only() {
    let f = Fixture::new();
    f.working("a");
    let blocked = f
        .store
        .report_blocked(
            &f.mg(worker(), 30, 1),
            &id("a"),
            BlockedClaim {
                actor_needed: "coordinator".into(),
                need: "a decision on D2".into(),
                reachability: Reachability::Alive,
                timer: Some(TimerPolicy {
                    after_seconds: 3_600,
                    action: "alarm the coordinator".into(),
                    extra: Default::default(),
                }),
                summary: String::new(),
                extra: Default::default(),
            },
        )
        .unwrap();
    assert!(blocked
        .projection
        .starts_with("BLOCKED: a needs a decision"));
    assert!(f.store.claim(&f.m(worker2(), 31), &id("a"), 60).is_err());
    let _ = f.finish("a", "missing");
    let counters = f.store.counters(at(100)).unwrap();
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
        .set_state(&f.mg(worker(), 40, 1), &id("a"), State::Working, "answered")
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
        extra: Default::default(),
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
        outputs: None,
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

// Must-fix regressions. The concurrent-process lock race, readonly, and
// exit codes belong to the CLI tests; everything below stays in the store,
// with injected clocks throughout.

fn note(evidence_id: &str, kind: &str, text: &str) -> Evidence {
    Evidence {
        evidence_id: EvidenceId::parse(evidence_id).unwrap(),
        kind: EvidenceKind::parse(kind).unwrap(),
        reference: String::new(),
        text: text.to_owned(),
        supersedes: None,
        extra: Default::default(),
    }
}

fn deliverable_record(deliverable: &str) -> Deliverable {
    Deliverable {
        deliverable_id: DeliverableId::parse(deliverable).unwrap(),
        kind: "code".into(),
        description: "the thing".into(),
        heads: Vec::new(),
        extra: Default::default(),
    }
}

fn intent(
    op: &str,
    name: &str,
    actor: Actor,
    seconds: i64,
    generation: Option<u64>,
    action: OfflineAction,
) -> OfflineIntent {
    OfflineIntent {
        schema: OUTBOX_SCHEMA.into(),
        op_id: OpId::parse(op).unwrap(),
        assignment_id: id(name),
        actor,
        recorded_at: at(seconds),
        expected_claim_generation: generation.map(ClaimGeneration),
        action,
        extra: Default::default(),
    }
}

/// The refusal, checked to carry the name a caller would branch on.
fn error_named<T: std::fmt::Debug>(result: Result<T>, expected: &str) -> String {
    let error = result.unwrap_err().to_string();
    assert!(error.contains(expected), "{expected:?} isn't in {error:?}");
    error
}

impl Fixture {
    fn dispatch_writable(&self, name: &str, prefixes: &[&str], byte_bound: Option<u64>) {
        self.dispatch_with(name, |facts| {
            facts.writable_set = Some(WritableSet {
                prefixes: prefixes.iter().map(|p| (*p).to_owned()).collect(),
                byte_bound,
                lease_until: None,
                extra: Default::default(),
            })
        });
    }
    fn dispatch_allocated(&self, name: &str, allocations: &[&str]) {
        self.dispatch_with(name, |facts| {
            facts.allocations = allocations
                .iter()
                .map(|a| AllocationId::parse(a).unwrap())
                .collect()
        });
    }
    fn check(&self, actor: Actor, name: &str, seconds: i64, paths: &[&str]) -> WritableCheck {
        self.store
            .check_writable(
                &self.held(name, actor, seconds),
                &id(name),
                &self.work_root(),
                paths.iter().map(|p| (*p).to_owned()).collect(),
            )
            .unwrap()
    }
    fn close(&self, name: &str) {
        self.store
            .close(&self.m(coord(), 50), &id(name), "accepted")
            .unwrap();
    }
}

#[test]
fn superseded_session_omitting_the_generation_cant_write_or_abandon() {
    // M2/M3. The same session loses the claim and wins a later one, so its
    // digest can't tell its old intent from its current work.
    let f = Fixture::new();
    f.working("a");
    f.store
        .takeover(&f.m(worker2(), 10_000), &id("a"), ClaimGeneration(1), 3_600)
        .unwrap();
    f.store
        .release_claim(&f.mg(worker2(), 10_001, 2), &id("a"), "handing back")
        .unwrap();
    let claimed = f
        .store
        .claim(&f.m(worker(), 10_002), &id("a"), 3_600)
        .unwrap();
    assert_eq!(claimed.claim_generation(), ClaimGeneration(3));

    error_named(
        f.store
            .add_evidence(&f.m(worker(), 10_003), &id("a"), note("e1", "note", "old")),
        "missing-claim-generation",
    );
    error_named(
        f.store.add_evidence(
            &f.mg(worker(), 10_004, 1),
            &id("a"),
            note("e1", "note", "old"),
        ),
        "stale-generation",
    );
    error_named(
        f.store
            .abandon(&f.m(worker(), 10_005), &id("a"), "giving up"),
        "not-the-coordinator",
    );
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.state, State::Working);
    assert!(view.evidence.is_empty());
    // The current generation still writes, because the fence asks who
    // holds the work now rather than shutting the holder out.
    f.store
        .add_evidence(
            &f.mg(worker(), 10_006, 3),
            &id("a"),
            note("e1", "note", "current"),
        )
        .unwrap();
    assert_eq!(f.store.show(&id("a")).unwrap().evidence.len(), 1);
}

#[test]
fn stranger_cant_run_the_coordinator_verbs() {
    // M3. Actors are self-asserted, so this is the protocol checking
    // somebody rather than a security boundary, but the declared lane is
    // still the only one that makes terminal and dependency decisions.
    let f = Fixture::new();
    f.dispatch("blocker");
    f.dispatch_with("waiting", |facts| facts.dependencies = vec![id("blocker")]);
    error_named(
        f.store
            .dep_remove(&f.m(stranger(), 20), &id("waiting"), &id("blocker")),
        "not-the-coordinator",
    );
    error_named(
        f.store
            .dep_add(&f.m(stranger(), 21), &id("blocker"), &id("waiting")),
        "not-the-coordinator",
    );
    error_named(
        f.store.set_state(
            &f.m(stranger(), 22),
            &id("waiting"),
            State::Released,
            "mine now",
        ),
        "not-the-coordinator",
    );
    error_named(
        f.store
            .abandon(&f.m(stranger(), 23), &id("waiting"), "mine now"),
        "not-the-coordinator",
    );
    let waiting = f.store.show(&id("waiting")).unwrap();
    assert_eq!(waiting.state, State::Queued);
    assert_eq!(waiting.dependencies, vec![id("blocker")]);

    // The holder's own finish still works. Closing it doesn't, because
    // accepting the work stays with the coordinator.
    f.dispatch_allocated("done", &["scratch-done"]);
    f.store
        .claim(&f.m(worker(), 24), &id("done"), 3_600)
        .unwrap();
    fs::write(f.scratch.join("scratch-done/output.txt"), "work").unwrap();
    f.completed("done", "d1");
    error_named(
        f.store
            .close(&f.m(worker(), 51), &id("done"), "I accept my own work"),
        "not-the-coordinator",
    );
    error_named(
        f.store.close(&f.m(stranger(), 52), &id("done"), "accepted"),
        "not-the-coordinator",
    );
    f.close("done");
    error_named(
        f.store.reopen(&f.m(stranger(), 53), &id("done"), "again"),
        "not-the-coordinator",
    );
    error_named(
        f.store.recycle(&f.m(stranger(), 54), &id("done"), None),
        "not-the-coordinator",
    );
    assert!(f.scratch.join("scratch-done/output.txt").exists());
    let recycled = f
        .store
        .recycle(&f.m(coord(), 55), &id("done"), None)
        .unwrap();
    assert_eq!(
        recycled.removed,
        vec![AllocationId::parse("scratch-done").unwrap()]
    );
}

#[test]
fn stranger_chain_leaves_the_scratch_file_in_place() {
    // The review's chain end to end: release the work, write harvest
    // evidence over it, plan a recycle, and run it. Every step used to
    // accept a stranger, so the file at the end is the assertion.
    let f = Fixture::new();
    f.dispatch_allocated("victim", &["scratch-victim"]);
    f.store
        .claim(&f.m(worker(), 20), &id("victim"), 3_600)
        .unwrap();
    let keep = f.scratch.join("scratch-victim/keep.txt");
    fs::write(&keep, "precious").unwrap();

    // A stranger's child would block the manager's finish too, so the
    // parent edge needs the coordinator or the parent's own holder.
    let mut child = f.facts();
    child.parent = Some(id("victim"));
    error_named(
        f.store
            .create(&f.mg(stranger(), 21, 1), Some(id("child")), child),
        "not-the-holder",
    );
    error_named(
        f.store.set_state(
            &f.m(stranger(), 22),
            &id("victim"),
            State::Released,
            "done here",
        ),
        "not-the-coordinator",
    );
    error_named(
        f.store.add_evidence(
            &f.mg(stranger(), 23, 1),
            &id("victim"),
            note("h1", "harvest", "outputs collected"),
        ),
        "not-the-holder",
    );
    let plan = f.store.recycle_plan(&id("victim")).unwrap();
    assert!(!plan.safe, "{plan:?}");
    assert_eq!(plan.entries[0].action, "keep");
    error_named(
        f.store
            .recycle(&f.m(stranger(), 24), &id("victim"), Some(&plan.plan_hash)),
        "not-the-coordinator",
    );
    assert_eq!(fs::read_to_string(&keep).unwrap(), "precious");
    let view = f.store.show(&id("victim")).unwrap();
    assert_eq!(view.state, State::Working);
    assert!(view.evidence.is_empty());
    assert_eq!(f.store.list().unwrap().len(), 1);
}

#[test]
fn harvest_evidence_alone_doesnt_make_released_or_abandoned_recyclable() {
    // Even the coordinator's honest harvest note is a note about
    // collection. Only finished or closed work whose accepted finish
    // collected the outputs recycles.
    let f = Fixture::new();
    f.dispatch_allocated("rel", &["scratch-rel"]);
    f.dispatch_allocated("abn", &["scratch-abn"]);
    for name in ["rel", "abn"] {
        fs::write(f.scratch.join(format!("scratch-{name}/data.txt")), name).unwrap();
        f.evidence_with(f.m(coord(), 30), name, "h1", "harvest", "outputs collected");
    }
    f.store
        .set_state(&f.m(coord(), 31), &id("rel"), State::Released, "not needed")
        .unwrap();
    f.store
        .abandon(&f.m(coord(), 32), &id("abn"), "not needed")
        .unwrap();

    for name in ["rel", "abn"] {
        let plan = f.store.recycle_plan(&id(name)).unwrap();
        assert!(!plan.safe, "{plan:?}");
        assert_eq!(plan.entries[0].action, "keep");
        assert!(
            plan.entries[0]
                .reasons
                .iter()
                .any(|r| r.contains("harvest evidence alone doesn't prove collection")),
            "{plan:?}"
        );
        let report = f.store.recycle(&f.m(coord(), 40), &id(name), None).unwrap();
        assert!(report.removed.is_empty(), "{report:?}");
        assert!(f.scratch.join(format!("scratch-{name}/data.txt")).exists());
    }
}

#[test]
fn empty_writable_check_is_recorded_failed_and_the_finish_stays_shut() {
    // M4. An empty list used to record a passing verdict, because no path
    // in it violated anything.
    let f = Fixture::new();
    f.dispatch_writable("a", &["out"], Some(100));
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.write_work("out/file.txt", "real output");
    let check = f.check(worker(), "a", 25, &[]);
    assert!(!check.passed, "{check:?}");
    assert!(
        check
            .violations
            .iter()
            .any(|v| v.contains("no paths were listed")),
        "{check:?}"
    );
    assert!(
        !f.store
            .show(&id("a"))
            .unwrap()
            .writable_check
            .unwrap()
            .passed
    );

    f.deliverable("a", "d1");
    let refused = f.finish("a", "d1");
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("writable-set")),
        "{:?}",
        refused.refusals
    );
    // A real check opens the disk guard, and the other facts still have to
    // be real: whitespace isn't a non-code output, and a blank validation
    // pointer doesn't hide beside an honest one.
    assert!(f.check(worker(), "a", 41, &["out/file.txt"]).passed);
    let mut whitespace = finish_request("d1");
    whitespace.deliverables = Vec::new();
    whitespace.non_code_output = Some(" \t ".into());
    let refused = f
        .store
        .report_finished(&f.mg(worker(), 42, 1), &id("a"), whitespace)
        .unwrap();
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("deliverables:")),
        "{:?}",
        refused.refusals
    );
    let mut blank = finish_request("d1");
    blank.validation_refs = vec!["cargo test assignments".into(), "  ".into()];
    let refused = f
        .store
        .report_finished(&f.mg(worker(), 43, 1), &id("a"), blank)
        .unwrap();
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("validation-refs:")),
        "{:?}",
        refused.refusals
    );
    let outcome = f.finish("a", "d1");
    assert!(outcome.accepted, "{}", outcome.projection);
}

#[test]
fn writable_check_measures_real_files_itself() {
    let f = Fixture::new();
    f.dispatch_writable("a", &["out"], Some(100));
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.write_work("out/real.txt", &"r".repeat(10));
    f.write_work("out/big.bin", &"b".repeat(500));

    let ghost = f.check(worker(), "a", 25, &["out/ghost.txt"]);
    assert!(!ghost.passed && ghost.byte_total == Some(0), "{ghost:?}");
    assert!(
        ghost.violations.iter().any(|v| v.contains("doesn't exist")),
        "{ghost:?}"
    );
    // The prefix directory itself is lexically inside the set, and listing
    // it verifies nothing about the outputs under it.
    let directory = f.check(worker(), "a", 26, &["out"]);
    assert!(!directory.passed, "{directory:?}");
    assert!(
        directory
            .violations
            .iter()
            .any(|v| v.contains("isn't a regular file")),
        "{directory:?}"
    );
    // There's no byte_total argument to lie with. The store weighs the
    // file, so 500 real bytes break the 100 byte bound however they're
    // described.
    let big = f.check(worker(), "a", 27, &["out/big.bin"]);
    assert!(!big.passed && big.byte_total == Some(500), "{big:?}");
    assert!(
        big.violations
            .iter()
            .any(|v| v.contains("500 bytes, over the 100 byte bound")),
        "{big:?}"
    );
    let real = f.check(worker(), "a", 28, &["out/real.txt"]);
    assert!(real.passed && real.byte_total == Some(10), "{real:?}");
}

#[test]
fn empty_and_absolute_writable_prefixes_are_refused_at_dispatch() {
    // An empty prefix would admit every path, which is how the lexical
    // guard used to open for anything at all.
    let f = Fixture::new();
    for (name, prefixes, expected) in [
        ("empty-prefix", vec!["".to_owned()], "is empty"),
        (
            "absolute",
            vec!["/etc".to_owned()],
            "isn't a plain relative path",
        ),
        ("no-prefixes", Vec::new(), "needs at least one path prefix"),
        ("dotdot", vec!["out/../etc".to_owned()], "`..` segment"),
    ] {
        let mut facts = f.facts();
        facts.writable_set = Some(WritableSet {
            prefixes,
            byte_bound: Some(100),
            lease_until: None,
            extra: Default::default(),
        });
        error_named(
            f.store.create(&f.m(coord(), 10), Some(id(name)), facts),
            expected,
        );
    }
    assert!(f.store.list().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn writable_check_sees_through_symlinks() {
    // Lexical prefixes don't see links, so containment is judged again on
    // the canonical path relative to the canonical root.
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    f.dispatch_writable("a", &["out"], None);
    f.dispatch_writable("b", &["linked"], None);
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.store.claim(&f.m(worker2(), 21), &id("b"), 3_600).unwrap();
    f.write_work("out/real.txt", "real");
    f.write_work("outside/secret.txt", "secret");
    f.write_work("elsewhere/file.txt", "elsewhere");
    symlink(
        f.work_root().join("outside"),
        f.work_root().join("out/escape"),
    )
    .unwrap();
    symlink(
        f.work_root().join("out/real.txt"),
        f.work_root().join("out/link.txt"),
    )
    .unwrap();
    symlink(
        f.work_root().join("elsewhere"),
        f.work_root().join("linked"),
    )
    .unwrap();

    // A directory link carries a lexically-inside path outside the set.
    let escape = f.check(worker(), "a", 25, &["out/escape/secret.txt"]);
    assert!(!escape.passed, "{escape:?}");
    assert!(
        escape
            .violations
            .iter()
            .any(|v| v.contains("resolves to outside/secret.txt")),
        "{escape:?}"
    );
    // Declared outputs are plain files, even when the link points inside.
    let linked_file = f.check(worker(), "a", 26, &["out/link.txt"]);
    assert!(!linked_file.passed, "{linked_file:?}");
    assert!(
        linked_file
            .violations
            .iter()
            .any(|v| v.contains("is a symlink")),
        "{linked_file:?}"
    );
    // A prefix that's itself a link elsewhere can't smuggle its target in.
    let linked_prefix = f.check(worker2(), "b", 27, &["linked/file.txt"]);
    assert!(!linked_prefix.passed, "{linked_prefix:?}");
    assert!(
        linked_prefix
            .violations
            .iter()
            .any(|v| v.contains("resolves to elsewhere/file.txt")),
        "{linked_prefix:?}"
    );
    assert!(f.check(worker(), "a", 28, &["out/real.txt"]).passed);
}

fn fold_names(folded: &FoldedStore) -> Vec<String> {
    folded.conflicts.iter().map(|c| c.name.clone()).collect()
}

fn rewrite_evidence(event: &mut Event, evidence_id: &str, text: &str) {
    let EventKind::EvidenceAdded { evidence, .. } = &mut event.event else {
        panic!("expected an evidence event");
    };
    evidence.evidence_id = EvidenceId::parse(evidence_id).unwrap();
    evidence.text = text.to_owned();
}

#[test]
fn fold_verifies_copies_before_choosing_whatever_order_they_arrive_in() {
    // M5. A tampered copy can keep the genuine hash field, sequence, and
    // id, so sorting on those fields alone left the winner to directory
    // order. Both input orders go through fold_events directly here,
    // because the store's own directory order is only one of them.
    let f = Fixture::new();
    f.working("a");
    f.evidence("a", "e1", "genuine");
    let events = f.store.events(None).unwrap();
    let genuine = events
        .iter()
        .find(|e| matches!(e.event, EventKind::EvidenceAdded { .. }))
        .unwrap()
        .clone();
    let same_fold = |left: Vec<Event>, extra: Event| {
        let mut forward = left.clone();
        forward.push(extra.clone());
        let mut backward = vec![extra];
        backward.extend(left.iter().rev().cloned());
        let forward = fold_events(forward);
        let backward = fold_events(backward);
        assert_eq!(forward.assignments, backward.assignments);
        assert_eq!(forward.conflicts, backward.conflicts);
        assert_eq!(forward.events, backward.events);
        forward
    };

    let mut tampered = genuine.clone();
    rewrite_evidence(&mut tampered, "e1", "tampered");
    assert_eq!(tampered.hash, genuine.hash, "the copy keeps the hash field");
    assert_eq!(tampered.sequence, genuine.sequence);
    assert_eq!(tampered.event_id, genuine.event_id);
    let folded = same_fold(events.clone(), tampered.clone());
    let names = fold_names(&folded);
    for expected in ["duplicate-event", "altered-event-hash"] {
        assert!(
            names.contains(&expected.to_owned()),
            "{expected} missing from {names:?}"
        );
    }
    let view = folded.get(&id("a")).unwrap();
    assert_eq!(view.evidence.len(), 1);
    assert_eq!(
        view.evidence[0].text, "genuine",
        "a copy that verifies wins"
    );

    // Two resealed copies both verify, since the hash isn't keyed. Nobody
    // can say which one a person meant, so the fold picks the canonically
    // first and names the duplicate, the same way in both orders.
    let mut resealed = tampered;
    resealed.seal().unwrap();
    let folded = same_fold(events.clone(), resealed);
    assert!(fold_names(&folded).contains(&"duplicate-event".to_owned()));
    assert!(!fold_names(&folded).contains(&"altered-event-hash".to_owned()));
    assert_eq!(folded.get(&id("a")).unwrap().evidence.len(), 1);

    // A forged id is a different door: the event reseals cleanly, but its
    // id isn't the one its operation derives, so one operation can't
    // become two events.
    let mut forged = genuine;
    forged.op_id = OpId::parse("forged-op").unwrap();
    forged.event_id = EventId::parse("evt-forged").unwrap();
    forged.sequence = Some(Sequence(4));
    rewrite_evidence(&mut forged, "e-forged", "forged");
    forged.seal().unwrap();
    assert_eq!(forged.compute_hash().unwrap(), forged.hash);
    let folded = same_fold(events, forged);
    assert!(fold_names(&folded).contains(&"altered-event-id".to_owned()));
    let view = folded.get(&id("a")).unwrap();
    assert_eq!(view.evidence.len(), 1);
    assert_eq!(view.evidence[0].evidence_id.as_str(), "e1");
}

/// The three strings the old marker carried, guessable from the ids alone.
fn legacy_marker(assignment: &str, allocation: &str) -> String {
    serde_json::to_string_pretty(&serde_json::json!({
        "schema": "mb-assignment-allocation/1",
        "assignment_id": assignment,
        "allocation_id": allocation,
    }))
    .unwrap()
}

#[test]
fn planted_legacy_marker_with_data_is_refused_at_create() {
    // M6. Anyone who knows the two ids can guess a /1 marker, so create
    // no longer adopts one, which is what makes it safe for recycling to
    // honor the ones the journal already records.
    let f = Fixture::new();
    let dir = f.scratch.join("scratch-planted");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(".mb-assignment-allocation.json"),
        legacy_marker("a", "scratch-planted"),
    )
    .unwrap();
    fs::write(dir.join("data.txt"), "somebody else's").unwrap();

    let mut facts = f.facts();
    facts.allocations = vec![AllocationId::parse("scratch-planted").unwrap()];
    error_named(
        f.store.create(&f.m(coord(), 10), Some(id("a")), facts),
        "unknown-allocation",
    );
    assert!(f.store.list().unwrap().is_empty());
    assert_eq!(
        fs::read_to_string(dir.join("data.txt")).unwrap(),
        "somebody else's"
    );
}

#[test]
fn contents_replaced_after_the_plan_keep_the_new_data() {
    // The replacement is the same size as the original, so only a digest
    // that covers contents can tell the plan went stale.
    let f = Fixture::new();
    f.dispatch_allocated("a", &["scratch-a"]);
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    let output = f.scratch.join("scratch-a/output.txt");
    fs::write(&output, "aaaaaaaa").unwrap();
    f.completed("a", "d1");
    f.close("a");
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(plan.safe, "{plan:?}");

    fs::write(&output, "bbbbbbbb").unwrap();
    error_named(
        f.store
            .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash)),
        "recycle-plan-changed",
    );
    assert_eq!(fs::read_to_string(&output).unwrap(), "bbbbbbbb");
    assert_ne!(
        f.store.recycle_plan(&id("a")).unwrap().plan_hash,
        plan.plan_hash
    );
}

#[test]
fn two_stores_sharing_a_scratch_root_and_an_id_dont_own_each_others_data() {
    // Markers name their store now. The second store records the same
    // assignment and allocation ids while it has no root of its own, then
    // gains the shared one, which is the honest way its journal comes to
    // name a directory it didn't create.
    let f = Fixture::new();
    f.dispatch_allocated("a", &["scratch-shared"]);
    let data = f.scratch.join("scratch-shared/data.txt");
    fs::write(&data, "the first store's").unwrap();

    let g = Fixture::bare();
    g.init_assignments(false);
    g.dispatch_allocated("a", &["scratch-shared"]);
    g.store.claim(&g.m(worker(), 20), &id("a"), 3_600).unwrap();
    g.completed("a", "d1");
    g.close("a");
    g.store
        .init(init_request("p1", 500, Some(f.scratch.clone()), Vec::new()))
        .unwrap();

    let plan = g.store.recycle_plan(&id("a")).unwrap();
    assert!(!plan.safe, "{plan:?}");
    assert_eq!(plan.entries[0].action, "keep");
    assert!(
        plan.entries[0]
            .reasons
            .iter()
            .any(|r| r.contains("unknown or unsure")),
        "{plan:?}"
    );
    assert!(g
        .store
        .recycle(&g.m(coord(), 60), &id("a"), None)
        .unwrap()
        .removed
        .is_empty());
    assert_eq!(fs::read_to_string(&data).unwrap(), "the first store's");
    // The store that made it still recycles it, so the binding identifies
    // an owner rather than refusing everyone.
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    f.close("a");
    let report = f.store.recycle(&f.m(coord(), 60), &id("a"), None).unwrap();
    assert_eq!(
        report.removed,
        vec![AllocationId::parse("scratch-shared").unwrap()]
    );
    assert!(!f.scratch.join("scratch-shared").exists());
}

#[cfg(unix)]
#[test]
fn symlinked_allocation_plans_as_keep() {
    // Swapping the allocation for a link after dispatch mustn't point the
    // deletion at whatever the link names.
    let f = Fixture::new();
    f.dispatch_allocated("a", &["scratch-a"]);
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    f.close("a");
    f.write_work("precious/data.txt", "precious");
    fs::remove_dir_all(f.scratch.join("scratch-a")).unwrap();
    std::os::unix::fs::symlink(f.work_root().join("precious"), f.scratch.join("scratch-a"))
        .unwrap();

    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(!plan.safe, "{plan:?}");
    assert_eq!(plan.entries[0].action, "keep");
    assert!(
        plan.entries[0]
            .reasons
            .iter()
            .any(|r| r.contains("is a symlink")),
        "{plan:?}"
    );
    assert!(f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), None)
        .unwrap()
        .removed
        .is_empty());
    assert_eq!(
        fs::read_to_string(f.work_root().join("precious/data.txt")).unwrap(),
        "precious"
    );
}

#[test]
fn legacy_marker_the_journal_records_still_recycles() {
    // The dogfood store's shape: a config written before store ids and a
    // three-string /1 marker. Create won't adopt such a marker any more,
    // but this allocation is in the journal, so the cycle still completes.
    let f = Fixture::new();
    f.dispatch_allocated("a", &["scratch-legacy"]);
    fs::write(f.scratch.join("scratch-legacy/data.txt"), "dogfood").unwrap();
    let config_path = f.store.root().join("config.json");
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    raw.as_object_mut().unwrap().remove("store_id");
    fs::write(&config_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
    fs::write(
        f.scratch
            .join("scratch-legacy/.mb-assignment-allocation.json"),
        legacy_marker("a", "scratch-legacy"),
    )
    .unwrap();
    assert!(f.store.config().unwrap().store_id.is_none());

    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    f.close("a");
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(plan.safe, "{plan:?}");
    assert!(
        plan.entries[0]
            .reasons
            .iter()
            .any(|r| r.contains("predates store-bound markers")),
        "{plan:?}"
    );
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(
        report.removed,
        vec![AllocationId::parse("scratch-legacy").unwrap()]
    );
    assert!(
        !f.scratch.join("scratch-legacy").exists(),
        "the allocation is actually gone"
    );
}

#[test]
fn prepare_failure_on_a_second_allocation_leaves_no_first_marker() {
    // Every allocation is preflighted before any of them is created, so a
    // refusal doesn't leave a marker poisoning the first id.
    let f = Fixture::new();
    fs::create_dir_all(f.scratch.join("scratch-second")).unwrap();
    fs::write(f.scratch.join("scratch-second/data.txt"), "unsure").unwrap();
    let mut facts = f.facts();
    facts.allocations = vec![
        AllocationId::parse("scratch-first").unwrap(),
        AllocationId::parse("scratch-second").unwrap(),
    ];
    error_named(
        f.store.create(&f.m(coord(), 10), Some(id("a")), facts),
        "unknown-allocation",
    );
    assert!(!f.scratch.join("scratch-first").exists());
    assert!(f.store.list().unwrap().is_empty());
    assert!(f.scratch.join("scratch-second/data.txt").exists());
    // The first id is still usable, which is the point of leaving nothing.
    f.dispatch_allocated("b", &["scratch-first"]);
}

#[cfg(unix)]
#[test]
fn partial_recycle_records_what_went_and_what_stayed() {
    // The second directory's removal really fails, after the first one
    // has gone. The journal has to say both, or the record keeps claiming
    // a deleted allocation exists. A digest change can't stage this
    // deterministically, because recycle replans inside the call and an
    // expected hash refuses the whole thing.
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    // Root unlinks out of a read-only directory anyway, so there's no
    // failure to stage there.
    let probe = f.write_work("probe/data.txt", "probe");
    fs::set_permissions(probe.parent().unwrap(), fs::Permissions::from_mode(0o555)).unwrap();
    let unlinked = fs::remove_file(&probe).is_ok();
    fs::set_permissions(probe.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
    if unlinked {
        return;
    }
    f.dispatch_allocated("a", &["scratch-one", "scratch-two"]);
    for name in ["scratch-one", "scratch-two"] {
        fs::write(f.scratch.join(format!("{name}/data.txt")), name).unwrap();
    }
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    f.close("a");
    fs::set_permissions(
        f.scratch.join("scratch-two"),
        fs::Permissions::from_mode(0o555),
    )
    .unwrap();
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(plan.safe, "both directories read as removable: {plan:?}");

    let report = f.store.recycle(&f.m(coord(), 60), &id("a"), None).unwrap();
    fs::set_permissions(
        f.scratch.join("scratch-two"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert_eq!(
        report.removed,
        vec![AllocationId::parse("scratch-one").unwrap()]
    );
    assert_eq!(report.kept.len(), 1, "{report:?}");
    assert!(
        report.kept[0].contains("scratch-two") && report.kept[0].contains("removal failed"),
        "{report:?}"
    );
    assert!(!f.scratch.join("scratch-one").exists());
    assert!(f.scratch.join("scratch-two/data.txt").exists());
    assert_eq!(
        f.store.show(&id("a")).unwrap().recycled_allocations,
        vec![AllocationId::parse("scratch-one").unwrap()]
    );
    let recorded = f
        .store
        .events(Some(&id("a")))
        .unwrap()
        .into_iter()
        .find_map(|e| match e.event {
            EventKind::Recycled { removed, kept, .. } => Some((removed, kept)),
            _ => None,
        })
        .expect("the partial removal is in the journal");
    assert_eq!(recorded.0, report.removed);
    assert_eq!(recorded.1, report.kept);
}

#[test]
fn outbox_admits_a_head_queued_before_its_deliverable() {
    // M8. Recorded order says what the lane meant, and the fixpoint repairs
    // the cases it can't: a head recorded before its deliverable, and the
    // pair at one timestamp where the operation ids sort the head first.
    for (head_at, deliverable_at, head_op, deliverable_op) in [
        (30, 31, "queued-head", "queued-deliverable"),
        (30, 30, "a-head", "z-deliverable"),
    ] {
        let f = Fixture::new();
        f.working("a");
        f.store
            .outbox_queue(intent(
                head_op,
                "a",
                worker(),
                head_at,
                Some(1),
                OfflineAction::DeliverableHead {
                    deliverable_id: DeliverableId::parse("d1").unwrap(),
                    head: DeliverableHead {
                        head: "def456".into(),
                        note: String::new(),
                        extra: Default::default(),
                    },
                    extra: Default::default(),
                },
            ))
            .unwrap();
        f.store
            .outbox_queue(intent(
                deliverable_op,
                "a",
                worker(),
                deliverable_at,
                Some(1),
                OfflineAction::Deliverable(deliverable_record("d1")),
            ))
            .unwrap();

        let report = f.store.outbox_flush().unwrap();
        assert_eq!(report.admitted.len(), 2, "{report:?}");
        assert!(
            report.conflicts.is_empty() && report.kept.is_empty(),
            "{report:?}"
        );
        let view = f.store.show(&id("a")).unwrap();
        assert_eq!(view.deliverables.len(), 1);
        assert_eq!(view.deliverables[0].heads.len(), 1);
        assert_eq!(view.deliverables[0].heads[0].head, "def456");
        assert!(f.store.outbox_list().unwrap().is_empty());
    }
}

#[test]
fn outbox_finish_waits_for_the_deliverable_queued_beside_it() {
    // Recording a refusal spends the operation, so a finish that would
    // refuse defers while other intents still make progress.
    let f = Fixture::new();
    f.working("a");
    f.store
        .outbox_queue(intent(
            "queued-finish",
            "a",
            worker(),
            30,
            Some(1),
            OfflineAction::ReportFinished(finish_request("d1")),
        ))
        .unwrap();
    f.store
        .outbox_queue(intent(
            "queued-deliverable",
            "a",
            worker(),
            31,
            Some(1),
            OfflineAction::Deliverable(deliverable_record("d1")),
        ))
        .unwrap();

    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.admitted.len(), 2, "{report:?}");
    assert!(
        report.conflicts.is_empty() && report.kept.is_empty(),
        "{report:?}"
    );
    assert_eq!(f.store.show(&id("a")).unwrap().state, State::Finished);
    assert!(f.store.outbox_list().unwrap().is_empty());
}

#[test]
fn outbox_keeps_a_spent_operation_and_still_admits_later_intents() {
    // Another machine spends the operation with a different payload, and a
    // git merge brings that event in beside the queued intent. (A direct
    // mutation in this store can't do it: operation ids are one namespace,
    // and the door refuses an id the outbox holds.) Dropping the queued
    // intent behind "already in the journal" is how offline work used to
    // vanish, because no conflict event carries the payload a person would
    // need to retry it.
    let f = Fixture::new();
    f.working("a");
    let g = clone_store(&f);
    f.store
        .outbox_queue(intent(
            "shared-op",
            "a",
            worker(),
            30,
            Some(1),
            OfflineAction::Evidence(note("e-queued", "note", "queued")),
        ))
        .unwrap();
    f.store
        .outbox_queue(intent(
            "later-op",
            "a",
            worker(),
            31,
            Some(1),
            OfflineAction::Evidence(note("e-later", "note", "later")),
        ))
        .unwrap();
    g.store
        .add_evidence(
            &Mutation::new(OpId::parse("shared-op").unwrap(), worker(), at(32))
                .expecting(ClaimGeneration(1)),
            &id("a"),
            note("e-direct", "note", "direct"),
        )
        .unwrap();
    merge_records(&g, &f);

    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.admitted.len(), 1, "{report:?}");
    assert!(report.admitted[0].contains("later-op"), "{report:?}");
    assert_eq!(report.kept.len(), 1, "{report:?}");
    assert!(
        report.kept[0].contains("spent-op") && report.kept[0].contains("shared-op"),
        "{report:?}"
    );
    let queued = f.store.outbox_list().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].op_id.as_str(), "shared-op");
    let view = f.store.show(&id("a")).unwrap();
    let texts: Vec<&str> = view.evidence.iter().map(|e| e.text.as_str()).collect();
    assert!(
        texts.contains(&"direct") && texts.contains(&"later"),
        "{texts:?}"
    );
    assert!(!texts.contains(&"queued"), "{texts:?}");
}

#[test]
fn outbox_keeps_newer_and_torn_intents_and_the_list_names_them() {
    // List, flush, and doctor share one reader, so an intent can't be
    // invisible in one and counted in another.
    let f = Fixture::new();
    f.working("a");
    f.store
        .outbox_queue(intent(
            "valid-op",
            "a",
            worker(),
            30,
            Some(1),
            OfflineAction::Evidence(note("e1", "note", "valid")),
        ))
        .unwrap();
    let outbox = f.store.root().join("outbox");
    fs::write(
        outbox.join("newer-intent.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "schema": "mb-assignment-outbox/2",
            "op_id": "from-the-future",
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(outbox.join("torn-intent.json"), "{\"schema\": \"mb-assign").unwrap();

    let error = f.store.outbox_list().unwrap_err().to_string();
    for expected in [
        "mb-assignment-outbox/2",
        "newer-intent.json",
        "torn-intent.json",
    ] {
        assert!(
            error.contains(expected),
            "{expected} isn't named in {error:?}"
        );
    }
    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.admitted.len(), 1, "{report:?}");
    assert_eq!(report.kept.len(), 2, "{report:?}");
    assert!(outbox.join("newer-intent.json").exists());
    assert!(outbox.join("torn-intent.json").exists());
    // A second flush guesses at neither of them.
    let report = f.store.outbox_flush().unwrap();
    assert!(report.admitted.is_empty(), "{report:?}");
    assert_eq!(report.kept.len(), 2, "{report:?}");
    assert!(f.store.outbox_list().is_err());
}

#[test]
fn refused_queued_finish_comes_back_as_a_conflict() {
    // The finish enters history as an honest refusal, and the flush report
    // has to say so rather than counting it as admitted work.
    let f = Fixture::new();
    f.working("a");
    f.store
        .outbox_queue(intent(
            "doomed-finish",
            "a",
            worker(),
            30,
            Some(1),
            OfflineAction::ReportFinished(finish_request("d1")),
        ))
        .unwrap();

    let report = f.store.outbox_flush().unwrap();
    assert!(report.admitted.is_empty(), "{report:?}");
    assert!(report.kept.is_empty(), "{report:?}");
    assert_eq!(report.conflicts.len(), 1, "{report:?}");
    assert!(
        report.conflicts[0].contains("doomed-finish")
            && report.conflicts[0].contains("refused")
            && report.conflicts[0].contains("deliverables:"),
        "{report:?}"
    );
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.state, State::Working);
    assert_eq!(view.finish_refusals, 1);
    assert!(f.store.outbox_list().unwrap().is_empty());
}

#[test]
fn huge_leases_refuse_by_name_at_every_claim_door() {
    // M9. u64::MAX used to wrap through a cast into a lease that ended
    // before it started, and i64::MAX panicked inside chrono.
    let f = Fixture::new();
    f.dispatch("a");
    for lease in [u64::MAX, i64::MAX as u64] {
        let error = error_named(
            f.store.claim(&f.m(worker(), 20), &id("a"), lease),
            "longer than a year",
        );
        assert!(error.contains(&lease.to_string()), "{error}");
    }
    assert_eq!(f.store.show(&id("a")).unwrap().state, State::Queued);
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    for lease in [u64::MAX, i64::MAX as u64] {
        error_named(
            f.store.renew(&f.mg(worker(), 30, 1), &id("a"), lease),
            "longer than a year",
        );
        error_named(
            f.store
                .takeover(&f.m(worker2(), 10_000), &id("a"), ClaimGeneration(1), lease),
            "longer than a year",
        );
    }
    // Nothing moved, and an honest takeover still lands afterwards.
    assert_eq!(
        f.store.show(&id("a")).unwrap().claim_generation(),
        ClaimGeneration(1)
    );
    let taken = f
        .store
        .takeover(&f.m(worker2(), 10_001), &id("a"), ClaimGeneration(1), 3_600)
        .unwrap();
    assert_eq!(taken.claim_generation(), ClaimGeneration(2));
}

fn sequence_max_event(f: &Fixture, op: &str) -> Event {
    let base = f.store.events(None).unwrap().pop().unwrap();
    let mut event = f.craft(&base, op);
    event.sequence = Some(Sequence(u64::MAX));
    event.event = EventKind::EvidenceAdded {
        evidence: note("e-max", "note", "at the ceiling"),
        backfill_decision: None,
        extra: Default::default(),
    };
    event
}

#[test]
fn altered_sequence_max_event_doesnt_wedge_the_next_mutation() {
    // The door counts admitted events only, so a quarantined hand edit at
    // the ceiling can't panic or block honest work.
    let f = Fixture::new();
    f.working("a");
    f.hand_write(&sequence_max_event(&f, "hand-max")); // not resealed

    f.evidence("a", "e1", "honest work after it");
    assert!(conflict_names(&f).contains(&"altered-event-hash".to_owned()));
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.evidence.len(), 1);
    assert_eq!(view.evidence[0].evidence_id.as_str(), "e1");
    let sequences: Vec<u64> = f
        .store
        .events(None)
        .unwrap()
        .iter()
        .filter_map(|e| e.sequence.map(|s| s.get()))
        .collect();
    assert_eq!(
        sequences,
        vec![1, 2, 3],
        "admission kept counting from the real journal"
    );
}

#[test]
fn resealed_valid_sequence_max_refuses_as_sequence_exhausted() {
    // A valid event at the ceiling is a different story: there's no next
    // sequence, so admission refuses by name instead of wrapping.
    let f = Fixture::new();
    f.working("a");
    let mut event = sequence_max_event(&f, "hand-max");
    event.seal().unwrap();
    f.hand_write(&event);

    assert_eq!(
        f.store.show(&id("a")).unwrap().evidence.len(),
        1,
        "the store stays readable"
    );
    error_named(
        f.store.add_evidence(
            &f.mg(worker(), 30, 1),
            &id("a"),
            note("e2", "note", "one more"),
        ),
        "sequence-exhausted",
    );
    assert_eq!(f.store.show(&id("a")).unwrap().evidence.len(), 1);
}

#[test]
fn terminal_parent_refuses_children_and_closing_rechecks_live_reports() {
    // Create refuses a terminal parent, so the live child here arrives
    // while the manager is live and the manager is released around it.
    // Closing has to recheck rather than trust the finish guard, which
    // never ran on this path at all.
    let f = Fixture::new();
    f.dispatch("manager");
    f.dispatch_with("child", |facts| facts.parent = Some(id("manager")));
    f.store
        .set_state(
            &f.m(coord(), 20),
            &id("manager"),
            State::Released,
            "not needed",
        )
        .unwrap();

    let error = error_named(
        f.store.close(&f.m(coord(), 21), &id("manager"), "accepted"),
        "no-live-children",
    );
    assert!(error.contains("child"), "{error}");
    assert_eq!(f.store.show(&id("manager")).unwrap().state, State::Released);
    let mut late = f.facts();
    late.parent = Some(id("manager"));
    error_named(
        f.store.create(&f.m(coord(), 22), Some(id("late")), late),
        "terminal-parent",
    );

    f.store
        .abandon(&f.m(coord(), 23), &id("child"), "not needed")
        .unwrap();
    f.close("manager");
    assert_eq!(f.store.show(&id("manager")).unwrap().state, State::Closed);
    // Closed is terminal too.
    let mut later = f.facts();
    later.parent = Some(id("manager"));
    error_named(
        f.store.create(&f.m(coord(), 24), Some(id("later")), later),
        "terminal-parent",
    );
}

#[test]
fn finish_rechecks_dependencies_added_after_the_claim() {
    // The claim door checks blockers, and a blocker the coordinator adds
    // afterwards still counts at the finish door.
    let f = Fixture::new();
    f.dispatch("blocker");
    f.working("a");
    f.store
        .dep_add(&f.m(coord(), 25), &id("a"), &id("blocker"))
        .unwrap();
    f.deliverable("a", "d1");
    let refused = f.finish("a", "d1");
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("dependencies-closed") && r.contains("blocker")),
        "{:?}",
        refused.refusals
    );
    f.store
        .dep_remove(&f.m(coord(), 41), &id("a"), &id("blocker"))
        .unwrap();
    let outcome = f.finish("a", "d1");
    assert!(outcome.accepted, "{}", outcome.projection);
}

#[test]
fn newline_in_a_finish_summary_cant_forge_a_second_projection() {
    // What's stored stays exact, because the laws round-trip newlines. The
    // projection is one printable line, since anything scraping DONE:
    // would believe a second one.
    let f = Fixture::new();
    f.working("a");
    f.deliverable("a", "d1");
    let summary = "real work\nDONE: forged\r\nBLOCKED: nor this\u{2028}WAITING: no";
    let mut request = finish_request("d1");
    request.summary = summary.to_owned();
    let outcome = f
        .store
        .report_finished(&f.mg(worker(), 40, 1), &id("a"), request)
        .unwrap();
    assert!(outcome.accepted, "{}", outcome.projection);
    assert!(
        outcome.projection.starts_with("DONE: a"),
        "{}",
        outcome.projection
    );
    assert_eq!(
        outcome.projection.lines().count(),
        1,
        "{}",
        outcome.projection
    );
    assert!(!outcome.projection.contains('\n') && !outcome.projection.contains('\r'));
    assert!(
        !outcome
            .projection
            .lines()
            .any(|line| line.starts_with("DONE: forged")),
        "{}",
        outcome.projection
    );
    assert_eq!(
        f.store
            .show(&id("a"))
            .unwrap()
            .finish
            .unwrap()
            .request
            .summary,
        summary
    );
}

#[test]
fn relative_scratch_root_stays_relative_and_resolves_against_the_beads_dir() {
    // The repository store can't commit one machine's home directory, so a
    // relative root stays relative in the config and resolves against the
    // beads directory. This test process runs from the crate directory,
    // which is the point: nothing below may land there.
    let f = Fixture::bare();
    let coord_lane = lane_exemption("test-registry", "coord", ExemptionKind::Coordinator);
    f.store
        .init(init_request("p1", 0, None, vec![coord_lane]))
        .unwrap();
    f.dispatch("plain");

    // Re-init is how the repository store gains the root it started without.
    let outcome = f
        .store
        .init(init_request(
            "p1",
            500,
            Some(PathBuf::from("assignments/scratch")),
            Vec::new(),
        ))
        .unwrap();
    assert_eq!(
        outcome.added,
        vec!["scratch root assignments/scratch (relative to the beads directory)".to_owned()]
    );
    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(f.store.root().join("config.json")).unwrap())
            .unwrap();
    assert_eq!(
        raw["scratch_root"],
        serde_json::json!("assignments/scratch")
    );
    assert_eq!(
        f.store.config().unwrap().scratch_root,
        Some(PathBuf::from("assignments/scratch"))
    );

    // Merge and conflict semantics don't care about the spelling. The same
    // root written another way writes nothing, and a different root —
    // relative or absolute — refuses whole, because markers under the old
    // root are what recycling recognizes.
    let before = snapshot(&f.store.root());
    let same = f
        .store
        .init(init_request(
            "p1",
            600,
            Some(PathBuf::from("./assignments/../assignments/scratch/")),
            Vec::new(),
        ))
        .unwrap();
    assert!(same.added.is_empty(), "{:?}", same.added);
    for other in [PathBuf::from("assignments/other"), f.scratch.clone()] {
        let error = error_named(
            f.store
                .init(init_request("p1", 700, Some(other.clone()), Vec::new())),
            "scratch-root-conflict",
        );
        assert!(
            error.contains("assignments/scratch") && error.contains(&other.display().to_string()),
            "{error}"
        );
    }
    assert_eq!(snapshot(&f.store.root()), before);

    // Allocations land under the beads directory, with the same marker
    // safety an absolute root gets: unsure data isn't adopted, and a plan
    // whose contents moved refuses instead of deleting the new data.
    let root = f.beads.join("assignments/scratch");
    fs::create_dir_all(root.join("scratch-unknown")).unwrap();
    fs::write(root.join("scratch-unknown/data.txt"), "unsure").unwrap();
    let mut facts = f.facts();
    facts.allocations = vec![AllocationId::parse("scratch-unknown").unwrap()];
    error_named(
        f.store.create(&f.m(coord(), 10), Some(id("nope")), facts),
        "unknown-allocation",
    );
    assert!(root.join("scratch-unknown/data.txt").exists());

    f.dispatch_allocated("a", &["scratch-a"]);
    assert!(root
        .join("scratch-a/.mb-assignment-allocation.json")
        .is_file());
    fs::write(root.join("scratch-a/output.txt"), "work").unwrap();
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    f.close("a");
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(plan.safe, "{plan:?}");
    assert_eq!(plan.entries[0].path, Some(root.join("scratch-a")));
    fs::write(root.join("scratch-a/output.txt"), "changed after the plan").unwrap();
    error_named(
        f.store
            .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash)),
        "recycle-plan-changed",
    );
    assert!(root.join("scratch-a/output.txt").exists());
    let fresh = f.store.recycle_plan(&id("a")).unwrap();
    let recycled = f
        .store
        .recycle(&f.m(coord(), 61), &id("a"), Some(&fresh.plan_hash))
        .unwrap();
    assert_eq!(
        recycled.removed,
        vec![AllocationId::parse("scratch-a").unwrap()]
    );
    assert!(!root.join("scratch-a").exists());
    assert!(root.join("scratch-unknown/data.txt").exists());

    // Leading `..` climbs out of the beads directory, which is the one
    // thing only the resolution point knows. An empty root names nothing
    // and refuses, while an absolute root keeps its old meaning — the rest
    // of this file's recycling tests run under one.
    let g = Fixture::bare();
    error_named(
        g.store
            .init(init_request("p1", 0, Some(PathBuf::new()), Vec::new())),
        "can't be empty",
    );
    g.store
        .init(init_request(
            "p1",
            0,
            Some(PathBuf::from("../allocations")),
            Vec::new(),
        ))
        .unwrap();
    assert_eq!(
        g.store.config().unwrap().scratch_root,
        Some(PathBuf::from("../allocations"))
    );
    g.dispatch_allocated("a", &["scratch-a"]);
    assert!(g
        .work_root()
        .join("allocations/scratch-a/.mb-assignment-allocation.json")
        .is_file());

    // A relative root an older binary left behind has a defined meaning
    // now, so the conflict protects it like any other configured root.
    // Nothing migrates allocations between roots, and a hand edit is the
    // route for a store that really meant somewhere else.
    let config_path = g.store.root().join("config.json");
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    raw["scratch_root"] = serde_json::json!("stale-relative");
    fs::write(&config_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
    error_named(
        g.store
            .init(init_request("p1", 500, Some(g.scratch.clone()), Vec::new())),
        "scratch-root-conflict",
    );
}

#[test]
fn check_writable_retry_returns_its_own_verdict() {
    // The retry is the same operation at a later clock. Returning the
    // latest check instead would hand the caller a verdict it never asked
    // for, over paths it never listed.
    let f = Fixture::new();
    f.dispatch_writable("a", &["out"], Some(100));
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.write_work("out/real.txt", "real");
    let first = f
        .store
        .check_writable(
            &Mutation::new(OpId::parse("check-first").unwrap(), worker(), at(25))
                .expecting(ClaimGeneration(1)),
            &id("a"),
            &f.work_root(),
            vec!["out/ghost.txt".into()],
        )
        .unwrap();
    assert!(!first.passed, "{first:?}");
    assert!(f.check(worker(), "a", 26, &["out/real.txt"]).passed);

    let retry = f
        .store
        .check_writable(
            &Mutation::new(OpId::parse("check-first").unwrap(), worker(), at(9_999))
                .expecting(ClaimGeneration(1)),
            &id("a"),
            &f.work_root(),
            vec!["out/ghost.txt".into()],
        )
        .unwrap();
    assert_eq!(retry, first);
    assert!(
        f.store
            .show(&id("a"))
            .unwrap()
            .writable_check
            .unwrap()
            .passed,
        "the latest check is still the latest"
    );
}

// Unknown fields at every stored level. The review found the envelope kept
// and everything nested dropped, with the hash still verifying because it
// ran after the drop.

fn future(n: u64) -> serde_json::Value {
    serde_json::json!({"n": n, "note": ["x", true, null], "deep": {"b": 1, "a": 2}})
}

fn event_file(f: &Fixture, name: &str, event: &Event) -> PathBuf {
    f.store
        .root()
        .join("records")
        .join(name)
        .join("events")
        .join(format!("{}.json", event.event_id))
}

/// Edit one stored event as raw JSON, the way a newer minor writer or a
/// tamperer would, optionally resealing it with the canonical hash.
fn edit_event_json(
    f: &Fixture,
    name: &str,
    kind: &str,
    reseal: bool,
    change: impl FnOnce(&mut serde_json::Value),
) -> Event {
    let event = f
        .store
        .events(Some(&id(name)))
        .unwrap()
        .into_iter()
        .find(|e| e.event.name() == kind)
        .unwrap_or_else(|| panic!("no {kind} event on {name}"));
    let path = event_file(f, name, &event);
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    change(&mut raw);
    if reseal {
        raw["hash"] = serde_json::json!(canonical_hash(&raw));
    }
    fs::write(&path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
    event
}

fn stored_event(f: &Fixture, name: &str, kind: &str) -> serde_json::Value {
    let event = f
        .store
        .events(Some(&id(name)))
        .unwrap()
        .into_iter()
        .find(|e| e.event.name() == kind)
        .unwrap_or_else(|| panic!("no {kind} event on {name}"));
    serde_json::to_value(event).unwrap()
}

#[test]
fn nested_unknown_fields_survive_and_editing_one_breaks_the_hash() {
    let f = Fixture::new();
    f.dispatch_writable("a", &["out"], None);
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.write_work("out/real.txt", "real");
    assert!(f.check(worker(), "a", 25, &["out/real.txt"]).passed);
    f.evidence("a", "e1", "honest");
    f.deliverable("a", "d1");
    f.store
        .link_message(
            &f.held("a", worker(), 30),
            &id("a"),
            LinkedMessage {
                inbox_id: InboxId::parse("inbox-1").unwrap(),
                message_id: MessageId::parse("msg-1").unwrap(),
                purpose: MessagePurpose::Brief,
                extra: Default::default(),
            },
        )
        .unwrap();

    // A newer minor writer's fields, at every depth the journal has.
    edit_event_json(&f, "a", "created", true, |raw| {
        raw["future_top"] = future(1);
        raw["actor"]["future_actor"] = future(2);
        raw["event"]["payload"]["future_payload"] = future(3);
        raw["event"]["payload"]["facts"]["future_facts"] = future(4);
        raw["event"]["payload"]["facts"]["writable_set"]["future_writable"] = future(5);
    });
    edit_event_json(&f, "a", "claimed", true, |raw| {
        raw["event"]["payload"]["future_payload"] = future(6);
        raw["event"]["payload"]["claim"]["future_claim"] = future(7);
        raw["event"]["payload"]["claim"]["holder"]["future_holder"] = future(8);
    });
    edit_event_json(&f, "a", "writable-set-checked", true, |raw| {
        raw["event"]["payload"]["future_check"] = future(9);
    });
    edit_event_json(&f, "a", "evidence-added", true, |raw| {
        raw["event"]["payload"]["evidence"]["future_evidence"] = future(10);
    });
    edit_event_json(&f, "a", "deliverable-added", true, |raw| {
        raw["event"]["payload"]["deliverable"]["future_deliverable"] = future(11);
        raw["event"]["payload"]["deliverable"]["heads"][0]["future_head"] = future(12);
    });
    edit_event_json(&f, "a", "message-linked", true, |raw| {
        raw["event"]["payload"]["message"]["future_message"] = future(13);
    });

    // A later mutation repairs the claim projection from the journal, and
    // the nested claim fields are in the projection it writes.
    f.coord_evidence("a", "e2", "still here");
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.facts.extra["future_facts"], future(4));
    assert_eq!(
        view.facts.writable_set.as_ref().unwrap().extra["future_writable"],
        future(5)
    );
    assert_eq!(view.evidence[0].extra["future_evidence"], future(10));
    assert_eq!(view.deliverables[0].extra["future_deliverable"], future(11));
    assert_eq!(
        view.deliverables[0].heads[0].extra["future_head"],
        future(12)
    );
    assert_eq!(view.messages[0].extra["future_message"], future(13));
    let claim_file: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(f.store.root().join("claims/a.json")).unwrap())
            .unwrap();
    assert_eq!(claim_file["future_claim"], future(7));
    assert_eq!(claim_file["holder"]["future_holder"], future(8));
    let created = stored_event(&f, "a", "created");
    assert_eq!(created["future_top"], future(1));
    assert_eq!(created["actor"]["future_actor"], future(2));
    assert_eq!(created["event"]["payload"]["future_payload"], future(3));
    assert_eq!(
        stored_event(&f, "a", "writable-set-checked")["event"]["payload"]["future_check"],
        future(9)
    );

    // The finish door still opens over all of it, and its own nested fields
    // ride the same way.
    let outcome = f.finish("a", "d1");
    assert!(outcome.accepted, "{}", outcome.projection);
    edit_event_json(&f, "a", "finish-claimed", true, |raw| {
        raw["event"]["payload"]["future_payload"] = future(14);
        raw["event"]["payload"]["request"]["future_request"] = future(15);
        raw["event"]["payload"]["guards"][0]["future_guard"] = future(16);
    });
    let view = f.store.show(&id("a")).unwrap();
    let finish = view.finish.as_ref().unwrap();
    assert_eq!(finish.request.extra["future_request"], future(15));
    assert_eq!(finish.guards[0].extra["future_guard"], future(16));
    assert_eq!(
        stored_event(&f, "a", "finish-claimed")["event"]["payload"]["future_payload"],
        future(14)
    );

    // Unknown fields arriving through the door aren't dropped either.
    let view = f
        .store
        .create_from_json(
            &f.m(coord(), 50),
            Some(id("b")),
            serde_json::json!({
                "role": "worker",
                "future_facts": future(17),
                "writable_set": {"prefixes": ["out"], "future_writable": future(18)}
            }),
        )
        .unwrap();
    assert_eq!(view.facts.extra["future_facts"], future(17));
    assert_eq!(
        view.facts.writable_set.as_ref().unwrap().extra["future_writable"],
        future(18)
    );

    // Tamper evidence, which is the half that used to fail silently: change
    // a nested unknown field without resealing and the hash no longer
    // verifies, so the fold quarantines the event by name.
    edit_event_json(&f, "a", "created", false, |raw| {
        raw["event"]["payload"]["facts"]["future_facts"]["n"] = serde_json::json!(999);
    });
    let names = conflict_names(&f);
    assert!(
        names.contains(&"altered-event-hash".to_owned()),
        "{names:?}"
    );
    assert!(
        f.store.show(&id("a")).is_err(),
        "the tampered creation can't apply"
    );
}

#[test]
fn unknown_fields_round_trip_in_every_stored_struct_and_payload() {
    fn round_trip<T: Serialize + serde::de::DeserializeOwned>(value: serde_json::Value) {
        let typed: T = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(typed).unwrap(), value);
    }
    let actor = serde_json::json!({
        "registry": "reg", "lane": "w1", "agent_generation_digest": "digest",
        "display_name": "w1", "future": future(1)
    });
    round_trip::<Actor>(actor.clone());
    round_trip::<LaneExemption>(serde_json::json!({
        "registry": "reg", "lane": "coord", "kind": "coordinator", "future": future(2)
    }));
    round_trip::<RetentionPolicy>(serde_json::json!({
        "closed": "explicit-prune", "prune": "report-only", "future": future(3)
    }));
    round_trip::<Config>(serde_json::json!({
        "schema": "mb-assignment-config/1", "partition": "p1",
        "created_at": "2026-12-23T12:00:00Z", "created_op": "op-1",
        "retention": {"closed": "c", "prune": "p", "future": future(3)},
        "transition_table_hash": "abc",
        "lane_exemptions": [{"registry": "reg", "lane": "coord", "kind": "coordinator", "future": future(2)}],
        "scratch_root": "assignments/scratch", "store_id": "store-1", "future": future(4)
    }));
    let facts = serde_json::json!({
        "task_ref": "human-1", "partition": "p1", "role": "worker", "summary": "s",
        "parent": "p0", "retention": "pinned", "standing": true,
        "fresh_session": "revival-same-deliverable", "deliverables_owned": ["d1"],
        "continued_deliverables": [{"deliverable_id": "d0", "previous_assignment_id": "a0", "future": future(5)}],
        "writable_set": {"prefixes": ["out"], "byte_bound": 10,
            "lease_until": "2026-12-23T12:00:00Z", "future": future(6)},
        "allocations": ["scratch-a"], "allocation_lease_until": "2026-12-23T12:00:00Z",
        "dependencies": ["a0"], "future": future(7)
    });
    round_trip::<DispatchFacts>(facts.clone());
    let claim = serde_json::json!({
        "schema": "mb-assignment-claim/1", "assignment_id": "a", "holder": actor,
        "generation": 1, "claimed_at": "2026-12-23T12:00:00Z",
        "until": "2026-12-23T13:00:00Z", "op_id": "op-1", "future": future(8)
    });
    round_trip::<Claim>(claim.clone());
    let evidence = serde_json::json!({
        "evidence_id": "e1", "kind": "note", "reference": "r", "text": "t",
        "supersedes": "e0", "future": future(9)
    });
    let deliverable = serde_json::json!({
        "deliverable_id": "d1", "kind": "code", "description": "d",
        "heads": [{"head": "abc", "note": "n", "future": future(10)}], "future": future(11)
    });
    let message = serde_json::json!({
        "inbox_id": "i1", "message_id": "m1", "purpose": "brief", "future": future(12)
    });
    let request = serde_json::json!({
        "deliverables": ["d1"], "non_code_output": "x", "handoff_ref": "h.md",
        "validation_refs": ["cargo test"], "declared_outputs_collected": true,
        "summary": "s", "future": future(13)
    });
    let blocked = serde_json::json!({
        "actor_needed": "coord", "need": "a decision", "reachability": "alive",
        "timer": {"after_seconds": 60, "action": "alarm", "future": future(14)},
        "summary": "s", "future": future(15)
    });
    let waiting = serde_json::json!({"event_id": "gate-1", "summary": "s", "future": future(16)});
    round_trip::<Evidence>(evidence.clone());
    round_trip::<Deliverable>(deliverable.clone());
    round_trip::<LinkedMessage>(message.clone());
    round_trip::<Guard>(serde_json::json!({
        "name": "slot_audit", "status": "unverified", "holder": "wrkslots",
        "detail": "d", "future": future(17)
    }));
    round_trip::<FinishRequest>(request.clone());
    round_trip::<BlockedClaim>(blocked.clone());
    round_trip::<WaitingClaim>(waiting.clone());

    // Every event payload and every outbox action, each with a field this
    // binary doesn't know.
    let payloads = [
        (
            "created",
            serde_json::json!({"facts": facts, "task_ref_present_at_dispatch": true}),
        ),
        ("dependency-added", serde_json::json!({"blocker": "b"})),
        ("dependency-removed", serde_json::json!({"blocker": "b"})),
        (
            "claimed",
            serde_json::json!({"claim": claim, "to_state": "working"}),
        ),
        (
            "claim-renewed",
            serde_json::json!({"until": "2026-12-23T13:00:00Z"}),
        ),
        (
            "claim-released",
            serde_json::json!({"to_state": "queued", "reason": "r"}),
        ),
        (
            "claim-taken-over",
            serde_json::json!({"claim": claim, "previous_generation": 1, "previous_holder": actor}),
        ),
        (
            "state-changed",
            serde_json::json!({"from": "working", "to": "ready-review", "reason": "r"}),
        ),
        ("evidence-added", serde_json::json!({"evidence": evidence})),
        (
            "deliverable-added",
            serde_json::json!({"deliverable": deliverable}),
        ),
        (
            "deliverable-head-added",
            serde_json::json!({"deliverable_id": "d1", "head": {"head": "abc", "note": "n", "future": future(10)}}),
        ),
        (
            "writable-set-checked",
            serde_json::json!({"paths": ["out/a"], "violations": [], "byte_total": 3, "passed": true}),
        ),
        (
            "finish-claimed",
            serde_json::json!({"request": request, "guards": [{"name": "g", "status": "passed", "detail": "d", "future": future(17)}], "accepted": true, "refusals": []}),
        ),
        ("blocked-claimed", serde_json::json!({"claim": blocked})),
        ("waiting-claimed", serde_json::json!({"claim": waiting})),
        (
            "conflict-recorded",
            serde_json::json!({"name": "duplicate-claim", "detail": "d", "holder": "reg/w1"}),
        ),
        ("message-linked", serde_json::json!({"message": message})),
        ("reopened", serde_json::json!({"reason": "r"})),
        ("closed", serde_json::json!({"reason": "r"})),
        ("released", serde_json::json!({"reason": "r"})),
        ("abandoned", serde_json::json!({"reason": "r"})),
        (
            "recycled",
            serde_json::json!({"removed": ["scratch-a"], "kept": []}),
        ),
    ];
    for (index, (kind, mut payload)) in payloads.into_iter().enumerate() {
        payload["future_payload"] = future(100 + index as u64);
        round_trip::<EventKind>(serde_json::json!({"kind": kind, "payload": payload}));
    }
    let actions = [
        ("evidence", evidence),
        ("deliverable", deliverable),
        (
            "deliverable-head",
            serde_json::json!({"deliverable_id": "d1", "head": {"head": "abc", "note": "n", "future": future(10)}, "future_payload": future(20)}),
        ),
        ("message", message),
        (
            "state",
            serde_json::json!({"to": "ready-review", "reason": "r", "future_payload": future(21)}),
        ),
        (
            "dependency-added",
            serde_json::json!({"blocker": "b", "future_payload": future(22)}),
        ),
        (
            "dependency-removed",
            serde_json::json!({"blocker": "b", "future_payload": future(23)}),
        ),
        ("report-finished", request),
        ("report-blocked", blocked),
        ("report-waiting", waiting),
        (
            "claim",
            serde_json::json!({"lease_seconds": 60, "future_payload": future(24)}),
        ),
    ];
    for (kind, payload) in actions {
        round_trip::<OfflineAction>(serde_json::json!({"kind": kind, "payload": payload}));
    }
}

#[test]
fn canonical_hash_sorts_keys_itself_and_keeps_the_old_bytes() {
    // The vector is the compact sorted encoding the sorted serde_json map
    // already produced, so sorting explicitly moves no existing hash. The
    // same value written in the opposite order at every depth hashes the
    // same, which is the property preserve_order would otherwise take away.
    let one: serde_json::Value =
        serde_json::from_str(r#"{"a":1,"z":{"a":2,"b":[3,{"w":2,"x":1}]}}"#).unwrap();
    let other: serde_json::Value =
        serde_json::from_str(r#"{"z":{"b":[3,{"x":1,"w":2}],"a":2},"a":1}"#).unwrap();
    assert_eq!(
        canonical_hash(&one),
        "792c4b3fec0ff0c149d47aa79f23921c118073e9e23ce33a409e439e71602992"
    );
    assert_eq!(canonical_hash(&one), canonical_hash(&other));
    assert_eq!(fingerprint(&one), fingerprint(&other));
    assert_eq!(
        canonical_json(&other),
        r#"{"a":1,"z":{"a":2,"b":[3,{"w":2,"x":1}]}}"#
    );
}

#[test]
fn unknown_fields_survive_a_config_rewrite_and_an_outbox_flush() {
    let f = Fixture::new();
    // The config is the one stored record a later command really rewrites,
    // so its nested fields have to ride through a re-init merge.
    let config_path = f.store.root().join("config.json");
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    raw["future_top"] = future(1);
    raw["retention"]["future_retention"] = future(2);
    raw["lane_exemptions"][0]["future_lane"] = future(3);
    fs::write(&config_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
    let outcome = f
        .store
        .init(init_request(
            "p1",
            500,
            None,
            vec![lane_exemption(
                "test-registry",
                "watch",
                ExemptionKind::Standing,
            )],
        ))
        .unwrap();
    assert!(!outcome.added.is_empty());
    let config = f.store.config().unwrap();
    assert_eq!(config.extra["future_top"], future(1));
    assert_eq!(config.retention.extra["future_retention"], future(2));
    assert_eq!(config.lane_exemptions[0].extra["future_lane"], future(3));

    // An intent becomes an event at flush, which is the other place fields
    // could vanish — with the intent file, in this case. Envelope, actor,
    // and payload fields all land on the event, and the fingerprint covers
    // them, so an event without them can't acknowledge the intent.
    f.working("a");
    f.deliverable("a", "d1");
    let mut who = worker();
    who.extra.insert("future_actor".into(), future(4));
    let mut queued = intent(
        "op-state",
        "a",
        who,
        30,
        Some(1),
        OfflineAction::State {
            to: State::ReadyReview,
            reason: "offline".into(),
            extra: [("future_payload".to_owned(), future(5))]
                .into_iter()
                .collect(),
        },
    );
    queued.extra.insert("future_top".into(), future(6));
    f.store.outbox_queue(queued).unwrap();
    let mut head = intent(
        "op-head",
        "a",
        worker(),
        31,
        Some(1),
        OfflineAction::DeliverableHead {
            deliverable_id: DeliverableId::parse("d1").unwrap(),
            head: DeliverableHead {
                head: "def456".into(),
                note: String::new(),
                extra: [("future_head".to_owned(), future(7))]
                    .into_iter()
                    .collect(),
            },
            extra: [("future_payload".to_owned(), future(8))]
                .into_iter()
                .collect(),
        },
    );
    head.extra.insert("future_top".into(), future(9));
    f.store.outbox_queue(head).unwrap();
    assert_eq!(f.store.outbox_list().unwrap().len(), 2);
    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.admitted.len(), 2, "{report:?}");
    let state = stored_event(&f, "a", "state-changed");
    assert_eq!(state["future_top"], future(6));
    assert_eq!(state["actor"]["future_actor"], future(4));
    assert_eq!(state["event"]["payload"]["future_payload"], future(5));
    let head = stored_event(&f, "a", "deliverable-head-added");
    assert_eq!(head["future_top"], future(9));
    assert_eq!(head["event"]["payload"]["future_payload"], future(8));
    assert_eq!(head["event"]["payload"]["head"]["future_head"], future(7));

    // Envelope fields aren't hints. An intent claiming a sequence refuses
    // at the door rather than being carried or quietly dropped.
    let mut claiming_sequence = intent(
        "op-seq",
        "a",
        worker(),
        32,
        Some(1),
        OfflineAction::Evidence(note("e9", "note", "x")),
    );
    claiming_sequence
        .extra
        .insert("sequence".into(), serde_json::json!(1));
    let error = error_named(f.store.outbox_queue(claiming_sequence), "unknown-field");
    assert!(error.contains("sequence"), "{error}");
}

#[test]
fn the_kind_payload_wrapper_refuses_what_it_cant_carry_by_name() {
    // Serde gives a tagged enum nowhere to put a field beside `kind` and
    // `payload`, and denying unknown fields on the enum would refuse the
    // payload's captured ones too. The readers name this one level instead
    // of applying a record and pretending they kept everything.
    let f = Fixture::new();
    f.working("a");
    f.evidence("a", "e1", "honest");
    edit_event_json(&f, "a", "evidence-added", true, |raw| {
        raw["event"]["future_tag"] = future(1);
    });
    let conflicts = f.store.conflicts(at(1_000_000)).unwrap();
    let unknown = conflicts
        .iter()
        .find(|c| c.name == "unknown-field")
        .unwrap_or_else(|| panic!("no unknown-field conflict in {conflicts:?}"));
    assert!(unknown.detail.contains("future_tag"), "{unknown:?}");
    assert!(f.store.show(&id("a")).unwrap().evidence.is_empty());

    // The outbox reader says the same thing and keeps the intent, because a
    // conflict event wouldn't carry the payload a person needs.
    f.store
        .outbox_queue(intent(
            "op-offline",
            "a",
            worker(),
            30,
            Some(1),
            OfflineAction::Evidence(note("e2", "note", "offline")),
        ))
        .unwrap();
    let path = f
        .store
        .root()
        .join("outbox")
        .join(format!("{}.json", sha256_hex(b"op-offline")));
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    raw["action"]["future_tag"] = future(2);
    fs::write(&path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
    let error = f.store.outbox_list().unwrap_err().to_string();
    assert!(error.contains("future_tag"), "{error}");
    let report = f.store.outbox_flush().unwrap();
    assert!(report.admitted.is_empty(), "{report:?}");
    assert!(
        report.kept.iter().any(|k| k.contains("future_tag")),
        "{report:?}"
    );
    assert!(path.exists());

    // Forbidden keys don't become legal by sitting deeper.
    let g = Fixture::new();
    g.working("a");
    g.evidence("a", "e1", "honest");
    edit_event_json(&g, "a", "evidence-added", true, |raw| {
        raw["event"]["payload"]["evidence"]["future"] =
            serde_json::json!({"reuse_claims": ["warm"]});
    });
    assert!(conflict_names(&g).contains(&"forbidden-key".to_owned()));
    assert!(g.store.show(&id("a")).unwrap().evidence.is_empty());
}

// Merging two machines that wrote from one base. Event files are what git
// merges cleanly — one file per operation, named by the operation — so the
// tests copy record trees the same way. A claim file only one machine
// wrote merges cleanly too, while two machines claiming one assignment
// conflict in git over that file; keeping either side is safe, because the
// journal is the authority and the next mutation rebuilds the projection.

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().flatten() {
        let target = to.join(entry.file_name());
        if entry.path().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A second machine that starts from exactly this store.
fn clone_store(f: &Fixture) -> Fixture {
    let g = Fixture::bare();
    fs::remove_dir_all(&g.beads).unwrap();
    copy_tree(&f.beads, &g.beads);
    g.ops.set(f.ops.get());
    g
}

/// What a git merge of the journal does: event files the other machine has
/// arrive, and files both machines have are the same event.
fn merge_records(from: &Fixture, to: &Fixture) {
    fn walk(from: &Path, to: &Path) {
        for entry in fs::read_dir(from).unwrap().flatten() {
            let target = to.join(entry.file_name());
            if entry.path().is_dir() {
                fs::create_dir_all(&target).unwrap();
                walk(&entry.path(), &target);
            } else if target.exists() {
                assert_eq!(fs::read(entry.path()).unwrap(), fs::read(&target).unwrap());
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    walk(
        &from.store.root().join("records"),
        &to.store.root().join("records"),
    );
    for entry in fs::read_dir(from.store.root().join("claims"))
        .unwrap()
        .flatten()
    {
        let target = to.store.root().join("claims").join(entry.file_name());
        if !target.exists() {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn manual(op: &str, who: Actor, seconds: i64) -> Mutation {
    Mutation::new(OpId::parse(op).unwrap(), who, at(seconds))
}
fn manualg(op: &str, who: Actor, seconds: i64, generation: u64) -> Mutation {
    manual(op, who, seconds).expecting(ClaimGeneration(generation))
}
fn holder_lane(view: &AssignmentView) -> Option<String> {
    view.active_claim()
        .and_then(|c| c.holder.as_ref())
        .map(|h| h.lane.to_string())
}

#[test]
fn competing_claims_from_one_base_freeze_the_assignment_until_a_coordinator_chooses() {
    let f = Fixture::new();
    f.dispatch("a");
    f.dispatch("other");
    let g = clone_store(&f);
    let w3 = actor("w3", "digest-w3");

    // Both machines claim `a` at sequence 3 and keep working, and one of
    // them also claims work the other never touched.
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
        .unwrap();
    f.store
        .add_evidence(
            &manualg("ev-f", worker(), 30, 1),
            &id("a"),
            note("e-f", "note", "f"),
        )
        .unwrap();
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .add_evidence(
            &manualg("ev-g", worker2(), 30, 1),
            &id("a"),
            note("e-g", "note", "g"),
        )
        .unwrap();
    g.store
        .claim(&manual("claim-other", w3.clone(), 30), &id("other"), 3_600)
        .unwrap();
    merge_records(&g, &f);

    // Neither claim takes hold. Showing either lane as holder would be a
    // coin flip presented as a resolution, so the view stays where the
    // merge found it and the later history waits in the journal.
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.state, State::Queued);
    assert!(view.active_claim().is_none(), "{view:?}");
    assert!(
        view.evidence.is_empty(),
        "later events are quarantined, not half-applied"
    );
    let merge = view.merge_conflict.as_ref().unwrap();
    assert_eq!(merge.sequence, Sequence(3));
    assert_eq!(merge.quarantined_events, 4);
    let mut ops: Vec<&str> = merge.contenders.iter().map(|c| c.op_id.as_str()).collect();
    ops.sort();
    assert_eq!(ops, ["claim-f", "claim-g"]);
    assert_eq!(
        holder_lane(&f.store.show(&id("other")).unwrap()).as_deref(),
        Some("w3")
    );
    let names = conflict_names(&f);
    assert!(
        names.contains(&"duplicate-sequence".to_owned()),
        "{names:?}"
    );
    assert!(
        names.contains(&"merge-claim-conflict".to_owned()),
        "{names:?}"
    );
    assert!(f.store.doctor(at(60)).unwrap().needs_attention());
    assert_eq!(f.store.counters(at(100)).unwrap().merge_claim_conflicts, 1);

    // No holder or coordinator mutation moves it, and the refusals write
    // nothing. Closing work whose later history is still quarantined would
    // judge a record the fold hasn't admitted.
    let before = f.store.events(None).unwrap().len();
    error_named(
        f.store.add_evidence(
            &manualg("ev-late", worker(), 40, 1),
            &id("a"),
            note("e-late", "note", "x"),
        ),
        "merge-claim-conflict",
    );
    error_named(
        f.store.add_evidence(
            &manual("ev-coord", coord(), 40),
            &id("a"),
            note("e-coord", "note", "x"),
        ),
        "merge-claim-conflict",
    );
    error_named(
        f.store
            .claim(&manual("claim-late", w3.clone(), 40), &id("a"), 60),
        "merge-claim-conflict",
    );
    error_named(
        f.store.report_finished(
            &manualg("finish-late", worker(), 40, 1),
            &id("a"),
            finish_request("d1"),
        ),
        "merge-claim-conflict",
    );
    error_named(
        f.store
            .close(&manual("close-late", coord(), 40), &id("a"), "done"),
        "merge-claim-conflict",
    );
    assert_eq!(f.store.events(None).unwrap().len(), before);
    // A retry of a claim the merge contested doesn't get told it held,
    // and the assignment isn't ready for a third lane either.
    error_named(
        f.store
            .claim(&manual("claim-f", worker(), 9_999), &id("a"), 3_600),
        "merge-claim-conflict",
    );
    assert!(f
        .store
        .ready()
        .unwrap()
        .iter()
        .all(|v| v.assignment_id != id("a")));

    // Queued intent stays queued with its payload, while independent
    // dispatch carries on at the next sequence.
    f.store
        .outbox_queue(intent(
            "op-queued",
            "a",
            worker(),
            41,
            Some(1),
            OfflineAction::Evidence(note("e-q", "note", "queued")),
        ))
        .unwrap();
    let report = f.store.outbox_flush().unwrap();
    assert!(
        report.admitted.is_empty() && report.conflicts.is_empty(),
        "{report:?}"
    );
    assert!(
        report
            .kept
            .iter()
            .any(|k| k.contains("merge-claim-conflict")),
        "{report:?}"
    );
    f.store
        .create(&manual("dispatch-c", coord(), 42), Some(id("c")), f.facts())
        .unwrap();

    // Only a coordinator chooses, and only between the contenders.
    error_named(
        f.store.resolve_merge(
            &manual("resolve-x", worker(), 50),
            &id("a"),
            &OpId::parse("claim-f").unwrap(),
            3_600,
            "",
        ),
        "not-the-coordinator",
    );
    error_named(
        f.store.resolve_merge(
            &manual("resolve-y", coord(), 50),
            &id("a"),
            &OpId::parse("claim-other").unwrap(),
            3_600,
            "",
        ),
        "merge-winner-not-a-contender",
    );
    let view = f
        .store
        .resolve_merge(
            &manual("resolve-a", coord(), 50),
            &id("a"),
            &OpId::parse("claim-g").unwrap(),
            3_600,
            "w2 kept the work",
        )
        .unwrap();
    assert_eq!(view.state, State::Working);
    assert_eq!(holder_lane(&view).as_deref(), Some("w2"));
    assert_eq!(view.claim_generation(), ClaimGeneration(2));
    assert!(view.merge_conflict.is_none());
    let mut evidence: Vec<&str> = view
        .evidence
        .iter()
        .map(|e| e.evidence_id.as_str())
        .collect();
    evidence.sort();
    assert_eq!(
        evidence,
        ["e-f", "e-g"],
        "growing records from either side stay"
    );
    let resolution = f
        .store
        .events(Some(&id("a")))
        .unwrap()
        .into_iter()
        .find(|e| e.event.name() == "merge-conflict-resolved")
        .unwrap();
    assert_eq!(resolution.sequence, Some(Sequence(7)));
    assert!(view.history.contains(&resolution.event_id));
    assert!(view
        .history
        .contains(&EventId::from_op(&OpId::parse("claim-g").unwrap())));
    assert!(!view
        .history
        .contains(&EventId::from_op(&OpId::parse("claim-f").unwrap())));

    // The loser is fenced by generation, and so is every token from before
    // the merge: the winner works at the generation the resolution handed
    // out, not the one its claim did.
    error_named(
        f.store.add_evidence(
            &manualg("ev-loser", worker(), 60, 1),
            &id("a"),
            note("e-loser", "note", "x"),
        ),
        "stale-generation",
    );
    error_named(
        f.store.add_evidence(
            &manualg("ev-old-token", worker2(), 60, 1),
            &id("a"),
            note("e-old", "note", "x"),
        ),
        "stale-generation",
    );
    f.store
        .add_evidence(
            &manualg("ev-winner", worker2(), 61, 2),
            &id("a"),
            note("e-winner", "note", "x"),
        )
        .unwrap();
    let retry = f
        .store
        .resolve_merge(
            &manual("resolve-a", coord(), 9_999),
            &id("a"),
            &OpId::parse("claim-g").unwrap(),
            3_600,
            "w2 kept the work",
        )
        .unwrap();
    assert_eq!(retry.claim_generation(), ClaimGeneration(2));
    error_named(
        f.store.resolve_merge(
            &manual("resolve-a", coord(), 62),
            &id("a"),
            &OpId::parse("claim-f").unwrap(),
            3_600,
            "w2 kept the work",
        ),
        "spent-op",
    );
    error_named(
        f.store.resolve_merge(
            &manual("resolve-again", coord(), 62),
            &id("a"),
            &OpId::parse("claim-g").unwrap(),
            3_600,
            "",
        ),
        "no-merge-conflict",
    );

    // Normal dispatch continues, and the sequence counts the merge rather
    // than pretending it didn't happen. The duplicate sequences stay in the
    // record without making a healthy store look broken.
    f.store
        .create(&manual("dispatch-d", coord(), 63), Some(id("d")), f.facts())
        .unwrap();
    let created = f
        .store
        .events(Some(&id("d")))
        .unwrap()
        .into_iter()
        .find(|e| e.event.name() == "created")
        .unwrap();
    assert_eq!(created.sequence, Some(Sequence(9)));
    assert!(!f.store.doctor(at(70)).unwrap().needs_attention());
    let counters = f.store.counters(at(100)).unwrap();
    assert_eq!(
        (counters.merge_claim_conflicts, counters.merge_resolutions),
        (0, 1)
    );

    // A second resolution arriving from another machine is named, and it
    // doesn't move the assignment again.
    let mut again = f.craft(&resolution, "resolve-from-elsewhere");
    again.seal().unwrap();
    f.hand_write(&again);
    assert!(conflict_names(&f).contains(&"duplicate-merge-resolution".to_owned()));
    assert_eq!(
        f.store.show(&id("a")).unwrap().claim_generation(),
        ClaimGeneration(2)
    );
}

#[test]
fn independent_work_at_one_sequence_folds_without_a_person() {
    let f = Fixture::new();
    f.dispatch("a");
    f.dispatch("b");
    f.dispatch("c");
    f.store
        .claim(&manual("claim-a", worker(), 20), &id("a"), 3_600)
        .unwrap();
    let g = clone_store(&f);
    let w3 = actor("w3", "digest-w3");

    // Evidence on the same assignment from both machines, and claims on
    // assignments the other machine never touched. Growing records only
    // add by id and disjoint assignments touch disjoint views, so there's
    // nothing here for a person to settle.
    f.store
        .add_evidence(
            &manual("ev-f", coord(), 30),
            &id("a"),
            note("e-f", "note", "f"),
        )
        .unwrap();
    f.store
        .claim(&manual("claim-b", worker2(), 31), &id("b"), 3_600)
        .unwrap();
    g.store
        .add_evidence(
            &manual("ev-g", coord(), 30),
            &id("a"),
            note("e-g", "note", "g"),
        )
        .unwrap();
    g.store
        .claim(&manual("claim-c", w3, 31), &id("c"), 3_600)
        .unwrap();
    merge_records(&g, &f);

    let view = f.store.show(&id("a")).unwrap();
    let mut evidence: Vec<&str> = view
        .evidence
        .iter()
        .map(|e| e.evidence_id.as_str())
        .collect();
    evidence.sort();
    assert_eq!(evidence, ["e-f", "e-g"]);
    assert_eq!(
        holder_lane(&f.store.show(&id("b")).unwrap()).as_deref(),
        Some("w2")
    );
    assert_eq!(
        holder_lane(&f.store.show(&id("c")).unwrap()).as_deref(),
        Some("w3")
    );
    assert!(f
        .store
        .list()
        .unwrap()
        .iter()
        .all(|v| v.merge_conflict.is_none()));
    assert!(conflict_names(&f).contains(&"duplicate-sequence".to_owned()));
    let doctor = f.store.doctor(at(60)).unwrap();
    assert!(
        !doctor.needs_attention(),
        "a merged sequence alone isn't live trouble: {:?}",
        doctor.conflicts
    );
    f.store
        .create(&manual("dispatch-d", coord(), 40), Some(id("d")), f.facts())
        .unwrap();
    assert_eq!(
        f.store.events(Some(&id("d"))).unwrap()[0].sequence,
        Some(Sequence(7))
    );
}

#[test]
fn competing_takeovers_freeze_until_a_coordinator_picks_one() {
    let f = Fixture::new();
    f.dispatch("a");
    f.store
        .claim(&manual("claim-a", worker(), 20), &id("a"), 60)
        .unwrap();
    let g = clone_store(&f);
    let w3 = actor("w3", "digest-w3");
    f.store
        .takeover(
            &manual("take-f", worker2(), 1_000),
            &id("a"),
            ClaimGeneration(1),
            3_600,
        )
        .unwrap();
    g.store
        .takeover(
            &manual("take-g", w3, 1_000),
            &id("a"),
            ClaimGeneration(1),
            3_600,
        )
        .unwrap();
    merge_records(&g, &f);

    // The pre-merge holder is still the holder on paper, expired lease and
    // all, until a coordinator picks a takeover.
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(holder_lane(&view).as_deref(), Some("w1"));
    assert_eq!(view.claim_generation(), ClaimGeneration(1));
    assert_eq!(
        view.merge_conflict.as_ref().unwrap().contenders[0].kind,
        "claim-taken-over"
    );
    let view = f
        .store
        .resolve_merge(
            &manual("resolve-a", coord(), 1_100),
            &id("a"),
            &OpId::parse("take-g").unwrap(),
            3_600,
            "",
        )
        .unwrap();
    assert_eq!(holder_lane(&view).as_deref(), Some("w3"));
    assert_eq!(view.claim_generation(), ClaimGeneration(3));
}

/// Two machines that each admitted one edge of a cycle from one base, so
/// neither lock could see the other's edge. Which op names which edge is a
/// parameter because the op ids decide which event sorts first, and the old
/// fold let that order pick the edge that survived.
fn concurrent_cycle(x_waits_on_y_op: &str, y_waits_on_x_op: &str) -> (Fixture, Fixture) {
    let f = Fixture::new();
    f.dispatch("x");
    f.dispatch("y");
    let g = clone_store(&f);
    f.store
        .dep_add(&manual(x_waits_on_y_op, coord(), 30), &id("x"), &id("y"))
        .unwrap();
    g.store
        .dep_add(&manual(y_waits_on_x_op, coord(), 30), &id("y"), &id("x"))
        .unwrap();
    (f, g)
}

/// Both machines merge the other's records, as two git merges would.
fn merge_both_ways(a: &Fixture, b: &Fixture) {
    merge_records(b, a);
    merge_records(a, b);
}

/// Everything a reader can see of the store, as bytes, so two replicas are
/// the same or they aren't.
fn visible(f: &Fixture) -> String {
    serde_json::to_string(&(
        f.store.list().unwrap(),
        f.store.conflicts(at(1_000_000)).unwrap(),
    ))
    .unwrap()
}

fn ready_names(f: &Fixture) -> Vec<String> {
    f.store
        .ready()
        .unwrap()
        .iter()
        .map(|v| v.assignment_id.to_string())
        .collect()
}

fn cycle_conflicts(f: &Fixture) -> Vec<Conflict> {
    f.store
        .conflicts(at(1_000_000))
        .unwrap()
        .into_iter()
        .filter(|c| c.name == "cyclic-dependency")
        .collect()
}

#[test]
fn concurrent_edges_that_close_a_cycle_hold_every_member_whichever_way_they_merge() {
    // The same two edges under both op orderings: the event ids sort the
    // other way round, and the outcome must not notice.
    for (x_op, y_op) in [("dep-a", "dep-b"), ("dep-b", "dep-a")] {
        let (f, g) = concurrent_cycle(x_op, y_op);
        merge_both_ways(&f, &g);
        assert_eq!(visible(&f), visible(&g), "the two replicas read one store");
        for replica in [&f, &g] {
            // Both edges stand. Nothing chose one by sorting event ids.
            assert_eq!(
                replica.store.show(&id("x")).unwrap().dependencies,
                vec![id("y")]
            );
            assert_eq!(
                replica.store.show(&id("y")).unwrap().dependencies,
                vec![id("x")]
            );
            // Neither member is ready, and no freeze marks either one: the
            // cycle holds readiness, not the assignments' own history.
            assert!(ready_names(replica).is_empty());
            assert!(replica
                .store
                .list()
                .unwrap()
                .iter()
                .all(|v| v.merge_conflict.is_none() && v.state == State::Queued));
            let found = cycle_conflicts(replica);
            assert_eq!(found.len(), 1, "{found:?}");
            let detail = &found[0].detail;
            assert!(detail.contains("x, y wait on each other"), "{detail}");
            // Each edge carries its own writer's op, whichever sorts first.
            assert!(
                detail.contains(&format!("x waits on y (op {x_op} by")),
                "{detail}"
            );
            assert!(
                detail.contains(&format!("y waits on x (op {y_op} by")),
                "{detail}"
            );
            assert!(detail.contains("dep remove"), "{detail}");
            assert_eq!(found[0].assignment_id, Some(id("x")));
            assert!(found[0]
                .holder
                .as_deref()
                .is_some_and(|h| h.contains("test-registry/coord")));
            assert!(replica.store.doctor(at(60)).unwrap().needs_attention());
        }
        // The claim door names the cycle rather than a blocker that will
        // close by itself.
        let error = f
            .store
            .claim(&manual("claim-x", worker(), 40), &id("x"), 3_600)
            .unwrap_err()
            .to_string();
        assert!(error.contains("dependency cycle"), "{error}");
        assert!(
            error.contains("a coordinator must remove an edge"),
            "{error}"
        );
        let error = g
            .store
            .claim(&manual("claim-y", worker2(), 40), &id("y"), 3_600)
            .unwrap_err()
            .to_string();
        assert!(error.contains("dependency cycle"), "{error}");
    }
}

#[test]
fn a_coordinator_ends_a_cycle_by_removing_either_edge_and_the_other_replica_agrees() {
    for (cut, keep, ready_after) in [(("x", "y"), ("y", "x"), "x"), (("y", "x"), ("x", "y"), "y")] {
        let (f, g) = concurrent_cycle("dep-a", "dep-b");
        merge_both_ways(&f, &g);
        assert!(f.store.doctor(at(60)).unwrap().needs_attention());

        // The resolution is the ordinary coordinator verb. The edge being
        // removed is in the view, which is why it can be removed at all.
        let view = f
            .store
            .dep_remove(&manual("cut", coord(), 100), &id(cut.0), &id(cut.1))
            .unwrap();
        assert!(view.dependencies.is_empty());
        assert!(cycle_conflicts(&f).is_empty());
        assert!(!f.store.doctor(at(200)).unwrap().needs_attention());
        // The edge nobody removed still holds its assignment back.
        assert_eq!(
            f.store.show(&id(keep.0)).unwrap().dependencies,
            vec![id(keep.1)]
        );
        assert_eq!(ready_names(&f), [ready_after]);

        // The other machine hasn't seen the resolution until it merges,
        // and then it reads exactly what the resolver reads.
        assert_eq!(cycle_conflicts(&g).len(), 1);
        merge_both_ways(&f, &g);
        assert_eq!(visible(&f), visible(&g));
        assert!(cycle_conflicts(&g).is_empty());
        assert_eq!(ready_names(&g), [ready_after]);
        assert!(!g.store.doctor(at(200)).unwrap().needs_attention());
    }
}

#[test]
fn a_cycle_through_a_settled_edge_names_every_edge_and_can_be_cut_at_the_old_one() {
    let f = Fixture::new();
    f.dispatch("x");
    f.dispatch("y");
    f.dispatch("z");
    // Settled before the machines forked, so it's in both histories and
    // neither machine's edge is the one that closed the cycle.
    f.store
        .dep_add(&manual("dep-xy", coord(), 20), &id("x"), &id("y"))
        .unwrap();
    let g = clone_store(&f);
    f.store
        .dep_add(&manual("dep-yz", coord(), 30), &id("y"), &id("z"))
        .unwrap();
    g.store
        .dep_add(&manual("dep-zx", coord(), 30), &id("z"), &id("x"))
        .unwrap();
    merge_both_ways(&f, &g);
    assert_eq!(visible(&f), visible(&g));

    let found = cycle_conflicts(&f);
    assert_eq!(found.len(), 1, "{found:?}");
    let detail = &found[0].detail;
    assert!(detail.contains("x, y, z wait on each other"), "{detail}");
    for op in ["dep-xy", "dep-yz", "dep-zx"] {
        assert!(detail.contains(&format!("(op {op} by")), "{op}: {detail}");
    }
    assert!(ready_names(&f).is_empty());

    // The old edge is as cuttable as a new one. Removing it leaves a chain,
    // so the end of the chain is ready and the other two wait.
    f.store
        .dep_remove(&manual("cut-xy", coord(), 100), &id("x"), &id("y"))
        .unwrap();
    assert!(cycle_conflicts(&f).is_empty());
    assert_eq!(ready_names(&f), ["x"]);
    merge_both_ways(&f, &g);
    assert_eq!(visible(&f), visible(&g));
}

#[test]
fn a_cycle_ends_when_a_member_closes_because_a_closed_blocker_holds_nothing() {
    let (f, g) = concurrent_cycle("dep-a", "dep-b");
    merge_both_ways(&f, &g);
    assert_eq!(cycle_conflicts(&f).len(), 1);
    f.store
        .abandon(&manual("drop-x", coord(), 100), &id("x"), "not needed")
        .unwrap();
    // Abandoned isn't closed: y still waits on a blocker that never lets go.
    assert_eq!(cycle_conflicts(&f).len(), 1);
    f.store
        .close(&manual("close-x", coord(), 110), &id("x"), "settled")
        .unwrap();
    assert!(cycle_conflicts(&f).is_empty());
    assert_eq!(ready_names(&f), ["y"]);
    assert!(!f.store.doctor(at(200)).unwrap().needs_attention());
}

#[test]
fn an_assignment_that_waits_on_itself_is_still_quarantined_not_held() {
    let f = Fixture::new();
    f.dispatch("x");
    let events = f.store.events(None).unwrap();
    let mut selfish = f.craft(&events[0], "hand-self");
    selfish.event = EventKind::DependencyAdded {
        blocker: id("x"),
        extra: Default::default(),
    };
    selfish.seal().unwrap();
    f.hand_write(&selfish);
    // A self-edge can't come from two machines, so it's a bad write rather
    // than a decision for a coordinator: the edge doesn't apply and the
    // assignment stays what it was.
    assert!(f.store.show(&id("x")).unwrap().dependencies.is_empty());
    assert_eq!(ready_names(&f), ["x"]);
    assert_eq!(cycle_conflicts(&f).len(), 1);
    assert!(cycle_conflicts(&f)[0]
        .detail
        .contains("can't depend on itself"));
}

#[test]
fn known_limit_two_coordinators_cutting_different_edges_leave_none() {
    // The one way the hold fails open, stated in the README: each of two
    // coordinators sees the same cycle, cuts a different edge, and the union
    // keeps neither. Nothing in a dependency event says which cycle it meant
    // to settle, so the fold can't call the second cut a competing one.
    let (f, g) = concurrent_cycle("dep-a", "dep-b");
    merge_both_ways(&f, &g);
    f.store
        .dep_remove(&manual("cut-f", coord(), 100), &id("x"), &id("y"))
        .unwrap();
    g.store
        .dep_remove(&manual("cut-g", coord(), 100), &id("y"), &id("x"))
        .unwrap();
    merge_both_ways(&f, &g);
    assert_eq!(visible(&f), visible(&g));
    assert!(f.store.show(&id("x")).unwrap().dependencies.is_empty());
    assert!(f.store.show(&id("y")).unwrap().dependencies.is_empty());
    assert_eq!(ready_names(&f), ["x", "y"]);
    assert!(cycle_conflicts(&f).is_empty());
}

#[test]
fn a_winner_who_already_finished_stays_finished_after_the_resolution() {
    let f = Fixture::new();
    f.dispatch("a");
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
        .unwrap();
    f.store
        .add_deliverable(
            &manualg("deliv-f", worker(), 30, 1),
            &id("a"),
            deliverable_record("d1"),
        )
        .unwrap();
    let outcome = f
        .store
        .report_finished(
            &manualg("finish-f", worker(), 40, 1),
            &id("a"),
            finish_request("d1"),
        )
        .unwrap();
    assert!(outcome.accepted, "{}", outcome.projection);
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .add_evidence(
            &manualg("ev-g", worker2(), 30, 1),
            &id("a"),
            note("e-g", "note", "g"),
        )
        .unwrap();
    merge_records(&g, &f);
    assert_eq!(f.store.show(&id("a")).unwrap().state, State::Queued);

    // Choosing a lineage isn't resurrecting a claim its holder gave up by
    // finishing. The generation still rises, so the loser's token is stale
    // either way.
    let view = f
        .store
        .resolve_merge(
            &manual("resolve-a", coord(), 50),
            &id("a"),
            &OpId::parse("claim-f").unwrap(),
            3_600,
            "the work landed",
        )
        .unwrap();
    assert_eq!(view.state, State::Finished);
    assert!(view.active_claim().is_none());
    assert_eq!(view.claim_generation(), ClaimGeneration(2));
    assert_eq!(
        view.evidence.len(),
        1,
        "the other lane's evidence is still evidence"
    );
    f.store
        .close(&manual("close-a", coord(), 60), &id("a"), "accepted")
        .unwrap();
    assert_eq!(f.store.show(&id("a")).unwrap().state, State::Closed);
}

impl Fixture {
    fn dispatch_build(&self, name: &str, directories: &[&str], byte_bound: u64) {
        self.dispatch_with(name, |facts| {
            facts.build_output = Some(BuildOutput {
                directories: directories
                    .iter()
                    .map(|path| BuildDirectory::new(*path))
                    .collect(),
                byte_bound,
                extra: Default::default(),
            });
        });
    }

    /// Bytes a compressing filesystem can't shrink away, so an allocated
    /// threshold means the same thing on tmpfs, ext4, and btrfs.
    fn write_bytes(&self, relative: &str, count: usize) {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let bytes: Vec<u8> = (0..count)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 32) as u8
            })
            .collect();
        let path = self.work_root().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    fn claim_worker(&self, name: &str) {
        self.store
            .claim(&self.m(worker(), 20), &id(name), 3_600)
            .unwrap();
    }
    fn finish_build(&self, name: &str) -> ReportOutcome {
        self.deliverable(name, "d1");
        self.finish(name, "d1")
    }
}

#[test]
fn build_output_measures_the_tree_itself_in_allocated_bytes() {
    let f = Fixture::new();
    f.dispatch_build("a", &["target", "other-target"], 64 * 1024 * 1024);
    // Dispatch prepared both trees, because neither held anything yet.
    assert!(f
        .work_root()
        .join("target/.mb-assignment-build-output.json")
        .is_file());
    f.claim_worker("a");
    f.write_bytes("target/debug/deps/lib.rlib", 100_000);
    f.write_work("target/debug/build/out.txt", "small");
    let first = f.check(worker(), "a", 25, &[]);
    assert!(first.passed, "{first:?}");
    let build = first.build_output.clone().unwrap();
    assert_eq!(build.directories.len(), 2);
    assert_eq!(
        build.allocated_bytes,
        build
            .directories
            .iter()
            .map(|d| d.allocated_bytes)
            .sum::<u64>()
    );
    let target = &build.directories[0];
    assert!(
        target.present && target.allocated_bytes >= 100_000,
        "{target:?}"
    );
    assert!(
        target.apparent_bytes >= 100_005,
        "nested files count without anybody listing them: {target:?}"
    );

    // Cargo link-copies its final binaries, so the same inode under a
    // second name — and in a second declared tree — counts once.
    fs::hard_link(
        f.work_root().join("target/debug/deps/lib.rlib"),
        f.work_root().join("target/debug/lib.rlib"),
    )
    .unwrap();
    fs::hard_link(
        f.work_root().join("target/debug/deps/lib.rlib"),
        f.work_root().join("other-target/lib.rlib"),
    )
    .unwrap();
    // A sparse file claims far more than the blocks it spent, and the
    // bound judges the blocks while the record keeps both numbers.
    let sparse = fs::File::create(f.work_root().join("target/sparse.bin")).unwrap();
    sparse.set_len(8 * 1024 * 1024).unwrap();
    drop(sparse);
    let second = f.check(worker(), "a", 26, &[]);
    assert!(second.passed, "{second:?}");
    let build = second.build_output.clone().unwrap();
    let target = &build.directories[0];
    assert!(
        target.apparent_bytes > 8 * 1024 * 1024
            && target.allocated_bytes + 1024 * 1024 < target.apparent_bytes,
        "allocated and apparent tell different stories: {target:?}"
    );
    assert!(
        target.notes.iter().any(|n| n.contains("hardlinked")),
        "{target:?}"
    );
    assert!(
        build.directories[1]
            .notes
            .iter()
            .any(|n| n.contains("already counted")),
        "{:?}",
        build.directories[1]
    );
    // A retry of one check returns that check's measurement, not a
    // remeasurement of whatever the tree became since.
    assert_eq!(f.store.show(&id("a")).unwrap().writable_check, Some(second));
}

#[test]
fn an_over_bound_build_tree_refuses_by_name_and_shuts_the_finish() {
    let f = Fixture::new();
    f.dispatch_with("a", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["src".into()],
            byte_bound: None,
            lease_until: None,
            extra: Default::default(),
        });
        facts.build_output = Some(BuildOutput {
            directories: vec![BuildDirectory::new("target")],
            byte_bound: 1_024,
            extra: Default::default(),
        });
    });
    f.claim_worker("a");
    f.write_work("src/lib.rs", "pub fn x() {}");
    f.write_bytes("target/debug/mb", 64_000);
    let check = f.check(worker(), "a", 25, &["src/lib.rs"]);
    assert!(!check.passed, "{check:?}");
    let measured = check.build_output.as_ref().unwrap().allocated_bytes;
    assert!(measured > 1_024);
    assert!(
        check.violations.iter().any(|v| {
            v.starts_with("build-output-over-bound:")
                && v.contains(&measured.to_string())
                && v.contains("1024 byte bound")
                && v.contains("target")
        }),
        "{check:?}"
    );

    // The source half was fine, so only the build guard shuts the door.
    let refused = f.finish_build("a");
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("build-output-over-bound:")),
        "{:?}",
        refused.refusals
    );
    assert!(
        !refused
            .refusals
            .iter()
            .any(|r| r.starts_with("writable-set")),
        "{:?}",
        refused.refusals
    );

    // Shrinking the tree and rechecking is the way through. There's no
    // number a caller can hand the door instead.
    fs::remove_dir_all(f.work_root().join("target/debug")).unwrap();
    // The marker and directory still spend blocks, which may or may not
    // fit 1024 depending on the filesystem, so the honest route here is
    // a missing tree: zero bytes, with the absence recorded.
    fs::remove_dir_all(f.work_root().join("target")).unwrap();
    let check = f.check(worker(), "a", 45, &["src/lib.rs"]);
    assert!(check.passed, "{check:?}");
    let outcome = f.finish("a", "d1");
    assert!(outcome.accepted, "{}", outcome.projection);
}

#[cfg(unix)]
#[test]
fn build_symlinks_dont_escape_the_accounting() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    f.claim_worker("a");
    f.write_bytes("target/debug/real.bin", 10_000);
    f.write_bytes("elsewhere/huge.bin", 500_000);
    symlink(
        f.work_root().join("target/debug/real.bin"),
        f.work_root().join("target/debug/alias.bin"),
    )
    .unwrap();
    symlink("no-such-place", f.work_root().join("target/broken")).unwrap();
    let inside = f.check(worker(), "a", 25, &[]);
    assert!(inside.passed, "{inside:?}");
    let measured = &inside.build_output.as_ref().unwrap().directories[0];
    assert!(
        measured.notes.iter().any(|n| n.contains("not followed")),
        "{measured:?}"
    );
    assert!(
        measured.apparent_bytes < 100_000,
        "the alias didn't recount its target: {measured:?}"
    );

    // A link to bytes parked elsewhere is the escape hatch, for a file
    // and for a whole directory alike.
    symlink(
        f.work_root().join("elsewhere/huge.bin"),
        f.work_root().join("target/debug/parked.bin"),
    )
    .unwrap();
    symlink(
        f.work_root().join("elsewhere"),
        f.work_root().join("target/parked-tree"),
    )
    .unwrap();
    let escaped = f.check(worker(), "a", 26, &[]);
    assert!(!escaped.passed, "{escaped:?}");
    for name in ["parked.bin", "parked-tree"] {
        assert!(
            escaped
                .violations
                .iter()
                .any(|v| v.contains(name) && v.contains("escape the bound")),
            "{name} isn't named: {escaped:?}"
        );
    }
    let measured = &escaped.build_output.as_ref().unwrap().directories[0];
    assert!(
        measured.apparent_bytes < 100_000,
        "nothing behind a link was followed or charged: {measured:?}"
    );

    // A declared tree that's itself a link, or sits behind one, refuses
    // at dispatch, because the coordinator can declare the real place.
    symlink(
        f.work_root().join("elsewhere"),
        f.work_root().join("linked"),
    )
    .unwrap();
    for (name, directory) in [("b", "linked"), ("c", "linked/target")] {
        let mut facts = f.facts();
        facts.build_output = Some(BuildOutput {
            directories: vec![BuildDirectory::new(directory)],
            byte_bound: 1_000_000,
            extra: Default::default(),
        });
        error_named(
            f.store.create(&f.m(coord(), 30), Some(id(name)), facts),
            "build-output-symlink",
        );
    }
}

#[test]
fn a_missing_build_tree_is_zero_with_a_note_not_a_silent_pass() {
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 1_000_000);
    f.claim_worker("a");
    fs::remove_dir_all(f.work_root().join("target")).unwrap();
    let check = f.check(worker(), "a", 25, &[]);
    assert!(check.passed, "{check:?}");
    let measured = &check.build_output.as_ref().unwrap().directories[0];
    assert!(!measured.present && measured.allocated_bytes == 0);
    assert!(
        measured
            .notes
            .iter()
            .any(|n| n.contains("doesn't exist") && n.contains("recorded")),
        "{measured:?}"
    );
    let outcome = f.finish_build("a");
    assert!(outcome.accepted, "{}", outcome.projection);
    let finish = outcome.assignment.finish.unwrap();
    let build = finish
        .guards
        .iter()
        .find(|g| g.name == "build_output")
        .unwrap();
    assert_eq!(build.status, GuardStatus::Passed);
    assert!(
        build.detail.contains("doesn't exist"),
        "the finish record carries the absence: {build:?}"
    );
    assert!(finish
        .guards
        .iter()
        .any(|g| g.name == "writable_set" && g.status == GuardStatus::NotApplicable));
    // An absent tree evicts as accounting, with zero bytes.
    f.close("a");
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(
        plan.safe && plan.build_output[0].action == "absent",
        "{plan:?}"
    );
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.build_output_removed.len(), 1);
    assert_eq!(report.build_output_removed[0].allocated_bytes, 0);
}

#[test]
fn build_dispatch_refuses_trees_the_store_cant_bound_honestly() {
    let f = Fixture::new();
    let build = |directories: &[&str], byte_bound: u64| BuildOutput {
        directories: directories
            .iter()
            .map(|path| BuildDirectory::new(*path))
            .collect(),
        byte_bound,
        extra: Default::default(),
    };
    let cases: Vec<(&str, BuildOutput, &str)> = vec![
        ("none", build(&[], 10), "at least one directory"),
        ("zero", build(&["target"], 0), "positive byte bound"),
        ("absolute", build(&["/etc"], 10), "plain relative path"),
        ("nested", build(&["target", "target/debug"], 10), "overlap"),
        ("repeated", build(&["target", "target"], 10), "overlap"),
        (
            "store",
            build(&[".minibeads/target"], 10),
            "build-output-store",
        ),
        // The fixture's scratch root is `allocations` beside the store.
        (
            "scratch",
            build(&["allocations/target"], 10),
            "build-output-scratch",
        ),
    ];
    for (name, output, expected) in cases {
        let mut facts = f.facts();
        facts.build_output = Some(output);
        error_named(
            f.store.create(&f.m(coord(), 10), Some(id(name)), facts),
            expected,
        );
    }
    // A source prefix inside a build tree makes the deliverable and the
    // regenerable output the same bytes. The reverse is ordinary.
    let mut facts = f.facts();
    facts.writable_set = Some(WritableSet {
        prefixes: vec!["target/debug".into()],
        byte_bound: None,
        lease_until: None,
        extra: Default::default(),
    });
    facts.build_output = Some(build(&["target"], 1_000_000));
    error_named(
        f.store.create(&f.m(coord(), 11), Some(id("inside")), facts),
        "sits inside build directory",
    );
    assert!(f.store.list().unwrap().is_empty());
    assert!(
        !f.work_root().join("target").exists(),
        "a refused dispatch left no prepared tree behind"
    );

    f.dispatch_with("ordinary", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["ext/minibeads".into()],
            byte_bound: None,
            lease_until: None,
            extra: Default::default(),
        });
        facts.build_output = Some(build(&["ext/minibeads/target"], 1_000_000));
    });
    f.claim_worker("ordinary");
    f.write_work("ext/minibeads/src/lib.rs", "pub fn x() {}");
    f.write_work("ext/minibeads/target/debug/mb", "binary");
    let listed = f.check(
        worker(),
        "ordinary",
        25,
        &["ext/minibeads/src/lib.rs", "ext/minibeads/target/debug/mb"],
    );
    assert!(!listed.passed, "{listed:?}");
    assert!(
        listed
            .violations
            .iter()
            .any(|v| v.contains("build walk already counts")),
        "{listed:?}"
    );
    assert!(
        f.check(worker(), "ordinary", 26, &["ext/minibeads/src/lib.rs"])
            .passed
    );
}

#[test]
fn the_finish_door_wants_a_current_generation_disk_check() {
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    f.claim_worker("a");
    f.write_work("target/debug/mb", "binary");
    // No check at all.
    let refused = f.finish_build("a");
    assert!(!refused.accepted);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("build-output: no `check-writable`")),
        "{:?}",
        refused.refusals
    );
    assert!(f.check(worker(), "a", 41, &[]).passed);

    // The claim moves, and the new holder doesn't inherit the old
    // holder's measurement of a tree it may have filled since.
    f.store
        .takeover(&f.m(worker2(), 10_000), &id("a"), ClaimGeneration(1), 3_600)
        .unwrap();
    let refused = f
        .store
        .report_finished(&f.mg(worker2(), 10_001, 2), &id("a"), finish_request("d1"))
        .unwrap();
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.contains("remeasure the build trees")),
        "{:?}",
        refused.refusals
    );
    assert!(f.check(worker2(), "a", 10_002, &[]).passed);
    assert!(
        f.store
            .report_finished(&f.mg(worker2(), 10_003, 2), &id("a"), finish_request("d1"))
            .unwrap()
            .accepted
    );
}

#[test]
fn a_check_from_before_build_output_cant_carry_a_finish() {
    // An older binary preserves `build_output` as an unknown field and
    // happily records a passing source check with no measurement in it.
    // Hand-writing that event is what its journal would look like here.
    let f = Fixture::new();
    f.dispatch_with("a", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["src".into()],
            byte_bound: None,
            lease_until: None,
            extra: Default::default(),
        });
        facts.build_output = Some(BuildOutput {
            directories: vec![BuildDirectory::new("target")],
            byte_bound: 64 * 1024 * 1024,
            extra: Default::default(),
        });
    });
    f.claim_worker("a");
    f.write_work("src/lib.rs", "pub fn x() {}");
    f.write_work("target/debug/mb", "binary");
    assert!(f.check(worker(), "a", 25, &["src/lib.rs"]).passed);
    let base = f
        .store
        .events(Some(&id("a")))
        .unwrap()
        .into_iter()
        .find(|e| matches!(e.event, EventKind::WritableSetChecked { .. }))
        .unwrap();
    let mut old = f.craft(&base, "old-binary-check");
    if let EventKind::WritableSetChecked {
        violations,
        passed,
        build_output,
        ..
    } = &mut old.event
    {
        *violations = Vec::new();
        *passed = true;
        *build_output = None;
    }
    old.seal().unwrap();
    f.hand_write(&old);

    let refused = f.finish_build("a");
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.contains("carries no build-output measurement")),
        "{:?}",
        refused.refusals
    );
    assert!(f.check(worker(), "a", 45, &["src/lib.rs"]).passed);
    assert!(f.finish("a", "d1").accepted);
}

#[test]
fn recycling_removes_only_a_tree_this_store_prepared() {
    let f = Fixture::new();
    // The motivating case: a target that already holds bytes when the
    // dispatch names it. The bound covers it; ownership doesn't follow.
    f.write_bytes("shared/debug/mb", 50_000);
    f.dispatch_with("a", |facts| {
        facts.allocations = vec![AllocationId::parse("scratch-a").unwrap()];
        facts.build_output = Some(BuildOutput {
            directories: vec![BuildDirectory::new("target"), BuildDirectory::new("shared")],
            byte_bound: 64 * 1024 * 1024,
            extra: Default::default(),
        });
    });
    assert!(
        !f.work_root()
            .join("shared/.mb-assignment-build-output.json")
            .exists(),
        "dispatch mustn't fabricate ownership of a shared cache"
    );
    assert!(f
        .work_root()
        .join("target/.mb-assignment-build-output.json")
        .is_file());
    f.claim_worker("a");
    f.write_bytes("target/debug/mb", 50_000);
    let check = f.check(worker(), "a", 25, &[]);
    assert!(check.passed, "{check:?}");
    assert!(
        check.build_output.as_ref().unwrap().allocated_bytes >= 100_000,
        "the bound covers the shared tree's bytes too"
    );
    assert!(f.finish_build("a").accepted);
    f.close("a");

    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(!plan.safe, "{plan:?}");
    assert_eq!(plan.entries[0].action, "remove");
    assert_eq!(plan.build_output[0].action, "remove");
    assert_eq!(plan.build_output[1].action, "keep");
    assert!(
        plan.build_output[1]
            .reasons
            .iter()
            .any(|r| r.contains("bound and never claimed")),
        "{:?}",
        plan.build_output[1]
    );
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert!(!f.work_root().join("target").exists(), "the bytes are gone");
    assert!(
        f.work_root().join("shared/debug/mb").is_file(),
        "the shared cache survives"
    );
    assert_eq!(report.build_output_removed.len(), 1);
    assert!(report.build_output_removed[0].allocated_bytes >= 50_000);
    assert!(report.kept.iter().any(|k| k.starts_with("build shared:")));
    // The journal, not the receipt, is what later readers see.
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.build_output_removed, report.build_output_removed);

    // A tree that reappears where a recycled one stood is new data.
    f.write_work("target/debug/new", "somebody else's");
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(plan.build_output[0].action, "keep");
    assert!(
        plan.build_output[0]
            .reasons
            .iter()
            .any(|r| r.contains("new data")),
        "{:?}",
        plan.build_output[0]
    );
}

#[test]
fn keeping_build_output_records_its_cost_until_eviction() {
    let f = Fixture::new();
    f.write_bytes("shared/debug/mb", 50_000);
    f.dispatch_build("a", &["shared"], 64 * 1024 * 1024);
    // Unmeasured isn't zero, in counters or doctor.
    let counters = f.store.counters(at(100)).unwrap();
    assert_eq!(counters.build_output.len(), 1);
    assert_eq!(counters.build_output[0].allocated_bytes, None);
    assert_eq!(counters.build_output[0].directories[0].status, "unmeasured");

    f.claim_worker("a");
    assert!(f.check(worker(), "a", 25, &[]).passed);
    assert!(f.finish_build("a").accepted);
    f.close("a");
    let kept_plan = f.store.recycle_plan_keeping(&id("a"), true).unwrap();
    assert!(kept_plan.safe, "{kept_plan:?}");
    assert!(kept_plan.build_output[0].explicit_keep);
    let removing = f.store.recycle_plan(&id("a")).unwrap();
    assert_ne!(
        kept_plan.plan_hash, removing.plan_hash,
        "a plan read for keeping can't authorize deleting"
    );
    // The keep hash refuses a removing recycle outright.
    error_named(
        f.store
            .recycle(&f.m(coord(), 59), &id("a"), Some(&kept_plan.plan_hash)),
        "recycle-plan-changed",
    );
    let report = f
        .store
        .recycle_keeping(
            &f.m(coord(), 60),
            &id("a"),
            Some(&kept_plan.plan_hash),
            true,
        )
        .unwrap();
    assert!(report.kept.is_empty(), "an asked-for keep isn't trouble");
    assert_eq!(report.build_output_kept.len(), 1);
    let cost = report.build_output_kept[0].allocated_bytes;
    assert!(cost >= 50_000 && f.work_root().join("shared/debug/mb").is_file());

    for summary in [
        f.store.counters(at(100)).unwrap().build_output,
        f.store.doctor(at(70)).unwrap().build_output,
    ] {
        assert_eq!(summary[0].allocated_bytes, Some(cost), "{summary:?}");
        assert_eq!(summary[0].directories[0].status, "kept");
        assert_eq!(summary[0].byte_bound, 64 * 1024 * 1024);
    }
    // This tree was never this store's to evict, so the cost stands and
    // a removing recycle keeps saying why instead of clearing it.
    let report = f.store.recycle(&f.m(coord(), 61), &id("a"), None).unwrap();
    assert!(report.build_output_removed.is_empty());
    assert_eq!(
        f.store.counters(at(100)).unwrap().build_output[0].allocated_bytes,
        Some(cost)
    );
}

#[test]
fn counters_follow_an_owned_tree_from_measured_to_recycled() {
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    f.claim_worker("a");
    f.write_bytes("target/debug/mb", 50_000);
    assert!(f.check(worker(), "a", 25, &[]).passed);
    let summary = f.store.counters(at(100)).unwrap().build_output;
    assert_eq!(summary[0].directories[0].status, "present");
    assert!(summary[0].allocated_bytes.unwrap() >= 50_000);
    assert!(f.finish_build("a").accepted);
    f.close("a");

    // Keep it, then evict it: the kept cost leaves with the bytes.
    let report = f
        .store
        .recycle_keeping(&f.m(coord(), 60), &id("a"), None, true)
        .unwrap();
    assert_eq!(report.build_output_kept.len(), 1);
    assert_eq!(
        f.store.counters(at(100)).unwrap().build_output[0].directories[0].status,
        "kept"
    );
    let report = f.store.recycle(&f.m(coord(), 61), &id("a"), None).unwrap();
    assert_eq!(report.build_output_removed.len(), 1);
    let summary = f.store.counters(at(100)).unwrap().build_output;
    assert_eq!(summary[0].allocated_bytes, Some(0));
    assert_eq!(summary[0].directories[0].status, "recycled");
    assert!(f.store.show(&id("a")).unwrap().build_output_kept.is_empty());
}

#[test]
fn recycle_safety_covers_live_pinned_changed_and_shared_claims() {
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    // Live work recycles nothing and keeps nothing on the record.
    let plan = f.store.recycle_plan_keeping(&id("a"), true).unwrap();
    assert_eq!(plan.build_output[0].action, "keep");
    assert!(!plan.build_output[0].explicit_keep);
    assert!(plan.build_output[0]
        .reasons
        .iter()
        .any(|r| r.contains("not terminal")));
    f.claim_worker("a");
    f.write_work("target/debug/mb", "binary");
    assert!(f.check(worker(), "a", 25, &[]).passed);
    assert!(f.finish_build("a").accepted);
    f.close("a");

    // A second dispatch still holding the same tree stops the deletion,
    // even though the marker names the first assignment.
    f.dispatch_build("b", &["target"], 64 * 1024 * 1024);
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(plan.build_output[0].action, "keep");
    assert!(
        plan.build_output[0]
            .reasons
            .iter()
            .any(|r| r.contains("b also declares")),
        "{:?}",
        plan.build_output[0]
    );
    f.store
        .abandon(&f.m(coord(), 55), &id("b"), "not needed")
        .unwrap();
    // Abandoning is the coordinator saying b needs nothing from the
    // tree, so it doesn't block deletion forever — a sharer whose own
    // bound was the smaller one couldn't have finished its way out.
    assert_eq!(
        f.store.recycle_plan(&id("a")).unwrap().build_output[0].action,
        "remove"
    );

    // A changed tree refuses a hash read earlier, and a tampered marker
    // reads as somebody else's tree.
    let g = Fixture::new();
    g.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    g.claim_worker("a");
    g.write_work("target/debug/mb", "binary");
    assert!(g.check(worker(), "a", 25, &[]).passed);
    assert!(g.finish_build("a").accepted);
    g.close("a");
    let plan = g.store.recycle_plan(&id("a")).unwrap();
    assert!(plan.safe, "{plan:?}");
    g.write_work("target/debug/more", "late bytes");
    error_named(
        g.store
            .recycle(&g.m(coord(), 60), &id("a"), Some(&plan.plan_hash)),
        "recycle-plan-changed",
    );
    fs::write(
        g.work_root()
            .join("target/.mb-assignment-build-output.json"),
        "{}",
    )
    .unwrap();
    let report = g.store.recycle(&g.m(coord(), 61), &id("a"), None).unwrap();
    assert!(report.build_output_removed.is_empty());
    assert!(g.work_root().join("target/debug/mb").is_file());
    assert!(report.kept[0].contains("no marker"), "{:?}", report.kept);

    // Pinned build output is quarantined, never deleted, though its cost
    // can still be recorded.
    let h = Fixture::new();
    h.dispatch_with("a", |facts| {
        facts.retention = Retention::Pinned;
        facts.build_output = Some(BuildOutput {
            directories: vec![BuildDirectory::new("target")],
            byte_bound: 64 * 1024 * 1024,
            extra: Default::default(),
        });
    });
    h.claim_worker("a");
    h.write_work("target/debug/mb", "binary");
    assert!(h.check(worker(), "a", 25, &[]).passed);
    assert!(h.finish_build("a").accepted);
    h.close("a");
    let plan = h.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(plan.build_output[0].action, "keep");
    assert!(plan.build_output[0].reasons[0].contains("pinned"));
    assert_eq!(
        h.store
            .recycle_keeping(&h.m(coord(), 60), &id("a"), None, true)
            .unwrap()
            .build_output_kept
            .len(),
        1
    );
    assert!(h.work_root().join("target/debug/mb").is_file());
}

#[test]
fn reopening_reprepares_an_evicted_build_tree() {
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    f.claim_worker("a");
    f.write_work("target/debug/mb", "binary");
    assert!(f.check(worker(), "a", 25, &[]).passed);
    assert!(f.finish_build("a").accepted);
    f.close("a");
    f.store.recycle(&f.m(coord(), 60), &id("a"), None).unwrap();
    assert!(!f.work_root().join("target").exists());

    let view = f
        .store
        .reopen(&f.m(coord(), 70), &id("a"), "more work")
        .unwrap();
    assert!(view.build_output_removed.is_empty() && view.writable_check.is_none());
    assert!(f
        .work_root()
        .join("target/.mb-assignment-build-output.json")
        .is_file());
    f.store.claim(&f.m(worker(), 80), &id("a"), 3_600).unwrap();
    f.write_work("target/debug/mb", "binary again");
    assert!(f.check(worker(), "a", 85, &[]).passed);
    assert!(f.finish("a", "d1").accepted);
    f.close("a");
    assert_eq!(
        f.store.recycle_plan(&id("a")).unwrap().build_output[0].action,
        "remove"
    );
}

#[test]
fn records_from_before_build_output_keep_their_exact_shape() {
    // Old JSON in, identical JSON out, at every level build output
    // touched. That's what lets an old record keep its hash and fold.
    fn round_trip<T: Serialize + serde::de::DeserializeOwned>(value: serde_json::Value) {
        let typed: T = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(typed).unwrap(), value);
    }
    round_trip::<DispatchFacts>(serde_json::json!({
        "partition": "p1", "role": "worker", "summary": "old",
        "retention": "ephemeral", "standing": false, "fresh_session": "fresh",
        "deliverables_owned": [], "continued_deliverables": [],
        "writable_set": {"prefixes": ["src"]},
        "allocations": ["scratch-a"], "dependencies": []
    }));
    round_trip::<EventKind>(serde_json::json!({
        "kind": "writable-set-checked",
        "payload": {"paths": ["src/a"], "violations": [], "byte_total": 3, "passed": true}
    }));
    round_trip::<EventKind>(serde_json::json!({
        "kind": "recycled",
        "payload": {"removed": ["scratch-a"], "kept": []}
    }));
    // And the new shapes carry unknown fields of their own, so the next
    // addition doesn't need a schema bump either.
    round_trip::<BuildOutput>(serde_json::json!({
        "directories": [{"path": "target", "future": future(1)}],
        "byte_bound": 10, "future": future(2)
    }));
    round_trip::<BuildOutputCheck>(serde_json::json!({
        "directories": [{"path": "target", "present": true, "allocated_bytes": 8,
            "apparent_bytes": 3, "notes": ["n"], "future": future(3)}],
        "allocated_bytes": 8, "byte_bound": 10, "future": future(4)
    }));

    // A whole old-style life, with no build field anywhere in its view,
    // its plan, its counters, or its doctor report.
    let f = Fixture::new();
    f.dispatch_with("a", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["src".into()],
            byte_bound: None,
            lease_until: None,
            extra: Default::default(),
        });
        facts.allocations = vec![AllocationId::parse("scratch-a").unwrap()];
    });
    f.claim_worker("a");
    f.write_work("src/lib.rs", "pub fn x() {}");
    assert!(f.check(worker(), "a", 25, &["src/lib.rs"]).passed);
    assert!(f.finish_build("a").accepted);
    f.close("a");
    let view = serde_json::to_value(f.store.show(&id("a")).unwrap()).unwrap();
    assert!(view["facts"].get("build_output").is_none(), "{view}");
    assert!(view.get("build_output_removed").is_none());
    assert!(view["writable_check"].get("build_output").is_none());
    let guards: Vec<&str> = view["finish"]["guards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert!(!guards.contains(&"build_output"), "{guards:?}");
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(plan.safe && plan.build_output.is_empty());
    assert!(serde_json::to_value(&plan)
        .unwrap()
        .get("build_output")
        .is_none());
    assert!(serde_json::to_value(f.store.counters(at(100)).unwrap())
        .unwrap()
        .get("build_output")
        .is_none());
    assert!(serde_json::to_value(f.store.doctor(at(70)).unwrap())
        .unwrap()
        .get("build_output")
        .is_none());
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.removed.len(), 1);
    for event in f.store.events(Some(&id("a"))).unwrap() {
        let text = serde_json::to_string(&event).unwrap();
        assert!(!text.contains("build_output"), "{text}");
        assert_eq!(event.hash, event.compute_hash().unwrap());
    }
}

#[test]
fn a_build_only_check_that_failed_for_a_listed_path_stays_shut() {
    // With no source set there's no writable guard to own the violation,
    // so the build guard has to, or a failed check would slip past both.
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    f.claim_worker("a");
    f.write_work("src/lib.rs", "pub fn x() {}");
    f.write_work("target/debug/mb", "binary");
    let check = f.check(worker(), "a", 25, &["src/lib.rs"]);
    assert!(!check.passed, "{check:?}");
    let refused = f.finish_build("a");
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.contains("without a source writable set")),
        "{:?}",
        refused.refusals
    );
    assert!(f.check(worker(), "a", 45, &[]).passed);
    assert!(f.finish("a", "d1").accepted);

    // The same declaration through raw JSON facts, which is how a
    // coordinator script would send it.
    let view = f
        .store
        .create_from_json(
            &f.m(coord(), 50),
            Some(id("json")),
            serde_json::json!({
                "role": "worker",
                "build_output": {
                    "directories": [{"path": "json-target"}],
                    "byte_bound": 1048576
                }
            }),
        )
        .unwrap();
    assert_eq!(
        view.facts.build_output.as_ref().unwrap().paths(),
        ["json-target"]
    );
    assert!(f
        .work_root()
        .join("json-target/.mb-assignment-build-output.json")
        .is_file());
}

// Cold delta must-fix regressions (#3402). The merge cases below are the
// shapes the review probed against the real binary: offset sequences, a
// loser's coordinator verbs, and resolutions that disagree with each other.

fn settle(f: &Fixture, op: &str, name: &str, winner: &str, seconds: i64) -> AssignmentView {
    f.store
        .resolve_merge(
            &manual(op, coord(), seconds),
            &id(name),
            &OpId::parse(winner).unwrap(),
            3_600,
            "settled by the coordinator",
        )
        .unwrap()
}

#[test]
fn offset_competing_claims_freeze_whichever_machine_did_more_work() {
    // Sequence is store-global, so one unrelated dispatch before claiming
    // used to escape the freeze entirely and hand authority to whichever
    // machine had done less other work. Both mirrors freeze now, because
    // the claims compete for one generation.
    for offset_first in [false, true] {
        let f = Fixture::new();
        f.dispatch("a");
        let g = clone_store(&f);
        if offset_first {
            f.store
                .create(
                    &manual("unrel-f", coord(), 15),
                    Some(id("unrel")),
                    f.facts(),
                )
                .unwrap();
        } else {
            g.store
                .create(
                    &manual("unrel-g", coord(), 15),
                    Some(id("unrel")),
                    g.facts(),
                )
                .unwrap();
        }
        f.store
            .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
            .unwrap();
        g.store
            .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
            .unwrap();
        g.store
            .add_evidence(
                &manualg("ev-g", worker2(), 30, 1),
                &id("a"),
                note("e-g", "note", "g"),
            )
            .unwrap();
        merge_records(&g, &f);

        let view = f.store.show(&id("a")).unwrap();
        assert_eq!(view.state, State::Queued, "offset_first={offset_first}");
        assert!(view.active_claim().is_none());
        let merge = view.merge_conflict.as_ref().expect("the freeze must stand");
        assert_eq!(merge.claim_generation, ClaimGeneration(1));
        assert_eq!(merge.contenders.len(), 2);
        assert!(f.store.doctor(at(60)).unwrap().needs_attention());
        error_named(
            f.store
                .claim(&manual("claim-third", actor("w3", "d3"), 40), &id("a"), 60),
            "merge-claim-conflict",
        );
        // The coordinator verb the review found missing works here.
        let view = settle(&f, "resolve-a", "a", "claim-g", 50);
        assert_eq!(holder_lane(&view).as_deref(), Some("w2"));
        assert_eq!(view.evidence.len(), 1);
        assert!(view.merge_conflict.is_none());
    }

    // Offset takeovers contend over their generation the same way, and
    // the pre-merge holder stays on paper until a coordinator chooses.
    let f = Fixture::new();
    f.dispatch("a");
    f.store
        .claim(&manual("claim-a", worker(), 20), &id("a"), 60)
        .unwrap();
    let g = clone_store(&f);
    g.store
        .create(
            &manual("unrel-g", coord(), 30),
            Some(id("unrel")),
            g.facts(),
        )
        .unwrap();
    f.store
        .takeover(
            &manual("take-f", worker2(), 1_000),
            &id("a"),
            ClaimGeneration(1),
            3_600,
        )
        .unwrap();
    g.store
        .takeover(
            &manual("take-g", actor("w3", "d3"), 1_000),
            &id("a"),
            ClaimGeneration(1),
            3_600,
        )
        .unwrap();
    merge_records(&g, &f);
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(holder_lane(&view).as_deref(), Some("w1"));
    assert_eq!(
        view.merge_conflict.as_ref().unwrap().claim_generation,
        ClaimGeneration(2)
    );
    assert_eq!(
        holder_lane(&settle(&f, "resolve-a", "a", "take-g", 1_100)).as_deref(),
        Some("w3")
    );
}

#[test]
fn a_resolution_replays_one_lineage_and_the_losers_verbs_stay_quarantined() {
    // The winner finished while the other machine's coordinator abandoned
    // the same work. Choosing the winner used to produce neither lineage:
    // abandoned, with the winner's finish as the conflict.
    let f = Fixture::new();
    f.dispatch("a");
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
        .unwrap();
    f.store
        .add_deliverable(
            &manualg("deliv-f", worker(), 30, 1),
            &id("a"),
            deliverable_record("d1"),
        )
        .unwrap();
    assert!(
        f.store
            .report_finished(
                &manualg("finish-f", worker(), 40, 1),
                &id("a"),
                finish_request("d1")
            )
            .unwrap()
            .accepted
    );
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .abandon(&manual("abandon-g", coord(), 30), &id("a"), "giving up")
        .unwrap();
    merge_records(&g, &f);
    let view = settle(&f, "resolve-a", "a", "claim-f", 50);
    assert_eq!(view.state, State::Finished);
    assert!(view.finish.is_some());
    assert!(conflict_names(&f).contains(&"merge-quarantined-event".to_owned()));
    assert!(
        !f.store.doctor(at(60)).unwrap().needs_attention(),
        "a settled merge is history, not live trouble forever: {:?}",
        f.store.doctor(at(60)).unwrap().conflicts
    );
    f.store
        .close(&manual("close-a", coord(), 60), &id("a"), "accepted")
        .unwrap();

    // Both sides finished and closed, and the loser then reopened. The
    // winner's closed first life stands.
    let f = Fixture::new();
    f.dispatch("a");
    let g = clone_store(&f);
    for (store, who, suffix) in [(&f, worker(), "f"), (&g, worker2(), "g")] {
        store
            .store
            .claim(
                &manual(&format!("claim-{suffix}"), who.clone(), 20),
                &id("a"),
                3_600,
            )
            .unwrap();
        store
            .store
            .add_deliverable(
                &manualg(&format!("deliv-{suffix}"), who.clone(), 30, 1),
                &id("a"),
                deliverable_record("d1"),
            )
            .unwrap();
        assert!(
            store
                .store
                .report_finished(
                    &manualg(&format!("finish-{suffix}"), who, 40, 1),
                    &id("a"),
                    finish_request("d1"),
                )
                .unwrap()
                .accepted
        );
        store
            .store
            .close(
                &manual(&format!("close-{suffix}"), coord(), 45),
                &id("a"),
                "done",
            )
            .unwrap();
    }
    g.store
        .reopen(&manual("reopen-g", coord(), 46), &id("a"), "again")
        .unwrap();
    merge_records(&g, &f);
    let view = settle(&f, "resolve-a", "a", "claim-f", 50);
    assert_eq!(view.state, State::Closed);
    assert_eq!(view.epoch, Epoch(1));

    // Dependency edits, a failed writable check, and a recycle from the
    // losing side don't cross into a winner who's still working either.
    let f = Fixture::new();
    f.dispatch("x");
    f.dispatch_with("a", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["out".into()],
            byte_bound: None,
            lease_until: None,
            extra: Default::default(),
        });
        facts.allocations = vec![AllocationId::parse("scratch-a").unwrap()];
    });
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .dep_add(&manual("dep-g", coord(), 25), &id("a"), &id("x"))
        .unwrap();
    let check = g
        .store
        .check_writable(
            &manualg("check-g", worker2(), 26, 1),
            &id("a"),
            &g.work_root(),
            vec!["out/ghost.txt".into()],
        )
        .unwrap();
    assert!(!check.passed);
    g.store
        .dep_remove(&manual("undep-g", coord(), 27), &id("a"), &id("x"))
        .unwrap();
    g.store
        .add_deliverable(
            &manualg("deliv-g", worker2(), 30, 1),
            &id("a"),
            deliverable_record("d1"),
        )
        .unwrap();
    // The check above failed, so the loser's finish needs an honest one
    // before its recycle can run at all.
    g.write_work("out/real.txt", "real");
    assert!(
        g.store
            .check_writable(
                &manualg("check-g2", worker2(), 31, 1),
                &id("a"),
                &g.work_root(),
                vec!["out/real.txt".into()],
            )
            .unwrap()
            .passed
    );
    assert!(
        g.store
            .report_finished(
                &manualg("finish-g", worker2(), 32, 1),
                &id("a"),
                finish_request("d1")
            )
            .unwrap()
            .accepted
    );
    g.store
        .recycle(&manual("recycle-g", coord(), 33), &id("a"), None)
        .unwrap();
    g.store
        .dep_add(&manual("dep-g2", coord(), 34), &id("a"), &id("x"))
        .unwrap();
    merge_records(&g, &f);
    let view = settle(&f, "resolve-a", "a", "claim-f", 50);
    assert_eq!(view.state, State::Working);
    assert!(view.dependencies.is_empty(), "{:?}", view.dependencies);
    assert!(
        view.writable_check.is_none(),
        "the loser's check isn't the winner's verdict"
    );
    assert!(view.finish.is_none());
    assert!(view.recycled_allocations.is_empty());
    // Growing records still stay, because evidence isn't authority.
    assert!(view
        .deliverable(&DeliverableId::parse("d1").unwrap())
        .is_some());
}

#[test]
fn competing_resolutions_keep_the_freeze_until_one_resolution_saw_both() {
    let f = Fixture::new();
    f.dispatch("a");
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
        .unwrap();
    f.store
        .add_evidence(
            &manualg("ev-f", worker(), 30, 1),
            &id("a"),
            note("e-f", "note", "f"),
        )
        .unwrap();
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .add_evidence(
            &manualg("ev-g", worker2(), 30, 1),
            &id("a"),
            note("e-g", "note", "g"),
        )
        .unwrap();
    merge_records(&g, &f);
    // Two coordinators settle the same merged store differently. The op
    // names are chosen so a hash order would pick either one; neither name
    // nor the unrelated dispatch offsetting one side gets a vote.
    let h = clone_store(&f);
    settle(&f, "resolve-f", "a", "claim-f", 50);
    f.store
        .set_state(
            &manualg("state-f", worker(), 55, 2),
            &id("a"),
            State::ReadyReview,
            "",
        )
        .unwrap();
    f.store
        .add_evidence(
            &manualg("ev-post-f", worker(), 56, 2),
            &id("a"),
            note("e-post-f", "note", "f"),
        )
        .unwrap();
    h.store
        .create(
            &manual("unrel-h", coord(), 45),
            Some(id("unrel")),
            h.facts(),
        )
        .unwrap();
    settle(&h, "resolve-g4", "a", "claim-g", 50);
    h.store
        .set_state(
            &manualg("state-g", worker2(), 55, 2),
            &id("a"),
            State::ReadyGate,
            "",
        )
        .unwrap();
    h.store
        .add_evidence(
            &manualg("ev-post-g", worker2(), 56, 2),
            &id("a"),
            note("e-post-g", "note", "g"),
        )
        .unwrap();
    merge_records(&h, &f);

    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.state, State::Queued, "neither resolution takes hold");
    let merge = view
        .merge_conflict
        .as_ref()
        .expect("the freeze stands one level up");
    assert_eq!(merge.competing_resolutions.len(), 2);
    assert!(conflict_names(&f).contains(&"competing-merge-resolutions".to_owned()));
    error_named(
        f.store.add_evidence(
            &manualg("ev-late", worker(), 60, 2),
            &id("a"),
            note("e-late", "note", "x"),
        ),
        "merge-claim-conflict",
    );

    // A resolution that saw both ends it. Work written under either
    // contested resolution stays quarantined beside the loser's, while
    // every side's evidence stays evidence.
    let view = settle(&f, "resolve-final", "a", "claim-g", 70);
    assert_eq!(holder_lane(&view).as_deref(), Some("w2"));
    assert_eq!(
        view.state,
        State::Working,
        "no contested state move merged in"
    );
    assert_eq!(view.claim_generation(), ClaimGeneration(3));
    let mut evidence: Vec<&str> = view
        .evidence
        .iter()
        .map(|e| e.evidence_id.as_str())
        .collect();
    evidence.sort();
    assert_eq!(evidence, ["e-f", "e-g", "e-post-f", "e-post-g"]);
    assert!(view.merge_conflict.is_none());
}

#[test]
fn a_journal_without_predecessors_freezes_by_generation_and_quarantines_what_it_cant_attribute() {
    // Strip the causal field the way an older binary's journal reads, then
    // reseal: the generation still names the contention, the winner's
    // holder verbs still carry their holder, and the coordinator verb
    // nobody can attribute quarantines instead of guessing a lineage.
    let f = Fixture::new();
    f.dispatch("a");
    let g = clone_store(&f);
    g.store
        .create(
            &manual("unrel-g", coord(), 15),
            Some(id("unrel")),
            g.facts(),
        )
        .unwrap();
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
        .unwrap();
    f.store
        .add_deliverable(
            &manualg("deliv-f", worker(), 30, 1),
            &id("a"),
            deliverable_record("d1"),
        )
        .unwrap();
    assert!(
        f.store
            .report_finished(
                &manualg("finish-f", worker(), 40, 1),
                &id("a"),
                finish_request("d1")
            )
            .unwrap()
            .accepted
    );
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .abandon(&manual("abandon-g", coord(), 30), &id("a"), "giving up")
        .unwrap();
    merge_records(&g, &f);
    fn strip(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            if entry.path().is_dir() {
                strip(&entry.path());
            } else if entry.path().extension().is_some_and(|e| e == "json") {
                let mut raw: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(entry.path()).unwrap()).unwrap();
                if raw
                    .as_object_mut()
                    .is_some_and(|m| m.remove("causal_predecessors").is_some())
                {
                    raw["hash"] = serde_json::json!(canonical_hash(&raw));
                    fs::write(entry.path(), serde_json::to_string_pretty(&raw).unwrap()).unwrap();
                }
            }
        }
    }
    strip(&f.store.root().join("records"));
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.state, State::Queued);
    assert!(view.merge_conflict.is_some());
    let view = settle(&f, "resolve-a", "a", "claim-f", 50);
    assert_eq!(view.state, State::Finished);
    assert!(conflict_names(&f).contains(&"merge-quarantined-event".to_owned()));
}

#[test]
fn real_git_conflict_markers_fence_mutations_until_a_person_resolves_them() {
    // Op ids are human-chosen, so two machines both using `op-claim-a`
    // write one filename with different contents and git conflicts over
    // it for real. Reads stay available; nothing claims beside the
    // markers, and no sequence gets reused around them.
    let f = Fixture::new();
    f.dispatch("a");
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=mb test",
                "-c",
                "user.email=mb@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(f.work_root())
            .output()
            .unwrap()
    };
    let ok = |args: &[&str]| {
        let out = git(args);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    ok(&["init", "-b", "main", "-q"]);
    ok(&["add", ".minibeads"]);
    ok(&["commit", "-q", "-m", "base"]);
    ok(&["checkout", "-q", "-b", "side"]);
    f.store
        .claim(&manual("op-claim-a", worker(), 20), &id("a"), 3_600)
        .unwrap();
    ok(&["add", ".minibeads"]);
    ok(&["commit", "-q", "-m", "side claim"]);
    ok(&["checkout", "-q", "main"]);
    f.store
        .claim(&manual("op-claim-a", worker2(), 20), &id("a"), 3_600)
        .unwrap();
    ok(&["add", ".minibeads"]);
    ok(&["commit", "-q", "-m", "main claim"]);
    let merged = git(&["merge", "--no-edit", "side"]);
    assert!(!merged.status.success(), "the merge must conflict for real");
    let conflicted: Vec<PathBuf> = fs::read_dir(f.store.root().join("records/a/events"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| fs::read_to_string(p).is_ok_and(|t| t.contains("<<<<<<<")))
        .collect();
    assert_eq!(conflicted.len(), 1, "{conflicted:?}");

    assert_eq!(f.store.show(&id("a")).unwrap().state, State::Queued);
    assert!(conflict_names(&f).contains(&"unreadable-event".to_owned()));
    assert!(f.store.doctor(at(60)).unwrap().needs_attention());
    let error = error_named(
        f.store
            .claim(&manual("claim-third", actor("w3", "d3"), 40), &id("a"), 60),
        "unreadable-event",
    );
    assert!(error.contains("no sequence gets reused"), "{error}");
    error_named(
        f.store
            .create(&manual("dispatch-b", coord(), 41), Some(id("b")), f.facts()),
        "unreadable-event",
    );
    // Queued intent stays queued with the reason named.
    f.store
        .outbox_queue(intent(
            "op-queued",
            "a",
            worker(),
            42,
            Some(1),
            OfflineAction::Evidence(note("e1", "note", "x")),
        ))
        .unwrap();
    let report = f.store.outbox_flush().unwrap();
    assert!(
        report.admitted.is_empty() && report.kept.iter().any(|k| k.contains("can't read")),
        "{report:?}"
    );
    assert_eq!(f.store.outbox_list().unwrap().len(), 1);

    // Resolving the file by hand is the route out, and the next sequence
    // counts the resolved claim rather than reusing its number.
    ok(&["checkout", "--ours", ".minibeads"]);
    let before = f
        .store
        .events(None)
        .unwrap()
        .iter()
        .filter_map(|e| e.sequence)
        .max()
        .unwrap();
    f.store
        .create(&manual("dispatch-b", coord(), 43), Some(id("b")), f.facts())
        .unwrap();
    let after = f.store.events(Some(&id("b"))).unwrap()[0].sequence.unwrap();
    assert!(after > before);
}

#[test]
fn unknown_kinds_and_variants_from_a_newer_binary_fence_mutations_too() {
    // The future-binary route to the same root: an event this mb can't
    // represent may be a claim or a resolution, so it gets the schema-2
    // treatment whatever level the unknown thing sits at.
    for (kind, edit) in [("evidence-added", 0), ("evidence-added", 1), ("created", 2)] {
        let f = Fixture::new();
        f.working("a");
        f.evidence("a", "e1", "honest");
        edit_event_json(&f, "a", kind, true, |raw| match edit {
            0 => raw["event"]["kind"] = serde_json::json!("parked"),
            1 => raw["event"]["future_tag"] = future(1),
            _ => raw["event"]["payload"]["facts"]["retention"] = serde_json::json!("forever"),
        });
        assert!(
            f.store.doctor(at(60)).unwrap().needs_attention(),
            "edit {edit}"
        );
        let error = f
            .store
            .create(&manual("dispatch-b", coord(), 50), Some(id("b")), f.facts())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("unreadable-event") || error.contains("unknown-field"),
            "edit {edit}: {error}"
        );
    }
    // Config markers name the route out instead of a bare serde error.
    let f = Fixture::new();
    fs::write(
        f.store.root().join("config.json"),
        "<<<<<<< HEAD\n{}\n=======\n{}\n>>>>>>> side\n",
    )
    .unwrap();
    let error = f.store.list().unwrap_err().to_string();
    assert!(error.contains("resolve the config by hand"), "{error}");
}

#[test]
fn a_merge_of_disjoint_assignments_still_names_lane_and_dependency_trouble() {
    // One lane claiming a here and b there folds cleanly per assignment,
    // which is exactly why doctor has to look across them.
    let f = Fixture::new();
    f.dispatch("a");
    f.dispatch("b");
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-a", worker(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .claim(&manual("claim-b", worker(), 20), &id("b"), 3_600)
        .unwrap();
    merge_records(&g, &f);
    let doctor = f.store.doctor(at(60)).unwrap();
    assert!(doctor.needs_attention());
    assert!(
        doctor
            .conflicts
            .iter()
            .any(|c| c.name == "lane-double-occupancy" && c.detail.contains("a, b")),
        "{:?}",
        doctor.conflicts
    );

    // A dependency added on the other machine under a live claim is named
    // the same way, rather than leaving a healthy doctor over it.
    let f = Fixture::new();
    f.dispatch("a");
    f.dispatch("x");
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-a", worker(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .dep_add(&manual("dep-g", coord(), 20), &id("a"), &id("x"))
        .unwrap();
    merge_records(&g, &f);
    let doctor = f.store.doctor(at(60)).unwrap();
    assert!(doctor.needs_attention());
    assert!(
        doctor
            .conflicts
            .iter()
            .any(|c| c.name == "claimed-with-unclosed-dependency"),
        "{:?}",
        doctor.conflicts
    );

    // A contender for a frozen assignment doesn't get to claim other work
    // in the meantime, since the resolution may hand it the frozen one.
    let f = Fixture::new();
    f.dispatch("a");
    f.dispatch("b");
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
        .unwrap();
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
        .unwrap();
    merge_records(&g, &f);
    error_named(
        f.store
            .claim(&manual("claim-b", worker(), 30), &id("b"), 60),
        "claim-refused",
    );
    // And the freeze runs in reverse: no edge or child attaches over the
    // quarantined history.
    error_named(
        f.store
            .dep_add(&manual("dep-b", coord(), 31), &id("b"), &id("a")),
        "merge-claim-conflict",
    );
    let mut child = f.facts();
    child.parent = Some(id("a"));
    error_named(
        f.store
            .create(&manual("dispatch-c", coord(), 32), Some(id("c")), child),
        "merge-claim-conflict",
    );
}

#[test]
fn a_scratch_root_cant_name_the_journal_the_claims_or_human_issues() {
    for root in [
        "assignments/records",
        "assignments/claims",
        "assignments/outbox",
        "assignments",
        "issues",
        "comments",
        ".",
        "..",
        "assignments/scratch/../records",
    ] {
        let f = Fixture::bare();
        error_named(
            f.store
                .init(init_request("p1", 0, Some(PathBuf::from(root)), Vec::new())),
            "scratch-root-store",
        );
    }
    // A symlink spelling resolves to where it lands, not where it sits.
    #[cfg(unix)]
    {
        let f = Fixture::bare();
        f.store
            .init(init_request("p1", 0, None, Vec::new()))
            .unwrap();
        std::os::unix::fs::symlink(f.store.root().join("records"), f.work_root().join("link"))
            .unwrap();
        error_named(
            f.store.init(init_request(
                "p1",
                1,
                Some(f.work_root().join("link")),
                Vec::new(),
            )),
            "scratch-root-store",
        );
    }
    // The portable root stays legal, because it overlaps none of it.
    let f = Fixture::bare();
    f.store
        .init(init_request(
            "p1",
            0,
            Some(PathBuf::from("assignments/scratch")),
            vec![lane_exemption(
                "test-registry",
                "coord",
                ExemptionKind::Coordinator,
            )],
        ))
        .unwrap();
    f.dispatch_allocated("a", &["scratch-a"]);

    // A hand-edited config bypasses init, so prepare and the plan judge
    // the root again: no allocation is created in the journal, and an
    // existing one plans as a keep however its marker reads.
    let f = Fixture::new();
    f.dispatch_allocated("a", &["scratch-a"]);
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    let config_path = f.store.root().join("config.json");
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    raw["scratch_root"] = serde_json::json!("assignments/records");
    fs::write(&config_path, serde_json::to_string_pretty(&raw).unwrap()).unwrap();
    let mut facts = f.facts();
    facts.allocations = vec![AllocationId::parse("victim").unwrap()];
    error_named(
        f.store.create(&f.m(coord(), 30), Some(id("b")), facts),
        "scratch-root-store",
    );
    assert!(!f.store.root().join("records/victim").exists());
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(!plan.safe);
    assert_eq!(plan.entries[0].action, "keep");
    assert!(
        plan.entries[0]
            .reasons
            .iter()
            .any(|r| r.contains("overlaps")),
        "{:?}",
        plan.entries[0].reasons
    );
    let report = f.store.recycle(&f.m(coord(), 60), &id("a"), None).unwrap();
    assert!(report.removed.is_empty());
    assert!(f.store.show(&id("a")).is_ok(), "the record is still there");
}

#[test]
fn long_decimals_in_unknown_fields_survive_their_own_hash() {
    // Without float_roundtrip these sealed, wrote, and then failed their
    // own check as altered-event-hash, with the next assignment reusing
    // the sequence.
    let f = Fixture::new();
    let facts: serde_json::Value = serde_json::from_str(
        r#"{"role":"worker","future":{"x":123456789.123456789,"y":0.1234567890123456789,"z":[987654321.987654321,1.7976931348623157e10],"big":9007199254740993}}"#,
    )
    .unwrap();
    let view = f
        .store
        .create_from_json(&f.m(coord(), 10), Some(id("a")), facts)
        .unwrap();
    assert_eq!(
        view.facts.extra["future"]["x"].to_string(),
        "123456789.12345679"
    );
    assert_eq!(
        f.store.show(&id("a")).unwrap().facts.extra["future"]["big"],
        serde_json::json!(9007199254740993u64)
    );
    assert!(!conflict_names(&f).contains(&"altered-event-hash".to_owned()));
    f.dispatch("b");
    let sequences: Vec<u64> = f
        .store
        .events(None)
        .unwrap()
        .iter()
        .filter_map(|e| e.sequence.map(|s| s.get()))
        .collect();
    assert_eq!(sequences, vec![1, 2], "no sequence gets reused");

    // A correctly resealed event from another writer reads the same way,
    // wherever the decimal sits.
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.evidence("a", "e1", "honest");
    edit_event_json(&f, "a", "evidence-added", true, |raw| {
        raw["event"]["payload"]["evidence"]["hint"] =
            serde_json::from_str("123456789.123456789").unwrap();
    });
    assert_eq!(f.store.show(&id("a")).unwrap().evidence.len(), 1);
    assert!(!conflict_names(&f).contains(&"altered-event-hash".to_owned()));

    // Plurals and _id forms of the forbidden concepts don't sail through.
    for key in [
        "topic_keys",
        "successor_id",
        "successor_assignment_id",
        "cache_donation",
        "warm_pool",
        "donated",
        "reuse_request",
    ] {
        let facts = serde_json::json!({"role": "worker", "future": {key: 1}});
        let error = f
            .store
            .create_from_json(&f.m(coord(), 30), Some(id("nope")), facts)
            .unwrap_err()
            .to_string();
        assert!(error.contains("forbidden key"), "{key}: {error}");
    }
}

#[test]
fn a_writable_prefix_spelled_build_output_cant_hide_its_own_failures() {
    // The guards split violations by a string prefix, so a source prefix
    // called `build-output/` produced failures the source guard filtered
    // out and the build guard never owned. Typed halves end that.
    let f = Fixture::new();
    f.dispatch_with("a", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: vec!["build-output".into()],
            byte_bound: None,
            lease_until: None,
            extra: Default::default(),
        });
        facts.build_output = Some(BuildOutput {
            directories: vec![BuildDirectory::new("target")],
            byte_bound: 64 * 1024 * 1024,
            extra: Default::default(),
        });
    });
    f.claim_worker("a");
    let check = f.check(worker(), "a", 25, &["build-output/ghost.txt"]);
    assert!(!check.passed);
    assert!(check
        .source_violations
        .as_ref()
        .is_some_and(|v| !v.is_empty()));
    assert_eq!(check.build_violations.as_deref(), Some(&[][..]));
    let refused = f.finish_build("a");
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("writable-set:")),
        "{:?}",
        refused.refusals
    );

    #[cfg(unix)]
    {
        f.write_work("secret.txt", "secret");
        fs::create_dir_all(f.work_root().join("build-output")).unwrap();
        std::os::unix::fs::symlink(
            f.work_root().join("secret.txt"),
            f.work_root().join("build-output/link.txt"),
        )
        .unwrap();
        assert!(
            !f.check(worker(), "a", 26, &["build-output/link.txt"])
                .passed
        );
        let refused = f.finish("a", "d1");
        assert!(!refused.accepted, "{}", refused.projection);
    }
    f.write_work("build-output/real.txt", "real");
    assert!(
        f.check(worker(), "a", 27, &["build-output/real.txt"])
            .passed
    );
    assert!(f.finish("a", "d1").accepted);
}

#[test]
fn checking_before_building_doesnt_satisfy_the_bound() {
    // The finish door rewalks, so the order a lane runs its commands in
    // can't decide whether the bound holds.
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 100_000);
    f.claim_worker("a");
    assert!(f.check(worker(), "a", 25, &[]).passed);
    f.write_bytes("target/big.bin", 1_000_000);
    let refused = f.finish_build("a");
    assert!(!refused.accepted, "{}", refused.projection);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.contains("build-output-over-bound") && r.contains("rewalked")),
        "{:?}",
        refused.refusals
    );
    fs::remove_file(f.work_root().join("target/big.bin")).unwrap();
    assert!(f.finish("a", "d1").accepted);

    // A tree that was missing at the check and reappears over the bound
    // fails the same way, rather than keeping its recorded zero.
    let g = Fixture::new();
    g.dispatch_build("a", &["target"], 100_000);
    g.claim_worker("a");
    fs::remove_dir_all(g.work_root().join("target")).unwrap();
    assert!(g.check(worker(), "a", 25, &[]).passed);
    g.write_bytes("target/big.bin", 1_000_000);
    assert!(!g.finish_build("a").accepted);
}

#[test]
fn a_tree_that_grows_during_the_walk_fails_the_check() {
    // The seam between the two passes grows the tree at exactly the
    // moment one pass would miss it: a file added after the listing, and
    // a file grown after its stat.
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    f.write_bytes("target/settled.bin", 10_000);
    let root = f.work_root().canonicalize().unwrap();
    for grow in [0, 1] {
        let mut seen = std::collections::BTreeSet::new();
        let work = f.work_root();
        let mut budget = WalkBudget::new(WalkLimits::SECTION, SectionKind::Recycle);
        let walk = super::build::walk_build_directory_between(
            &root,
            "target",
            &mut seen,
            &mut budget,
            &mut || {
                if grow == 0 {
                    fs::write(work.join("target/added.bin"), vec![7u8; 50_000]).unwrap();
                } else {
                    fs::write(work.join("target/settled.bin"), vec![7u8; 90_000]).unwrap();
                }
            },
        );
        assert!(
            walk.problems
                .iter()
                .any(|p| p.contains("changed while it was being measured")),
            "grow {grow}: {:?}",
            walk.problems
        );
        assert!(walk.digest.is_none());
    }
    // The settled tree measures cleanly, and a hand-written absolute
    // declaration never measures outside the worktree.
    let mut seen = std::collections::BTreeSet::new();
    let mut budget = WalkBudget::new(WalkLimits::SECTION, SectionKind::Recycle);
    assert!(
        super::build::walk_build_directory(&root, "target", &mut seen, &mut budget)
            .problems
            .is_empty()
    );
    let mut seen = std::collections::BTreeSet::new();
    let outside = super::build::walk_build_directory(&root, "/etc", &mut seen, &mut budget);
    assert!(!outside.problems.is_empty());
    assert_eq!(outside.measurement.allocated_bytes, 0);
}

#[test]
fn a_tree_that_outgrows_its_second_listing_is_blamed_on_itself_not_on_earlier_trees() {
    // One declared tree alone in a 20-entry section: four entries on the first
    // pass, thirty more between the passes, so the second pass runs out with
    // sixteen left for the four the first one found. No tree came before it,
    // and the words say the tree changed, which the walk already says for a
    // tree two finished passes disagree on.
    let limits = WalkLimits {
        entries: 20,
        content_bytes: 1 << 20,
    };
    for kind in [SectionKind::Recycle, SectionKind::Measure] {
        let f = Fixture::new();
        f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
        for n in 0..4 {
            f.write_bytes(&format!("target/f-{n}.bin"), 100);
        }
        let root = f.work_root().canonicalize().unwrap();
        let work = f.work_root();
        let mut seen = std::collections::BTreeSet::new();
        let mut budget = WalkBudget::new(limits, kind);
        let walk = super::build::walk_build_directory_between(
            &root,
            "target",
            &mut seen,
            &mut budget,
            &mut || {
                for n in 0..30 {
                    fs::write(work.join(format!("target/added-{n}.bin")), "x").unwrap();
                }
            },
        );
        let problems = walk.problems.join("; ");
        assert!(
            problems.contains("it changed while it was being")
                && !problems.contains("the trees before it left")
                && !problems.contains("the trees before it had spent"),
            "{kind:?}: {problems}"
        );
        assert!(walk.digest.is_none());
        // And the refused tree is recorded as unmeasured, not as zero bytes.
        assert!(
            walk.measurement
                .notes
                .iter()
                .any(|n| n.starts_with("not measured:")),
            "{kind:?}: {:?}",
            walk.measurement
        );
    }
    // The control: the same four entries behind a tree that spent fourteen
    // of the twenty are a tree whose room ran out, and the words still say so.
    let f = Fixture::new();
    f.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    for n in 0..4 {
        f.write_bytes(&format!("target/f-{n}.bin"), 100);
    }
    let root = f.work_root().canonicalize().unwrap();
    let mut budget = WalkBudget::new(limits, SectionKind::Recycle);
    budget.begin_tree();
    budget.visit(14).unwrap();
    let walk = super::build::walk_build_directory(
        &root,
        "target",
        &mut std::collections::BTreeSet::new(),
        &mut budget,
    );
    let problems = walk.problems.join("; ");
    assert!(
        problems.contains("takes more entries than the trees before it left")
            && !problems.contains("it changed while it was being"),
        "{problems}"
    );
}

#[test]
fn a_planted_marker_doesnt_turn_a_shared_cache_deletable() {
    // The marker's binding hashes values that sit in the committed
    // config, so presence alone was never ownership. The journal records
    // what dispatch actually prepared, and recycling wants both.
    let f = Fixture::new();
    f.write_bytes("shared/debug/mb", 50_000);
    f.dispatch_build("a", &["shared"], 64 * 1024 * 1024);
    assert!(f
        .store
        .show(&id("a"))
        .unwrap()
        .prepared_build_directories
        .is_empty());
    f.claim_worker("a");
    assert!(f.check(worker(), "a", 25, &[]).passed);
    let marker = super::build::build_marker_value(&f.store.config().unwrap(), &id("a"), "shared");
    fs::write(
        f.work_root()
            .join("shared/.mb-assignment-build-output.json"),
        serde_json::to_string_pretty(&marker).unwrap(),
    )
    .unwrap();
    assert!(f.finish_build("a").accepted);
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(plan.build_output[0].action, "keep");
    assert!(
        plan.build_output[0]
            .reasons
            .iter()
            .any(|r| r.contains("wasn't recorded as prepared")),
        "{:?}",
        plan.build_output[0].reasons
    );
    let report = f.store.recycle(&f.m(coord(), 60), &id("a"), None).unwrap();
    assert!(report.build_output_removed.is_empty());
    assert!(f.work_root().join("shared/debug/mb").is_file());

    // Reopening doesn't launder the planted marker either.
    let view = f
        .store
        .reopen(&f.m(coord(), 61), &id("a"), "again")
        .unwrap();
    assert!(view.prepared_build_directories.is_empty());

    // A tree dispatch did prepare carries the record and still recycles,
    // and .git is never a build tree in the first place.
    let g = Fixture::new();
    g.dispatch_build("a", &["target"], 64 * 1024 * 1024);
    assert_eq!(
        g.store.show(&id("a")).unwrap().prepared_build_directories,
        ["target"]
    );
    let mut facts = g.facts();
    facts.build_output = Some(BuildOutput {
        directories: vec![BuildDirectory::new(".git/objects")],
        byte_bound: 1_000_000,
        extra: Default::default(),
    });
    error_named(
        g.store.create(&g.m(coord(), 30), Some(id("b")), facts),
        "build-output-store",
    );
}

#[test]
fn a_plan_covers_a_sparse_file_and_symlink_loops_without_chasing_either() {
    // The real allocation that hung recycle-plan for over six minutes: a
    // 1 TiB sparse file the digest read as zeros, beside symlink loops
    // and a FIFO it never reached. Completing this test is the evidence;
    // it carries no wall-clock budget.
    let f = Fixture::new();
    f.dispatch_allocated("a", &["scratch-a"]);
    let dir = f.scratch.join("scratch-a");
    let sparse = fs::File::create(dir.join("sparse")).unwrap();
    sparse.set_len(1 << 40).unwrap();
    drop(sparse);
    fs::write(dir.join("honest.txt"), "work").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("loop2", dir.join("loop")).unwrap();
        std::os::unix::fs::symlink("loop", dir.join("loop2")).unwrap();
        std::os::unix::fs::symlink(".", dir.join("self")).unwrap();
        std::os::unix::fs::symlink("nope", dir.join("broken")).unwrap();
    }
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(plan.safe, "{plan:?}");
    assert!(plan.entries[0].digest.is_some());

    // Data written far into the hole moves the digest, because the plan
    // hashes allocated extents with their offsets rather than the size.
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("sparse"))
            .unwrap();
        file.seek(SeekFrom::Start((1 << 39) + 4096)).unwrap();
        file.write_all(b"far away").unwrap();
    }
    let moved = f.store.recycle_plan(&id("a")).unwrap();
    assert_ne!(moved.plan_hash, plan.plan_hash);
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&moved.plan_hash))
        .unwrap();
    assert_eq!(report.removed.len(), 1);
    assert!(!dir.exists());

    // A FIFO beside the sparse file keeps the tree promptly, because the
    // walk classifies every entry before it reads any of them.
    #[cfg(unix)]
    {
        let g = Fixture::new();
        g.dispatch_allocated("a", &["scratch-a"]);
        let dir = g.scratch.join("scratch-a");
        fs::File::create(dir.join("a-sparse"))
            .unwrap()
            .set_len(1 << 40)
            .unwrap();
        let fifo =
            std::ffi::CString::new(dir.join("z-pipe").to_string_lossy().into_owned()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        g.store.claim(&g.m(worker(), 20), &id("a"), 3_600).unwrap();
        g.completed("a", "d1");
        let plan = g.store.recycle_plan(&id("a")).unwrap();
        assert_eq!(plan.entries[0].action, "keep");
        assert!(
            plan.entries[0].reasons.iter().any(|r| r.contains("z-pipe")),
            "{:?}",
            plan.entries[0].reasons
        );
    }
}

#[test]
fn later_groups_only_contend_over_what_survived_the_first_resolution() {
    // Both lineages take over to generation 2. Settling generation 1
    // quarantines one takeover with its lineage, so the other doesn't
    // freeze the assignment a second time over a claim that didn't stand.
    let f = Fixture::new();
    f.dispatch("a");
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 60)
        .unwrap();
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 60)
        .unwrap();
    f.store
        .takeover(
            &manual("take-f", actor("w3", "d3"), 1_000),
            &id("a"),
            ClaimGeneration(1),
            3_600,
        )
        .unwrap();
    g.store
        .takeover(
            &manual("take-g", actor("w4", "d4"), 1_000),
            &id("a"),
            ClaimGeneration(1),
            3_600,
        )
        .unwrap();
    f.store
        .add_evidence(
            &manualg("ev-f2", actor("w3", "d3"), 1_010, 2),
            &id("a"),
            note("e-f2", "note", "f"),
        )
        .unwrap();
    g.store
        .add_evidence(
            &manualg("ev-g2", actor("w4", "d4"), 1_010, 2),
            &id("a"),
            note("e-g2", "note", "g"),
        )
        .unwrap();
    merge_records(&g, &f);
    let view = settle(&f, "resolve-a", "a", "claim-f", 1_100);
    assert_eq!(holder_lane(&view).as_deref(), Some("w3"));
    assert_eq!(view.claim_generation(), ClaimGeneration(3));
    let mut evidence: Vec<&str> = view
        .evidence
        .iter()
        .map(|e| e.evidence_id.as_str())
        .collect();
    evidence.sort();
    assert_eq!(
        evidence,
        ["e-f2", "e-g2"],
        "the loser's later evidence stays too"
    );

    // Two coordinators agreeing on one winner isn't a coin flip, and a
    // fresh conflict after a clean resolution freezes again.
    let f = Fixture::new();
    f.dispatch("a");
    let g = clone_store(&f);
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("a"), 60)
        .unwrap();
    g.store
        .claim(&manual("claim-g", worker2(), 20), &id("a"), 60)
        .unwrap();
    merge_records(&g, &f);
    let h = clone_store(&f);
    settle(&f, "resolve-f", "a", "claim-f", 50);
    settle(&h, "resolve-h", "a", "claim-f", 50);
    merge_records(&h, &f);
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(holder_lane(&view).as_deref(), Some("w1"));
    assert!(view.merge_conflict.is_none());
    assert!(conflict_names(&f).contains(&"duplicate-merge-resolution".to_owned()));
    // The next mutation repairs the claim projection the merge left
    // naming the other resolution, and then the settled merge is history.
    f.store
        .create(&manual("dispatch-z", coord(), 55), Some(id("z")), f.facts())
        .unwrap();
    assert!(
        !f.store.doctor(at(60)).unwrap().needs_attention(),
        "{:?}",
        f.store.doctor(at(60)).unwrap().conflicts
    );

    let g = clone_store(&f);
    f.store
        .takeover(
            &manual("take-f", worker2(), 10_000),
            &id("a"),
            ClaimGeneration(2),
            3_600,
        )
        .unwrap();
    g.store
        .create(
            &manual("unrel-g", coord(), 60),
            Some(id("unrel")),
            g.facts(),
        )
        .unwrap();
    g.store
        .takeover(
            &manual("take-g", actor("w3", "d3"), 10_000),
            &id("a"),
            ClaimGeneration(2),
            3_600,
        )
        .unwrap();
    merge_records(&g, &f);
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(
        holder_lane(&view).as_deref(),
        Some("w1"),
        "the second freeze holds the settled holder"
    );
    assert_eq!(
        view.merge_conflict.as_ref().unwrap().claim_generation,
        ClaimGeneration(3)
    );
    assert_eq!(
        holder_lane(&settle(&f, "resolve-again", "a", "take-g", 10_100)).as_deref(),
        Some("w3")
    );
}

// Capacity, attention, and handoff observations, with the D50 thresholds.
// Every clock is injected, and sparse evidence has to say so.

const OBS_DAY: i64 = 24 * 60 * 60;

fn capacity_request(idle: u64, holds: Vec<AssignmentId>) -> CapacityRequest {
    CapacityRequest {
        idle_partition: PartitionId::parse("other").unwrap(),
        idle_lanes: IdleLaneCount(idle),
        total_lanes: Some(LaneCount(8)),
        source: ObservationSource::parse("roster-command").unwrap(),
        human_holds: holds,
        note: String::new(),
        supersedes: None,
    }
}

fn coverage(f: &Fixture, op: &str, counter: CoverageCounter, until: i64) {
    f.store
        .observe_coverage(
            &manual(op, coord(), until),
            CoverageRequest {
                counter,
                covers_from: at(until - 14 * OBS_DAY),
                covers_until: at(until),
                source: ObservationSource::parse("reconciler").unwrap(),
                note: String::new(),
                supersedes: None,
            },
        )
        .unwrap();
}

#[test]
fn a_capacity_sample_derives_its_ready_side_and_a_retry_gets_it_back() {
    let f = Fixture::new();
    f.dispatch("a");
    f.dispatch_with("c", |facts| facts.dependencies = vec![id("a")]);
    f.dispatch("d");
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    f.store
        .close(&manual("close-a", coord(), 5_000), &id("a"), "accepted")
        .unwrap();
    let request = capacity_request(3, vec![id("d")]);
    let record = f
        .store
        .observe_capacity(&manual("sample-1", coord(), 20_000), request.clone())
        .unwrap();
    assert_eq!(record.observer, ObserverKind::DeclaredCoordinator);
    let Observation::Capacity(sample) = &record.observation else {
        panic!("a capacity sample")
    };
    assert_eq!(sample.store_partition.as_str(), "p1");
    assert_eq!(sample.idle_partition.as_str(), "other");
    let ready: Vec<_> = sample
        .ready
        .iter()
        .map(|r| (r.assignment_id.as_str(), r.ready_seconds, r.human_hold))
        .collect();
    // c became ready when its blocker closed, not when it was dispatched.
    assert_eq!(ready, vec![("c", 15_000, false), ("d", 19_990, true)]);

    // The work moves, and the retry still gets the sample that was taken.
    f.store
        .claim(&manual("claim-c", worker(), 21_000), &id("c"), 3_600)
        .unwrap();
    let retry = f
        .store
        .observe_capacity(&manual("sample-1", coord(), 22_000), request)
        .unwrap();
    assert_eq!(retry, record);
    assert_eq!(f.store.observations().unwrap().len(), 1);
    // A different payload, and a journal operation, are both spent under it.
    assert!(f
        .store
        .observe_capacity(
            &manual("sample-1", coord(), 22_000),
            capacity_request(2, vec![])
        )
        .is_err());
    assert!(f
        .store
        .create(
            &manual("sample-1", coord(), 22_000),
            Some(id("z")),
            f.facts()
        )
        .is_err());

    // Holds name ready work, and a roster can't hold more idle than total.
    assert!(f
        .store
        .observe_capacity(
            &manual("sample-2", coord(), 23_000),
            capacity_request(3, vec![id("a")])
        )
        .is_err());
    let mut impossible = capacity_request(9, vec![]);
    impossible.total_lanes = Some(LaneCount(8));
    assert!(f
        .store
        .observe_capacity(&manual("sample-3", coord(), 23_000), impossible)
        .is_err());
}

#[test]
fn observation_doors_refuse_what_counters_couldnt_weigh() {
    let f = Fixture::new();
    let attention = |minutes: u64, reason: &str, occurred: i64| AttentionRequest {
        occurred_at: at(occurred),
        partition: None,
        minutes: Minutes(minutes),
        reason: reason.into(),
        source: ObservationSource::parse("self-report:coord").unwrap(),
        assignment_id: None,
        supersedes: None,
    };
    assert!(f
        .store
        .observe_attention(&manual("t1", coord(), 100), attention(0, "x", 90))
        .is_err());
    assert!(f
        .store
        .observe_attention(&manual("t2", coord(), 100), attention(5, " ", 90))
        .is_err());
    assert!(f
        .store
        .observe_attention(&manual("t3", coord(), 100), attention(5, "x", 200))
        .is_err());
    let entry = f
        .store
        .observe_attention(
            &manual("t4", worker(), 100),
            attention(5, "re-dispatched", 90),
        )
        .unwrap();
    assert_eq!(
        entry.observer,
        ObserverKind::OtherLane,
        "provenance travels"
    );
    assert!(f
        .store
        .observe_handoff(
            &manual("h1", coord(), 100),
            HandoffRequest {
                occurred_at: at(90),
                from_partition: PartitionId::parse("p1").unwrap(),
                to_partition: PartitionId::parse("p1").unwrap(),
                assignment_id: id("a"),
                crossing_minutes: Minutes(10),
                source: ObservationSource::parse("self-report:coord").unwrap(),
                note: String::new(),
                supersedes: None,
            },
        )
        .is_err());
    assert!(
        f.store
            .observe_coverage(
                &manual("v1", coord(), 100),
                CoverageRequest {
                    counter: CoverageCounter::CoordinatorAttention,
                    covers_from: at(0),
                    covers_until: at(200),
                    source: ObservationSource::parse("reconciler").unwrap(),
                    note: String::new(),
                    supersedes: None,
                },
            )
            .is_err(),
        "coverage can't vouch for the future"
    );
    // An undeclared lane may report what it saw, but it can't vouch for
    // an absence.
    assert!(f
        .store
        .observe_coverage(
            &manual("v2", worker(), 100),
            CoverageRequest {
                counter: CoverageCounter::CoordinatorAttention,
                covers_from: at(0),
                covers_until: at(100),
                source: ObservationSource::parse("self-report:w1").unwrap(),
                note: String::new(),
                supersedes: None,
            },
        )
        .is_err());
}

#[test]
fn a_correction_supersedes_the_mistake_counters_would_have_read() {
    let f = Fixture::new();
    f.dispatch("a");
    // A sample from a stale roster: three idle lanes that weren't there.
    let stale = f
        .store
        .observe_capacity(&manual("s1", coord(), 20_000), capacity_request(3, vec![]))
        .unwrap();
    let mut correction = capacity_request(0, vec![]);
    correction.supersedes = Some(stale.observation_id.clone());
    f.store
        .observe_capacity(&manual("s2", coord(), 21_000), correction)
        .unwrap();
    assert_eq!(
        f.store.observations().unwrap().len(),
        2,
        "the log keeps both"
    );
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.observations, 1);
    assert_eq!(counters.d50.superseded_observations, 1);
    assert_eq!(counters.d50.capacity.samples, 1);
    assert_eq!(counters.d50.capacity.qualifying_days_by_week, vec![0, 0]);
    // A correction names a readable record of its own kind.
    let mut wrong = capacity_request(0, vec![]);
    wrong.supersedes = Some(ObservationId::parse("obs-missing").unwrap());
    assert!(f
        .store
        .observe_capacity(&manual("s3", coord(), 22_000), wrong)
        .is_err());
}

#[test]
fn an_empty_log_is_insufficient_data_never_a_healthy_zero() {
    let f = Fixture::new();
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.thresholds().len(), 5);
    for threshold in counters.d50.thresholds() {
        assert_eq!(
            threshold.status,
            ThresholdStatus::InsufficientData,
            "{}: {}",
            threshold.counter,
            threshold.detail
        );
    }
    assert_eq!(counters.unavailable.len(), 5);
    // Coverage is what turns a quiet attention log into evidence.
    coverage(
        &f,
        "cover-attention",
        CoverageCounter::CoordinatorAttention,
        14 * OBS_DAY,
    );
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(
        counters.d50.attention.threshold.status,
        ThresholdStatus::NotCrossed
    );
    assert_eq!(counters.d50.attention.interventions, 0);
    assert_eq!(
        counters.d50.capacity.threshold.status,
        ThresholdStatus::InsufficientData
    );
}

#[test]
fn ready_beside_idle_crosses_on_receipts_and_holds_stay_excluded() {
    let sample_days = |f: &Fixture, holds: Vec<AssignmentId>, idle: u64, days: &[i64]| {
        for (index, day) in days.iter().enumerate() {
            f.store
                .observe_capacity(
                    &manual(&format!("sample-{index}"), coord(), day * OBS_DAY + 20_000),
                    capacity_request(idle, holds.clone()),
                )
                .unwrap();
        }
    };
    let f = Fixture::new();
    f.dispatch("a");
    sample_days(&f, vec![], 3, &[0, 1, 2, 7, 8, 9]);
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.capacity.qualifying_days_by_week, vec![3, 3]);
    assert_eq!(counters.d50.capacity.sampled_days, 6);
    assert_eq!(
        counters.d50.capacity.threshold.status,
        ThresholdStatus::Crossed
    );
    assert!(counters
        .d50
        .capacity
        .threshold
        .detail
        .contains("6 elsewhere sample(s) over 6 of 14 days"));

    // The same samples with the work held qualify on no day, and six
    // sampled days can't call the fortnight uncrossed either.
    let f = Fixture::new();
    f.dispatch("a");
    sample_days(&f, vec![id("a")], 3, &[0, 1, 2, 7, 8, 9]);
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.capacity.qualifying_days_by_week, vec![0, 0]);
    assert_eq!(counters.d50.capacity.human_holds_excluded, 6);
    assert_eq!(
        counters.d50.capacity.threshold.status,
        ThresholdStatus::InsufficientData
    );

    // A sample on every day, none qualifying, is what uncrossed takes.
    let f = Fixture::new();
    f.dispatch("a");
    sample_days(&f, vec![], 1, &(0..14).collect::<Vec<_>>());
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.capacity.sampled_days, 14);
    assert_eq!(
        counters.d50.capacity.threshold.status,
        ThresholdStatus::NotCrossed
    );
}

fn handoff(f: &Fixture, op: &str, assignment: &str, minutes: u64, occurred: i64) {
    f.store
        .observe_handoff(
            &manual(op, coord(), occurred),
            HandoffRequest {
                occurred_at: at(occurred),
                from_partition: PartitionId::parse("p1").unwrap(),
                to_partition: PartitionId::parse("other").unwrap(),
                assignment_id: id(assignment),
                crossing_minutes: Minutes(minutes),
                source: ObservationSource::parse("self-report:coord").unwrap(),
                note: String::new(),
                supersedes: None,
            },
        )
        .unwrap();
}

#[test]
fn attention_and_handoff_shares_cross_sparse_while_a_median_waits_for_coverage() {
    let f = Fixture::new();
    for name in ["a", "b", "c", "d"] {
        f.dispatch(name);
    }
    f.store
        .observe_attention(
            &manual("attn-1", coord(), 1_000),
            AttentionRequest {
                occurred_at: at(1_000),
                partition: None,
                minutes: Minutes(421),
                reason: "a host failure took the day".into(),
                source: ObservationSource::parse("self-report:coord").unwrap(),
                assignment_id: None,
                supersedes: None,
            },
        )
        .unwrap();
    handoff(&f, "cross-1", "a", 10, 1_000);
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(
        counters.d50.attention.threshold.status,
        ThresholdStatus::Crossed
    );
    assert_eq!(counters.d50.attention.total_minutes, 421);
    assert_eq!(counters.d50.handoffs.dispatches, 4);
    assert_eq!(
        counters.d50.handoffs.threshold.status,
        ThresholdStatus::Crossed,
        "one of four dispatches crossing is already over 20%"
    );
    assert_eq!(counters.partition_handoffs, 1);

    // One slow crossing of ten: the share is fine, and the median means
    // nothing until somebody vouches for the whole window.
    let f = Fixture::new();
    for index in 0..10 {
        f.dispatch(&format!("w{index}"));
    }
    handoff(&f, "cross-1", "w0", 31, 1_000);
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.handoffs.median_crossing_seconds, Some(31 * 60));
    assert_eq!(
        counters.d50.handoffs.threshold.status,
        ThresholdStatus::InsufficientData
    );
    coverage(
        &f,
        "cover-handoffs",
        CoverageCounter::PartitionHandoffs,
        14 * OBS_DAY,
    );
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(
        counters.d50.handoffs.threshold.status,
        ThresholdStatus::Crossed
    );
}

#[test]
fn ready_to_claim_needs_fifty_dispatches_and_names_missing_attribution() {
    let build = |slow: usize| {
        let f = Fixture::new();
        for index in 0..50 {
            let name = format!("w{index}");
            f.dispatch(&name);
            let claimed = if index < slow { 3_710 } else { 110 };
            f.store
                .claim(
                    &manual(
                        &format!("claim-{index}"),
                        actor(&format!("lane{index}"), "d"),
                        claimed,
                    ),
                    &id(&name),
                    3_600,
                )
                .unwrap();
        }
        f
    };
    let counters = build(0).store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.ready_to_claim.claimed_dispatches, 50);
    assert_eq!(counters.d50.ready_to_claim.p90_seconds, Some(100));
    assert_eq!(
        counters.d50.ready_to_claim.threshold.status,
        ThresholdStatus::NotCrossed
    );

    // Six slow claims put the nearest-rank p90 over an hour, and the
    // counter won't claim the partition explained what nobody attributed.
    let counters = build(6).store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.ready_to_claim.p90_seconds, Some(3_700));
    assert_eq!(
        counters.d50.ready_to_claim.threshold.status,
        ThresholdStatus::InsufficientData
    );
    assert!(counters
        .d50
        .ready_to_claim
        .threshold
        .detail
        .contains("whether the partition explains it"));
}

#[test]
fn duplicate_claims_read_the_journals_refusals_with_their_denominator() {
    let f = Fixture::new();
    f.working("a");
    assert!(f.store.claim(&f.m(worker2(), 30), &id("a"), 60).is_err());
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.duplicate_claims.rejected_tentative_claims, 1);
    assert_eq!(counters.d50.duplicate_claims.claim_attempts, 2);
    assert_eq!(
        counters.d50.duplicate_claims.threshold.status,
        ThresholdStatus::Crossed
    );
    assert!(counters
        .d50
        .duplicate_claims
        .duplicate_active_execution
        .contains("not observable"));

    let f = Fixture::new();
    f.working("a");
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(
        counters.d50.duplicate_claims.threshold.status,
        ThresholdStatus::NotCrossed
    );
    // A young store hasn't spanned the window, whatever its journal says.
    let counters = f.store.counters(at(OBS_DAY)).unwrap();
    assert_eq!(
        counters.d50.duplicate_claims.threshold.status,
        ThresholdStatus::InsufficientData
    );
}

#[test]
fn a_torn_or_altered_observation_blocks_uncrossed_without_wedging_claims() {
    let f = Fixture::new();
    coverage(
        &f,
        "cover-attention",
        CoverageCounter::CoordinatorAttention,
        14 * OBS_DAY,
    );
    assert_eq!(
        f.store
            .counters(at(14 * OBS_DAY))
            .unwrap()
            .d50
            .attention
            .threshold
            .status,
        ThresholdStatus::NotCrossed
    );
    let dir = f.store.root().join("observations");
    fs::write(dir.join("obs-torn.json"), "{").unwrap();
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(
        counters.d50.attention.threshold.status,
        ThresholdStatus::InsufficientData
    );
    assert_eq!(counters.d50.unreadable_observations.len(), 1);
    assert!(conflict_names(&f).contains(&"unreadable-observation".to_owned()));
    // Evidence carries no authority over work, so dispatch and claim move.
    f.dispatch("a");
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();

    // Editing a sealed file is the same story, unknown fields included.
    fs::remove_file(dir.join("obs-torn.json")).unwrap();
    let sealed = fs::read_dir(&dir).unwrap().flatten().next().unwrap().path();
    let text = fs::read_to_string(&sealed)
        .unwrap()
        .replace("reconciler", "somebody-else");
    fs::write(&sealed, text).unwrap();
    let counters = f.store.counters(at(14 * OBS_DAY)).unwrap();
    assert_eq!(counters.d50.observations, 0);
    assert_eq!(counters.d50.unreadable_observations.len(), 1);
    assert_eq!(f.store.doctor(at(14 * OBS_DAY)).unwrap().observations, 0);
}

// Absolute local references, refused at the door and kept in old history.

fn evidence_ref(evidence_id: &str, reference: &str) -> Evidence {
    Evidence {
        evidence_id: EvidenceId::parse(evidence_id).unwrap(),
        kind: EvidenceKind::parse("log").unwrap(),
        reference: reference.to_owned(),
        text: String::new(),
        supersedes: None,
        extra: Default::default(),
    }
}

#[test]
fn absolute_references_are_refused_in_every_spelling_a_command_hides() {
    for value in [
        "/home/someone/scratch/eval.log",
        "log: /home/someone/scratch/eval.log",
        "cargo test --log=/tmp/eval.log",
        "pytest (/tmp/eval.log)",
        "~/scratch/eval.log",
        "~someone/scratch/eval.log",
        "C:\\scratch\\eval.log",
        "c:/scratch/eval.log",
        "\\\\server\\share\\eval.log",
        "file:///home/someone/eval.log",
        "FILE:/home/someone/eval.log",
    ] {
        assert!(carries_absolute_path(value), "{value:?} slipped through");
    }
    for value in [
        "",
        "handoffs/fix.md",
        ".minibeads/assignments/scratch/lane/handoff.md",
        "cargo test -p minibeads --lib",
        "pytest py/tests/test_x.py -q (~5 minutes)",
        "https://example.com/a/b?log=/tmp/x",
        "see https://example.com/a/b for the run",
        "git:refs/heads/main",
        "abc123def456",
        "self-report:coord",
    ] {
        assert!(!carries_absolute_path(value), "{value:?} was refused");
    }
}

#[test]
fn every_typed_reference_refuses_an_absolute_path_and_stores_nothing() {
    let f = Fixture::new();
    f.working("a");
    let before = snapshot(&f.beads.join("assignments"));
    let absolute = "/home/someone/scratch/outside-the-worktree/eval.log";

    let error = error_named(
        f.store.add_evidence(
            &f.held("a", worker(), 30),
            &id("a"),
            evidence_ref("e1", absolute),
        ),
        "evidence reference",
    );
    assert!(
        error.contains("refuses rather than relativizing"),
        "{error}"
    );

    let mut deliverable = deliverable_record("d1");
    deliverable.heads = vec![DeliverableHead {
        head: absolute.into(),
        note: String::new(),
        extra: Default::default(),
    }];
    error_named(
        f.store
            .add_deliverable(&f.held("a", worker(), 31), &id("a"), deliverable),
        "deliverable head",
    );
    f.deliverable("a", "d1");
    error_named(
        f.store.add_deliverable_head(
            &f.held("a", worker(), 32),
            &id("a"),
            &DeliverableId::parse("d1").unwrap(),
            DeliverableHead {
                head: absolute.into(),
                note: String::new(),
                extra: Default::default(),
            },
        ),
        "deliverable head",
    );

    // A finish is the important one. An ordinary refused finish stays
    // in history with its guards, and those guards copy the validation
    // pointers, so this refusal has to store nothing at all.
    let mut request = finish_request("d1");
    request.handoff_ref = absolute.into();
    error_named(
        f.store
            .report_finished(&f.held("a", worker(), 40), &id("a"), request),
        "handoff_ref",
    );
    let mut request = finish_request("d1");
    request.validation_refs = vec![format!("cargo test (log {absolute})")];
    error_named(
        f.store
            .report_finished(&f.held("a", worker(), 41), &id("a"), request),
        "validation_ref",
    );
    let mut request = finish_request("d1");
    request.deliverables = Vec::new();
    request.non_code_output = Some(absolute.into());
    error_named(
        f.store
            .report_finished(&f.held("a", worker(), 42), &id("a"), request),
        "non_code_output",
    );

    // The outbox stores bytes before flush admits anything, so it's a
    // door of its own rather than a waiting room for a bad reference.
    error_named(
        f.store.outbox_queue(intent(
            "queued-absolute",
            "a",
            worker(),
            43,
            Some(1),
            OfflineAction::Evidence(evidence_ref("e2", absolute)),
        )),
        "evidence reference",
    );

    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.state, State::Working);
    assert!(view.evidence.is_empty());
    assert_eq!(view.finish_refusals, 0, "a refused path entered history");
    // Only the deliverable the test itself recorded may differ.
    let after = snapshot(&f.beads.join("assignments"));
    let added: Vec<_> = after.keys().filter(|k| !before.contains_key(*k)).collect();
    assert_eq!(added.len(), 1, "{added:?}");
    assert!(!after
        .values()
        .any(|bytes| String::from_utf8_lossy(bytes).contains(absolute)));
}

#[test]
fn a_record_written_before_the_reference_rule_stays_readable() {
    let f = Fixture::new();
    let view = f.working("a");
    let base = f.store.events(None).unwrap().pop().unwrap();
    let mut event = f.craft(&base, "before-the-rule");
    event.actor = worker();
    event.claim_generation = view.claim_generation();
    event.event = EventKind::EvidenceAdded {
        evidence: evidence_ref("old", "/home/someone/scratch/eval.log"),
        backfill_decision: None,
        extra: Default::default(),
    };
    event.seal().unwrap();
    f.hand_write(&event);
    let shown = f.store.show(&id("a")).unwrap();
    assert_eq!(shown.evidence.len(), 1);
    assert_eq!(
        shown.evidence[0].reference, "/home/someone/scratch/eval.log",
        "history was rewritten or quarantined on read"
    );
    assert!(conflict_names(&f).is_empty(), "{:?}", conflict_names(&f));
    // New work beside it still moves, with a portable reference.
    f.store
        .add_evidence(
            &f.held("a", worker(), 50),
            &id("a"),
            evidence_ref("new", "assignments/scratch/lane/eval.log"),
        )
        .unwrap();
    assert_eq!(f.store.show(&id("a")).unwrap().evidence.len(), 2);
}

#[test]
fn an_observation_source_is_a_reference_too() {
    let f = Fixture::new();
    error_named(
        f.store.observe_coverage(
            &manual("cover-absolute", coord(), 100),
            CoverageRequest {
                counter: CoverageCounter::CoordinatorAttention,
                covers_from: at(0),
                covers_until: at(100),
                source: ObservationSource::parse("/home/someone/roster.log").unwrap(),
                note: String::new(),
                supersedes: None,
            },
        ),
        "observation source",
    );
    assert_eq!(f.store.counters(at(100)).unwrap().d50.observations, 0);
}

// Redaction of unpublished events that predate the reference rule.

/// One stored event as a binary from before the reference rule would have
/// admitted it: the same door fingerprint over the absolute payload, then
/// a fresh seal. Crafting it any other way would test redaction against a
/// record no door ever wrote.
fn before_the_rule(
    f: &Fixture,
    op: &str,
    expected: Option<u64>,
    change: impl FnOnce(&mut Event),
) -> Event {
    let mut event = f
        .store
        .events(None)
        .unwrap()
        .into_iter()
        .find(|e| e.op_id.as_str() == op)
        .unwrap_or_else(|| panic!("no event for {op}"));
    change(&mut event);
    let action = match &event.event {
        EventKind::EvidenceAdded { evidence, .. } => OfflineAction::Evidence(evidence.clone()),
        EventKind::DeliverableAdded { deliverable, .. } => {
            OfflineAction::Deliverable(deliverable.clone())
        }
        EventKind::DeliverableHeadAdded {
            deliverable_id,
            head,
            extra,
        } => OfflineAction::DeliverableHead {
            deliverable_id: deliverable_id.clone(),
            head: head.clone(),
            extra: extra.clone(),
        },
        EventKind::FinishClaimed { request, .. } => OfflineAction::ReportFinished(request.clone()),
        other => panic!("{} has no typed reference", other.name()),
    };
    let mut mutation = Mutation::new(event.op_id.clone(), event.actor.clone(), event.recorded_at);
    mutation.expected_claim_generation = expected.map(ClaimGeneration);
    mutation.event_extra = event.extra.clone();
    event.op_fingerprint =
        super::store::action_fingerprint(&mutation, &event.assignment_id, &action);
    event.seal().unwrap();
    f.hand_write(&event);
    event
}

fn evidence_reference(event: &mut Event) -> &mut String {
    match &mut event.event {
        EventKind::EvidenceAdded { evidence, .. } => &mut evidence.reference,
        other => panic!("{} isn't evidence", other.name()),
    }
}

/// Views as JSON with everything redaction may touch blanked, written out
/// here rather than borrowed from the code under test.
fn fold_without_references(f: &Fixture) -> serde_json::Value {
    fn blank(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map.iter_mut() {
                    if matches!(
                        key.as_str(),
                        "reference" | "head" | "handoff_ref" | "non_code_output" | "detail"
                    ) {
                        *child = serde_json::json!("");
                    } else if key == "validation_refs" {
                        *child = serde_json::json!(child
                            .as_array()
                            .map(|refs| vec![""; refs.len()])
                            .unwrap_or_default());
                    } else {
                        blank(child);
                    }
                }
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(blank),
            _ => {}
        }
    }
    let mut views = serde_json::to_value(f.store.list().unwrap()).unwrap();
    blank(&mut views);
    views
}

#[test]
fn redaction_rewrites_named_unpublished_events_and_nothing_else() {
    let f = Fixture::new();
    f.working("a");
    let mut evidence = evidence_ref("e1", "assignments/scratch/lane/eval.log");
    evidence.text = "the eval walked /proc as well".into();
    f.store
        .add_evidence(&manualg("ev-in", worker(), 30, 1), &id("a"), evidence)
        .unwrap();
    f.store
        .add_evidence(
            &manualg("ev-cmd", worker(), 31, 1),
            &id("a"),
            evidence_ref("e2", "cargo test"),
        )
        .unwrap();
    let mut deliverable = deliverable_record("d1");
    deliverable.heads = vec![DeliverableHead {
        head: "abc123".into(),
        note: String::new(),
        extra: Default::default(),
    }];
    f.store
        .add_deliverable(&manualg("deliv", worker(), 32, 1), &id("a"), deliverable)
        .unwrap();
    f.store
        .add_deliverable_head(
            &manualg("head1", worker(), 33, 1),
            &id("a"),
            &DeliverableId::parse("d1").unwrap(),
            DeliverableHead {
                head: "def456".into(),
                note: String::new(),
                extra: Default::default(),
            },
        )
        .unwrap();
    let mut request = finish_request("d1");
    request.validation_refs = vec!["log".into(), "cargo test assignment".into()];
    let outcome = f
        .store
        .report_finished(&manualg("fin", worker(), 40, 1), &id("a"), request)
        .unwrap();
    assert!(outcome.accepted, "{}", outcome.projection);
    // An older record beside them, the kind that's usually already
    // committed. Nobody names it below, so nobody rewrites it.
    f.dispatch("b");
    f.store
        .add_evidence(
            &manual("ev-b", coord(), 35),
            &id("b"),
            evidence_ref("old", "handoff.md"),
        )
        .unwrap();

    let in_store = f
        .beads
        .join("assignments/scratch/lane/eval.log")
        .display()
        .to_string();
    let handoff = f
        .beads
        .join("assignments/scratch/lane/handoff.md")
        .display()
        .to_string();
    let mut named = Vec::new();
    named.push(
        before_the_rule(&f, "ev-in", Some(1), |event| {
            *evidence_reference(event) = in_store.clone();
            event
                .extra
                .insert("future_hint".into(), serde_json::json!({"n": 1}));
            if let EventKind::EvidenceAdded { evidence, .. } = &mut event.event {
                evidence
                    .extra
                    .insert("future_note".into(), serde_json::json!(true));
            }
        })
        .event_id,
    );
    named.push(
        before_the_rule(&f, "ev-cmd", Some(1), |event| {
            *evidence_reference(event) =
                "cargo test --log=/home/someone/secret/eval.log (green)".into();
        })
        .event_id,
    );
    named.push(
        before_the_rule(&f, "deliv", Some(1), |event| {
            if let EventKind::DeliverableAdded { deliverable, .. } = &mut event.event {
                deliverable.heads[0].head = "/home/someone/secret/handoff.md".into();
            }
        })
        .event_id,
    );
    named.push(
        before_the_rule(&f, "head1", Some(1), |event| {
            if let EventKind::DeliverableHeadAdded { head, .. } = &mut event.event {
                head.head = "~/secret/notes.md".into();
            }
        })
        .event_id,
    );
    named.push(
        before_the_rule(&f, "fin", Some(1), |event| {
            if let EventKind::FinishClaimed {
                request, guards, ..
            } = &mut event.event
            {
                request.handoff_ref = handoff.clone();
                request.validation_refs[0] = "/home/someone/secret/eval.log".into();
                // What the old door did: the unverified guards copied the
                // pointers into their own details.
                for guard in guards {
                    if let Some((prefix, _)) = guard.detail.split_once("; validation pointers: ") {
                        guard.detail = format!(
                            "{prefix}; validation pointers: {}",
                            request.validation_refs.join(", ")
                        );
                    }
                }
            }
        })
        .event_id,
    );
    before_the_rule(&f, "ev-b", None, |event| {
        *evidence_reference(event) = "~/old/handoff.md".into();
    });

    let untouched = snapshot(&f.beads.join("assignments"));
    let fold_before = fold_without_references(&f);
    let identity_before: Vec<_> = f
        .store
        .events(None)
        .unwrap()
        .iter()
        .map(|e| {
            (
                e.event_id.clone(),
                e.op_id.clone(),
                e.assignment_id.clone(),
                e.epoch,
                e.claim_generation,
                e.sequence,
                e.causal_predecessors.clone(),
                e.actor.clone(),
                e.recorded_at,
                e.transition_table_hash.clone(),
            )
        })
        .collect();

    // The inventory names the older record too, because it can't know
    // which of these left the machine. That's the coordinator's fact.
    let dry = f
        .store
        .redact(&manual("redact-1", coord(), 100), &[], false, false)
        .unwrap();
    assert!(dry.dry_run && !dry.asserted_unpublished);
    assert_eq!(dry.events.len(), 6, "{dry:?}");
    assert_eq!(snapshot(&f.beads.join("assignments")), untouched);
    let dry = f
        .store
        .redact(&manual("redact-1", coord(), 100), &named, false, false)
        .unwrap();
    assert_eq!(dry.events.len(), 5);
    assert!(dry
        .events
        .iter()
        .flat_map(|e| &e.changes)
        .any(|c| c.field.starts_with("guards[")));
    assert_eq!(
        snapshot(&f.beads.join("assignments")),
        untouched,
        "a dry run wrote"
    );

    error_named(
        f.store
            .redact(&manual("redact-1", worker(), 100), &named, false, false),
        "not-the-coordinator",
    );
    error_named(
        f.store
            .redact(&manual("redact-1", coord(), 100), &[], true, true),
        "needs the events named",
    );
    error_named(
        f.store
            .redact(&manual("redact-1", coord(), 100), &named, true, false),
        "--assert-unpublished",
    );
    assert_eq!(snapshot(&f.beads.join("assignments")), untouched);

    let report = f
        .store
        .redact(&manual("redact-1", coord(), 100), &named, true, true)
        .unwrap();
    assert!(!report.dry_run && report.asserted_unpublished);
    assert_eq!(report.events.len(), 5);
    assert!(report.unchanged.is_empty());

    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(
        view.evidence[0].reference,
        "assignments/scratch/lane/eval.log"
    );
    assert_eq!(view.evidence[0].text, "the eval walked /proc as well");
    assert_eq!(
        view.evidence[1].reference,
        "cargo test --log=redacted-local-path/eval.log (green)"
    );
    let heads: Vec<&str> = view.deliverables[0]
        .heads
        .iter()
        .map(|h| h.head.as_str())
        .collect();
    assert_eq!(
        heads,
        [
            "redacted-local-path/handoff.md",
            "redacted-local-path/notes.md"
        ]
    );
    let finish = view.finish.as_ref().unwrap();
    assert_eq!(
        finish.request.handoff_ref,
        "assignments/scratch/lane/handoff.md"
    );
    assert_eq!(
        finish.request.validation_refs,
        ["redacted-local-path/eval.log", "cargo test assignment"]
    );
    assert!(finish
        .guards
        .iter()
        .all(|g| !g.detail.contains("/home/someone")));
    assert!(finish
        .guards
        .iter()
        .any(|g| g.detail.contains("redacted-local-path/eval.log")));

    // The record nobody named kept its bytes, and the named ones kept
    // everything that identifies them.
    let after = snapshot(&f.beads.join("assignments"));
    for (path, bytes) in &untouched {
        if path.to_string_lossy().contains("records/b/") {
            assert_eq!(&after[path], bytes, "{path:?} moved without being named");
        }
    }
    let identity_after: Vec<_> = f
        .store
        .events(None)
        .unwrap()
        .iter()
        .map(|e| {
            (
                e.event_id.clone(),
                e.op_id.clone(),
                e.assignment_id.clone(),
                e.epoch,
                e.claim_generation,
                e.sequence,
                e.causal_predecessors.clone(),
                e.actor.clone(),
                e.recorded_at,
                e.transition_table_hash.clone(),
            )
        })
        .collect();
    assert_eq!(identity_after, identity_before);
    assert_eq!(fold_without_references(&f), fold_before);
    let doctor = f.store.doctor(at(1_000)).unwrap();
    assert!(!doctor.needs_attention(), "{:?}", doctor.conflicts);
    assert!(doctor.conflicts.is_empty(), "{:?}", doctor.conflicts);

    // Unknown fields survived at both depths, the provenance names fields
    // rather than paths, and every rewritten event verifies.
    let events = f.store.events(None).unwrap();
    let first = events.iter().find(|e| e.op_id.as_str() == "ev-in").unwrap();
    assert_eq!(first.extra["future_hint"], serde_json::json!({"n": 1}));
    if let EventKind::EvidenceAdded { evidence, .. } = &first.event {
        assert_eq!(evidence.extra["future_note"], serde_json::json!(true));
    } else {
        panic!("ev-in isn't evidence");
    }
    let provenance = first.extra["mb_redactions"].to_string();
    assert!(provenance.contains("redact-1"), "{provenance}");
    assert!(provenance.contains("evidence.reference"), "{provenance}");
    assert!(
        provenance.contains("asserted-by-coordinator"),
        "{provenance}"
    );
    assert!(!provenance.contains("/home"), "{provenance}");
    assert!(
        !provenance.contains(&f.beads.display().to_string()),
        "{provenance}"
    );
    for event in events.iter().filter(|e| named.contains(&e.event_id)) {
        assert_eq!(event.compute_hash().unwrap(), event.hash);
        assert!(event.extra.contains_key("mb_redactions"));
        let text = serde_json::to_string(event).unwrap();
        assert!(!text.contains("/home/someone"), "{text}");
        assert!(!text.contains("~/secret"), "{text}");
        assert!(!text.contains(&f.beads.display().to_string()), "{text}");
    }

    // The fingerprint identifies the rewritten intent now. A retry of the
    // redacted operation gets the original result, while the absolute
    // spelling under the same operation is a different payload.
    let retry = f
        .store
        .add_evidence(
            &manualg("ev-cmd", worker(), 999, 1),
            &id("a"),
            evidence_ref(
                "e2",
                "cargo test --log=redacted-local-path/eval.log (green)",
            ),
        )
        .unwrap();
    assert_eq!(retry.evidence.len(), 2);
    error_named(
        f.store.add_evidence(
            &manualg("ev-cmd", worker(), 999, 1),
            &id("a"),
            evidence_ref(
                "e2",
                "cargo test --log=/home/someone/secret/eval.log (green)",
            ),
        ),
        "spent-op",
    );

    // A rerun finishes an interrupted run and otherwise does nothing, down
    // to the bytes and the clock it was given.
    let again = f
        .store
        .redact(&manual("redact-1", coord(), 500), &named, true, true)
        .unwrap();
    assert!(again.events.is_empty(), "{again:?}");
    assert_eq!(again.unchanged.len(), 5);
    assert_eq!(snapshot(&f.beads.join("assignments")), after);
}

#[test]
fn redaction_spells_every_absolute_form_portably() {
    let f = Fixture::new();
    f.dispatch("a");
    let cases = [
        (
            f.work_root().join("src/x.rs").display().to_string(),
            "../src/x.rs".to_owned(),
        ),
        (f.beads.display().to_string(), ".".into()),
        (
            format!(
                "file://{}",
                f.beads.join("assignments/scratch/x.log").display()
            ),
            "assignments/scratch/x.log".into(),
        ),
        (r"C:\secret\h.md".into(), "redacted-local-path/h.md".into()),
        (
            r"\\server\share\h.md".into(),
            "redacted-local-path/h.md".into(),
        ),
        ("~/secret/h.md".into(), "redacted-local-path/h.md".into()),
        (
            "~someone/secret/h.md".into(),
            "redacted-local-path/h.md".into(),
        ),
        (
            "log \"/home/x/my log.txt\" done".into(),
            "log \"redacted-local-path/my log.txt\" done".into(),
        ),
        (
            "/home/x/a.log:/home/y/b.log".into(),
            "redacted-local-path/a.log:redacted-local-path/b.log".into(),
        ),
        (
            "see /home/x/eval.log.".into(),
            "see redacted-local-path/eval.log.".into(),
        ),
        (
            "https://example.com/a?log=/tmp/x and /home/x/real.log".into(),
            "https://example.com/a?log=/tmp/x and redacted-local-path/real.log".into(),
        ),
    ];
    let mut named = Vec::new();
    for (index, (absolute, _)) in cases.iter().enumerate() {
        let op = format!("ev-{index}");
        // Coordinator evidence around queued work, so these also cover the
        // fingerprint a caller who named no claim generation left behind.
        f.store
            .add_evidence(
                &manual(&op, coord(), 30 + index as i64),
                &id("a"),
                evidence_ref(&format!("e{index}"), "clean"),
            )
            .unwrap();
        let absolute = absolute.clone();
        named.push(
            before_the_rule(&f, &op, None, |event| {
                *evidence_reference(event) = absolute;
            })
            .event_id,
        );
    }
    f.store
        .redact(&manual("redact-1", coord(), 100), &named, true, true)
        .unwrap();
    let references: Vec<String> = f
        .store
        .show(&id("a"))
        .unwrap()
        .evidence
        .iter()
        .map(|e| e.reference.clone())
        .collect();
    let expected: Vec<String> = cases.into_iter().map(|(_, portable)| portable).collect();
    assert_eq!(references, expected);
    assert!(references.iter().all(|r| !carries_absolute_path(r)));
}

/// One queued assignment whose only evidence predates the rule.
fn redaction_fixture() -> (Fixture, Event) {
    let f = Fixture::new();
    f.dispatch("a");
    f.store
        .add_evidence(
            &manual("ev-1", coord(), 30),
            &id("a"),
            evidence_ref("e1", "clean"),
        )
        .unwrap();
    let event = before_the_rule(&f, "ev-1", None, |event| {
        *evidence_reference(event) = "/home/someone/secret/eval.log".into();
    });
    (f, event)
}

#[test]
fn redaction_refuses_what_it_cant_prove_and_writes_nothing() {
    // A batch with one good event and one it can't trust writes neither.
    let (f, good) = redaction_fixture();
    f.store
        .add_evidence(
            &manual("ev-2", coord(), 31),
            &id("a"),
            evidence_ref("e2", "clean"),
        )
        .unwrap();
    let mut altered = before_the_rule(&f, "ev-2", None, |event| {
        *evidence_reference(event) = "/home/someone/secret/other.log".into();
    });
    *evidence_reference(&mut altered) = "/home/someone/secret/tampered.log".into();
    f.hand_write(&altered);
    let untouched = snapshot(&f.beads.join("assignments"));
    error_named(
        f.store.redact(
            &manual("redact-1", coord(), 100),
            &[good.event_id.clone(), altered.event_id.clone()],
            true,
            true,
        ),
        "altered-event-hash",
    );
    error_named(
        f.store.redact(
            &manual("redact-1", coord(), 100),
            &[EventId::parse("evt-nope").unwrap()],
            true,
            true,
        ),
        "no event evt-nope",
    );
    error_named(
        f.store.redact(
            &manual("ev-1", coord(), 100),
            std::slice::from_ref(&good.event_id),
            true,
            true,
        ),
        "spent-op",
    );
    error_named(
        f.store.redact(
            &manualg("redact-1", coord(), 100, 1),
            &[good.event_id],
            true,
            true,
        ),
        "holds no claim",
    );
    assert_eq!(snapshot(&f.beads.join("assignments")), untouched);

    // A fingerprint nothing here reproduces: a refused finish from a
    // superseded session looks like this, and guessing isn't on offer.
    let (f, event) = redaction_fixture();
    let mut strange = event.clone();
    strange.op_fingerprint = "0".repeat(64);
    strange.seal().unwrap();
    f.hand_write(&strange);
    let untouched = snapshot(&f.beads.join("assignments"));
    error_named(
        f.store.redact(
            &manual("redact-1", coord(), 100),
            &[event.event_id],
            true,
            true,
        ),
        "redaction-unreproducible",
    );
    assert_eq!(snapshot(&f.beads.join("assignments")), untouched);

    // Two copies, and one copy in the wrong record directory. Writing the
    // canonical path in either case would leave absolute bytes behind.
    for duplicate in [true, false] {
        let (f, event) = redaction_fixture();
        let canonical = f
            .store
            .root()
            .join("records/a/events")
            .join(format!("{}.json", event.event_id));
        let elsewhere = f.store.root().join("records/other/events");
        fs::create_dir_all(&elsewhere).unwrap();
        let elsewhere = elsewhere.join(format!("{}.json", event.event_id));
        fs::copy(&canonical, &elsewhere).unwrap();
        if !duplicate {
            fs::remove_file(&canonical).unwrap();
        }
        let untouched = snapshot(&f.beads.join("assignments"));
        error_named(
            f.store.redact(
                &manual("redact-1", coord(), 100),
                &[event.event_id],
                true,
                true,
            ),
            if duplicate {
                "duplicate-event"
            } else {
                "redaction-event-misplaced"
            },
        );
        assert_eq!(snapshot(&f.beads.join("assignments")), untouched);
    }

    // No coordinator declared is its own refusal, with the way out in it.
    let f = Fixture::bare();
    f.store
        .init(InitRequest {
            partition: PartitionId::parse("p1").unwrap(),
            at: at(0),
            op_id: None,
            scratch_root: None,
            lane_exemptions: Vec::new(),
            outputs: None,
        })
        .unwrap();
    f.dispatch("a");
    error_named(
        f.store
            .redact(&manual("redact-1", coord(), 100), &[], false, false),
        "declares none yet",
    );
}

#[test]
fn redaction_refuses_a_batch_that_would_move_the_fold() {
    let f = Fixture::new();
    f.working("a");
    let mut deliverable = deliverable_record("d1");
    deliverable.heads = vec![DeliverableHead {
        head: "redacted-local-path/eval.log".into(),
        note: String::new(),
        extra: Default::default(),
    }];
    f.store
        .add_deliverable(&manualg("deliv", worker(), 30, 1), &id("a"), deliverable)
        .unwrap();
    f.store
        .add_deliverable_head(
            &manualg("head1", worker(), 31, 1),
            &id("a"),
            &DeliverableId::parse("d1").unwrap(),
            DeliverableHead {
                head: "other".into(),
                note: String::new(),
                extra: Default::default(),
            },
        )
        .unwrap();
    let event = before_the_rule(&f, "head1", Some(1), |event| {
        if let EventKind::DeliverableHeadAdded { head, .. } = &mut event.event {
            head.head = "/home/someone/secret/eval.log".into();
        }
    });
    let untouched = snapshot(&f.beads.join("assignments"));
    // Two heads would become one, which changes what history says the
    // deliverable went through rather than how a path is spelled.
    error_named(
        f.store.redact(
            &manual("redact-1", coord(), 100),
            &[event.event_id],
            true,
            true,
        ),
        "redaction-would-move-the-fold",
    );
    assert_eq!(snapshot(&f.beads.join("assignments")), untouched);
    assert_eq!(
        f.store.show(&id("a")).unwrap().deliverables[0].heads.len(),
        2
    );
}

#[test]
fn an_inventory_names_what_it_wont_rewrite_instead_of_refusing_the_list() {
    let (f, good) = redaction_fixture();
    f.store
        .add_evidence(
            &manual("ev-2", coord(), 31),
            &id("a"),
            evidence_ref("e2", "clean"),
        )
        .unwrap();
    let mut strange = before_the_rule(&f, "ev-2", None, |event| {
        *evidence_reference(event) = "/home/someone/secret/other.log".into();
    });
    strange.op_fingerprint = "0".repeat(64);
    strange.seal().unwrap();
    f.hand_write(&strange);
    let inventory = f
        .store
        .redact(&manual("redact-1", coord(), 100), &[], false, false)
        .unwrap();
    assert_eq!(inventory.events.len(), 1, "{inventory:?}");
    assert_eq!(inventory.events[0].event_id, good.event_id);
    assert_eq!(inventory.problems.len(), 1, "{inventory:?}");
    assert!(
        inventory.problems[0].contains("redaction-unreproducible"),
        "{inventory:?}"
    );
}

#[test]
fn redaction_cleans_a_refused_finish_and_its_non_code_output() {
    let f = Fixture::new();
    f.working("a");
    let mut request = finish_request("d1");
    request.deliverables = Vec::new();
    request.non_code_output = Some("a report".into());
    request.declared_outputs_collected = false;
    let outcome = f
        .store
        .report_finished(&manualg("fin", worker(), 40, 1), &id("a"), request)
        .unwrap();
    assert!(!outcome.accepted);
    let event = before_the_rule(&f, "fin", Some(1), |event| {
        if let EventKind::FinishClaimed {
            request,
            guards,
            refusals,
            ..
        } = &mut event.event
        {
            request.non_code_output = Some("/home/someone/secret/report.md".into());
            request.handoff_ref = "/home/someone/secret/handoff.md".into();
            request.validation_refs = vec!["/home/someone/secret/eval.log".into()];
            for guard in guards {
                if let Some((prefix, _)) = guard.detail.split_once("; validation pointers: ") {
                    guard.detail = format!(
                        "{prefix}; validation pointers: {}",
                        request.validation_refs.join(", ")
                    );
                }
            }
            // A writable-set problem in a refusal is the other place the
            // old door copied a local path into a finish.
            refusals.push(
                "writable-set: path \"/home/someone/secret/out.rs\" isn't a plain relative path"
                    .into(),
            );
        }
    });
    let report = f
        .store
        .redact(
            &manual("redact-1", coord(), 100),
            std::slice::from_ref(&event.event_id),
            true,
            true,
        )
        .unwrap();
    let fields: Vec<&str> = report.events[0]
        .changes
        .iter()
        .map(|c| c.field.as_str())
        .collect();
    assert!(fields.contains(&"request.non_code_output"), "{fields:?}");
    assert!(
        fields.iter().any(|f| f.starts_with("guards[")),
        "{fields:?}"
    );
    assert!(
        fields.iter().any(|f| f.starts_with("refusals[")),
        "{fields:?}"
    );
    let stored = f
        .store
        .events(None)
        .unwrap()
        .into_iter()
        .find(|e| e.event_id == event.event_id)
        .unwrap();
    assert!(!serde_json::to_string(&stored)
        .unwrap()
        .contains("/home/someone"));
    // Refused stays refused, and it stays in history.
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.finish_refusals, 1);
    assert!(view.finish.is_none());
    assert_eq!(view.state, State::Working);
}

// Backfilling work core created first, and the hold it starts under.

fn backfill_request(subject: Actor, asserted_state: AssertedSubjectState) -> BackfillRequest {
    BackfillRequest {
        subject,
        asserted_state,
        source: BackfillSource::parse("agentctl-list").unwrap(),
        evidence_refs: vec!["rosters/2026-12-23.json".into()],
    }
}

impl Fixture {
    fn backfill_with(
        &self,
        name: &str,
        subject: Actor,
        asserted_state: AssertedSubjectState,
        change: impl FnOnce(&mut DispatchFacts),
    ) -> AssignmentView {
        let mut facts = self.facts();
        change(&mut facts);
        self.store
            .backfill(
                &self.m(coord(), 10),
                Some(id(name)),
                facts,
                backfill_request(subject, asserted_state),
            )
            .unwrap()
    }
    fn backfilled(&self, name: &str) -> AssignmentView {
        self.backfill_with(name, worker(), AssertedSubjectState::Listed, |_| {})
    }
}

#[test]
fn listed_backfill_records_provenance_and_waits_for_its_subject() {
    let f = Fixture::new();
    f.dispatch("ordinary");
    let view = f.backfill_with("core", worker(), AssertedSubjectState::Listed, |facts| {
        facts.summary = "fix the parser".into();
        facts.allocations = vec![AllocationId::parse("scratch-core").unwrap()];
    });

    // Provenance lives in the facts, and nobody holds the work. A claim by
    // the coordinator here would have named exactly the wrong holder.
    let backfill = view.facts.backfill.as_ref().unwrap();
    assert_eq!(backfill.provenance, BackfillProvenance::Backfilled);
    assert!(backfill.backfilled_by.same_agent(&coord()));
    assert_eq!(backfill.source.as_str(), "agentctl-list");
    assert!(backfill.subject.same_agent(&worker()));
    assert_eq!(backfill.asserted_state, AssertedSubjectState::Listed);
    assert_eq!(backfill.evidence_refs, ["rosters/2026-12-23.json"]);
    assert_eq!(view.state, State::Queued);
    assert!(view.claim.is_none());
    assert!(view.automation_held());
    // An ordinary assignment keeps its exact view shape.
    let ordinary = serde_json::to_value(f.store.show(&id("ordinary")).unwrap()).unwrap();
    assert!(ordinary.get("backfill_verification").is_none());
    assert!(ordinary["facts"].get("backfill").is_none());

    // Held work isn't a pool, its disk isn't eligible, and doctor names the
    // hold without calling the store unhealthy.
    let ready: Vec<String> = f
        .store
        .ready()
        .unwrap()
        .into_iter()
        .map(|v| v.assignment_id.to_string())
        .collect();
    assert_eq!(ready, ["ordinary"]);
    let plan = f.store.recycle_plan(&id("core")).unwrap();
    assert!(!plan.safe && plan.entries[0].action == "keep");
    assert!(
        plan.entries[0]
            .reasons
            .iter()
            .any(|r| r.contains("isn't eligible for recycling")),
        "{:?}",
        plan.entries[0].reasons
    );
    let doctor = f.store.doctor(at(60)).unwrap();
    assert!(!doctor.needs_attention(), "{:?}", doctor.conflicts);
    assert!(doctor
        .notes
        .iter()
        .any(|n| n.contains("held from automation") && n.contains("core")));

    // Neither another lane nor the next session under the subject's lane
    // name can claim it, and the refusals stay in history.
    error_named(
        f.store.claim(&f.m(worker2(), 20), &id("core"), 3_600),
        "claim-refused",
    );
    let next = actor("w1", "digest-next");
    let error = error_named(
        f.store.claim(&f.m(next, 21), &id("core"), 3_600),
        "digest-next",
    );
    assert!(error.contains("wrong holder"), "{error}");
    assert_eq!(
        conflict_names(&f)
            .iter()
            .filter(|n| *n == "claim-refused")
            .count(),
        2
    );
    assert!(f.store.show(&id("core")).unwrap().automation_held());

    // The subject verifies it by claiming it, and from there the ordinary
    // bars decide: a typed finish, then a recycling plan that can remove.
    let claimed = f
        .store
        .claim(&manual("claim-core", worker(), 30), &id("core"), 3_600)
        .unwrap();
    assert_eq!(claimed.state, State::Working);
    assert!(!claimed.automation_held());
    let verification = claimed.backfill_verification.as_ref().unwrap();
    let verified = verification.verified_claim.as_ref().unwrap();
    assert!(verified.actor.same_agent(&worker()));
    assert_eq!(verified.claim_generation, ClaimGeneration(1));
    assert!(verification.person_decision.is_none());
    // Paperwork lag isn't ready work sitting beside idle lanes.
    assert!(f.store.counters(at(100)).unwrap().ready_to_claim.is_empty());

    f.deliverable("core", "d1");
    let outcome = f.finish("core", "d1");
    assert!(outcome.accepted, "{}", outcome.projection);
    let guard = outcome
        .assignment
        .finish
        .as_ref()
        .unwrap()
        .guards
        .iter()
        .find(|g| g.name == "backfill_verification")
        .unwrap()
        .clone();
    assert_eq!(guard.status, GuardStatus::Passed);
    assert!(
        guard.detail.contains("claimed it at generation 1"),
        "{guard:?}"
    );
    fs::write(f.scratch.join("scratch-core/output.txt"), "work").unwrap();
    let plan = f.store.recycle_plan(&id("core")).unwrap();
    assert!(plan.safe, "{plan:?}");
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("core"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.removed.len(), 1);
    assert!(!f.scratch.join("scratch-core").exists());
}

#[test]
fn archived_backfill_never_becomes_finished_by_backfilling_it() {
    let f = Fixture::new();
    let view = f.backfill_with("old", worker(), AssertedSubjectState::Archived, |facts| {
        facts.allocations = vec![AllocationId::parse("scratch-old").unwrap()];
        facts.build_output = Some(BuildOutput {
            directories: vec![BuildDirectory::new("target")],
            byte_bound: 1_000_000,
            extra: Default::default(),
        });
    });
    // Queued and held, whatever the core record looked like. A stopped lane
    // and an old DONE: line aren't a finish guard.
    assert_eq!(view.state, State::Queued);
    assert!(view.finish.is_none() && view.automation_held());
    assert!(f.store.ready().unwrap().is_empty());
    let plan = f.store.recycle_plan(&id("old")).unwrap();
    assert!(!plan.safe);
    assert_eq!(plan.entries[0].action, "keep");
    assert_eq!(plan.build_output[0].action, "keep");
    for reasons in [&plan.entries[0].reasons, &plan.build_output[0].reasons] {
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("isn't eligible for recycling")),
            "{reasons:?}"
        );
    }
    // Keeping build output on purpose is recycling's accounting, so the
    // hold refuses that too rather than recording a cost automation may act on.
    let keeping = f.store.recycle_plan_keeping(&id("old"), true).unwrap();
    assert!(!keeping.build_output[0].explicit_keep);

    // Nobody claims it while the hold stands, its own subject included, and
    // the finish door has no claim to accept a finish over.
    for who in [worker(), worker2(), coord()] {
        let error = error_named(f.store.claim(&f.m(who, 20), &id("old"), 3_600), "archived");
        assert!(error.contains("can't make it finished"), "{error}");
    }
    let outcome = f
        .store
        .report_finished(&f.mg(worker(), 30, 0), &id("old"), finish_request("d1"))
        .unwrap();
    assert!(!outcome.accepted);
    assert!(outcome
        .refusals
        .iter()
        .any(|r| r.starts_with("backfill-verification:")));

    // A coordinator may still abandon and close the record, but closing
    // paperwork doesn't verify it: the hold stays up, pruning doesn't offer
    // it, and its disk stays where it is.
    f.store
        .abandon(&f.m(coord(), 40), &id("old"), "the lane is gone")
        .unwrap();
    f.store
        .close(&f.m(coord(), 50), &id("old"), "recorded for history")
        .unwrap();
    let closed = f.store.show(&id("old")).unwrap();
    assert_eq!(closed.state, State::Closed);
    assert!(closed.automation_held() && closed.finish.is_none());
    assert!(f.store.prune(at(1_000_000)).unwrap().candidates.is_empty());
    assert_eq!(
        f.store.recycle_plan(&id("old")).unwrap().entries[0].action,
        "keep"
    );
    assert!(f.scratch.join("scratch-old").is_dir());

    // A person's decision lifts the hold without moving the state or
    // inventing a harvest, so the allocation still isn't deletable.
    let decided = f
        .store
        .backfill_decision(
            &manual("decide-old", coord(), 60),
            &id("old"),
            "the handoff and the archive record agree",
            vec!["handoffs/old.md".into()],
        )
        .unwrap();
    assert_eq!(decided.state, State::Closed);
    assert!(!decided.automation_held() && decided.finish.is_none());
    let plan = f.store.recycle_plan(&id("old")).unwrap();
    assert_eq!(plan.entries[0].action, "keep");
    assert!(plan.entries[0]
        .reasons
        .iter()
        .any(|r| r.contains("no accepted finish collected")));
    assert!(!plan.entries[0]
        .reasons
        .iter()
        .any(|r| r.contains("isn't eligible for recycling")));
    assert_eq!(
        f.store.prune(at(1_000_000)).unwrap().candidates,
        [id("old")],
        "a decided record is ordinary closed history again"
    );
}

#[test]
fn person_decision_lifts_the_hold_and_nothing_else() {
    let f = Fixture::new();
    f.dispatch("ordinary");
    f.backfill_with("core", worker(), AssertedSubjectState::Listed, |facts| {
        facts.allocations = vec![AllocationId::parse("scratch-core").unwrap()];
    });

    // Only the coordinator decides, only over backfilled work, and only
    // with a reason and evidence.
    error_named(
        f.store.backfill_decision(
            &f.m(worker(), 20),
            &id("core"),
            "looks right to me",
            vec!["handoffs/core.md".into()],
        ),
        "not-the-coordinator",
    );
    error_named(
        f.store.backfill_decision(
            &f.m(coord(), 21),
            &id("ordinary"),
            "nothing to lift",
            vec!["handoffs/core.md".into()],
        ),
        "not-backfilled",
    );
    error_named(
        f.store
            .backfill_decision(&f.m(coord(), 22), &id("core"), "  ", vec!["h.md".into()]),
        "needs a reason",
    );
    error_named(
        f.store
            .backfill_decision(&f.m(coord(), 23), &id("core"), "checked", Vec::new()),
        "at least one evidence pointer",
    );
    error_named(
        f.store.backfill_decision(
            &f.m(coord(), 24),
            &id("core"),
            "checked",
            vec!["/home/someone/handoff.md".into()],
        ),
        "absolute local path",
    );
    assert!(f.store.show(&id("core")).unwrap().automation_held());

    let decide = manual("decide-core", coord(), 30);
    let decided = f
        .store
        .backfill_decision(
            &decide,
            &id("core"),
            "the subject session is gone and the handoff agrees with the roster",
            vec!["handoffs/core.md".into(), "rosters/2026-12-23.json".into()],
        )
        .unwrap();
    // The state didn't move and nobody holds it; the record is simply
    // ordinary work again, ready list included.
    assert_eq!(decided.state, State::Queued);
    assert!(decided.claim.is_none() && !decided.automation_held());
    let decision = decided
        .backfill_verification
        .as_ref()
        .unwrap()
        .person_decision
        .as_ref()
        .unwrap()
        .clone();
    assert!(decision.decided_by.same_agent(&coord()));
    assert_eq!(decision.evidence_refs.len(), 2);
    assert!(decided
        .evidence
        .iter()
        .any(|e| e.kind.as_str() == "backfill-decision"));
    assert!(f
        .store
        .ready()
        .unwrap()
        .iter()
        .any(|v| v.assignment_id == id("core")));

    // The same operation retries as itself at a later clock, a different
    // payload under it is spent, and a second decision doesn't replace the
    // judgment that's standing.
    let retry = f
        .store
        .backfill_decision(
            &manual("decide-core", coord(), 999),
            &id("core"),
            "the subject session is gone and the handoff agrees with the roster",
            vec!["handoffs/core.md".into(), "rosters/2026-12-23.json".into()],
        )
        .unwrap();
    assert_eq!(retry, decided);
    error_named(
        f.store.backfill_decision(
            &manual("decide-core", coord(), 31),
            &id("core"),
            "a different judgment",
            vec!["handoffs/core.md".into()],
        ),
        "spent-op",
    );
    error_named(
        f.store.backfill_decision(
            &manual("decide-again", coord(), 32),
            &id("core"),
            "checked twice",
            vec!["handoffs/core.md".into()],
        ),
        "backfill-already-decided",
    );

    // Salvage still passes every ordinary bar: another lane claims it, the
    // typed finish accepts it, and only then may recycling remove what this
    // store prepared.
    f.store
        .claim(&f.m(worker2(), 40), &id("core"), 3_600)
        .unwrap();
    f.store
        .add_deliverable(&f.mg(worker2(), 41, 1), &id("core"), {
            let mut record = deliverable_record("d1");
            record.heads = vec![DeliverableHead {
                head: "abc123".into(),
                note: String::new(),
                extra: Default::default(),
            }];
            record
        })
        .unwrap();
    let outcome = f
        .store
        .report_finished(&f.mg(worker2(), 42, 1), &id("core"), finish_request("d1"))
        .unwrap();
    assert!(outcome.accepted, "{}", outcome.projection);
    assert!(outcome
        .assignment
        .finish
        .as_ref()
        .unwrap()
        .guards
        .iter()
        .any(|g| g.name == "backfill_verification"
            && g.status == GuardStatus::Passed
            && g.detail.contains("decided it on evidence")));
    // The verified-claim half stays empty, because the subject never claimed it.
    assert!(outcome
        .assignment
        .backfill_verification
        .as_ref()
        .unwrap()
        .verified_claim
        .is_none());
    let plan = f.store.recycle_plan(&id("core")).unwrap();
    assert!(plan.safe, "{plan:?}");
}

#[test]
fn backfill_is_coordinator_only_evidence_bearing_and_idempotent() {
    let f = Fixture::new();
    // A worker can't backfill its own work into existence.
    error_named(
        f.store.backfill(
            &f.m(worker(), 10),
            Some(id("core")),
            f.facts(),
            backfill_request(worker(), AssertedSubjectState::Listed),
        ),
        "not-the-coordinator",
    );
    assert!(f.store.list().unwrap().is_empty());

    // Evidence and a source are the act, not decoration on it, and a refused
    // pointer leaves no prepared allocation behind.
    for (name, request, expected) in [
        (
            "none",
            BackfillRequest {
                evidence_refs: Vec::new(),
                ..backfill_request(worker(), AssertedSubjectState::Listed)
            },
            "at least one evidence pointer",
        ),
        (
            "blank",
            BackfillRequest {
                evidence_refs: vec!["  ".into()],
                ..backfill_request(worker(), AssertedSubjectState::Listed)
            },
            "blank evidence pointer",
        ),
        (
            "repeated",
            BackfillRequest {
                evidence_refs: vec!["a.json".into(), "a.json".into()],
                ..backfill_request(worker(), AssertedSubjectState::Listed)
            },
            "more than once",
        ),
        (
            "absolute",
            BackfillRequest {
                evidence_refs: vec!["/home/someone/roster.json".into()],
                ..backfill_request(worker(), AssertedSubjectState::Listed)
            },
            "absolute local path",
        ),
        (
            "sourceless",
            BackfillRequest {
                source: BackfillSource::parse(" ").unwrap(),
                ..backfill_request(worker(), AssertedSubjectState::Listed)
            },
            "needs a source",
        ),
    ] {
        let mut facts = f.facts();
        facts.allocations = vec![AllocationId::parse(&format!("scratch-{name}")).unwrap()];
        error_named(
            f.store
                .backfill(&f.m(coord(), 11), Some(id(name)), facts, request),
            expected,
        );
        assert!(
            !f.scratch.join(format!("scratch-{name}")).exists(),
            "a refused backfill prepared disk for {name}"
        );
    }
    assert!(f.store.list().unwrap().is_empty());

    // Ordinary dispatch can't carry the provenance, spelled as flags facts
    // or as raw JSON, and the backfill door stamps its own.
    let mut dressed = f.facts();
    dressed.backfill = Some(BackfillFacts {
        provenance: BackfillProvenance::Backfilled,
        backfilled_by: coord(),
        source: BackfillSource::parse("agentctl-list").unwrap(),
        subject: worker(),
        asserted_state: AssertedSubjectState::Listed,
        evidence_refs: vec!["rosters/a.json".into()],
        extra: Default::default(),
    });
    error_named(
        f.store
            .create(&f.m(coord(), 12), Some(id("dressed")), dressed.clone()),
        "named act",
    );
    error_named(
        f.store.create_from_json(
            &f.m(coord(), 13),
            Some(id("dressed-json")),
            serde_json::to_value(&dressed).unwrap(),
        ),
        "named act",
    );
    error_named(
        f.store.backfill(
            &f.mg(coord(), 14, 0),
            Some(id("fenced")),
            f.facts(),
            backfill_request(worker(), AssertedSubjectState::Listed),
        ),
        "nothing to fence",
    );

    let first = f
        .store
        .backfill(
            &manual("backfill-core", coord(), 20),
            Some(id("core")),
            f.facts(),
            backfill_request(worker(), AssertedSubjectState::Listed),
        )
        .unwrap();
    // Exact retry at a later clock, then the same facts under a new operation.
    assert_eq!(
        f.store
            .backfill(
                &manual("backfill-core", coord(), 999),
                Some(id("core")),
                f.facts(),
                backfill_request(worker(), AssertedSubjectState::Listed),
            )
            .unwrap(),
        first
    );
    assert_eq!(f.store.events(None).unwrap().len(), 1);
    // A different subject, source, or pointer list under the spent operation
    // is a different act, and so is an ordinary dispatch of the same facts.
    for request in [
        backfill_request(worker2(), AssertedSubjectState::Listed),
        backfill_request(worker(), AssertedSubjectState::Archived),
        BackfillRequest {
            source: BackfillSource::parse("roster-command").unwrap(),
            ..backfill_request(worker(), AssertedSubjectState::Listed)
        },
        BackfillRequest {
            evidence_refs: vec!["rosters/other.json".into()],
            ..backfill_request(worker(), AssertedSubjectState::Listed)
        },
    ] {
        error_named(
            f.store.backfill(
                &manual("backfill-core", coord(), 30),
                Some(id("core")),
                f.facts(),
                request,
            ),
            "spent-op",
        );
    }
    error_named(
        f.store.create(
            &manual("backfill-core", coord(), 31),
            Some(id("core")),
            f.facts(),
        ),
        "spent-op",
    );

    // One live record per core generation. Terminal work frees the subject,
    // which is how a mistaken assertion gets corrected.
    error_named(
        f.store.backfill(
            &f.m(coord(), 40),
            Some(id("core-again")),
            f.facts(),
            backfill_request(worker(), AssertedSubjectState::Listed),
        ),
        "backfill-subject-already-recorded",
    );
    f.store
        .abandon(
            &f.m(coord(), 50),
            &id("core"),
            "asserted the wrong unit of work",
        )
        .unwrap();
    let corrected = f
        .store
        .backfill(
            &f.m(coord(), 60),
            Some(id("core-again")),
            f.facts(),
            backfill_request(worker(), AssertedSubjectState::Listed),
        )
        .unwrap();
    assert!(corrected.automation_held());

    // A store with no coordinator declared says so rather than letting the
    // first caller become one by asking.
    let bare = Fixture::bare();
    bare.store
        .init(InitRequest {
            partition: PartitionId::parse("p1").unwrap(),
            at: at(0),
            op_id: None,
            scratch_root: None,
            lane_exemptions: Vec::new(),
            outputs: None,
        })
        .unwrap();
    let error = error_named(
        bare.store.backfill(
            &bare.m(coord(), 10),
            Some(id("core")),
            bare.facts(),
            backfill_request(worker(), AssertedSubjectState::Listed),
        ),
        "declares none yet",
    );
    assert!(error.contains("--coordinator-lane"), "{error}");
}

#[test]
fn older_binaries_read_a_backfill_as_unknown_fields_in_known_kinds() {
    // A reader from before this verb existed, written out here rather than
    // borrowed: it knows `created` and `evidence-added`, captures what it
    // doesn't know at every depth, and hashes all of it. A new event kind
    // would have failed this deserialize instead, losing the assignment and
    // fencing every mutation in the store behind an unreadable event.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct OldFacts {
        partition: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    }
    #[derive(serde::Serialize, serde::Deserialize)]
    #[serde(tag = "kind", content = "payload", rename_all = "kebab-case")]
    enum OldKind {
        Created {
            facts: OldFacts,
            #[serde(flatten)]
            extra: Map<String, Value>,
        },
        EvidenceAdded {
            evidence: Value,
            #[serde(flatten)]
            extra: Map<String, Value>,
        },
    }
    #[derive(serde::Serialize, serde::Deserialize)]
    struct OldEvent {
        event: OldKind,
        hash: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    }

    let f = Fixture::new();
    f.backfilled("core");
    f.store
        .backfill_decision(
            &manual("decide-core", coord(), 30),
            &id("core"),
            "the handoff agrees",
            vec!["handoffs/core.md".into()],
        )
        .unwrap();
    let events = f.store.events(Some(&id("core"))).unwrap();
    assert_eq!(
        events.iter().map(|e| e.event.name()).collect::<Vec<_>>(),
        ["created", "evidence-added"]
    );
    for event in &events {
        let old: OldEvent = serde_json::from_value(serde_json::to_value(event).unwrap()).unwrap();
        assert_eq!(
            canonical_hash(&serde_json::to_value(&old).unwrap()),
            event.hash,
            "an older reader dropped something the hash covers in {}",
            event.event.name()
        );
        match &old.event {
            OldKind::Created { facts, .. } => {
                assert_eq!(facts.extra["backfill"]["provenance"], "backfilled");
                assert_eq!(facts.extra["backfill"]["subject"]["lane"], "w1");
            }
            OldKind::EvidenceAdded { extra, .. } => {
                assert_eq!(
                    extra["backfill_decision"]["evidence_refs"][0],
                    "handoffs/core.md"
                );
            }
        }
    }

    // Unknown fields inside the new records survive too, and editing the
    // evidence a backfill stands on breaks its hash instead of passing.
    let mut created = events[0].clone();
    if let EventKind::Created { facts, .. } = &mut created.event {
        facts
            .backfill
            .as_mut()
            .unwrap()
            .extra
            .insert("future_hint".into(), serde_json::json!({"n": 1}));
    }
    created.seal().unwrap();
    let round_trip: Event =
        serde_json::from_value(serde_json::to_value(&created).unwrap()).unwrap();
    assert_eq!(round_trip, created);
    let mut tampered = created.clone();
    if let EventKind::Created { facts, .. } = &mut tampered.event {
        facts.backfill.as_mut().unwrap().evidence_refs = vec!["rosters/forged.json".into()];
    }
    let folded = fold_events(vec![tampered]);
    assert!(folded.assignments.is_empty());
    assert_eq!(folded.conflicts[0].name, "altered-event-hash");
}

#[test]
fn a_claim_an_older_binary_admitted_verifies_nothing() {
    // Preservation isn't enforcement. A binary that doesn't know the hold
    // lists backfilled work as ready, claims it for anybody, and accepts a
    // finish over that claim. This fold is where that stops being true, and
    // it's the reason verification is derived here rather than stamped by
    // whichever door happened to admit the claim.
    let f = Fixture::new();
    f.backfill_with("core", worker(), AssertedSubjectState::Archived, |facts| {
        facts.allocations = vec![AllocationId::parse("scratch-core").unwrap()];
    });
    let created = f.store.events(None).unwrap()[0].clone();

    let mut claim = f.craft(&created, "old-claim");
    claim.actor = worker2();
    claim.claim_generation = ClaimGeneration(1);
    claim.causal_predecessors = Some(vec![created.event_id.clone()]);
    claim.event = EventKind::Claimed {
        claim: Box::new(Claim {
            schema: CLAIM_SCHEMA.into(),
            assignment_id: id("core"),
            holder: Some(worker2()),
            generation: ClaimGeneration(1),
            claimed_at: Some(at(20)),
            until: Some(at(3_620)),
            op_id: OpId::parse("old-claim").unwrap(),
            extra: Default::default(),
        }),
        to_state: Some(State::Working),
        extra: Default::default(),
    };
    claim.seal().unwrap();
    f.hand_write(&claim);
    let view = f.store.show(&id("core")).unwrap();
    assert_eq!(view.state, State::Working, "the claim applies as a claim");
    assert!(view.automation_held(), "and verifies nothing");

    // This binary's finish door refuses it, and so does the fold when the
    // older binary already wrote an accepted finish.
    let mut request = finish_request("d1");
    request.deliverables = Vec::new();
    request.non_code_output = Some("reports/core.md".into());
    let outcome = f
        .store
        .report_finished(&f.mg(worker2(), 30, 1), &id("core"), request.clone())
        .unwrap();
    assert!(!outcome.accepted);
    assert!(outcome
        .refusals
        .iter()
        .any(|r| r.starts_with("backfill-verification:")));

    let mut finish = f.craft(&created, "old-finish");
    finish.actor = worker2();
    finish.claim_generation = ClaimGeneration(1);
    finish.event = EventKind::FinishClaimed {
        request,
        guards: Vec::new(),
        accepted: true,
        refusals: Vec::new(),
        extra: Default::default(),
    };
    finish.seal().unwrap();
    f.hand_write(&finish);
    let view = f.store.show(&id("core")).unwrap();
    assert_eq!(view.state, State::Working);
    assert!(view.finish.is_none() && view.automation_held());
    assert!(conflict_names(&f).contains(&"backfill-unverified-finish".to_owned()));
    assert_eq!(
        f.store.recycle_plan(&id("core")).unwrap().entries[0].action,
        "keep"
    );
    assert!(f.scratch.join("scratch-core").is_dir());

    // Reviewing that record is what a decision is for, even in this state.
    let decided = f
        .store
        .backfill_decision(
            &manual("decide-core", coord(), 60),
            &id("core"),
            "an older binary claimed it; the handoff says the salvage is real",
            vec!["handoffs/core.md".into()],
        )
        .unwrap();
    assert!(!decided.automation_held());
    assert_eq!(decided.state, State::Working);
}

#[test]
fn fold_quarantines_a_backfill_or_decision_no_door_substantiated() {
    let f = Fixture::new();
    f.backfilled("core");
    let created = f.store.events(None).unwrap()[0].clone();
    // No evidence, and provenance naming somebody other than the actor.
    for (name, op, change) in [("bare", "hand-bare", 0), ("forged", "hand-forged", 1)] {
        let mut event = f.craft(&created, op);
        event.assignment_id = id(name);
        event.sequence = Some(Sequence(f.next_sequence()));
        if let EventKind::Created { facts, .. } = &mut event.event {
            let backfill = facts.backfill.as_mut().unwrap();
            if change == 0 {
                backfill.evidence_refs = Vec::new();
            } else {
                backfill.backfilled_by = worker();
            }
        }
        event.seal().unwrap();
        f.hand_write(&event);
    }
    let names: Vec<String> = f
        .store
        .list()
        .unwrap()
        .into_iter()
        .map(|v| v.assignment_id.to_string())
        .collect();
    assert_eq!(names, ["core"]);
    assert_eq!(
        conflict_names(&f)
            .iter()
            .filter(|n| *n == "backfill-unsubstantiated")
            .count(),
        2
    );

    // A decision with no evidence, and one on ordinary work, lift nothing.
    f.dispatch("ordinary");
    for (name, op, refs) in [
        ("core", "hand-decide-bare", Vec::new()),
        ("ordinary", "hand-decide-ordinary", vec!["h.md".into()]),
    ] {
        let mut event = f.craft(&created, op);
        event.assignment_id = id(name);
        event.sequence = Some(Sequence(f.next_sequence()));
        event.claim_generation = ClaimGeneration(0);
        event.event = EventKind::EvidenceAdded {
            evidence: note(&format!("e-{op}"), "backfill-decision", "trust me"),
            backfill_decision: Some(BackfillDecision {
                decided_by: coord(),
                reason: "trust me".into(),
                evidence_refs: refs,
                extra: Default::default(),
            }),
            extra: Default::default(),
        };
        event.seal().unwrap();
        f.hand_write(&event);
    }
    assert!(f.store.show(&id("core")).unwrap().automation_held());
    assert_eq!(
        conflict_names(&f)
            .iter()
            .filter(|n| *n == "backfill-decision-unsubstantiated")
            .count(),
        2
    );
}

#[test]
fn ordinary_recovery_applies_once_the_subject_has_verified() {
    // Only the front of the recovery is narrow. Work the subject verified
    // and then gave up shouldn't be stranded with one dead session, so
    // release, reclaim, and takeover go back to being ordinary.
    let f = Fixture::new();
    f.backfilled("core");
    f.store
        .claim(&f.m(worker(), 20), &id("core"), 3_600)
        .unwrap();
    f.store
        .release_claim(&f.mg(worker(), 30, 1), &id("core"), "session ending")
        .unwrap();
    let view = f.store.show(&id("core")).unwrap();
    assert_eq!(view.state, State::Queued);
    assert!(!view.automation_held());
    assert!(f
        .store
        .ready()
        .unwrap()
        .iter()
        .any(|v| v.assignment_id == id("core")));
    f.store
        .claim(&f.m(worker2(), 40), &id("core"), 3_600)
        .unwrap();
    let taken = f
        .store
        .takeover(
            &f.m(actor("w3", "digest-w3"), 10_000),
            &id("core"),
            ClaimGeneration(2),
            3_600,
        )
        .unwrap();
    assert_eq!(taken.claim_generation(), ClaimGeneration(3));
    // The first verified claim is the one history keeps.
    assert_eq!(
        taken
            .backfill_verification
            .as_ref()
            .unwrap()
            .verified_claim
            .as_ref()
            .unwrap()
            .claim_generation,
        ClaimGeneration(1)
    );

    // A reopening doesn't put the hold back either, because what was
    // verified was the record rather than one life of it.
    f.store
        .abandon(&f.m(coord(), 10_100), &id("core"), "superseded")
        .unwrap();
    let reopened = f
        .store
        .reopen(&f.m(coord(), 10_200), &id("core"), "the work came back")
        .unwrap();
    assert_eq!(reopened.epoch, Epoch(2));
    assert!(!reopened.automation_held());
}

#[test]
fn subject_takeover_verifies_and_a_losing_decision_quarantines() {
    // An older binary's paperwork claim, expired: the subject taking its own
    // work back is a verified claim, and nobody else may take it over.
    let f = Fixture::new();
    f.backfilled("core");
    let created = f.store.events(None).unwrap()[0].clone();
    let mut claim = f.craft(&created, "old-claim");
    claim.actor = worker2();
    claim.claim_generation = ClaimGeneration(1);
    claim.event = EventKind::Claimed {
        claim: Box::new(Claim {
            schema: CLAIM_SCHEMA.into(),
            assignment_id: id("core"),
            holder: Some(worker2()),
            generation: ClaimGeneration(1),
            claimed_at: Some(at(20)),
            until: Some(at(100)),
            op_id: OpId::parse("old-claim").unwrap(),
            extra: Default::default(),
        }),
        to_state: Some(State::Working),
        extra: Default::default(),
    };
    claim.seal().unwrap();
    f.hand_write(&claim);
    error_named(
        f.store.takeover(
            &f.m(actor("w3", "digest-w3"), 200),
            &id("core"),
            ClaimGeneration(1),
            3_600,
        ),
        "wrong holder",
    );
    let taken = f
        .store
        .takeover(&f.m(worker(), 201), &id("core"), ClaimGeneration(1), 3_600)
        .unwrap();
    assert!(!taken.automation_held());
    assert_eq!(
        taken
            .backfill_verification
            .as_ref()
            .unwrap()
            .verified_claim
            .as_ref()
            .unwrap()
            .claim_generation,
        ClaimGeneration(2)
    );

    // Two machines from one base: one where the subject claims its work, one
    // where a coordinator decides it and another lane salvages it. The claims
    // compete, and the decision belongs to the lineage that didn't stand —
    // it's authority, so it doesn't replay the way ordinary evidence does.
    let a = Fixture::new();
    a.backfilled("core");
    let b = clone_store(&a);
    a.store
        .claim(&manual("claim-a", worker(), 20), &id("core"), 3_600)
        .unwrap();
    b.store
        .backfill_decision(
            &manual("decide-b", coord(), 20),
            &id("core"),
            "the subject looks gone from here",
            vec!["handoffs/core.md".into()],
        )
        .unwrap();
    b.store
        .claim(&manual("claim-b", worker2(), 30), &id("core"), 3_600)
        .unwrap();
    b.store
        .add_evidence(
            &manualg("ev-b", worker2(), 40, 1),
            &id("core"),
            note("e-b", "note", "b"),
        )
        .unwrap();
    merge_records(&b, &a);
    let frozen = a.store.show(&id("core")).unwrap();
    assert!(frozen.merge_conflict.is_some(), "{frozen:?}");
    error_named(
        a.store.backfill_decision(
            &manual("decide-frozen", coord(), 50),
            &id("core"),
            "while it's frozen",
            vec!["handoffs/core.md".into()],
        ),
        "merge-claim-conflict",
    );
    let resolved = a
        .store
        .resolve_merge(
            &manual("resolve-core", coord(), 60),
            &id("core"),
            &OpId::parse("claim-a").unwrap(),
            3_600,
            "the subject had it all along",
        )
        .unwrap();
    let verification = resolved.backfill_verification.as_ref().unwrap();
    assert!(verification.verified_claim.is_some());
    assert!(
        verification.person_decision.is_none(),
        "a decision from the losing lineage lifted the hold: {verification:?}"
    );
    assert!(
        resolved
            .evidence
            .iter()
            .any(|e| e.evidence_id.as_str() == "e-b"),
        "ordinary evidence from that lineage is still evidence"
    );
    assert!(conflict_names(&a).contains(&"merge-quarantined-event".to_owned()));
}

#[test]
fn redaction_cleans_backfill_pointers_it_can_reproduce() {
    // The doors refuse an absolute pointer today, so this crafts the record
    // a binary from before the rule would have admitted: the same fingerprint
    // over the absolute payload, then a fresh seal.
    let f = Fixture::new();
    f.store
        .backfill(
            &manual("backfill-core", coord(), 10),
            Some(id("core")),
            f.facts(),
            backfill_request(worker(), AssertedSubjectState::Listed),
        )
        .unwrap();
    f.store
        .backfill_decision(
            &manual("decide-core", coord(), 30),
            &id("core"),
            "the handoff agrees",
            vec!["handoffs/core.md".into()],
        )
        .unwrap();
    let mut named = Vec::new();
    for op in ["backfill-core", "decide-core"] {
        let mut event = f
            .store
            .events(None)
            .unwrap()
            .into_iter()
            .find(|e| e.op_id.as_str() == op)
            .unwrap();
        match &mut event.event {
            EventKind::Created { facts, .. } => {
                facts.backfill.as_mut().unwrap().evidence_refs =
                    vec!["/home/someone/secret/roster.json".into()];
                event.op_fingerprint = super::store::creation_fingerprint(
                    &manual(op, coord(), 10),
                    &event.assignment_id,
                    facts,
                );
            }
            EventKind::EvidenceAdded {
                backfill_decision: Some(decision),
                ..
            } => {
                decision.evidence_refs = vec!["/home/someone/secret/handoff.md".into()];
                event.op_fingerprint = super::store::backfill_decision_fingerprint(
                    &manual(op, coord(), 30),
                    &event.assignment_id,
                    decision,
                );
            }
            other => panic!("{} wasn't one of the two", other.name()),
        }
        event.seal().unwrap();
        f.hand_write(&event);
        named.push(event.event_id.clone());
    }
    // Reading doesn't judge what the door refused to store, and the inventory
    // doesn't quietly exclude the newest pointers.
    assert!(!f.store.show(&id("core")).unwrap().automation_held());
    let inventory = f
        .store
        .redact(&manual("redact-look", coord(), 100), &[], false, false)
        .unwrap();
    let fields: Vec<&str> = inventory
        .events
        .iter()
        .flat_map(|e| e.changes.iter().map(|c| c.field.as_str()))
        .collect();
    assert!(
        fields.contains(&"facts.backfill.evidence_refs[0]"),
        "{fields:?}"
    );
    assert!(
        fields.contains(&"backfill_decision.evidence_refs[0]"),
        "{fields:?}"
    );
    f.store
        .redact(&manual("redact-1", coord(), 101), &named, true, true)
        .unwrap();
    let view = f.store.show(&id("core")).unwrap();
    assert_eq!(
        view.facts.backfill.as_ref().unwrap().evidence_refs,
        ["redacted-local-path/roster.json"]
    );
    assert_eq!(
        view.backfill_verification
            .as_ref()
            .unwrap()
            .person_decision
            .as_ref()
            .unwrap()
            .evidence_refs,
        ["redacted-local-path/handoff.md"]
    );
    assert!(!view.automation_held());
}

// ---- Round 4 must-fixes --------------------------------------------------

impl Fixture {
    fn claim_file(&self, name: &str) -> PathBuf {
        self.store
            .root()
            .join("claims")
            .join(format!("{name}.json"))
    }
    fn event_files(&self, name: &str) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> =
            fs::read_dir(self.store.root().join("records").join(name).join("events"))
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .collect();
        files.sort();
        files
    }
}

#[test]
fn r4_must1_a_newer_claim_file_survives_the_refusal_and_keeps_refusing() {
    let f = Fixture::new();
    f.working("a");
    let path = f.claim_file("a");
    let mut claim: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    claim["schema"] = "mb-assignment-claim/2".into();
    claim["generation"] = 99.into();
    let newer = serde_json::to_string_pretty(&claim).unwrap();
    fs::write(&path, &newer).unwrap();
    for attempt in 0..3 {
        let error = f
            .store
            .add_evidence(
                &f.m(coord(), 40 + attempt),
                &id("a"),
                Evidence {
                    evidence_id: EvidenceId::parse(&format!("e{attempt}")).unwrap(),
                    kind: EvidenceKind::parse("note").unwrap(),
                    reference: String::new(),
                    text: "x".into(),
                    supersedes: None,
                    extra: Default::default(),
                },
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("mb-assignment-claim/2"),
            "attempt {attempt} should refuse the newer claim by name: {error}"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            newer,
            "attempt {attempt} rewrote the claim file it refused over"
        );
    }
}

#[test]
fn r4_must1_a_torn_claim_event_keeps_the_claim_file_that_names_the_holder() {
    let f = Fixture::new();
    f.working("a");
    let path = f.claim_file("a");
    let before = fs::read_to_string(&path).unwrap();
    // Tear the claimed event the way a crash mid-write leaves it.
    let claimed = f
        .event_files("a")
        .into_iter()
        .find(|p| fs::read_to_string(p).unwrap().contains("\"claimed\""))
        .expect("the claimed event");
    let text = fs::read_to_string(&claimed).unwrap();
    fs::write(&claimed, &text[..text.len() / 2]).unwrap();
    let error = f
        .store
        .claim(&f.m(worker2(), 50), &id("a"), 3_600)
        .unwrap_err()
        .to_string();
    assert!(error.contains("can't read"), "{error}");
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        before,
        "the refused claim deleted the only readable record of the holder"
    );
    // And the next mutation refuses again instead of finding the fence gone.
    assert!(f.store.claim(&f.m(worker2(), 51), &id("a"), 3_600).is_err());
    assert!(path.exists());
}

#[test]
fn r4_must1_a_lagging_projection_still_repairs_when_the_journal_reads() {
    let f = Fixture::new();
    f.working("a");
    let path = f.claim_file("a");
    let before = fs::read_to_string(&path).unwrap();
    fs::remove_file(&path).unwrap();
    // A readable journal explains the missing file completely, so the next
    // mutation puts it back and goes on.
    f.coord_evidence("a", "e1", "note");
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

/// Two machines each create `x`, with different writable sets and
/// allocations, and the first machine claims it and carries on. Returns
/// the merged store (the first machine's copy) after both directions.
fn competing_creations() -> (Fixture, Fixture) {
    let f = Fixture::new();
    let g = clone_store(&f);
    let facts_with = |f: &Fixture, prefix: &str, allocation: &str| {
        let mut facts = f.facts();
        facts.writable_set = Some(WritableSet {
            prefixes: vec![prefix.to_owned()],
            byte_bound: None,
            lease_until: None,
            extra: Default::default(),
        });
        facts.allocations = vec![AllocationId::parse(allocation).unwrap()];
        facts
    };
    // The first machine dispatches unrelated work first, so its creation
    // of `x` sits at a higher sequence than the other machine's.
    f.store
        .create(&manual("unrelated-f", coord(), 5), Some(id("u")), f.facts())
        .unwrap();
    f.store
        .create(
            &manual("create-f", coord(), 10),
            Some(id("x")),
            facts_with(&f, "src-a", "s-a"),
        )
        .unwrap();
    f.store
        .claim(&manual("claim-f", worker(), 20), &id("x"), 3_600)
        .unwrap();
    g.store
        .create(
            &manual("create-g", coord(), 10),
            Some(id("x")),
            facts_with(&g, "src-b", "s-b"),
        )
        .unwrap();
    merge_records(&g, &f);
    merge_records(&f, &g);
    (f, g)
}

#[test]
fn r4_must2_two_creations_with_different_facts_freeze_the_assignment() {
    let (f, g) = competing_creations();
    for side in [&f, &g] {
        let view = side.store.show(&id("x")).unwrap();
        let merge = view
            .merge_conflict
            .as_ref()
            .expect("different creation facts must freeze the assignment");
        assert!(merge.over_creation(), "{merge:?}");
        let mut ops: Vec<&str> = merge.contenders.iter().map(|c| c.op_id.as_str()).collect();
        ops.sort();
        assert_eq!(ops, ["create-f", "create-g"]);
        // The coin flip is gone: the claim isn't presented as held, the
        // work isn't ready, and no door moves it.
        assert!(view.active_claim().is_none(), "{view:?}");
        assert!(!side
            .store
            .ready()
            .unwrap()
            .iter()
            .any(|v| v.assignment_id == id("x")));
        assert!(conflict_names(side).contains(&"merge-creation-conflict".to_owned()));
    }
    // The holder's next mutation, a coordinator verb, and a fresh claim all
    // refuse by the creation conflict's name.
    error_named(
        f.store
            .claim(&manual("claim-late", worker2(), 60), &id("x"), 3_600),
        "merge-creation-conflict",
    );
    error_named(
        f.store.add_evidence(
            &manualg("ev-holder", worker(), 61, 1),
            &id("x"),
            note("e1", "note", "holder"),
        ),
        "merge-creation-conflict",
    );
    error_named(
        f.store
            .close(&manual("close-x", coord(), 62), &id("x"), "accepted"),
        "merge-creation-conflict",
    );
    // Independent work keeps moving.
    f.store
        .create(&manual("dispatch-z", coord(), 63), Some(id("z")), f.facts())
        .unwrap();
}

#[test]
fn r4_must2_the_coordinator_chooses_the_creation_and_its_lineage_follows() {
    // Winner: the creation the claim sits under. The claim survives, fenced.
    let (f, _g) = competing_creations();
    let view = f
        .store
        .resolve_merge(
            &manual("resolve-x", coord(), 70),
            &id("x"),
            &OpId::parse("create-f").unwrap(),
            3_600,
            "the first machine's dispatch matched what its worker ran",
        )
        .unwrap();
    assert!(view.merge_conflict.is_none());
    assert_eq!(
        view.facts.writable_set.as_ref().unwrap().prefixes,
        ["src-a"]
    );
    assert_eq!(
        view.facts.allocations,
        [AllocationId::parse("s-a").unwrap()]
    );
    assert_eq!(holder_lane(&view).as_deref(), Some("w1"));
    assert_eq!(view.claim_generation(), ClaimGeneration(2));
    assert!(conflict_names(&f).contains(&"merge-quarantined-event".to_owned()));

    // Winner: the other creation. The claim was predicated on facts that
    // didn't stand, so it quarantines and the work is queued under the
    // winner's facts, with both old tokens fenced.
    let (f, g) = competing_creations();
    let view = f
        .store
        .resolve_merge(
            &manual("resolve-x", coord(), 70),
            &id("x"),
            &OpId::parse("create-g").unwrap(),
            3_600,
            "the other machine's facts are the ones we meant",
        )
        .unwrap();
    assert!(view.merge_conflict.is_none());
    assert_eq!(
        view.facts.writable_set.as_ref().unwrap().prefixes,
        ["src-b"]
    );
    assert_eq!(
        view.facts.allocations,
        [AllocationId::parse("s-b").unwrap()]
    );
    assert_eq!(view.state, State::Queued);
    assert!(view.active_claim().is_none(), "{view:?}");
    assert!(view.claim_generation().get() >= 2);
    // The same merged journal reads the same on the other machine.
    merge_records(&f, &g);
    assert_eq!(
        g.store.show(&id("x")).unwrap(),
        f.store.show(&id("x")).unwrap()
    );
}

#[test]
fn r4_must2_creations_that_agree_on_every_fact_stay_a_harmless_duplicate() {
    let f = Fixture::new();
    let g = clone_store(&f);
    f.store
        .create(&manual("create-f", coord(), 10), Some(id("y")), f.facts())
        .unwrap();
    g.store
        .create(&manual("create-g", coord(), 10), Some(id("y")), g.facts())
        .unwrap();
    merge_records(&g, &f);
    let view = f.store.show(&id("y")).unwrap();
    assert!(view.merge_conflict.is_none(), "{view:?}");
    assert!(conflict_names(&f).contains(&"duplicate-created".to_owned()));
    // And the work is still dispatchable.
    f.store
        .claim(&manual("claim-y", worker(), 20), &id("y"), 3_600)
        .unwrap();
}

#[test]
fn r4_must5_recycle_records_a_removal_that_outran_its_journal_write() {
    let f = Fixture::new();
    f.dispatch_allocated("a", &["scratch-one", "scratch-two"]);
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    f.completed("a", "d1");
    f.close("a");
    // The state a crash leaves between the delete and the journal write:
    // finished and harvested, one allocation gone, no event naming it.
    fs::remove_dir_all(f.scratch.join("scratch-one")).unwrap();
    let before = f.store.events(Some(&id("a"))).unwrap().len();
    assert!(f
        .store
        .show(&id("a"))
        .unwrap()
        .recycled_allocations
        .is_empty());

    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert!(plan.safe, "{plan:?}");
    let absent = plan
        .entries
        .iter()
        .find(|e| e.allocation_id.as_str() == "scratch-one")
        .unwrap();
    assert_eq!(absent.action, "absent", "{absent:?}");

    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(
        report.removed,
        vec![
            AllocationId::parse("scratch-one").unwrap(),
            AllocationId::parse("scratch-two").unwrap()
        ],
        "{report:?}"
    );
    assert!(report.kept.is_empty(), "{report:?}");
    let recorded = f.store.show(&id("a")).unwrap().recycled_allocations;
    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert_eq!(f.store.events(Some(&id("a"))).unwrap().len(), before + 1);

    // Running it again changes nothing: both are recorded and gone.
    let again = f.store.recycle(&f.m(coord(), 61), &id("a"), None).unwrap();
    assert!(
        again.removed.is_empty() && again.kept.is_empty(),
        "{again:?}"
    );
    assert_eq!(f.store.events(Some(&id("a"))).unwrap().len(), before + 1);
}

#[test]
fn r4_must5_an_absent_directory_is_not_recorded_while_the_work_is_unfinished() {
    let f = Fixture::new();
    f.dispatch_allocated("a", &["scratch-one"]);
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    fs::remove_dir_all(f.scratch.join("scratch-one")).unwrap();
    // Working, not terminal: every other bar still applies, so a vanished
    // directory is kept by name rather than recorded as a recycle.
    let report = f.store.recycle(&f.m(coord(), 60), &id("a"), None).unwrap();
    assert!(report.removed.is_empty(), "{report:?}");
    assert!(f
        .store
        .show(&id("a"))
        .unwrap()
        .recycled_allocations
        .is_empty());
}

#[test]
fn r4_cold_renew_extends_a_lease_and_never_shortens_it() {
    let f = Fixture::new();
    f.dispatch("a");
    f.store.claim(&f.m(worker(), 20), &id("a"), 14_400).unwrap();
    let ends = f
        .store
        .show(&id("a"))
        .unwrap()
        .claim
        .unwrap()
        .until
        .unwrap();
    let before = f.store.events(Some(&id("a"))).unwrap().len();

    // A heartbeat asking for ten seconds leaves the four hours alone and
    // writes nothing, so nobody can take the work at T0+16.
    let view = f
        .store
        .renew(&f.held("a", worker(), 30), &id("a"), 10)
        .unwrap();
    assert_eq!(view.claim.as_ref().unwrap().until, Some(ends));
    assert_eq!(f.store.events(Some(&id("a"))).unwrap().len(), before);
    assert!(f
        .store
        .takeover(&f.m(worker2(), 45), &id("a"), ClaimGeneration(1), 3_600)
        .is_err());

    // A renewal that really extends still lands. The refused takeover above
    // is the one journaled refusal in between.
    let refused = f.store.events(Some(&id("a"))).unwrap().len();
    assert_eq!(refused, before + 1);
    let longer = f
        .store
        .renew(&f.held("a", worker(), 50), &id("a"), 20_000)
        .unwrap();
    assert!(longer.claim.unwrap().until.unwrap() > ends);
    assert_eq!(f.store.events(Some(&id("a"))).unwrap().len(), refused + 1);
}

#[test]
fn r4_cold_a_retry_loop_of_refused_claims_journals_one_refusal() {
    let f = Fixture::new();
    f.working("a");
    let before = f.store.events(Some(&id("a"))).unwrap().len();
    for attempt in 0..25 {
        error_named(
            f.store
                .claim(&f.m(worker2(), 30 + attempt), &id("a"), 3_600),
            "duplicate-claim",
        );
    }
    assert_eq!(
        f.store.events(Some(&id("a"))).unwrap().len(),
        before + 1,
        "25 identical refusals must be one fact, not 25 events folded by every later command"
    );
    // A different lane is a different fact, and so is a renewed lease.
    let w3 = actor("w3", "digest-w3");
    error_named(
        f.store.claim(&f.m(w3, 60), &id("a"), 3_600),
        "duplicate-claim",
    );
    assert_eq!(f.store.events(Some(&id("a"))).unwrap().len(), before + 2);
    f.store
        .renew(&f.held("a", worker(), 70), &id("a"), 7_200)
        .unwrap();
    error_named(
        f.store.claim(&f.m(worker2(), 80), &id("a"), 3_600),
        "duplicate-claim",
    );
    assert_eq!(f.store.events(Some(&id("a"))).unwrap().len(), before + 4);
}

fn queued_evidence(op: &str, assignment: &str, text: &str) -> OfflineIntent {
    OfflineIntent {
        schema: OUTBOX_SCHEMA.into(),
        op_id: OpId::parse(op).unwrap(),
        assignment_id: id(assignment),
        actor: coord(),
        recorded_at: at(30),
        expected_claim_generation: None,
        action: OfflineAction::Evidence(note("e1", "note", text)),
        extra: Default::default(),
    }
}

#[test]
fn r4_op_ids_are_one_namespace_across_the_journal_and_the_outbox() {
    let f = Fixture::new();
    f.dispatch("a");
    // Queue first: a direct mutation under that id is refused rather than
    // spent out from under the intent, and flush still admits the intent.
    f.store
        .outbox_queue(queued_evidence("o1", "a", "queued"))
        .unwrap();
    error_named(
        f.store.add_evidence(
            &manual("o1", coord(), 31),
            &id("a"),
            note("e2", "note", "direct"),
        ),
        "o1",
    );
    assert_eq!(
        f.store.outbox_list().unwrap().len(),
        1,
        "the intent stayed queued"
    );
    let report = f.store.outbox_flush().unwrap();
    assert_eq!(report.admitted.len(), 1, "{report:?}");
    assert!(f.store.outbox_list().unwrap().is_empty());
    assert_eq!(f.store.show(&id("a")).unwrap().evidence[0].text, "queued");

    // Journal first: queueing under an id an admitted event already spent
    // is refused at the door, not discovered by flush later.
    f.store
        .add_evidence(
            &manual("o2", coord(), 40),
            &id("a"),
            note("e3", "note", "direct"),
        )
        .unwrap();
    error_named(
        f.store.outbox_queue(queued_evidence("o2", "a", "late")),
        "o2",
    );
    assert!(f.store.outbox_list().unwrap().is_empty());
}

/// The recycle section's walk budget, shared across everything one recycle
/// reads (`super::walk`). Every tree below fits the budget by itself, which
/// is the case a per-tree bound passed; together they don't.
impl Fixture {
    fn with_walk_limits(mut self, limits: WalkLimits) -> Self {
        self.store = AssignmentStore::new(self.beads.clone()).with_walk_limits(limits);
        self
    }
    /// An assignment that is finished, collected, and closed, with
    /// `files` plain files written into every allocation and build tree it
    /// declared, ready for a recycle plan.
    fn recyclable(&self, name: &str, allocations: &[&str], trees: &[&str], files: usize) {
        self.dispatch_with(name, |facts| {
            facts.allocations = allocations
                .iter()
                .map(|a| AllocationId::parse(a).unwrap())
                .collect();
            if !trees.is_empty() {
                facts.build_output = Some(BuildOutput {
                    directories: trees.iter().map(|t| BuildDirectory::new(*t)).collect(),
                    byte_bound: 64 * 1024 * 1024,
                    extra: Default::default(),
                });
            }
        });
        self.claim_worker(name);
        for allocation in allocations {
            for n in 0..files {
                let path = self.scratch.join(allocation).join(format!("out-{n}.txt"));
                fs::write(path, format!("{allocation} {n}\n").repeat(40)).unwrap();
            }
        }
        for tree in trees {
            for n in 0..files {
                self.write_work(&format!("{tree}/out-{n}.o"), "object");
            }
        }
        if !trees.is_empty() {
            assert!(self.check(worker(), name, 25, &[]).passed);
        }
        let outcome = self.finish_build(name);
        assert!(outcome.accepted, "{}", outcome.projection);
        self.close(name);
    }
}

#[test]
fn one_recycle_spends_one_content_budget_across_its_allocations() {
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2", "s-3"], &[], 1);
    let marker = fs::metadata(f.scratch.join("s-1/.mb-assignment-allocation.json"))
        .unwrap()
        .len();
    let one = marker + fs::metadata(f.scratch.join("s-1/out-0.txt")).unwrap().len();
    // Room for two allocations and a little over: each is far inside the
    // budget alone, which is all the old per-allocation bound asked.
    let f = f.with_walk_limits(WalkLimits {
        entries: 10_000,
        content_bytes: 2 * one + one / 2,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    let actions: Vec<&str> = plan.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["remove", "remove", "keep"], "{plan:?}");
    assert!(
        plan.entries[2]
            .reasons
            .iter()
            .any(|r| r.contains("content budget")),
        "{:?}",
        plan.entries[2].reasons
    );
    assert!(!plan.safe);
    // Executing rechecks the two it removes under a budget of its own, which
    // the plan's spending doesn't reduce, so the digests the plan covered
    // still match and the third waits for a recycle of its own.
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.removed.len(), 2, "{report:?}");
    assert_eq!(report.kept.len(), 1, "{report:?}");
    assert!(!f.scratch.join("s-1").exists() && !f.scratch.join("s-2").exists());
    assert!(f.scratch.join("s-3").is_dir(), "unsure data is kept");
    // What is left is now a section of its own.
    let again = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(again.entries[2].action, "remove", "{again:?}");
}

#[test]
fn allocations_and_build_trees_spend_one_entry_budget() {
    let f = Fixture::new();
    f.recyclable("a", &["s-1"], &["t-1", "t-2"], 20);
    // The allocation costs about 22 entries and each tree about 21, listed
    // twice (the second pass is what catches a tree growing mid-walk), so
    // the three together come to about 90. 70 admits the allocation and the
    // first tree and not the second, which fits the budget alone.
    let f = f.with_walk_limits(WalkLimits {
        entries: 70,
        content_bytes: 64 * 1024 * 1024,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(plan.entries[0].action, "remove", "{plan:?}");
    assert_eq!(plan.build_output[0].action, "remove", "{plan:?}");
    assert_eq!(plan.build_output[1].action, "keep", "{plan:?}");
    assert!(
        plan.build_output[1]
            .reasons
            .iter()
            .any(|r| r.contains("entry budget")),
        "{:?}",
        plan.build_output[1].reasons
    );
    // A section that ran out says so, and doesn't pass for a tree that moved.
    assert!(
        !plan.build_output[1]
            .reasons
            .iter()
            .any(|r| r.contains("changed while")),
        "{:?}",
        plan.build_output[1].reasons
    );
    // It ran out inside the tree's first listing, after the trees before it
    // spent part of the section, so what the plan knows is that it can't
    // tell, not that a later recycle has the room.
    let reasons = plan.build_output[1].reasons.join("; ");
    assert!(
        reasons.contains("can't tell whether the tree would fit a section of its own")
            && !reasons.contains("has the room")
            && !reasons.contains("no recycle will cover it"),
        "{reasons}"
    );
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.removed, [AllocationId::parse("s-1").unwrap()]);
    assert_eq!(report.build_output_removed.len(), 1, "{report:?}");
    assert!(!f.work_root().join("t-1").exists());
    assert!(
        f.work_root().join("t-2").is_dir(),
        "a tree the budget never covered is kept"
    );
}

#[test]
fn the_check_door_measures_declared_trees_under_one_entry_budget() {
    let f = Fixture::new();
    f.dispatch_build("a", &["t-1", "t-2"], 64 * 1024 * 1024);
    f.claim_worker("a");
    for tree in ["t-1", "t-2"] {
        for n in 0..20 {
            f.write_work(&format!("{tree}/out-{n}.o"), "object");
        }
    }
    // Each tree is about 42 entry visits, so 60 covers one and not both.
    let f = f.with_walk_limits(WalkLimits {
        entries: 60,
        content_bytes: 64 * 1024 * 1024,
    });
    let check = f.check(worker(), "a", 25, &[]);
    assert!(!check.passed, "{check:?}");
    assert!(
        check
            .violations
            .iter()
            .any(|v| v.contains("build-output") && v.contains("entry budget")),
        "{:?}",
        check.violations
    );
    // The check isn't a recycle, so it doesn't talk about one: what the
    // reader needs is what makes the door pass.
    let violation = check.violations.join("; ");
    assert!(
        violation.contains("the door can't pass") && !violation.contains("recycle"),
        "{violation}"
    );
    // The same trees under the production budget measure cleanly, so what
    // failed was the section's bound and not the trees.
    let g = Fixture::new();
    g.dispatch_build("a", &["t-1", "t-2"], 64 * 1024 * 1024);
    g.claim_worker("a");
    for tree in ["t-1", "t-2"] {
        for n in 0..20 {
            g.write_work(&format!("{tree}/out-{n}.o"), "object");
        }
    }
    assert!(g.check(worker(), "a", 25, &[]).passed);
}

#[test]
fn the_finish_door_rewalks_declared_trees_under_one_entry_budget() {
    // The finish door is its own section: it rewalks what the check
    // measured, with a fresh budget, so this is the door itself and not
    // the check door that shares its measuring function.
    let f = Fixture::new();
    f.dispatch_build("a", &["t-1", "t-2"], 64 * 1024 * 1024);
    f.claim_worker("a");
    for tree in ["t-1", "t-2"] {
        for n in 0..20 {
            f.write_work(&format!("{tree}/out-{n}.o"), "object");
        }
    }
    // The check passes under the production budget and records its verdict.
    assert!(f.check(worker(), "a", 25, &[]).passed);
    // About 42 entry visits a tree, so 60 covers one and not both.
    let f = f.with_walk_limits(WalkLimits {
        entries: 60,
        content_bytes: 64 * 1024 * 1024,
    });
    let outcome = f.finish_build("a");
    assert!(!outcome.accepted, "{outcome:?}");
    assert!(
        outcome
            .refusals
            .iter()
            .any(|r| r.contains("entry budget") && r.contains("rewalked at the finish door")),
        "{:?}",
        outcome.refusals
    );
    let refusals = outcome.refusals.join("; ");
    assert!(
        refusals.contains("the door can't pass") && !refusals.contains("recycle"),
        "{refusals}"
    );
}

/// The bytes one allocation holds, the way the plan's content budget counts
/// them for files that aren't sparse.
fn allocation_bytes(f: &Fixture, allocation: &str) -> u64 {
    fs::read_dir(f.scratch.join(allocation))
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum()
}

#[test]
fn an_oversized_first_allocation_doesnt_starve_a_one_line_second() {
    // The cold review's staging at a scale a test can afford: a first
    // allocation holding one file a little over the content budget (the
    // review wrote 2,100 MiB against 2,048), and a second holding a line.
    // The content check refuses before it reads anything, so it spent
    // nothing, yet the second allocation was kept too, plan after plan.
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2"], &[], 1);
    fs::write(f.scratch.join("s-1/big.bin"), vec![7u8; 2100]).unwrap();
    assert!(allocation_bytes(&f, "s-2") < 2048);
    let f = f.with_walk_limits(WalkLimits {
        entries: 10_000,
        content_bytes: 2048,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    let actions: Vec<&str> = plan.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["keep", "remove"], "{plan:?}");
    let reasons = plan.entries[0].reasons.join("; ");
    assert!(
        reasons.contains("bigger than the whole content budget (2048 bytes")
            && reasons.contains("no recycle will cover it"),
        "{reasons}"
    );
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.removed, [AllocationId::parse("s-2").unwrap()]);
    assert_eq!(report.kept.len(), 1, "{report:?}");
    assert!(!f.scratch.join("s-2").exists());
    assert!(
        f.scratch.join("s-1/big.bin").is_file(),
        "the oversized tree is kept, whole"
    );
}

#[test]
fn repeated_recycles_progress_until_only_the_oversized_tree_stays_named() {
    // Oversized first, then two neighbours that fit the section one at a
    // time and not together. Each recycle covers what the budget allows and
    // the next gets the rest, until the one tree no section can cover is
    // all that is left, named, and the same plan keeps saying so.
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2", "s-3"], &[], 1);
    fs::write(f.scratch.join("s-1/big.bin"), vec![7u8; 2100]).unwrap();
    for neighbour in ["s-2", "s-3"] {
        fs::write(f.scratch.join(neighbour).join("more.bin"), vec![3u8; 1100]).unwrap();
    }
    let one = allocation_bytes(&f, "s-2");
    assert!(
        one <= 2048 && 2 * one > 2048,
        "the neighbours were meant to fit one a section: {one} bytes each"
    );
    let f = f.with_walk_limits(WalkLimits {
        entries: 10_000,
        content_bytes: 2048,
    });
    let mut removed = Vec::new();
    for round in 0..4i64 {
        let plan = f.store.recycle_plan(&id("a")).unwrap();
        let report = f
            .store
            .recycle(&f.m(coord(), 60 + round), &id("a"), Some(&plan.plan_hash))
            .unwrap();
        removed.push(
            report
                .removed
                .iter()
                .map(|a| a.as_str().to_owned())
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(
        removed,
        [vec!["s-2"], vec!["s-3"], Vec::<&str>::new(), Vec::new()],
        "each recycle that could cover a neighbour did, and then none had one to cover"
    );
    assert!(f.scratch.join("s-1/big.bin").is_file());
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(plan.entries[0].action, "keep", "{plan:?}");
    assert!(
        plan.entries[0]
            .reasons
            .iter()
            .any(|r| r.contains("bigger than the whole content budget")),
        "{:?}",
        plan.entries[0].reasons
    );
    assert!(
        plan.entries[1..].iter().all(|e| e.action == "absent"),
        "{plan:?}"
    );
}

#[test]
fn files_that_each_fit_but_not_together_are_refused_before_any_is_read() {
    // Charging a file at a time read the first one and refused the second,
    // so the tree spent most of the section and then kept everything behind
    // it. The tree's content is charged once, up front.
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2", "s-3"], &[], 1);
    for name in ["x.bin", "y.bin"] {
        fs::write(f.scratch.join("s-1").join(name), vec![5u8; 1500]).unwrap();
    }
    assert!(allocation_bytes(&f, "s-2") + allocation_bytes(&f, "s-3") <= 2048);
    let f = f.with_walk_limits(WalkLimits {
        entries: 10_000,
        content_bytes: 2048,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    let actions: Vec<&str> = plan.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["keep", "remove", "remove"], "{plan:?}");
    assert!(plan.entries[0].digest.is_none());
}

#[test]
fn a_tree_that_fits_a_fresh_section_is_told_to_wait_for_one() {
    // A tree the section can't take now, because earlier trees spent its
    // room, isn't oversized: the refusal says a later recycle has the room,
    // and the later recycle does.
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2"], &[], 1);
    for neighbour in ["s-1", "s-2"] {
        fs::write(f.scratch.join(neighbour).join("more.bin"), vec![3u8; 1100]).unwrap();
    }
    let f = f.with_walk_limits(WalkLimits {
        entries: 10_000,
        content_bytes: 2048,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    let actions: Vec<&str> = plan.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["remove", "keep"], "{plan:?}");
    let reasons = plan.entries[1].reasons.join("; ");
    assert!(
        reasons.contains("it fits a section of its own, so a recycle covers it once the trees before it that were read have gone")
            && !reasons.contains("no recycle will cover it"),
        "{reasons}"
    );
    // The refusal read nothing and charged no content, but it doesn't claim
    // to have cost nothing: its listing was charged to the entry budget.
    assert!(
        reasons.contains("none of it is charged to the content budget")
            && reasons.contains("listing it spent entries")
            && !reasons.contains("unaffected"),
        "{reasons}"
    );
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.removed, [AllocationId::parse("s-1").unwrap()]);
    let again = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(again.entries[1].action, "remove", "{again:?}");
}

#[test]
fn a_tree_that_is_kept_whatever_it_holds_isnt_walked() {
    // Walking an allocation can't change the answer when the assignment
    // isn't finished, so it spends none of the section: the budget is for
    // work that could end in a removal, not for data nothing was going to
    // remove. Both allocations are kept for the real reason, and neither
    // is blamed on the budget.
    let f = Fixture::new();
    f.dispatch_with("a", |facts| {
        facts.allocations = ["s-1", "s-2"]
            .iter()
            .map(|a| AllocationId::parse(a).unwrap())
            .collect();
    });
    f.claim_worker("a");
    for allocation in ["s-1", "s-2"] {
        for n in 0..30 {
            fs::write(f.scratch.join(allocation).join(format!("out-{n}.txt")), "x").unwrap();
        }
    }
    let f = f.with_walk_limits(WalkLimits {
        entries: 40,
        content_bytes: 64 * 1024 * 1024,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    for entry in &plan.entries {
        assert_eq!(entry.action, "keep", "{plan:?}");
        assert!(entry.digest.is_none(), "{entry:?}");
        let reasons = entry.reasons.join("; ");
        assert!(
            reasons.contains("not terminal in a recyclable way"),
            "{reasons}"
        );
        assert!(!reasons.contains("budget"), "{reasons}");
    }
}

#[test]
fn an_entry_heavy_tree_that_runs_the_section_out_is_named_and_keeps_those_behind_it() {
    // The one starvation that stays, on purpose (`walk`): listing a tree is
    // work done by the time it is refused, so it is charged, and a tree
    // bigger than the whole entry budget uses the section up. It is named
    // as bigger than any section, the data is kept, and the neighbours wait
    // for a person to clear it. Capping what a tree may spend while others
    // wait would also strand honest trees, which the next test shows.
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2"], &[], 1);
    for n in 0..100 {
        fs::write(f.scratch.join("s-1").join(format!("extra-{n}.txt")), "x").unwrap();
    }
    let f = f.with_walk_limits(WalkLimits {
        entries: 60,
        content_bytes: 64 * 1024 * 1024,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    let actions: Vec<&str> = plan.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["keep", "keep"], "{plan:?}");
    assert!(
        plan.entries[0]
            .reasons
            .iter()
            .any(|r| r.contains("bigger than the whole entry budget (60 entries")),
        "{:?}",
        plan.entries[0].reasons
    );
    // The neighbour began with nothing left, so the section can't say
    // whether it fits alone, and it doesn't claim a later recycle will cover
    // it: that needs the tree ahead of it gone.
    let behind = plan.entries[1].reasons.join("; ");
    assert!(
        behind.contains("can't tell whether the tree would fit a section of its own")
            && behind.contains("only once they have gone or shrunk")
            && !behind.contains("has the room")
            && !behind.contains("no recycle will cover it"),
        "{behind}"
    );
    // Repeated recycles don't progress here: the small tree behind an
    // entry-heavy one waits for it, however many times a recycle runs.
    for round in 0..2i64 {
        let again = f.store.recycle_plan(&id("a")).unwrap();
        let report = f
            .store
            .recycle(&f.m(coord(), 60 + round), &id("a"), Some(&again.plan_hash))
            .unwrap();
        assert!(report.removed.is_empty(), "{report:?}");
        assert!(f.scratch.join("s-2/out-0.txt").is_file());
    }
    // Nothing is lost, and once a person clears the oversized tree the
    // neighbour recycles.
    fs::remove_dir_all(f.scratch.join("s-1")).unwrap();
    let after = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(after.entries[1].action, "remove", "{after:?}");
}

#[test]
fn two_honest_trees_that_each_need_most_of_the_section_recycle_one_per_recycle() {
    // Why a tree isn't capped at a share of the section while others wait:
    // two build trees that each fit alone and are each more than half of it
    // would never recycle. Walked in declared order, one goes per recycle.
    let f = Fixture::new();
    f.recyclable("a", &[], &["t-1", "t-2"], 20);
    // About 42 entry visits a tree, listed twice, against a section of 70.
    let f = f.with_walk_limits(WalkLimits {
        entries: 70,
        content_bytes: 64 * 1024 * 1024,
    });
    let first = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(first.build_output[0].action, "remove", "{first:?}");
    assert_eq!(first.build_output[1].action, "keep", "{first:?}");
    // The second tree's first listing finished, so the section knows what
    // it costs and that a section of its own holds both listings.
    let reasons = first.build_output[1].reasons.join("; ");
    assert!(
        reasons.contains("listing it twice takes more entries than the trees before it left")
            && reasons.contains("though a section of its own (70 entries) holds both listings")
            && !reasons.contains("can't tell"),
        "{reasons}"
    );
    f.store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&first.plan_hash))
        .unwrap();
    assert!(!f.work_root().join("t-1").exists());
    assert!(f.work_root().join("t-2").is_dir());
    let second = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(second.build_output[1].action, "remove", "{second:?}");
    f.store
        .recycle(&f.m(coord(), 61), &id("a"), Some(&second.plan_hash))
        .unwrap();
    assert!(!f.work_root().join("t-2").exists());
}

#[test]
fn a_content_refusal_then_an_entry_refusal_leave_the_trees_behind_named_for_what_is_known() {
    // The review's staging at a scale a test can afford: a content-oversized
    // first allocation, an entry-oversized second, and a small third, at 60
    // entries and 2,048 bytes. The first spends three entries before its
    // content refusal, the second runs out of what is left, and the third
    // begins with nothing. The second and third both used to read "a recycle
    // after those have gone has the room", though the first isn't going and
    // the second still wouldn't fit alone if a person cleared it.
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2", "s-3"], &[], 1);
    fs::write(f.scratch.join("s-1/big.bin"), vec![7u8; 2100]).unwrap();
    for n in 0..100 {
        fs::write(f.scratch.join("s-2").join(format!("extra-{n}.txt")), "x").unwrap();
    }
    let f = f.with_walk_limits(WalkLimits {
        entries: 60,
        content_bytes: 2048,
    });
    for round in 0..2i64 {
        let plan = f.store.recycle_plan(&id("a")).unwrap();
        let actions: Vec<&str> = plan.entries.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, ["keep", "keep", "keep"], "round {round}: {plan:?}");
        let first = plan.entries[0].reasons.join("; ");
        assert!(
            first.contains("bigger than the whole content budget (2048 bytes")
                && first.contains("no recycle will cover it")
                && first.contains("listing it spent entries"),
            "{first}"
        );
        for behind in [&plan.entries[1], &plan.entries[2]] {
            let reasons = behind.reasons.join("; ");
            assert!(
                reasons.contains("can't tell whether the tree would fit a section of its own")
                    && reasons.contains("only once they have gone or shrunk")
                    && !reasons.contains("has the room")
                    && !reasons.contains("no recycle will cover it"),
                "round {round}: {reasons}"
            );
        }
        let report = f
            .store
            .recycle(&f.m(coord(), 60 + round), &id("a"), Some(&plan.plan_hash))
            .unwrap();
        assert!(report.removed.is_empty(), "round {round}: {report:?}");
    }
    for kept in ["s-1/big.bin", "s-2/extra-99.txt", "s-3/out-0.txt"] {
        assert!(f.scratch.join(kept).is_file(), "{kept} is kept, whole");
    }
    // Clearing the first tree doesn't make the promise true: the second
    // begins with the whole section now and is named as bigger than it,
    // and the small one behind it still can't be covered.
    fs::remove_dir_all(f.scratch.join("s-1")).unwrap();
    let after = f.store.recycle_plan(&id("a")).unwrap();
    assert!(
        after.entries[1]
            .reasons
            .iter()
            .any(|r| r.contains("bigger than the whole entry budget (60 entries")),
        "{:?}",
        after.entries[1].reasons
    );
    assert_eq!(after.entries[2].action, "keep", "{after:?}");
}

#[test]
fn a_content_oversized_tree_with_many_entries_keeps_a_neighbour_that_fits_alone() {
    // The cold delta review's third staging, at a scale a test can afford (60
    // entries, 2,048 bytes). The first allocation lists 50 entries before its
    // content is refused, 2,100 bytes of them in one file, and the listing is
    // charged, which leaves ten. The second lists 21 and recycles alone, yet
    // behind the first it is kept as "can't tell", recycle after recycle.
    // Content never starves a neighbour's content; a tree that stays and was
    // listed spends entries every plan, content-refused ones included, and
    // the README says so rather than promising that content progresses.
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2"], &[], 1);
    fs::write(f.scratch.join("s-1/big.bin"), vec![7u8; 2100]).unwrap();
    for n in 0..47 {
        fs::write(f.scratch.join("s-1").join(format!("small-{n}.txt")), "x").unwrap();
    }
    for n in 0..19 {
        fs::write(f.scratch.join("s-2").join(format!("extra-{n}.txt")), "x").unwrap();
    }
    let f = f.with_walk_limits(WalkLimits {
        entries: 60,
        content_bytes: 2048,
    });
    for round in 0..3i64 {
        let plan = f.store.recycle_plan(&id("a")).unwrap();
        let actions: Vec<&str> = plan.entries.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, ["keep", "keep"], "round {round}: {plan:?}");
        let first = plan.entries[0].reasons.join("; ");
        assert!(
            first.contains("bigger than the whole content budget (2048 bytes")
                && first.contains("listing it spent entries"),
            "round {round}: {first}"
        );
        let behind = plan.entries[1].reasons.join("; ");
        assert!(
            behind.contains("can't tell whether the tree would fit a section of its own")
                && behind.contains("only once they have gone or shrunk")
                && !behind.contains("budget would"),
            "round {round}: {behind}"
        );
        let report = f
            .store
            .recycle(&f.m(coord(), 60 + round), &id("a"), Some(&plan.plan_hash))
            .unwrap();
        assert!(report.removed.is_empty(), "round {round}: {report:?}");
    }
    assert!(f.scratch.join("s-2/extra-18.txt").is_file());
    // The neighbour is not the problem: with the first tree gone it plans
    // for removal on its own.
    fs::remove_dir_all(f.scratch.join("s-1")).unwrap();
    let alone = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(alone.entries[1].action, "remove", "{alone:?}");
}

#[test]
fn a_build_tree_kept_whatever_it_holds_isnt_walked_unless_the_keep_is_explicit() {
    // An entry-heavy tree that is kept for another reason (here a missing
    // marker) used to use the section up and keep the owned tree behind it
    // in an ordinary recycle, with no cost recorded for the honour.
    let f = Fixture::new();
    f.recyclable("a", &[], &["t-1", "t-2"], 20);
    for n in 0..100 {
        f.write_work(&format!("t-1/extra-{n}.o"), "object");
    }
    fs::remove_file(f.work_root().join("t-1/.mb-assignment-build-output.json")).unwrap();
    let f = f.with_walk_limits(WalkLimits {
        entries: 60,
        content_bytes: 64 * 1024 * 1024,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    let kept = &plan.build_output[0];
    assert_eq!(kept.action, "keep", "{plan:?}");
    let reasons = kept.reasons.join("; ");
    assert!(
        reasons.contains("has no marker for this store's")
            && !reasons.contains("budget")
            && !reasons.contains("plan digest"),
        "{reasons}"
    );
    assert!(kept.digest.is_none());
    assert!(
        kept.measurement
            .notes
            .iter()
            .any(|n| n.contains("not measured")),
        "{:?}",
        kept.measurement
    );
    assert_eq!(plan.build_output[1].action, "remove", "{plan:?}");
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.build_output_removed.len(), 1, "{report:?}");
    assert!(!f.work_root().join("t-2").exists());
    assert!(f.work_root().join("t-1/extra-99.o").is_file());
    // The same tree under an explicit keep is walked, because recording what
    // it costs is what keeping it is for, and the plan says what happened
    // to the walk instead of passing it over.
    let keeping = f.store.recycle_plan_keeping(&id("a"), true).unwrap();
    let walked = keeping.build_output[0].reasons.join("; ");
    let notes = &keeping.build_output[0].measurement.notes;
    assert!(
        walked.contains("bigger than the whole entry budget (60 entries")
            && !notes
                .iter()
                .any(|n| n.contains("the plan keeps it whatever it holds"))
            && notes
                .iter()
                .any(|n| n
                    .contains("not measured: the section's entry budget turned its listing away")),
        "{walked} / {notes:?}"
    );
}

#[test]
fn a_kept_tree_gaining_a_file_doesnt_refuse_a_recycle_over_its_neighbour() {
    // The review's staging: t-1 plans for removal and t-2 is kept because the
    // section had spent its room, known to fit alone. A file lands in t-2
    // between the plan and the recycle. The refusal's words once carried the
    // tree's entry count, which is hashed, so the approved plan read as
    // changed and nothing was removed, though t-1 was untouched and t-2 was
    // never going to be removed.
    let f = Fixture::new();
    f.recyclable("a", &[], &["t-1", "t-2"], 20);
    let f = f.with_walk_limits(WalkLimits {
        entries: 70,
        content_bytes: 64 * 1024 * 1024,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(plan.build_output[0].action, "remove", "{plan:?}");
    assert_eq!(plan.build_output[1].action, "keep", "{plan:?}");
    assert!(plan.build_output[1]
        .reasons
        .iter()
        .any(|r| r.contains("takes more entries than the trees before it left")));
    f.write_work("t-2/late.o", "object");
    assert_eq!(
        f.store.recycle_plan(&id("a")).unwrap().plan_hash,
        plan.plan_hash,
        "a tree that stays refused can grow without moving the plan hash"
    );
    let report = f
        .store
        .recycle(&f.m(coord(), 60), &id("a"), Some(&plan.plan_hash))
        .unwrap();
    assert_eq!(report.build_output_removed.len(), 1, "{report:?}");
    assert!(!f.work_root().join("t-1").exists());
    assert!(f.work_root().join("t-2/late.o").is_file());
}

#[test]
fn an_unfinished_assignments_build_trees_arent_walked() {
    // The build-tree twin of the allocation test: nothing is going to be
    // removed or kept at a cost, so no tree spends the section.
    let f = Fixture::new();
    f.dispatch_build("a", &["t-1", "t-2"], 64 * 1024 * 1024);
    f.claim_worker("a");
    for tree in ["t-1", "t-2"] {
        for n in 0..30 {
            f.write_work(&format!("{tree}/out-{n}.o"), "object");
        }
    }
    let f = f.with_walk_limits(WalkLimits {
        entries: 40,
        content_bytes: 64 * 1024 * 1024,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    assert_eq!(plan.build_output.len(), 2);
    for entry in &plan.build_output {
        assert_eq!(entry.action, "keep", "{plan:?}");
        let reasons = entry.reasons.join("; ");
        assert!(
            reasons.contains("not terminal in a recyclable way") && !reasons.contains("budget"),
            "{reasons}"
        );
        assert!(entry.digest.is_none());
    }
}

#[test]
fn the_measuring_doors_name_an_oversized_tree_and_its_neighbour_without_a_recycle() {
    // A check measuring declared trees isn't a recycle. The first tree is
    // bigger than the whole section across its two listings, and the second
    // begins with nothing left; each is named, in the words of a door that
    // can't pass until a tree shrinks or stops being declared.
    let f = Fixture::new();
    f.dispatch_build("a", &["t-1", "t-2"], 64 * 1024 * 1024);
    f.claim_worker("a");
    for n in 0..20 {
        f.write_work(&format!("t-1/out-{n}.o"), "object");
    }
    f.write_work("t-2/out-0.o", "object");
    let f = f.with_walk_limits(WalkLimits {
        entries: 21,
        content_bytes: 64 * 1024 * 1024,
    });
    let check = f.check(worker(), "a", 25, &[]);
    assert!(!check.passed, "{check:?}");
    let first = check
        .violations
        .iter()
        .find(|v| v.contains("t-1"))
        .expect("the first tree is named");
    assert!(
        first.contains("bigger than the whole entry budget (21 entries")
            && first.contains("the door can't pass until the tree shrinks")
            && !first.contains("recycle"),
        "{first}"
    );
    let second = check
        .violations
        .iter()
        .find(|v| v.contains("t-2"))
        .expect("the neighbour is named");
    assert!(
        second.contains("can't tell whether the tree would fit a section of its own")
            && second.contains("the door can't pass while a declared tree goes unmeasured")
            && !second.contains("recycle"),
        "{second}"
    );
    // The wording doesn't claim what it can't know: an absent tree behind
    // the refusal is measured, and the last tree has nothing after it.
    for words in [first, second] {
        assert!(
            words.contains("any declared tree after it that needs a walk wasn't measured either")
                && !words.contains("the declared trees after it"),
            "{words}"
        );
    }
    // And a tree the door refused isn't recorded as a clean zero: its
    // verdict says it wasn't measured, in the words a plan's skipped tree
    // uses.
    let measured = check
        .build_output
        .as_ref()
        .expect("the check measured the trees");
    for directory in &measured.directories {
        assert!(
            directory.present
                && directory.allocated_bytes == 0
                && directory
                    .notes
                    .iter()
                    .any(|n| n.starts_with("not measured:")),
            "{directory:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn naming_extents_stops_once_the_tree_is_over_the_whole_content_limit() {
    // A tree whose first file already passes the content limit is refused
    // whatever follows, so the files after it aren't opened to name their
    // extents. The file after the big one can't be opened at all, which is
    // how the stop is seen: the plan names the tree as too big, not as
    // unreadable. (Run as root the file opens either way, and the test
    // passes without proving the stop.)
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    f.recyclable("a", &["s-1"], &[], 1);
    fs::write(f.scratch.join("s-1/a-big.bin"), vec![7u8; 2100]).unwrap();
    let locked = f.scratch.join("s-1/z-locked.bin");
    fs::write(&locked, "unreadable").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let f = f.with_walk_limits(WalkLimits {
        entries: 10_000,
        content_bytes: 2048,
    });
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(plan.entries[0].action, "keep", "{plan:?}");
    let reasons = plan.entries[0].reasons.join("; ");
    assert!(
        reasons.contains("bigger than the whole content budget (2048 bytes")
            && !reasons.contains("Permission denied"),
        "{reasons}"
    );
}

#[cfg(unix)]
#[test]
fn naming_extents_stops_inside_a_file_at_the_first_extent_past_the_allowance() {
    // The stop between files didn't bound a file that is itself fragmented:
    // as the first file, one with twenty thousand extents cost two syscalls
    // each before the charge could refuse it. The stop is now inside the
    // file, and it is seen in the extents that come back, so it proves
    // itself whoever runs it, which a permission error on a later file
    // can't. Three hundred one-byte extents a mebibyte apart.
    use std::io::{Seek, SeekFrom, Write};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fragmented.bin");
    let mut file = fs::File::create(&path).unwrap();
    for n in 0..300u64 {
        file.seek(SeekFrom::Start(n * 1024 * 1024)).unwrap();
        file.write_all(&[1u8]).unwrap();
    }
    file.sync_all().unwrap();
    let len = 300 * 1024 * 1024;
    let file = fs::File::open(&path).unwrap();
    let Some(all) = super::store::data_extents(&file, len, u64::MAX) else {
        // A filesystem that won't name extents has nothing to stop; the
        // whole file is then one range, which the plan test below covers.
        return;
    };
    assert!(
        all.len() >= 100,
        "the filesystem merged the extents, so this file proves nothing: {}",
        all.len()
    );
    let past = 10_000;
    let stopped = super::store::data_extents(&file, len, past).unwrap();
    let mut running = 0;
    let mut expected = Vec::new();
    for &(start, end) in &all {
        expected.push((start, end));
        running += end - start;
        if running > past {
            break;
        }
    }
    assert_eq!(stopped, expected, "the first extent that passes {past}");
    assert!(
        stopped.len() * 10 < all.len(),
        "{} of {} named",
        stopped.len(),
        all.len()
    );
    // The boundary: `past` is passed, not reached, so an allowance equal to
    // the whole file names all of it, and one byte under still ends at the
    // last extent.
    let total: u64 = all.iter().map(|(start, end)| end - start).sum();
    assert_eq!(super::store::data_extents(&file, len, total).unwrap(), all);
    assert_eq!(
        super::store::data_extents(&file, len, total - 1).unwrap(),
        all
    );
}

#[cfg(unix)]
#[test]
fn a_fragmented_file_over_the_limit_is_named_as_too_big_and_the_next_tree_recycles() {
    // The plan-level twin: the first allocation's only large file is
    // fragmented and over the whole content limit by its first extent. It is
    // refused as too big, not as partly named, and the one behind it recycles.
    use std::io::{Seek, SeekFrom, Write};
    let f = Fixture::new();
    f.recyclable("a", &["s-1", "s-2"], &[], 1);
    let mut file = fs::File::create(f.scratch.join("s-1/fragmented.bin")).unwrap();
    for n in 0..300u64 {
        file.seek(SeekFrom::Start(n * 1024 * 1024)).unwrap();
        file.write_all(&[1u8]).unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    let f = f.with_walk_limits(WalkLimits {
        entries: 10_000,
        content_bytes: 2048,
    });
    super::store::EXTENTS_NAMED.with(|count| count.set(0));
    let plan = f.store.recycle_plan(&id("a")).unwrap();
    let named = super::store::EXTENTS_NAMED.with(|count| count.get());
    let actions: Vec<&str> = plan.entries.iter().map(|e| e.action.as_str()).collect();
    assert_eq!(actions, ["keep", "remove"], "{plan:?}");
    let reasons = plan.entries[0].reasons.join("; ");
    assert!(
        reasons.contains("bigger than the whole content budget (2048 bytes")
            && !reasons.contains("partly named"),
        "{reasons}"
    );
    // The plan handed the file its allowance: three hundred extents sit in
    // the file, a handful are named for it and for the two small files in
    // each allocation. (A filesystem that won't name extents names none.)
    assert!(named < 30, "{named} extents named, of 300 in one file");
}

#[test]
fn assignment_sections_fit_inside_the_lock_wait() {
    // What the locked sections may spend is the budget in `walk`, so the
    // wait a contender gives a live holder is priced from it. The rates are
    // the pessimistic ones the README states, and this is the arithmetic
    // that the default wait has to clear: if either budget grows, so must
    // the wait, or this fails.
    let limits = WalkLimits::SECTION;
    // Entries cost the same to visit and to delete on the rates measured at
    // load 35 of 316 threads, rounded up to leave room for a hotter host.
    let micros_per_entry_op: u64 = 20;
    // A cold disk's hashing rate.
    let hash_bytes_per_second: u64 = 100 * 1024 * 1024;
    // A recycle makes at most two such sections (the plan, then the recheck
    // inside execution), then removes only what those walked, which is
    // bounded by the entries of one of them.
    let walks = 2;
    let removal_entries = limits.entries;
    let entry_ops = walks * limits.entries + removal_entries;
    let seconds = entry_ops * micros_per_entry_op / 1_000_000
        + walks * limits.content_bytes / hash_bytes_per_second;
    let wait = crate::lock::default_wait().as_secs();
    assert!(
        seconds < wait,
        "a full recycle is priced at {seconds}s and the lock wait is {wait}s"
    );
    // And it isn't priced past the point of meaning anything: the wait is
    // the pricing with a bounded margin, not an arbitrary large number.
    assert!(wait <= 2 * seconds + 60, "{seconds}s against {wait}s");
}

// Amending a writable set. The verb exists because a lane whose version bump
// had to touch the lockfile found no door that could say so, and the only
// route was abandoning work that was live.

fn prefixes_of(view: &AssignmentView) -> Vec<String> {
    view.facts
        .writable_set
        .as_ref()
        .map(|set| set.prefixes.clone())
        .unwrap_or_default()
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|item| (*item).to_owned()).collect()
}

impl Fixture {
    fn amend(
        &self,
        name: &str,
        add: &[&str],
        remove: &[&str],
        reason: &str,
    ) -> Result<AssignmentView> {
        self.store.amend_writable_set(
            &self.m(coord(), 41),
            &id(name),
            names(add),
            names(remove),
            reason,
        )
    }
    /// A claimed assignment holding a writable set, with the files its lane
    /// would have produced already on disk.
    fn bounded(&self, name: &str, prefixes: &[&str]) {
        self.dispatch_writable(name, prefixes, None);
        self.store
            .claim(&self.m(worker(), 20), &id(name), 3_600)
            .unwrap();
    }
}

#[test]
fn a_coordinator_amendment_frees_the_path_a_lane_was_blocked_on() {
    let f = Fixture::new();
    f.bounded("a", &["ext/minibeads/src"]);
    f.write_work("ext/minibeads/src/lib.rs", "pub fn a() {}\n");
    f.write_work("ext/minibeads/Cargo.lock", "# lock\n");
    let outputs = ["ext/minibeads/src/lib.rs", "ext/minibeads/Cargo.lock"];

    // The lane lists the lockfile as an output and the set refuses it. Nothing
    // in the lane's own reach can change that.
    let blocked = f.check(worker(), "a", 30, &outputs);
    assert!(!blocked.passed, "{blocked:?}");
    f.deliverable("a", "d1");
    assert!(!f.finish("a", "d1").accepted);
    for who in [worker(), stranger()] {
        error_named(
            f.store.amend_writable_set(
                &f.mg(who, 40, 1),
                &id("a"),
                names(&["ext/minibeads/Cargo.lock"]),
                Vec::new(),
                "mine",
            ),
            "not-the-coordinator",
        );
    }
    let events_before = f.store.events(None).unwrap().len();

    let amended = f
        .amend(
            "a",
            &["ext/minibeads/Cargo.lock"],
            &[],
            "the version bump has to update the lockfile",
        )
        .unwrap();
    assert_eq!(
        prefixes_of(&amended),
        ["ext/minibeads/src", "ext/minibeads/Cargo.lock"]
    );
    assert_eq!(amended.writable_amendments.len(), 1);
    let record = &amended.writable_amendments[0];
    assert_eq!(record.added, ["ext/minibeads/Cargo.lock"]);
    assert!(record.removed.is_empty());
    assert_eq!(record.reason, "the version bump has to update the lockfile");
    assert_eq!(record.amended_by, coord());
    // One event, and nothing about the claim moved: the holder keeps its
    // lease and its generation, because the bound changed, not the lane.
    assert_eq!(f.store.events(None).unwrap().len(), events_before + 1);
    assert_eq!(amended.state, State::Working);
    assert_eq!(amended.claim_generation(), ClaimGeneration(1));
    assert_eq!(holder_lane(&amended).as_deref(), Some("w1"));
    // The old verdict stays readable (accounting reads its build bytes) but
    // it judged a different set, so it isn't one the door will finish on.
    assert!(amended.writable_check.is_some());

    let stale = f.finish("a", "d1");
    assert!(!stale.accepted, "{}", stale.projection);
    let refusal = stale
        .refusals
        .iter()
        .find(|r| r.starts_with("writable-set"))
        .unwrap_or_else(|| panic!("{:?}", stale.refusals));
    for expected in [
        "amended",
        "the version bump has to update the lockfile",
        "check-writable",
    ] {
        assert!(
            refusal.contains(expected),
            "{expected:?} isn't in {refusal:?}"
        );
    }
    assert!(
        !refusal.contains("no `check-writable` verdict"),
        "the holder did check; the set moved: {refusal}"
    );

    let rechecked = f.check(worker(), "a", 50, &outputs);
    assert!(rechecked.passed, "{rechecked:?}");
    let done = f.finish("a", "d1");
    assert!(done.accepted, "{}", done.projection);
    assert_eq!(
        prefixes_of(&done.assignment),
        ["ext/minibeads/src", "ext/minibeads/Cargo.lock"]
    );
}

#[test]
fn narrowing_retires_a_passing_check_and_shuts_the_path() {
    let f = Fixture::new();
    f.bounded("a", &["out", "docs/"]);
    f.write_work("out/a.txt", "a");
    f.write_work("docs/b.txt", "b");
    let outputs = ["out/a.txt", "docs/b.txt"];
    assert!(f.check(worker(), "a", 30, &outputs).passed);
    f.deliverable("a", "d1");

    // The set a passing check was judged against is gone, so the verdict
    // can't wave a path through that the coordinator has since shut. The
    // trailing slash is the same place either way.
    let narrowed = f
        .amend("a", &[], &["docs"], "docs belong to another lane")
        .unwrap();
    assert_eq!(prefixes_of(&narrowed), ["out"]);
    assert_eq!(narrowed.writable_amendments[0].removed, ["docs"]);
    let refused = f.finish("a", "d1");
    assert!(!refused.accepted);
    assert!(
        refused
            .refusals
            .iter()
            .any(|r| r.starts_with("writable-set") && r.contains("docs belong to another lane")),
        "{:?}",
        refused.refusals
    );

    // The same outputs now fail on their own, by name, and the narrower
    // list passes and finishes.
    let stranded = f.check(worker(), "a", 50, &outputs);
    assert!(!stranded.passed);
    assert!(
        stranded
            .violations
            .iter()
            .any(|v| v.contains("docs/b.txt is outside the declared writable set [out]")),
        "{:?}",
        stranded.violations
    );
    assert!(f.check(worker(), "a", 51, &["out/a.txt"]).passed);
    assert!(f.finish("a", "d1").accepted);
}

#[test]
fn the_amend_door_refuses_what_it_should_by_name_and_writes_nothing() {
    let f = Fixture::new();
    f.bounded("a", &["ext/minibeads", "out"]);
    f.dispatch("plain");
    f.dispatch_with("built", |facts| {
        facts.writable_set = Some(WritableSet {
            prefixes: names(&["ext/minibeads/src"]),
            byte_bound: None,
            lease_until: None,
            extra: Default::default(),
        });
        facts.build_output = Some(BuildOutput {
            directories: vec![BuildDirectory::new("ext/minibeads/target")],
            byte_bound: 1 << 30,
            extra: Default::default(),
        });
    });
    f.dispatch_writable("ended", &["out"], None);
    f.store
        .abandon(&f.m(coord(), 30), &id("ended"), "done with it")
        .unwrap();
    let before = f.store.events(None).unwrap().len();

    // Who and why.
    error_named(f.amend("a", &["x"], &[], ""), "needs a reason");
    error_named(f.amend("a", &["x"], &[], "  \n"), "needs a reason");
    error_named(
        f.amend("a", &[], &[], "no change named"),
        "names something to change",
    );
    error_named(
        f.amend("a", &["x"], &["x/"], "both ways"),
        "added and removed",
    );

    // What goes in is a plain relative path inside the root.
    for bad in ["/etc", "../up", "a/../b", "", "a\\b"] {
        let error = f
            .amend("a", &[bad], &[], "bad spelling")
            .unwrap_err()
            .to_string();
        assert!(error.contains("writable prefix"), "{bad:?}: {error}");
    }

    // What comes out has to be there, by the spelling it went in with.
    error_named(
        f.amend("a", &[], &["ext/minibeads/src"], "typo?"),
        "prefix-not-in-set",
    );
    let covered = error_named(
        f.amend("a", &[], &["ext/minibeads/Cargo.lock"], "shut the lockfile"),
        "ext/minibeads still covers it",
    );
    assert!(
        covered.contains("remove it and add the narrower ones"),
        "{covered}"
    );
    let plain = f
        .amend("a", &[], &["elsewhere"], "typo")
        .unwrap_err()
        .to_string();
    assert!(
        plain.contains("prefix-not-in-set") && !plain.contains("still covers"),
        "{plain}"
    );

    // A bound with nothing in it, and a bound that swallows a build tree, aren't bounds.
    error_named(
        f.amend("a", &[], &["ext/minibeads", "out"], "close everything"),
        "at least one path prefix",
    );
    error_named(
        f.amend(
            "built",
            &["ext/minibeads/target/debug"],
            &[],
            "the build output",
        ),
        "sits inside build directory",
    );

    // What it amends: a set that exists, on work that is live.
    error_named(
        f.amend("plain", &["x"], &[], "bound it now"),
        "no-writable-set",
    );
    error_named(f.amend("ended", &["x"], &[], "too late"), "not-live");
    error_named(f.amend("missing", &["x"], &[], "who?"), "missing");

    assert_eq!(
        f.store.events(None).unwrap().len(),
        before,
        "a refusal wrote something"
    );
    assert_eq!(
        prefixes_of(&f.store.show(&id("a")).unwrap()),
        ["ext/minibeads", "out"]
    );
}

#[test]
fn an_amendment_that_changes_nothing_writes_nothing_and_a_retry_is_one_event() {
    let f = Fixture::new();
    f.bounded("a", &["src", "out"]);
    let before = f.store.events(None).unwrap().len();

    // Already true, in either spelling: nothing to record.
    let same = f.amend("a", &["src/", "out"], &[], "restating").unwrap();
    assert_eq!(prefixes_of(&same), ["src", "out"]);
    assert!(same.writable_amendments.is_empty());
    assert_eq!(f.store.events(None).unwrap().len(), before);

    // The record names what the amendment changed, not what it was asked.
    let mixed = f
        .amend("a", &["src", "Cargo.lock"], &[], "lockfile")
        .unwrap();
    assert_eq!(prefixes_of(&mixed), ["src", "out", "Cargo.lock"]);
    let Some(EventKind::WritableSetAmended {
        added,
        removed,
        reason,
        ..
    }) = f.store.events(None).unwrap().pop().map(|e| e.event)
    else {
        panic!("the last event should be the amendment");
    };
    assert_eq!(
        (added, removed, reason),
        (names(&["Cargo.lock"]), Vec::new(), "lockfile".to_owned())
    );

    // A retry under the same operation gets the original answer and adds
    // nothing; a different payload under a spent operation is refused.
    let op = |payload: &[&str], reason: &str| {
        f.store.amend_writable_set(
            &manual("amend-op", coord(), 60),
            &id("a"),
            names(payload),
            Vec::new(),
            reason,
        )
    };
    let first = op(&["docs"], "docs too").unwrap();
    let events = f.store.events(None).unwrap().len();
    assert_eq!(op(&["docs"], "docs too").unwrap(), first);
    assert_eq!(f.store.events(None).unwrap().len(), events);
    error_named(op(&["elsewhere"], "docs too"), "spent-op");
    assert_eq!(first.writable_amendments.len(), 2);
}

fn sorted(mut list: Vec<String>) -> Vec<String> {
    list.sort();
    list
}

fn amend_as(
    f: &Fixture,
    op: &str,
    add: &[&str],
    remove: &[&str],
    seconds: i64,
) -> Result<AssignmentView> {
    f.store.amend_writable_set(
        &manual(op, coord(), seconds),
        &id("a"),
        names(add),
        names(remove),
        "from one base",
    )
}

#[test]
fn concurrent_amendments_from_one_base_compose_whichever_way_they_merge() {
    // Each machine's door checks removals against its own view, so two
    // machines can't disagree about one spelling, and what they add and
    // remove composes. Two merges, one in each direction, must agree.
    let base = Fixture::new();
    base.bounded("a", &["src", "docs"]);
    let f = clone_store(&base);
    let g = clone_store(&base);
    amend_as(&f, "amend-f", &["Cargo.lock"], &[], 30).unwrap();
    amend_as(&g, "amend-g", &["docs/guide"], &["docs"], 30).unwrap();

    let into_f = clone_store(&f);
    merge_records(&g, &into_f);
    let into_g = clone_store(&g);
    merge_records(&f, &into_g);
    let expected = names(&["Cargo.lock", "docs/guide", "src"]);
    for merged in [&into_f, &into_g] {
        let view = merged.store.show(&id("a")).unwrap();
        assert_eq!(sorted(prefixes_of(&view)), expected);
        assert_eq!(view.writable_amendments.len(), 2);
        assert!(
            !conflict_names(merged)
                .iter()
                .any(|n| n.starts_with("amendment")),
            "{:?}",
            conflict_names(merged)
        );
    }
    // The digest ignores order, so a check judged on either machine's reading
    // names the same set.
    let digest = |f: &Fixture| {
        f.store
            .show(&id("a"))
            .unwrap()
            .facts
            .writable_set
            .unwrap()
            .digest()
    };
    assert_eq!(digest(&into_f), digest(&into_g));

    // Two machines making one change are one amendment in the view, with
    // both events kept in the journal.
    let f = clone_store(&base);
    let g = clone_store(&base);
    amend_as(&f, "same-f", &["Cargo.lock"], &[], 30).unwrap();
    amend_as(&g, "same-g", &["Cargo.lock"], &[], 30).unwrap();
    merge_records(&g, &f);
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(prefixes_of(&view), ["src", "docs", "Cargo.lock"]);
    assert_eq!(view.writable_amendments.len(), 1);
    assert_eq!(
        f.store
            .events(None)
            .unwrap()
            .iter()
            .filter(|e| matches!(e.event, EventKind::WritableSetAmended { .. }))
            .count(),
        2
    );

    // Removing everything is refused on each machine alone only when it would
    // empty that machine's set. Two machines each leaving one prefix behind
    // can't both apply: the later in sequence is named and the set keeps
    // what the first left, deterministically, in either merge direction.
    let f = clone_store(&base);
    let g = clone_store(&base);
    amend_as(&f, "gone-f", &[], &["src"], 30).unwrap();
    amend_as(&g, "gone-g", &[], &["docs"], 31).unwrap();
    let into_f = clone_store(&f);
    merge_records(&g, &into_f);
    let into_g = clone_store(&g);
    merge_records(&f, &into_g);
    let left: Vec<Vec<String>> = [&into_f, &into_g]
        .iter()
        .map(|m| prefixes_of(&m.store.show(&id("a")).unwrap()))
        .collect();
    assert_eq!(left[0], left[1], "the two merge directions disagree");
    assert_eq!(left[0].len(), 1, "{left:?}");
    assert!(conflict_names(&into_f).contains(&"amendment-invalid".to_owned()));
}

#[test]
fn a_check_written_before_its_machine_saw_the_amendment_is_still_retired() {
    // Machine g checks the old set after f has amended it, and its check
    // lands later in sequence than the amendment. Order must not matter: the
    // check names the set it judged, and that isn't the set in force.
    let base = Fixture::new();
    base.bounded("a", &["src"]);
    let f = clone_store(&base);
    let g = clone_store(&base);
    g.write_work("src/lib.rs", "pub fn a() {}\n");
    f.write_work("src/lib.rs", "pub fn a() {}\n");

    amend_as(&f, "amend-f", &["Cargo.lock"], &[], 30).unwrap();
    g.store
        .add_deliverable(
            &manualg("deliv-g", worker(), 31, 1),
            &id("a"),
            deliverable_record("d1"),
        )
        .unwrap();
    let check = g
        .store
        .check_writable(
            &manualg("check-g", worker(), 32, 1),
            &id("a"),
            &g.work_root(),
            names(&["src/lib.rs"]),
        )
        .unwrap();
    assert!(check.passed, "it judged a set it had every right to");
    merge_records(&g, &f);

    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(prefixes_of(&view), ["src", "Cargo.lock"]);
    assert!(view.writable_check.is_some());
    let outcome = f
        .store
        .report_finished(
            &manualg("finish-f", worker(), 40, 1),
            &id("a"),
            finish_request("d1"),
        )
        .unwrap();
    assert!(!outcome.accepted, "{}", outcome.projection);
    assert!(
        outcome
            .refusals
            .iter()
            .any(|r| r.starts_with("writable-set") && r.contains("amended")),
        "{:?}",
        outcome.refusals
    );
}

#[test]
fn an_amendment_written_under_the_losing_claim_stays_quarantined() {
    let build = || {
        let f = Fixture::new();
        f.dispatch_writable("a", &["src"], None);
        let g = clone_store(&f);
        f.store
            .claim(&manual("claim-f", worker(), 20), &id("a"), 3_600)
            .unwrap();
        amend_as(&f, "amend-f", &["Cargo.lock"], &[], 25).unwrap();
        g.store
            .claim(&manual("claim-g", worker2(), 20), &id("a"), 3_600)
            .unwrap();
        merge_records(&g, &f);
        f
    };

    // While the claims contend, the bound doesn't move either way and
    // nothing can amend it.
    let f = build();
    let frozen = f.store.show(&id("a")).unwrap();
    assert_eq!(prefixes_of(&frozen), ["src"]);
    assert!(frozen.writable_amendments.is_empty());
    error_named(
        amend_as(&f, "amend-frozen", &["x"], &[], 40),
        "merge-claim-conflict",
    );

    // The loser's coordinator verb doesn't cross into the winner's view. A
    // coordinator who still means it issues it again over the settled history.
    let settled = settle(&f, "resolve-g", "a", "claim-g", 50);
    assert_eq!(prefixes_of(&settled), ["src"]);
    assert!(conflict_names(&f).contains(&"merge-quarantined-event".to_owned()));
    let again = amend_as(&f, "amend-again", &["Cargo.lock"], &[], 60).unwrap();
    assert_eq!(prefixes_of(&again), ["src", "Cargo.lock"]);

    // The same amendment under the winning claim stands.
    let f = build();
    let settled = settle(&f, "resolve-f", "a", "claim-f", 50);
    assert_eq!(prefixes_of(&settled), ["src", "Cargo.lock"]);
    assert_eq!(settled.writable_amendments.len(), 1);
}

#[test]
fn the_fold_refuses_hand_written_amendments_the_door_would_refuse() {
    let f = Fixture::new();
    f.bounded("a", &["src"]);
    f.dispatch("plain");
    f.amend("a", &["Cargo.lock"], &[], "lockfile").unwrap();
    let base = f.store.events(None).unwrap().pop().unwrap();
    let hand = |op: &str, assignment: &str, added: &[&str], removed: &[&str], reason: &str| {
        let mut event = f.craft(&base, op);
        event.assignment_id = id(assignment);
        event.actor = coord();
        event.claim_generation = f.store.show(&id(assignment)).unwrap().claim_generation();
        event.event = EventKind::WritableSetAmended {
            added: names(added),
            removed: names(removed),
            reason: reason.to_owned(),
            extra: Default::default(),
        };
        event.seal().unwrap();
        f.hand_write(&event);
    };
    let standing = ["src", "Cargo.lock"];

    hand("hand-blank", "a", &["x"], &[], "  ");
    hand("hand-empty", "a", &[], &[], "no change at all");
    hand("hand-bare", "plain", &["x"], &[], "nothing to amend");
    hand(
        "hand-all",
        "a",
        &[],
        &["src", "Cargo.lock"],
        "an empty bound",
    );
    hand("hand-bad", "a", &["../up"], &[], "an escape");
    assert_eq!(prefixes_of(&f.store.show(&id("a")).unwrap()), standing);
    assert!(f
        .store
        .show(&id("plain"))
        .unwrap()
        .facts
        .writable_set
        .is_none());
    let seen = conflict_names(&f);
    for expected in [
        "amendment-unsubstantiated",
        "amendment-without-set",
        "amendment-invalid",
    ] {
        assert!(
            seen.contains(&expected.to_owned()),
            "{expected} missing from {seen:?}"
        );
    }

    // Ended work isn't re-judged by a later amendment either.
    f.store
        .abandon(&f.m(coord(), 60), &id("a"), "giving up")
        .unwrap();
    hand("hand-late", "a", &["late"], &[], "after the fact");
    assert_eq!(prefixes_of(&f.store.show(&id("a")).unwrap()), standing);
    assert!(conflict_names(&f).contains(&"amendment-not-live".to_owned()));
    assert_eq!(f.store.show(&id("a")).unwrap().writable_amendments.len(), 1);
}

#[test]
fn a_prefix_recorded_before_prefixes_were_validated_can_be_removed_by_name() {
    // The README used to say there was no verb to edit dispatch facts and
    // that redispatching was the route. This is the case that named it.
    let f = Fixture::new();
    f.bounded("a", &["src"]);
    let mut created = f
        .store
        .events(None)
        .unwrap()
        .into_iter()
        .find(|e| matches!(e.event, EventKind::Created { .. }))
        .unwrap();
    if let EventKind::Created { facts, .. } = &mut created.event {
        facts
            .writable_set
            .as_mut()
            .unwrap()
            .prefixes
            .push("/home/somebody/out".into());
    }
    created.seal().unwrap();
    f.hand_write(&created);
    assert_eq!(
        prefixes_of(&f.store.show(&id("a")).unwrap()),
        ["src", "/home/somebody/out"]
    );

    // Keeping it fails the amended set; taking it out by name is the fix.
    error_named(
        f.amend("a", &["docs"], &[], "keep the bad one"),
        "wouldn't stand",
    );
    let fixed = f
        .amend(
            "a",
            &["docs"],
            &["/home/somebody/out"],
            "drop the machine-specific prefix",
        )
        .unwrap();
    assert_eq!(prefixes_of(&fixed), ["src", "docs"]);
}

#[test]
fn a_binary_that_cant_read_the_amendment_fences_instead_of_judging_by_the_old_set() {
    // What an older binary sees is a kind it has no name for. Quietly
    // keeping the amendment as an unknown field would leave it judging every
    // finish by the dispatch-time set: refusing the path a widening freed,
    // and accepting the path a narrowing shut. The fence is the safe answer.
    let f = Fixture::new();
    f.bounded("a", &["src", "docs"]);
    f.write_work("docs/b.txt", "b");
    f.amend("a", &[], &["docs"], "docs belong to another lane")
        .unwrap();
    edit_event_json(&f, "a", "writable-set-amended", true, |raw| {
        raw["event"]["kind"] = serde_json::json!("parked")
    });
    assert!(f.store.doctor(at(60)).unwrap().needs_attention());
    error_named(
        f.store.check_writable(
            &f.mg(worker(), 50, 1),
            &id("a"),
            &f.work_root(),
            names(&["docs/b.txt"]),
        ),
        "unreadable-event",
    );
    error_named(
        f.amend("a", &["Cargo.lock"], &[], "more"),
        "unreadable-event",
    );
}

// Exported outputs (#3486). Fixtures use a fake local cold store, a fake
// Manifold client, and injected clocks; no live scratch, no network, no
// wall-clock budget.

use super::outputs::{ColdStore, InjectedCold, LocalColdStore, ManifoldClient};
use std::cell::RefCell;

fn outputs_config(f: &Fixture, lane: u64, aggregate: u64, salvage: u64) -> OutputsConfig {
    // The tempdir stands in for the project harness, so the tree and
    // the local cold root sit where the decision puts them.
    OutputsConfig {
        root: f.work_root().join("ignored/experiments/outputs"),
        cold_root: Some(f.work_root().join("ignored/experiments/outputs-cold")),
        manifold: None,
        lane_quota_bytes: lane,
        aggregate_quota_bytes: aggregate,
        salvage_quota_bytes: salvage,
        small_text_max_bytes: 1024,
        extra: Default::default(),
    }
}

fn init_outputs(f: &Fixture, outputs: OutputsConfig) -> Result<InitOutcome> {
    f.store.init(InitRequest {
        partition: PartitionId::parse("p1").unwrap(),
        at: at(0),
        op_id: None,
        scratch_root: None,
        lane_exemptions: Vec::new(),
        outputs: Some(outputs),
    })
}

fn configure_outputs(f: &Fixture, lane: u64, aggregate: u64, salvage: u64) -> (PathBuf, PathBuf) {
    let config = outputs_config(f, lane, aggregate, salvage);
    let roots = (config.root.clone(), config.cold_root.clone().unwrap());
    init_outputs(f, config).unwrap();
    roots
}

fn manifold(bucket: &str, prefix: &str) -> ManifoldConfig {
    ManifoldConfig {
        bucket: bucket.to_owned(),
        prefix: prefix.to_owned(),
        extra: Default::default(),
    }
}

/// A store whose cold home is Manifold, with the tree it still keeps in
/// the harness. No client comes with it: that's the production shape.
fn configure_manifold(f: &Fixture, lane: u64, aggregate: u64, salvage: u64) -> PathBuf {
    let mut config = outputs_config(f, lane, aggregate, salvage);
    config.cold_root = None;
    config.manifold = Some(manifold("project-bucket", "agent-utils/outputs"));
    let root = config.root.clone();
    init_outputs(f, config).unwrap();
    root
}

/// Manifold without a network: objects by bucket and key, in memory,
/// never overwriting what's already there.
#[derive(Default)]
struct FakeManifold {
    objects: RefCell<BTreeMap<(String, String), Vec<u8>>>,
}

impl ManifoldClient for FakeManifold {
    fn put(&self, bucket: &str, key: &str, bytes: &[u8]) -> Result<()> {
        self.objects
            .borrow_mut()
            .entry((bucket.to_owned(), key.to_owned()))
            .or_insert_with(|| bytes.to_vec());
        Ok(())
    }
    fn get(&self, bucket: &str, key: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .objects
            .borrow()
            .get(&(bucket.to_owned(), key.to_owned()))
            .cloned())
    }
    fn contains(&self, bucket: &str, key: &str) -> bool {
        self.objects
            .borrow()
            .contains_key(&(bucket.to_owned(), key.to_owned()))
    }
    fn delete(&self, bucket: &str, key: &str) -> Result<()> {
        self.objects
            .borrow_mut()
            .remove(&(bucket.to_owned(), key.to_owned()));
        Ok(())
    }
}

fn declared(name: &str, kind: OutputKind, path: &str) -> DeclaredOutput {
    DeclaredOutput::new(OutputId::parse(name).unwrap(), kind, path)
}

fn export_request(slot: &Path, owner: &str, expires: i64) -> ExportRequest {
    ExportRequest {
        slot_root: slot.to_path_buf(),
        commit: CommitRef::parse("abc123").unwrap(),
        owner: OwnerRecordRef::parse(owner).unwrap(),
        expires_at: at(expires),
        rescue: RescueRequirement::NotRequired,
        empty_rescue: None,
        deadline: None,
    }
}

/// What the reaper's verified bundle starts with. The channel judges the
/// header and the read-back hash, since it doesn't run git.
const BUNDLE: &[u8] = b"# v3 git bundle\nunpushed and uncommitted";

/// The reaper's reading of a clean lane: HEAD is the export's commit,
/// nothing stands ahead of the remote branch, the porcelain status came
/// back clean after the quiesce, and no other ref or stash entry carries
/// work. Being behind is ordinary, since the upstream may have moved
/// while the lane sat frozen.
fn proven_empty() -> EmptyRescue {
    EmptyRescue {
        head: CommitRef::parse("abc123").unwrap(),
        upstream: UpstreamRef::parse("origin/main").unwrap(),
        ahead: 0,
        behind: 2,
        porcelain_status: String::new(),
        unpushed_refs: Some(0),
        stash_entries: Some(0),
        quiesced_at: at(25),
        captured_at: at(28),
        extra: Default::default(),
    }
}

fn remaining_names(reading: &ExportStatusReport) -> Vec<&str> {
    reading
        .remaining
        .iter()
        .map(|problem| problem.name.as_str())
        .collect()
}

/// A reading authorizes nothing, whatever it holds. The key has to be
/// absent rather than false, since a false on a fully held attempt
/// would invite a coordinator to reconcile it as bytes that never
/// landed, and a true couldn't see the slot that exists now.
fn assert_reading_allows_no_teardown(reading: &ExportStatusReport) {
    let json = serde_json::to_value(reading).unwrap();
    assert!(
        json.get("teardown_allowed").is_none(),
        "only a fresh receipt may carry teardown_allowed: {json}"
    );
}

fn op(value: &str) -> OpId {
    OpId::parse(value).unwrap()
}

fn slot_with(f: &Fixture, name: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let slot = f.work_root().join(name);
    for (path, bytes) in files {
        let path = slot.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
    }
    slot
}

fn tree_bytes(root: &Path, output: &ExportedOutput) -> Vec<u8> {
    match &output.destination {
        OutputDestination::Tree(locator) => fs::read(root.join(locator)).unwrap(),
        other => panic!("expected the tree, got {}", other.label()),
    }
}

fn cold_bytes(cold: &Path, output: &ExportedOutput) -> Vec<u8> {
    match &output.destination {
        OutputDestination::Cold(locator) | OutputDestination::LocalOnly(locator) => {
            fs::read(cold.join(locator)).unwrap()
        }
        other => panic!("expected cold storage, got {}", other.label()),
    }
}

fn refusal_names(receipt: &ExportReceipt) -> Vec<&str> {
    receipt
        .refused
        .iter()
        .map(|problem| problem.name.as_str())
        .collect()
}

#[test]
fn exported_text_evidence_handoff_and_rescue_read_back_after_the_slot_dies() {
    let f = Fixture::new();
    let (tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("notes", OutputKind::CoordinationText, "notes.txt"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    f.store.claim(&f.m(worker(), 20), &id("a"), 3_600).unwrap();
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"the handoff\n"),
            ("notes.txt", b"small text\n"),
            ("evidence.bin", b"\x00\x01large evidence bytes"),
            ("rescue.bundle", BUNDLE),
            // Undeclared. It stays behind however important it looks.
            ("secret.txt", b"never declared"),
        ],
    );
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.deadline = Some(ExportDeadline {
        t0: at(1_000),
        quiesce_seconds: 300,
        export_seconds: 1_200,
    });
    let receipt = f
        .store
        .export_outputs(
            &manualg("export-a", worker(), 30, 1),
            &id("a"),
            request.clone(),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert!(receipt.teardown_allowed);
    // The deadline is T0 + quiesce + export, computed once.
    assert_eq!(receipt.deadline, Some(at(2_500)));
    assert_eq!(receipt.exported.len(), 4);
    for output in &receipt.exported {
        assert_eq!(output.assignment_id, id("a"));
        assert_eq!(output.commit.as_str(), "abc123");
        assert_eq!(output.owner.as_str(), "lane-w1");
        assert_eq!(output.expires_at, at(100_000));
    }
    // The slot dies. Everything declared still reads, by asking the
    // record rather than remembering a path the lane invented.
    fs::remove_dir_all(&slot).unwrap();
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.exported_outputs.len(), 4);
    let by_name = |name: &str| {
        &view
            .exported_outputs
            .iter()
            .find(|recorded| recorded.output.output_id.as_str() == name)
            .unwrap()
            .output
    };
    assert_eq!(tree_bytes(&tree, by_name("handoff")), b"the handoff\n");
    assert_eq!(tree_bytes(&tree, by_name("notes")), b"small text\n");
    assert_eq!(
        cold_bytes(&cold, by_name("evidence")),
        b"\x00\x01large evidence bytes"
    );
    assert_eq!(cold_bytes(&cold, by_name("rescue")), BUNDLE);
    assert_eq!(by_name("handoff").sha256, sha256_hex(b"the handoff\n"));
    // Nothing undeclared travelled.
    for bytes in snapshot(&tree).values().chain(snapshot(&cold).values()) {
        assert_ne!(bytes, b"never declared");
    }
    // The operation covered that one attempt, so its id won't answer
    // again from the journal with the slot gone. The status reading is
    // where the attempt's objects get read back, and it still holds all
    // four of them.
    let retry = f
        .store
        .export_outputs(
            &manualg("export-a", worker(), 40, 1),
            &id("a"),
            request.clone(),
        )
        .unwrap();
    assert_eq!(retry.status, ExportStatus::Refused, "{retry:?}");
    assert_eq!(refusal_names(&retry), ["export-operation-spent"]);
    let reading = f.store.export_status(&op("export-a")).unwrap();
    assert_eq!(reading.status, ExportStatus::Exported, "{reading:?}");
    assert_eq!(reading.exported.len(), 4);
    assert_eq!(f.store.show(&id("a")).unwrap().exported_outputs.len(), 4);
    // A different payload under a spent operation refuses as the rest of
    // the store spells it.
    request.commit = CommitRef::parse("def456").unwrap();
    error_named(
        f.store
            .export_outputs(&manualg("export-a", worker(), 50, 1), &id("a"), request),
        "spent-op",
    );
}

#[test]
fn exported_over_quota_is_refused_by_name_and_keeps_the_slot() {
    let f = Fixture::new();
    let (tree, cold) = configure_outputs(&f, 20, 25, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"1234567890"),
            ("evidence.bin", b"12345678901"),
        ],
    );
    let receipt = f
        .store
        .export_outputs(
            &manual("export-a", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    // 21 bytes over a 20 byte lane bound: judged before a byte moves, so
    // neither side holds a half of the export.
    assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
    assert!(!receipt.teardown_allowed);
    assert_eq!(
        refusal_names(&receipt),
        ["outputs-lane-quota", "outputs-lane-quota"]
    );
    assert!(snapshot(&tree).is_empty());
    assert!(snapshot(&cold).is_empty());
    assert!(slot.join("evidence.bin").exists());
    assert!(f.store.show(&id("a")).unwrap().exported_outputs.is_empty());

    // The aggregate bounds lanes that each fit alone.
    let f = Fixture::new();
    configure_outputs(&f, 20, 25, 10_000);
    for (name, owner) in [("a", "lane-w1"), ("b", "lane-w2")] {
        f.dispatch_with(name, |facts| {
            facts.outputs = vec![declared("evidence", OutputKind::LargeEvidence, "e.bin")];
        });
        let slot = slot_with(
            &f,
            &format!("slot-{name}"),
            &[("e.bin", name.repeat(20).as_bytes())],
        );
        let receipt = f
            .store
            .export_outputs(
                &f.m(coord(), 30),
                &id(name),
                export_request(&slot, owner, 100_000),
            )
            .unwrap();
        if name == "a" {
            assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
        } else {
            assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
            assert_eq!(refusal_names(&receipt), ["outputs-aggregate-quota"]);
            assert!(slot.join("e.bin").exists());
        }
    }
}

/// A cold store whose first upload lands half its bytes. The read-back is
/// what has to catch it, because the put itself claimed success.
struct HalfUploadCold {
    inner: LocalColdStore,
    remaining: Cell<usize>,
}

impl ColdStore for HalfUploadCold {
    fn put(&self, sha256: &str, bytes: &[u8]) -> Result<String> {
        if self.remaining.get() > 0 {
            self.remaining.set(self.remaining.get() - 1);
            // Write the half directly: the local store's own put is
            // atomic, which is exactly the failure a network backend
            // won't promise.
            self.inner.delete(sha256)?;
            let half = &bytes[..bytes.len() / 2];
            return self.inner.put(sha256, half);
        }
        self.inner.delete(sha256)?;
        self.inner.put(sha256, bytes)
    }
    fn get(&self, locator: &str) -> Result<Option<Vec<u8>>> {
        self.inner.get(locator)
    }
    fn contains(&self, locator: &str) -> bool {
        self.inner.contains(locator)
    }
    fn delete(&self, locator: &str) -> Result<()> {
        self.inner.delete(locator)
    }
}

#[test]
fn exported_half_upload_prunes_nothing_and_the_retry_finishes_it() {
    let f = Fixture::new();
    let (_tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"handoff\n"),
            ("evidence.bin", b"0123456789abcdef"),
        ],
    );
    let fake = HalfUploadCold {
        inner: LocalColdStore::new(cold.clone()),
        remaining: Cell::new(1),
    };
    let receipt = f
        .store
        .export_with(
            &manual("export-a", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Partial, "{receipt:?}");
    assert!(!receipt.teardown_allowed);
    assert_eq!(receipt.exported.len(), 1);
    assert_eq!(refusal_names(&receipt), ["output-read-back-failed"]);
    // Pruning waits for the read-back, always: the slot keeps every
    // source, and an expiry prune before the date removes nothing.
    assert!(slot.join("evidence.bin").exists());
    assert!(slot.join("handoff.md").exists());
    let prune = f
        .store
        .prune_outputs_with(
            &manual("prune-early", coord(), 40),
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert!(
        prune.pruned.is_empty() && prune.kept.is_empty(),
        "{prune:?}"
    );
    // The next attempt takes a fresh operation. It re-reads the handoff
    // at its destination and deduplicates it, so only the evidence
    // travels again and nothing lands twice.
    let retry = f
        .store
        .export_with(
            &manual("export-a2", coord(), 50),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(retry.status, ExportStatus::Exported, "{retry:?}");
    assert!(retry.teardown_allowed);
    assert_eq!(f.store.show(&id("a")).unwrap().exported_outputs.len(), 2);
    assert_eq!(cold_bytes(&cold, &retry.exported[1]), b"0123456789abcdef");
}

#[test]
fn exported_expiry_waits_while_a_live_record_cites_the_item() {
    let f = Fixture::new();
    let (_tree, cold) = configure_outputs(&f, 30, 1_000, 1_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"1234567890"),
            ("evidence.bin", b"12345678901234567890"),
        ],
    );
    let receipt = f
        .store
        .export_outputs(
            &manual("export-a", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    f.dispatch("review");
    f.store
        .cite_output(
            &f.m(coord(), 40),
            &id("review"),
            OutputCitation {
                assignment_id: id("a"),
                output_id: OutputId::parse("evidence").unwrap(),
                extra: Default::default(),
            },
        )
        .unwrap();
    let prune = f
        .store
        .prune_outputs(&manual("prune-1", coord(), 200))
        .unwrap();
    assert_eq!(prune.pruned.len(), 1, "{prune:?}");
    assert_eq!(prune.pruned[0].output_id.as_str(), "handoff");
    assert_eq!(prune.kept.len(), 1);
    assert_eq!(prune.kept[0].name, "output-cited");
    assert!(prune.kept[0].detail.contains("review"));
    assert_eq!(snapshot(&cold).len(), 1);
    // The expired evidence still counts, because it's still on the disk:
    // 20 present bytes plus 11 new ones pass the lane's 30.
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![declared("evidence", OutputKind::LargeEvidence, "e.bin")];
    });
    let slot_b = slot_with(&f, "slot-b", &[("e.bin", b"12345678901")]);
    let refused = f
        .store
        .export_outputs(
            &manual("export-b", coord(), 210),
            &id("b"),
            export_request(&slot_b, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(
        refusal_names(&refused),
        ["outputs-lane-quota"],
        "{refused:?}"
    );
    // The review ends, so the expiry fires and the export fits under a
    // fresh operation.
    f.store
        .abandon(&f.m(coord(), 220), &id("review"), "the review settled")
        .unwrap();
    let prune = f
        .store
        .prune_outputs(&manual("prune-2", coord(), 300))
        .unwrap();
    assert_eq!(prune.pruned.len(), 1, "{prune:?}");
    assert!(snapshot(&cold).is_empty());
    let retry = f
        .store
        .export_outputs(
            &manual("export-b2", coord(), 310),
            &id("b"),
            export_request(&slot_b, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(retry.status, ExportStatus::Exported, "{retry:?}");
}

#[test]
fn exported_same_evidence_from_two_lanes_lands_once() {
    let f = Fixture::new();
    // The aggregate holds the evidence exactly once. A second copy
    // wouldn't fit, which is what makes the deduplication load-bearing.
    let (_tree, cold) = configure_outputs(&f, 20, 20, 1_000);
    let mut destinations = Vec::new();
    for (name, owner, expires) in [("a", "lane-w1", 100), ("b", "lane-w2", 1_000)] {
        f.dispatch_with(name, |facts| {
            facts.outputs = vec![declared("evidence", OutputKind::LargeEvidence, "e.bin")];
        });
        let slot = slot_with(
            &f,
            &format!("slot-{name}"),
            &[("e.bin", b"12345678901234567890")],
        );
        let receipt = f
            .store
            .export_outputs(
                &f.m(coord(), 30),
                &id(name),
                export_request(&slot, owner, expires),
            )
            .unwrap();
        assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
        destinations.push(receipt.exported[0].destination.clone());
    }
    assert_eq!(destinations[0], destinations[1]);
    assert_eq!(snapshot(&cold).len(), 1);
    // Two provenance records, one object. The early expiry can't delete
    // bytes the other lane still holds.
    assert_eq!(f.store.show(&id("a")).unwrap().exported_outputs.len(), 1);
    assert_eq!(f.store.show(&id("b")).unwrap().exported_outputs.len(), 1);
    let prune = f
        .store
        .prune_outputs(&manual("prune-1", coord(), 200))
        .unwrap();
    assert!(prune.pruned.is_empty(), "{prune:?}");
    assert_eq!(prune.kept[0].name, "cold-object-shared");
    assert_eq!(snapshot(&cold).len(), 1);
    let prune = f
        .store
        .prune_outputs(&manual("prune-2", coord(), 1_100))
        .unwrap();
    assert_eq!(prune.pruned.len(), 2, "{prune:?}");
    assert!(snapshot(&cold).is_empty());
}

#[test]
fn exported_rescue_is_required_separately_bounded_and_a_gone_slot_refuses_by_name() {
    let f = Fixture::new();
    let (tree, cold) = configure_outputs(&f, 5, 1_000, 1_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot = slot_with(&f, "slot-a", &[("h.md", b"hi\n")]);
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    let receipt = f
        .store
        .export_outputs(&f.m(coord(), 30), &id("a"), request)
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Refused);
    assert_eq!(refusal_names(&receipt), ["rescue-missing"]);
    assert!(receipt.empty_rescue.is_none());

    // Neither a collectable bundle nor a proof refuses the export whole,
    // handoff included, rather than landing evidence over unrescued work.
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    let slot = slot_with(&f, "slot-b", &[("h.md", b"hi\n")]);
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    let receipt = f
        .store
        .export_outputs(&f.m(coord(), 30), &id("b"), request)
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
    assert!(refusal_names(&receipt)
        .iter()
        .all(|name| *name == "rescue-missing"));
    assert!(snapshot(&tree).is_empty());

    // The bundle counts against salvage, so an evidence bound that
    // refuses the evidence doesn't refuse the rescue with it.
    f.dispatch_with("c", |facts| {
        facts.outputs = vec![
            declared("evidence", OutputKind::LargeEvidence, "e.bin"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-c",
        &[
            ("e.bin", b"1234567890"),
            // Twenty bytes, header included.
            ("rescue.bundle", b"# v3 git bundle\n1234"),
        ],
    );
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    let receipt = f
        .store
        .export_outputs(&f.m(coord(), 30), &id("c"), request)
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Partial, "{receipt:?}");
    assert_eq!(receipt.exported.len(), 1);
    assert_eq!(receipt.exported[0].kind, OutputKind::RescueBundle);
    assert_eq!(refusal_names(&receipt), ["outputs-lane-quota"]);
    assert_eq!(snapshot(&cold).len(), 1);

    // A slot root that isn't there is a refusal on this live call. It
    // doesn't claim the node vanished, since a call on a vanished node
    // returns nothing at all; the frame this attempt admitted is what
    // lets a later status reading name the handoff instead.
    f.dispatch_with("d", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let receipt = f
        .store
        .export_outputs(
            &manual("export-d", coord(), 30),
            &id("d"),
            export_request(&f.work_root().join("slot-d-gone"), "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
    assert!(!receipt.teardown_allowed);
    assert_eq!(refusal_names(&receipt), ["slot-root-missing"]);
    assert!(receipt.refused[0]
        .detail
        .contains("says nothing about the node"));
    let reading = f.store.export_status(&op("export-d")).unwrap();
    assert_eq!(reading.assignment_id, Some(id("d")));
    assert_eq!(reading.status, ExportStatus::Refused, "{reading:?}");
    assert!(reading.exported.is_empty());
    assert_eq!(remaining_names(&reading), ["output-not-held"]);
    assert_eq!(
        reading.remaining[0]
            .output_id
            .as_ref()
            .map(|id| id.as_str()),
        Some("handoff")
    );
}

#[test]
fn exported_clean_lane_proves_its_rescue_empty_instead_of_bundling_nothing() {
    let f = Fixture::new();
    // The salvage bound holds one byte, because a proof in the journal
    // isn't salvage and shouldn't spend any of it.
    let (_tree, cold) = configure_outputs(&f, 10_000, 100_000, 1);
    let fake = HalfUploadCold {
        inner: LocalColdStore::new(cold.clone()),
        remaining: Cell::new(0),
    };
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    // The reaper quiesced a clean lane, so it made no bundle at all.
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"the handoff\n"),
            ("evidence.bin", b"\x00\x01evidence"),
        ],
    );
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.empty_rescue = Some(proven_empty());
    request.deadline = Some(ExportDeadline {
        t0: at(0),
        quiesce_seconds: 300,
        export_seconds: 1_200,
    });
    let receipt = f
        .store
        .export_with(
            &manual("export-a", coord(), 30),
            &id("a"),
            request.clone(),
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert!(receipt.teardown_allowed);
    assert_eq!(receipt.exported.len(), 2);
    assert!(receipt.refused.is_empty());
    assert_eq!(receipt.empty_rescue, Some(proven_empty()));
    assert_eq!(snapshot(&cold).len(), 1, "only the evidence travels cold");
    let view = f.store.show(&id("a")).unwrap();
    assert_eq!(view.exported_outputs.len(), 2);
    assert_eq!(view.export_operations.len(), 1);
    assert_eq!(view.export_operations[0].empty_rescue, Some(proven_empty()));

    // The slot dies, and the channel still holds all of it, proof
    // included. That proof answers for this operation's reading alone.
    fs::remove_dir_all(&slot).unwrap();
    let reading = f
        .store
        .export_status_with(&op("export-a"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Exported, "{reading:?}");
    assert_reading_allows_no_teardown(&reading);
    assert_eq!(reading.exported.len(), 2);
    assert_eq!(reading.empty_rescue, Some(proven_empty()));
    // A reading isn't an attempt, so it carries no deadline at all.
    // A later attempt is a new reading of the lane under a fresh
    // operation, with its own timeline and a proof captured inside it;
    // the first proof couldn't settle it, however clean the lane still
    // is. The bytes deduplicate after the destination reads them back.
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"the handoff\n"),
            ("evidence.bin", b"\x00\x01evidence"),
        ],
    );
    let fresh_proof = EmptyRescue {
        quiesced_at: at(10_025),
        captured_at: at(10_028),
        behind: 3,
        ..proven_empty()
    };
    request.slot_root = slot;
    request.empty_rescue = Some(fresh_proof.clone());
    request.deadline = Some(ExportDeadline {
        t0: at(10_000),
        quiesce_seconds: 300,
        export_seconds: 1_200,
    });
    let retry = f
        .store
        .export_with(
            &manual("export-a2", coord(), 10_040),
            &id("a"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(retry.status, ExportStatus::Exported, "{retry:?}");
    assert_eq!(retry.empty_rescue, Some(fresh_proof));
    assert_eq!(retry.deadline, Some(at(11_500)));
    assert_eq!(f.store.show(&id("a")).unwrap().exported_outputs.len(), 2);

    // A lane that declared only its rescue still gets an exported
    // answer from the proof, and so does one that declared no bundle
    // for the proof to stand in for.
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![declared(
            "rescue",
            OutputKind::RescueBundle,
            "rescue.bundle",
        )];
    });
    let slot_b = f.work_root().join("slot-b");
    fs::create_dir_all(&slot_b).unwrap();
    let mut request = export_request(&slot_b, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.empty_rescue = Some(proven_empty());
    request.deadline = Some(teardown_deadline());
    let receipt = f
        .store
        .export_with(
            &manual("export-b", coord(), 30),
            &id("b"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert!(receipt.teardown_allowed);
    assert!(receipt.exported.is_empty());
    assert_eq!(receipt.empty_rescue, Some(proven_empty()));
    f.dispatch_with("c", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot_c = slot_with(&f, "slot-c", &[("h.md", b"hi\n")]);
    let mut request = export_request(&slot_c, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.empty_rescue = Some(proven_empty());
    request.deadline = Some(teardown_deadline());
    let receipt = f
        .store
        .export_with(
            &manual("export-c", coord(), 30),
            &id("c"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert_eq!(receipt.empty_rescue, Some(proven_empty()));

    // A proof nobody asked for is a caller error, not a record the
    // channel quietly keeps.
    let mut request = export_request(&slot_c, "lane-w1", 100_000);
    request.empty_rescue = Some(proven_empty());
    error_named(
        f.store
            .export_outputs(&manual("export-loose", coord(), 30), &id("c"), request),
        "doesn't require the rescue",
    );
}

#[test]
fn exported_a_record_that_doesnt_prove_the_lane_clean_leaves_the_rescue_missing() {
    let f = Fixture::new();
    let (tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    let fake = HalfUploadCold {
        inner: LocalColdStore::new(cold.clone()),
        remaining: Cell::new(0),
    };
    // Ahead of the upstream, dirty, captured before the quiesce, and
    // naming another HEAD: each one leaves the export with neither a
    // bundle nor a proof, which is the whole meaning of rescue-missing.
    let unproven = [
        EmptyRescue {
            ahead: 1,
            ..proven_empty()
        },
        EmptyRescue {
            porcelain_status: " M src/lib.rs\n".into(),
            ..proven_empty()
        },
        EmptyRescue {
            captured_at: at(20),
            ..proven_empty()
        },
        EmptyRescue {
            head: CommitRef::parse("def456").unwrap(),
            ..proven_empty()
        },
    ];
    for (index, proof) in unproven.into_iter().enumerate() {
        let name = format!("lane-{index}");
        f.dispatch_with(&name, |facts| {
            facts.outputs = vec![
                declared("handoff", OutputKind::CoordinationText, "h.md"),
                declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
            ];
        });
        let slot = slot_with(&f, &format!("slot-{index}"), &[("h.md", b"hi\n")]);
        let mut request = export_request(&slot, "lane-w1", 100_000);
        request.rescue = RescueRequirement::Required;
        request.empty_rescue = Some(proof);
        request.deadline = Some(teardown_deadline());
        let receipt = f
            .store
            .export_with(
                &manual(&format!("export-{index}"), coord(), 30),
                &id(&name),
                request,
                Some(InjectedCold::Local(&fake)),
            )
            .unwrap();
        assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
        assert!(receipt.empty_rescue.is_none());
        assert!(
            refusal_names(&receipt)
                .iter()
                .all(|name| *name == "rescue-missing"),
            "{receipt:?}"
        );
        assert!(
            receipt
                .refused
                .iter()
                .any(|problem| problem.detail.contains("doesn't prove it empty")),
            "{receipt:?}"
        );
    }
    assert!(snapshot(&tree).is_empty());
    assert!(snapshot(&cold).is_empty());

    // The reaper's next fire supplies the proof its first attempt lacked,
    // under a fresh operation, because the refused one is spent.
    let slot = f.work_root().join("slot-0");
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.empty_rescue = Some(proven_empty());
    request.deadline = Some(teardown_deadline());
    let receipt = f
        .store
        .export_with(
            &manual("export-0b", coord(), 40),
            &id("lane-0"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert_eq!(receipt.empty_rescue, Some(proven_empty()));

    // A bundle that actually arrives wins over the record. The reaper
    // made these bytes with git bundle and git stash create and verified
    // them; the channel judges the header, reads them back by hash, and
    // charges salvage.
    f.dispatch_with("dirty", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-dirty",
        &[("h.md", b"hi\n"), ("rescue.bundle", BUNDLE)],
    );
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.empty_rescue = Some(proven_empty());
    request.deadline = Some(teardown_deadline());
    let receipt = f
        .store
        .export_with(
            &manual("export-dirty", coord(), 30),
            &id("dirty"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert!(receipt.empty_rescue.is_none());
    assert_eq!(receipt.exported.len(), 2);
    assert_eq!(cold_bytes(&cold, &receipt.exported[1]), BUNDLE);

    // The proof alone is some of the export rather than none of it, so a
    // handoff an evidence bound refuses leaves a partial reading for
    // that operation. The next attempt still reads the lane again.
    let f = Fixture::new();
    let (_tree, cold) = configure_outputs(&f, 2, 100_000, 10_000);
    let fake = HalfUploadCold {
        inner: LocalColdStore::new(cold),
        remaining: Cell::new(0),
    };
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    let slot = slot_with(&f, "slot-a", &[("h.md", b"hi\n")]);
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.empty_rescue = Some(proven_empty());
    request.deadline = Some(teardown_deadline());
    let receipt = f
        .store
        .export_with(
            &manual("export-a", coord(), 30),
            &id("a"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Partial, "{receipt:?}");
    assert_eq!(refusal_names(&receipt), ["outputs-lane-quota"]);
    let reading = f
        .store
        .export_status_with(&op("export-a"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Partial, "{reading:?}");
    assert_eq!(reading.empty_rescue, Some(proven_empty()));
    assert_eq!(remaining_names(&reading), ["output-not-held"]);
}

#[test]
fn exported_status_says_all_some_or_nothing_after_the_call_never_returns() {
    let f = Fixture::new();
    let (tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    let fake = HalfUploadCold {
        inner: LocalColdStore::new(cold.clone()),
        remaining: Cell::new(1),
    };
    // A call that vanished before it arrived left no frame and no
    // objects, and nothing held is the reading rather than an error.
    let reading = f
        .store
        .export_status_with(&op("export-never"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Refused, "{reading:?}");
    assert_reading_allows_no_teardown(&reading);
    assert_eq!(reading.assignment_id, None);
    // No frame stands, so there's no attempt time or expiry to report
    // and the reading doesn't invent either one.
    assert_eq!(reading.recorded_at, None);
    assert_eq!(reading.expires_at, None);
    assert!(reading.exported.is_empty());
    assert_eq!(remaining_names(&reading), ["export-operation-unknown"]);

    // Some of it: the evidence upload landed half its bytes, the handoff
    // and the reaper's bundle read back whole, and then the slot went
    // before anybody could retry. The coordinator asks the channel
    // instead of trusting a receipt it may never have received.
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("evidence", OutputKind::LargeEvidence, "e.bin"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("h.md", b"handoff\n"),
            ("e.bin", b"0123456789abcdef"),
            ("rescue.bundle", BUNDLE),
        ],
    );
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    let receipt = f
        .store
        .export_with(
            &manual("export-a", coord(), 30),
            &id("a"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Partial, "{receipt:?}");
    fs::remove_dir_all(&slot).unwrap();
    let reading = f
        .store
        .export_status_with(&op("export-a"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.assignment_id, Some(id("a")));
    assert_eq!(reading.status, ExportStatus::Partial, "{reading:?}");
    assert_reading_allows_no_teardown(&reading);
    assert_eq!(
        reading
            .exported
            .iter()
            .map(|output| output.output_id.as_str())
            .collect::<Vec<_>>(),
        ["handoff", "rescue"]
    );
    assert_eq!(remaining_names(&reading), ["output-not-held"]);
    assert_eq!(
        reading.remaining[0]
            .output_id
            .as_ref()
            .map(|id| id.as_str()),
        Some("evidence")
    );

    // All of it, and nothing framed: a finished lane reads exported
    // after its slot dies, while an attempt the rescue refused whole
    // still names every object the channel doesn't hold.
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-b",
        &[("h.md", b"done\n"), ("rescue.bundle", BUNDLE)],
    );
    let mut request = export_request(&slot, "lane-w2", 100_000);
    request.rescue = RescueRequirement::Required;
    f.store
        .export_with(
            &manual("export-b", coord(), 30),
            &id("b"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    fs::remove_dir_all(&slot).unwrap();
    let reading = f
        .store
        .export_status_with(&op("export-b"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Exported, "{reading:?}");
    assert_reading_allows_no_teardown(&reading);
    assert!(reading.remaining.is_empty());
    f.dispatch_with("c", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
        ];
    });
    let slot = slot_with(&f, "slot-c", &[("h.md", b"hi\n")]);
    let mut request = export_request(&slot, "lane-w3", 100_000);
    request.rescue = RescueRequirement::Required;
    f.store
        .export_with(
            &manual("export-c", coord(), 30),
            &id("c"),
            request,
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    let reading = f
        .store
        .export_status_with(&op("export-c"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Refused, "{reading:?}");
    assert_eq!(
        remaining_names(&reading),
        ["output-not-held", "rescue-missing"]
    );

    // Held means the destination still produces the recorded hash. A
    // cold object deleted without a prune and a corrupt tree object
    // both move to remaining, and a pruned export reads as gone however
    // honestly it landed once.
    f.dispatch_with("d", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("evidence", OutputKind::LargeEvidence, "e.bin"),
        ];
    });
    let slot = slot_with(&f, "slot-d", &[("h.md", b"hi\n"), ("e.bin", b"evidence")]);
    let receipt = f
        .store
        .export_with(
            &manual("export-d", coord(), 30),
            &id("d"),
            export_request(&slot, "lane-w4", 100_000),
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    let OutputDestination::LocalOnly(locator) = &receipt.exported[1].destination else {
        panic!("expected cold storage")
    };
    fs::remove_file(cold.join(locator)).unwrap();
    let reading = f
        .store
        .export_status_with(&op("export-d"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Partial, "{reading:?}");
    assert_eq!(remaining_names(&reading), ["output-not-held"]);
    let OutputDestination::Tree(locator) = &receipt.exported[0].destination else {
        panic!("expected the tree")
    };
    fs::write(tree.join(locator), b"tampered\n").unwrap();
    let reading = f
        .store
        .export_status_with(&op("export-d"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Refused, "{reading:?}");
    assert_eq!(
        remaining_names(&reading),
        ["output-read-back-failed", "output-not-held"]
    );
    f.dispatch_with("e", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot = slot_with(&f, "slot-e", &[("h.md", b"hi\n")]);
    f.store
        .export_with(
            &manual("export-e", coord(), 30),
            &id("e"),
            export_request(&slot, "lane-w5", 100),
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    f.store
        .prune_outputs_with(
            &manual("prune-e", coord(), 200),
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    let reading = f
        .store
        .export_status_with(&op("export-e"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Refused, "{reading:?}");
    assert_eq!(remaining_names(&reading), ["output-pruned"]);

    // One operation answers only for itself. The same bytes a later
    // incarnation re-exports count as held under its own operation,
    // while an earlier handoff doesn't answer for an incarnation whose
    // slot wasn't there.
    f.dispatch_with("g", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot = slot_with(&f, "slot-g", &[("h.md", b"first\n")]);
    for operation in ["export-g1", "export-g2"] {
        let receipt = f
            .store
            .export_with(
                &manual(operation, coord(), 30),
                &id("g"),
                export_request(&slot, "lane-w6", 100_000),
                Some(InjectedCold::Local(&fake)),
            )
            .unwrap();
        assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    }
    assert_eq!(f.store.show(&id("g")).unwrap().exported_outputs.len(), 1);
    let reading = f
        .store
        .export_status_with(&op("export-g2"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Exported, "{reading:?}");
    let receipt = f
        .store
        .export_with(
            &manual("export-g3", coord(), 30),
            &id("g"),
            export_request(&f.work_root().join("slot-g-gone"), "lane-w6", 100_000),
            Some(InjectedCold::Local(&fake)),
        )
        .unwrap();
    assert_eq!(refusal_names(&receipt), ["slot-root-missing"]);
    let reading = f
        .store
        .export_status_with(&op("export-g3"), Some(InjectedCold::Local(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Refused, "{reading:?}");
    assert!(reading.exported.is_empty());
    assert_eq!(remaining_names(&reading), ["output-not-held"]);

    // A different request under a framed operation spends it, even when
    // the first attempt landed nothing, because the frame is what a
    // status reading measures the operation against.
    error_named(
        f.store.export_with(
            &manual("export-c", coord(), 40),
            &id("c"),
            export_request(&f.work_root().join("elsewhere"), "lane-w3", 100_000),
            Some(InjectedCold::Local(&fake)),
        ),
        "spent-op",
    );
}

#[test]
fn exported_door_needs_a_configured_store_and_honest_declarations() {
    let f = Fixture::new();
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot = slot_with(&f, "slot-a", &[("h.md", b"hi\n")]);
    error_named(
        f.store.export_outputs(
            &f.m(coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        ),
        "outputs-not-configured",
    );
    let mut facts = f.facts();
    facts.outputs = vec![
        declared("handoff", OutputKind::CoordinationText, "h.md"),
        declared("handoff", OutputKind::CoordinationText, "other.md"),
    ];
    error_named(
        f.store.create(&f.m(coord(), 10), Some(id("dup")), facts),
        "declared more than once",
    );
    let mut facts = f.facts();
    facts.outputs = vec![declared(
        "handoff",
        OutputKind::CoordinationText,
        "/elsewhere/h.md",
    )];
    error_named(
        f.store.create(&f.m(coord(), 10), Some(id("abs")), facts),
        "plain relative path",
    );
}

#[test]
fn exported_a_deadline_an_old_frame_kept_doesnt_make_it_another_request() {
    // The fold compares a second frame of one operation through
    // same_request, and a frame written before the deadline left the
    // operation still carries that attempt's timeline in extra.
    let frame = ExportOperation {
        operation_id: op("export-a"),
        commit: CommitRef::parse("abc123").unwrap(),
        owner: OwnerRecordRef::parse("lane-w1").unwrap(),
        expires_at: at(100_000),
        rescue: RescueRequirement::Required,
        extra: Default::default(),
    };
    let mut old = frame.clone();
    old.extra.insert(
        "deadline".into(),
        serde_json::json!({"t0": at(1_000), "quiesce_seconds": 300,
                           "export_seconds": 1_200}),
    );
    let mut later = old.clone();
    later.extra.insert(
        "deadline".into(),
        serde_json::json!({"t0": at(10_000), "quiesce_seconds": 300,
                           "export_seconds": 1_200}),
    );
    assert_ne!(old, frame, "the deadlines really do differ");
    assert!(old.same_request(&frame));
    assert!(frame.same_request(&old));
    assert!(old.same_request(&later));
    // Everything else still tells two requests apart, an unknown field
    // included, because this binary can't say what a newer one meant.
    let mut other = frame.clone();
    other.commit = CommitRef::parse("def456").unwrap();
    assert!(!old.same_request(&other));
    let mut unknown = old.clone();
    unknown
        .extra
        .insert("future_hint".into(), serde_json::json!({"n": 1}));
    assert!(!unknown.same_request(&old));
    let mut changed = unknown.clone();
    changed
        .extra
        .insert("future_hint".into(), serde_json::json!({"n": 2}));
    assert!(!unknown.same_request(&changed));
}

#[test]
fn exported_the_tree_lives_under_experiments_and_small_text_stays_in_ai_docs() {
    let f = Fixture::new();
    // Anywhere else refuses by name, `ignored/experiments` itself and a
    // local cold root outside it included. None of these stores a
    // config, so the next spelling gets judged on its own.
    for (root, cold) in [
        ("outputs", "ignored/experiments/outputs-cold"),
        ("ignored/experiments", "ignored/experiments/outputs-cold"),
        ("ai_docs/outputs", "ignored/experiments/outputs-cold"),
        ("ignored/experiments/outputs", "cold"),
        ("ignored/experiments/outputs", "ignored/experiments"),
    ] {
        let mut config = outputs_config(&f, 10_000, 100_000, 10_000);
        config.root = f.work_root().join(root);
        config.cold_root = Some(f.work_root().join(cold));
        error_named(init_outputs(&f, config), "outputs-root-outside-experiments");
    }
    let (tree, _cold) = configure_outputs(&f, 10_000, 100_000, 10_000);

    // Small tracked text doesn't declare here at all.
    let mut facts = f.facts();
    facts.outputs = vec![declared("report", OutputKind::SmallText, "report.md")];
    let error = error_named(
        f.store.create(&f.m(coord(), 10), Some(id("report")), facts),
        "small-text-belongs-in-ai-docs",
    );
    assert!(error.contains("ai_docs"), "{error}");

    // A journal written before the decision gets the same answer at the
    // door rather than a quiet copy into the tree.
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![declared("notes", OutputKind::CoordinationText, "notes.md")];
    });
    let mut created = f
        .store
        .events(None)
        .unwrap()
        .into_iter()
        .find(|e| e.assignment_id == id("a") && matches!(e.event, EventKind::Created { .. }))
        .unwrap();
    if let EventKind::Created { facts, .. } = &mut created.event {
        facts.outputs[0].kind = OutputKind::SmallText;
    }
    created.seal().unwrap();
    f.hand_write(&created);
    let slot = slot_with(&f, "slot-a", &[("notes.md", b"a report\n")]);
    let receipt = f
        .store
        .export_outputs(
            &manual("export-a", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
    assert_eq!(refusal_names(&receipt), ["small-text-belongs-in-ai-docs"]);
    assert!(snapshot(&tree).is_empty());
    assert!(slot.join("notes.md").exists());

    // Coordination lands in its assignment's own subdirectory.
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot = slot_with(&f, "slot-b", &[("h.md", b"the handoff\n")]);
    let receipt = f
        .store
        .export_outputs(
            &manual("export-b", coord(), 30),
            &id("b"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    let OutputDestination::Tree(locator) = &receipt.exported[0].destination else {
        panic!(
            "expected the tree, got {}",
            receipt.exported[0].destination.label()
        )
    };
    assert!(locator.starts_with("b/handoff/"), "{locator}");
    assert!(tree.join("b").join("handoff").is_dir());
    assert_eq!(tree_bytes(&tree, &receipt.exported[0]), b"the handoff\n");
}

#[test]
fn exported_without_a_bucket_large_evidence_stays_local_only_under_quota() {
    let f = Fixture::new();
    let (_tree, cold) = configure_outputs(&f, 30, 1_000, 1_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("evidence", OutputKind::LargeEvidence, "e.bin"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[("h.md", b"1234567890"), ("e.bin", b"12345678901234567890")],
    );
    let receipt = f
        .store
        .export_outputs(
            &manual("export-a", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert!(
        receipt.cold_storage.contains("stay local only")
            && receipt.cold_storage.contains("nothing was uploaded"),
        "{}",
        receipt.cold_storage
    );
    let evidence = &receipt.exported[1];
    assert!(
        matches!(evidence.destination, OutputDestination::LocalOnly(_)),
        "{}",
        evidence.destination.label()
    );
    assert_eq!(evidence.assignment_id, id("a"));
    assert_eq!(evidence.sha256, sha256_hex(b"12345678901234567890"));
    assert_eq!(evidence.bytes, 20);
    assert_eq!(evidence.expires_at, at(100_000));
    assert_eq!(cold_bytes(&cold, evidence), b"12345678901234567890");
    let json = serde_json::to_value(&receipt).unwrap();
    assert_eq!(json["exported"][1]["destination"]["store"], "local-only");
    assert!(json["cold_storage"]
        .as_str()
        .unwrap()
        .contains("local only"));
    // The reconciliation reading doesn't sound more uploaded either.
    let reading = f.store.export_status(&op("export-a")).unwrap();
    assert_eq!(reading.cold_storage, receipt.cold_storage);

    // Local only isn't a way around a bound: 30 present bytes plus one
    // more lane export refuses by quota and keeps the slot.
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![declared("evidence", OutputKind::LargeEvidence, "e.bin")];
    });
    let slot_b = slot_with(&f, "slot-b", &[("e.bin", b"x")]);
    let refused = f
        .store
        .export_outputs(
            &manual("export-b", coord(), 40),
            &id("b"),
            export_request(&slot_b, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(
        refusal_names(&refused),
        ["outputs-lane-quota"],
        "{refused:?}"
    );
    assert!(refused.cold_storage.contains("local only"));
    assert!(slot_b.join("e.bin").exists());
}

#[test]
fn exported_manifold_needs_a_project_bucket_and_prefix_with_no_default() {
    let f = Fixture::new();
    let attempt = |change: &dyn Fn(&mut OutputsConfig)| {
        let mut config = outputs_config(&f, 10_000, 100_000, 10_000);
        config.cold_root = None;
        change(&mut config);
        init_outputs(&f, config)
    };
    error_named(attempt(&|_| {}), "outputs-cold-not-configured");
    error_named(
        attempt(&|c| c.manifold = Some(manifold("", "agent-utils/outputs"))),
        "manifold-bucket-required",
    );
    error_named(
        attempt(&|c| c.manifold = Some(manifold("   ", "agent-utils/outputs"))),
        "manifold-bucket-required",
    );
    error_named(
        attempt(&|c| c.manifold = Some(manifold("project-bucket", ""))),
        "manifold-prefix-required",
    );
    error_named(
        attempt(&|c| c.manifold = Some(manifold("a/b", "outputs"))),
        "manifold-bucket-invalid",
    );
    error_named(
        attempt(&|c| c.manifold = Some(manifold("project-bucket", "../outputs"))),
        "manifold-prefix-invalid",
    );
    error_named(
        attempt(&|c| c.manifold = Some(manifold("project-bucket", "/outputs"))),
        "manifold-prefix-invalid",
    );
    // A bucket with a local directory beside it would invite the quiet
    // fallback the receipt mustn't hide.
    let mut both = outputs_config(&f, 10_000, 100_000, 10_000);
    both.manifold = Some(manifold("project-bucket", "agent-utils/outputs"));
    error_named(init_outputs(&f, both), "outputs-cold-ambiguous");

    // The pair the coordinators named stands, a re-init with the same
    // spelling changes nothing, and another bucket can't take the store
    // over once provenance points at the first.
    configure_manifold(&f, 10_000, 100_000, 10_000);
    let config = f.store.config().unwrap().outputs.unwrap();
    assert_eq!(
        config.manifold,
        Some(manifold("project-bucket", "agent-utils/outputs"))
    );
    assert!(config.cold_root.is_none());
    let mut same = outputs_config(&f, 10_000, 100_000, 10_000);
    same.cold_root = None;
    same.manifold = Some(manifold("project-bucket", "agent-utils/outputs"));
    assert!(init_outputs(&f, same).unwrap().added.is_empty());
    let mut other = outputs_config(&f, 10_000, 100_000, 10_000);
    other.cold_root = None;
    other.manifold = Some(manifold("other-bucket", "agent-utils/outputs"));
    error_named(init_outputs(&f, other), "outputs-config-conflict");
}

#[test]
fn exported_a_configured_bucket_without_a_client_refuses_by_name() {
    let f = Fixture::new();
    let tree = configure_manifold(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("evidence", OutputKind::LargeEvidence, "e.bin"),
            declared("rescue", OutputKind::RescueBundle, "r.bundle"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("h.md", b"the handoff\n"),
            ("e.bin", b"evidence bytes"),
            ("r.bundle", BUNDLE),
        ],
    );
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    let receipt = f
        .store
        .export_outputs(&manual("export-a", coord(), 30), &id("a"), request)
        .unwrap();
    // The handoff lands and the cold objects refuse. Nothing falls back
    // to a local directory under a Manifold name, and teardown doesn't
    // get an exported answer from half a harvest.
    assert_eq!(receipt.status, ExportStatus::Partial, "{receipt:?}");
    assert!(!receipt.teardown_allowed);
    assert_eq!(receipt.exported.len(), 1);
    assert_eq!(
        refusal_names(&receipt),
        ["manifold-client-unavailable", "manifold-client-unavailable"]
    );
    assert!(
        receipt.refused[0].detail.contains("project-bucket")
            && receipt.refused[0].detail.contains("agent-utils/outputs"),
        "{}",
        receipt.refused[0].detail
    );
    assert!(
        receipt.cold_storage.contains("project-bucket")
            && receipt.cold_storage.contains("no real Manifold client"),
        "{}",
        receipt.cold_storage
    );
    assert_eq!(snapshot(&tree).len(), 1);
    assert!(!f
        .work_root()
        .join("ignored/experiments/outputs-cold")
        .exists());
    assert!(slot.join("e.bin").exists() && slot.join("r.bundle").exists());
    assert_eq!(f.store.show(&id("a")).unwrap().exported_outputs.len(), 1);
}

#[test]
fn exported_a_fake_manifold_client_carries_hash_size_assignment_and_expiry() {
    let f = Fixture::new();
    configure_manifold(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("evidence", OutputKind::LargeEvidence, "e.bin"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[("h.md", b"the handoff\n"), ("e.bin", b"evidence bytes")],
    );
    let fake = FakeManifold::default();
    let receipt = f
        .store
        .export_with(
            &manual("export-a", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100),
            Some(InjectedCold::Manifold(&fake)),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    let evidence = &receipt.exported[1];
    let hash = sha256_hex(b"evidence bytes");
    assert_eq!(evidence.assignment_id, id("a"));
    assert_eq!(evidence.sha256, hash);
    assert_eq!(evidence.bytes, 14);
    assert_eq!(evidence.expires_at, at(100));
    assert_eq!(
        evidence.destination,
        OutputDestination::Manifold(format!("project-bucket/agent-utils/outputs/{hash}"))
    );
    assert_eq!(
        fake.objects
            .borrow()
            .get(&(
                "project-bucket".to_owned(),
                format!("agent-utils/outputs/{hash}")
            ))
            .map(Vec::as_slice),
        Some(b"evidence bytes".as_slice())
    );
    let json = serde_json::to_value(&receipt).unwrap();
    assert_eq!(json["exported"][1]["destination"]["store"], "manifold");
    assert_eq!(json["exported"][1]["assignment_id"], "a");
    assert_eq!(json["exported"][1]["sha256"], hash);
    assert_eq!(json["exported"][1]["bytes"], 14);
    assert!(json["exported"][1].get("expires_at").is_some());

    // A later operation without a client doesn't answer exported from
    // the journal's memory of the bucket.
    let again = f
        .store
        .export_outputs(
            &manual("export-a2", coord(), 35),
            &id("a"),
            export_request(&slot, "lane-w1", 100),
        )
        .unwrap();
    assert_eq!(again.status, ExportStatus::Partial, "{again:?}");
    assert_eq!(refusal_names(&again), ["manifold-client-unavailable"]);

    // Status reads it back through the client, and without one it says
    // unreachable rather than absent.
    let reading = f
        .store
        .export_status_with(&op("export-a"), Some(InjectedCold::Manifold(&fake)))
        .unwrap();
    assert_eq!(reading.status, ExportStatus::Exported, "{reading:?}");
    let reading = f.store.export_status(&op("export-a")).unwrap();
    assert_eq!(reading.status, ExportStatus::Partial, "{reading:?}");
    assert_eq!(remaining_names(&reading), ["manifold-client-unavailable"]);
    assert_reading_allows_no_teardown(&reading);

    // A prune without a client proves nothing about the bucket, so the
    // evidence stays and keeps counting. The handoff still goes.
    let prune = f
        .store
        .prune_outputs(&manual("prune-1", coord(), 200))
        .unwrap();
    assert_eq!(prune.pruned.len(), 1, "{prune:?}");
    assert_eq!(prune.kept.len(), 1);
    assert_eq!(prune.kept[0].name, "manifold-client-unavailable");
    assert_eq!(fake.objects.borrow().len(), 1);
    let prune = f
        .store
        .prune_outputs_with(
            &manual("prune-2", coord(), 300),
            Some(InjectedCold::Manifold(&fake)),
        )
        .unwrap();
    assert_eq!(prune.pruned.len(), 1, "{prune:?}");
    assert!(prune.kept.is_empty());
    assert!(fake.objects.borrow().is_empty());
}

#[test]
fn exported_only_a_coordinator_raises_a_lane_bound_and_history_keeps_it() {
    let f = Fixture::new();
    configure_outputs(&f, 20, 40, 10_000);
    let dispatch = |name: &str, bytes: &[u8]| {
        f.dispatch_with(name, |facts| {
            facts.outputs = vec![declared("evidence", OutputKind::LargeEvidence, "e.bin")];
        });
        slot_with(&f, &format!("slot-{name}"), &[("e.bin", bytes)])
    };
    let export = |operation: &str, name: &str, slot: &Path, seconds: i64| {
        f.store
            .export_outputs(
                &manual(operation, coord(), seconds),
                &id(name),
                export_request(slot, "lane-w1", 100_000),
            )
            .unwrap()
    };
    let raise = |operation: &str, who: Actor, name: &str, bound: u64, reason: &str, at_s: i64| {
        f.store.raise_outputs_lane_bound(
            &manual(operation, who, at_s),
            &id(name),
            OwnerRecordRef::parse("lane-w1").unwrap(),
            bound,
            reason,
        )
    };
    let slot_a = dispatch("a", b"123456789012345678901");
    let refused = export("export-a", "a", &slot_a, 30);
    assert_eq!(
        refusal_names(&refused),
        ["outputs-lane-quota"],
        "{refused:?}"
    );
    assert!(refused.refused[0].detail.contains("coordinator to raise"));

    // Neither the holder's lane nor a stranger takes this door, and a
    // raise that doesn't go up or gives no reason isn't one.
    error_named(
        raise("raise-w", worker(), "a", 30, "I need it", 31),
        "not-the-coordinator",
    );
    error_named(
        raise("raise-s", stranger(), "a", 30, "trust me", 31),
        "not-the-coordinator",
    );
    error_named(
        raise("raise-flat", coord(), "a", 20, "the same bound", 31),
        "outputs-lane-bound-not-a-raise",
    );
    error_named(
        raise("raise-blank", coord(), "a", 30, "  ", 31),
        "needs a reason",
    );
    assert!(f
        .store
        .show(&id("a"))
        .unwrap()
        .output_lane_bound_raises
        .is_empty());

    let view = raise(
        "raise-1",
        coord(),
        "a",
        30,
        "the gate evidence is the deliverable",
        32,
    )
    .unwrap();
    assert_eq!(view.output_lane_bound_raises.len(), 1);
    let recorded = &view.output_lane_bound_raises[0];
    assert_eq!(recorded.owner.as_str(), "lane-w1");
    assert_eq!(recorded.previous_bound_bytes, 20);
    assert_eq!(recorded.bound_bytes, 30);
    assert_eq!(recorded.reason, "the gate evidence is the deliverable");
    assert_eq!(recorded.raised_by.lane.to_string(), "coord");
    assert!(view.history.contains(&recorded.event_id));
    let events = f.store.events(Some(&id("a"))).unwrap();
    let event = events
        .iter()
        .find(|e| e.event.name() == "output-lane-bound-raised")
        .expect("the raise is history, not a config edit");
    assert_eq!(event.event_id, recorded.event_id);
    assert_eq!(event.op_id, op("raise-1"));
    // A retry finds its own raise standing, and a smaller raise after
    // it refuses rather than shrinking the bound by spelling.
    let view = raise(
        "raise-1",
        coord(),
        "a",
        30,
        "the gate evidence is the deliverable",
        33,
    )
    .unwrap();
    assert_eq!(view.output_lane_bound_raises.len(), 1);
    error_named(
        raise("raise-down", coord(), "a", 25, "actually less", 34),
        "outputs-lane-bound-not-a-raise",
    );

    // The refused export now lands under a fresh operation, and the
    // bound follows the owner to another assignment.
    let receipt = export("export-a2", "a", &slot_a, 40);
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    let slot_b = dispatch("b", b"12345678");
    let receipt = export("export-b", "b", &slot_b, 41);
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");

    // Raising the lane doesn't raise the harness.
    raise("raise-2", coord(), "b", 100, "more evidence coming", 42).unwrap();
    let slot_c = dispatch("c", b"123456789012");
    let refused = export("export-c", "c", &slot_c, 43);
    assert_eq!(
        refusal_names(&refused),
        ["outputs-aggregate-quota"],
        "{refused:?}"
    );
    assert!(slot_c.join("e.bin").exists());

    // The fold won't free room on a sealed hand-written raise that goes
    // backwards, whatever the door would have said.
    let base = f
        .store
        .events(Some(&id("a")))
        .unwrap()
        .into_iter()
        .find(|e| e.event.name() == "output-lane-bound-raised")
        .unwrap();
    let mut hand = f.craft(&base, "raise-hand");
    hand.event = EventKind::OutputLaneBoundRaised {
        owner: OwnerRecordRef::parse("lane-w1").unwrap(),
        previous_bound_bytes: 500,
        bound_bytes: 400,
        reason: "backwards".into(),
        extra: Default::default(),
    };
    hand.seal().unwrap();
    f.hand_write(&hand);
    assert_eq!(
        f.store
            .show(&id("a"))
            .unwrap()
            .output_lane_bound_raises
            .len(),
        1
    );
    assert!(
        conflict_names(&f).contains(&"output-lane-bound-raise-invalid".to_owned()),
        "{:?}",
        conflict_names(&f)
    );
}

/// The teardown timeline the clean-lane fixtures sit inside: teardown
/// started at 0, the lane quiesced at 25 and the reaper captured its
/// proof at 28, and the export window closes at 1,500.
fn teardown_deadline() -> ExportDeadline {
    ExportDeadline {
        t0: at(0),
        quiesce_seconds: 300,
        export_seconds: 1_200,
    }
}

#[test]
fn exported_a_spent_operation_doesnt_answer_for_destinations_that_vanished() {
    // The cold review's P1. The same-operation retry used to push each
    // journaled item straight into the receipt after checking only that
    // the fold still carried it, so it printed exported over zero bytes
    // while a status reading of the same operation said refused.
    let f = Fixture::new();
    let (tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"the handoff\n"),
            ("evidence.bin", b"evidence bytes"),
        ],
    );
    let receipt = f
        .store
        .export_outputs(
            &manual("export-1", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");

    // Both destinations vanish without a prune recording either one.
    fs::remove_dir_all(&tree).unwrap();
    fs::remove_dir_all(&cold).unwrap();
    let reading = f.store.export_status(&op("export-1")).unwrap();
    assert_eq!(reading.status, ExportStatus::Refused, "{reading:?}");
    assert_reading_allows_no_teardown(&reading);
    assert_eq!(
        remaining_names(&reading),
        ["output-not-held", "output-not-held"]
    );

    // The operation is spent, so its id can't answer again from the
    // journal. The receipt and the status reading have to tell one story.
    let retry = f
        .store
        .export_outputs(
            &manual("export-1", coord(), 40),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(retry.status, ExportStatus::Refused, "{retry:?}");
    assert!(!retry.teardown_allowed);
    assert!(retry.exported.is_empty());
    assert_eq!(refusal_names(&retry), ["export-operation-spent"]);
    assert!(
        retry.refused[0].detail.contains("fresh operation"),
        "{}",
        retry.refused[0].detail
    );

    // A fresh attempt re-reads each destination, finds nothing there,
    // and lands the slot's bytes again before it says exported.
    let fresh = f
        .store
        .export_outputs(
            &manual("export-2", coord(), 50),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(fresh.status, ExportStatus::Exported, "{fresh:?}");
    assert_eq!(tree_bytes(&tree, &fresh.exported[0]), b"the handoff\n");
    assert_eq!(cold_bytes(&cold, &fresh.exported[1]), b"evidence bytes");
    assert_eq!(f.store.show(&id("a")).unwrap().exported_outputs.len(), 2);

    // Destinations and slot both gone is a refusal on the live call,
    // never an exported answer borrowed from an earlier operation.
    fs::remove_dir_all(&tree).unwrap();
    fs::remove_dir_all(&cold).unwrap();
    fs::remove_dir_all(&slot).unwrap();
    let gone = f
        .store
        .export_outputs(
            &manual("export-3", coord(), 60),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(gone.status, ExportStatus::Refused, "{gone:?}");
    assert!(!gone.teardown_allowed);
    assert!(gone.exported.is_empty());
}

#[test]
fn exported_work_a_lane_does_after_a_partial_isnt_settled_by_the_old_proof() {
    // The cold review's P2. A partial refusal is exactly the answer that
    // keeps the slot until the lane produces what's missing, so the lane
    // runs on. The retry used to skip a declared bundle without looking
    // whenever a proof stood, and it never even judged the retry's own
    // proof, which let new unpushed work die behind an exported answer.
    let f = Fixture::new();
    let (_tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    let clean_attempt = |name: &str, operation: &str| {
        f.dispatch_with(name, |facts| {
            facts.outputs = vec![
                declared("handoff", OutputKind::CoordinationText, "handoff.md"),
                declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
            ];
        });
        let slot = f.work_root().join(format!("slot-{name}"));
        fs::create_dir_all(&slot).unwrap();
        let mut request = export_request(&slot, "lane-w1", 100_000);
        request.rescue = RescueRequirement::Required;
        request.empty_rescue = Some(proven_empty());
        request.deadline = Some(teardown_deadline());
        let receipt = f
            .store
            .export_outputs(&manual(operation, coord(), 30), &id(name), request)
            .unwrap();
        assert_eq!(receipt.status, ExportStatus::Partial, "{receipt:?}");
        assert_eq!(refusal_names(&receipt), ["output-missing"]);
        assert_eq!(receipt.empty_rescue, Some(proven_empty()));
        slot
    };

    // The lane writes its handoff and produces a bundle of new work.
    let slot = clean_attempt("a", "export-a1");
    fs::write(slot.join("handoff.md"), b"handoff v2\n").unwrap();
    fs::write(
        slot.join("rescue.bundle"),
        b"# v3 git bundle\nnew unpushed work",
    )
    .unwrap();
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    let retry = f
        .store
        .export_outputs(&manual("export-a1", coord(), 40), &id("a"), request.clone())
        .unwrap();
    assert_eq!(retry.status, ExportStatus::Refused, "{retry:?}");
    assert!(!retry.teardown_allowed);
    assert_eq!(refusal_names(&retry), ["export-operation-spent"]);
    // The fresh attempt carries no proof over, so it collects the bundle
    // that's actually standing in the slot.
    let fresh = f
        .store
        .export_outputs(&manual("export-a2", coord(), 50), &id("a"), request)
        .unwrap();
    assert_eq!(fresh.status, ExportStatus::Exported, "{fresh:?}");
    assert!(fresh.empty_rescue.is_none());
    assert_eq!(fresh.exported.len(), 2);
    assert_eq!(
        cold_bytes(&cold, &fresh.exported[1]),
        b"# v3 git bundle\nnew unpushed work"
    );

    // Same start, and this time the reaper's new proof is dirty. Neither
    // the spent operation nor a fresh one may settle the rescue on the
    // clean reading from before the lane ran on.
    let slot = clean_attempt("b", "export-b1");
    fs::write(slot.join("handoff.md"), b"handoff v2\n").unwrap();
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.empty_rescue = Some(EmptyRescue {
        porcelain_status: " M src/lib.rs\n".into(),
        ..proven_empty()
    });
    request.deadline = Some(teardown_deadline());
    let retry = f
        .store
        .export_outputs(&manual("export-b1", coord(), 40), &id("b"), request.clone())
        .unwrap();
    assert_eq!(retry.status, ExportStatus::Refused, "{retry:?}");
    assert_eq!(refusal_names(&retry), ["export-operation-spent"]);
    let fresh = f
        .store
        .export_outputs(&manual("export-b2", coord(), 50), &id("b"), request)
        .unwrap();
    assert_eq!(fresh.status, ExportStatus::Refused, "{fresh:?}");
    assert!(!fresh.teardown_allowed);
    assert!(fresh.empty_rescue.is_none());
    assert!(
        refusal_names(&fresh)
            .iter()
            .all(|name| *name == "rescue-missing"),
        "{fresh:?}"
    );
}

#[test]
fn exported_a_rewritten_handoff_lands_as_what_the_slot_holds_now() {
    // The cold review's P2b. Journaled items came back as they were
    // first exported and the source wasn't re-read, so a handoff the
    // lane rewrote after a partial attempt died with the slot while the
    // receipt reported the old text as exported.
    let f = Fixture::new();
    let (tree, _cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
        ];
    });
    let slot = slot_with(&f, "slot-a", &[("handoff.md", b"handoff v1\n")]);
    let receipt = f
        .store
        .export_outputs(
            &manual("export-1", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Partial, "{receipt:?}");
    assert_eq!(tree_bytes(&tree, &receipt.exported[0]), b"handoff v1\n");

    fs::write(slot.join("handoff.md"), b"handoff v2\n").unwrap();
    fs::write(slot.join("evidence.bin"), b"evidence bytes").unwrap();
    let retry = f
        .store
        .export_outputs(
            &manual("export-1", coord(), 40),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(retry.status, ExportStatus::Refused, "{retry:?}");
    assert_eq!(refusal_names(&retry), ["export-operation-spent"]);
    // The fresh attempt reads the source again, so the rewritten
    // handoff lands under its new hash beside the version a review may
    // still cite rather than over it.
    let fresh = f
        .store
        .export_outputs(
            &manual("export-2", coord(), 50),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(fresh.status, ExportStatus::Exported, "{fresh:?}");
    assert_eq!(fresh.exported[0].sha256, sha256_hex(b"handoff v2\n"));
    assert_eq!(tree_bytes(&tree, &fresh.exported[0]), b"handoff v2\n");
    let reading = f.store.export_status(&op("export-2")).unwrap();
    assert_eq!(reading.status, ExportStatus::Exported, "{reading:?}");
    assert_eq!(reading.exported[0].sha256, sha256_hex(b"handoff v2\n"));
}

#[test]
fn exported_the_same_bytes_dont_answer_under_an_expiry_nobody_granted() {
    // The cold review's P3. Re-exporting the same bytes under a new
    // operation returned the first export's record with its expiry, so
    // a request at 150 that asked to keep the bytes until 100,000
    // answered exported with both objects already expired at 100.
    let f = Fixture::new();
    let (tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"the handoff\n"),
            ("evidence.bin", b"evidence bytes"),
        ],
    );
    let receipt = f
        .store
        .export_outputs(
            &manual("export-1", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");

    let again = f
        .store
        .export_outputs(
            &manual("export-2", coord(), 150),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(again.status, ExportStatus::Refused, "{again:?}");
    assert!(!again.teardown_allowed);
    assert!(
        again.exported.is_empty(),
        "nothing expired counts: {again:?}"
    );
    assert_eq!(
        refusal_names(&again),
        [
            "output-expiry-shorter-than-requested",
            "output-expiry-shorter-than-requested"
        ]
    );
    // The refused operation doesn't borrow the objects for its status
    // reading either.
    let reading = f.store.export_status(&op("export-2")).unwrap();
    assert_eq!(reading.status, ExportStatus::Refused, "{reading:?}");
    assert_reading_allows_no_teardown(&reading);

    // Shorter than asked is the refusal, not merely already expired: a
    // record that runs to 1,000 can't answer a request for 2,000.
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot_b = slot_with(&f, "slot-b", &[("h.md", b"hi\n")]);
    f.store
        .export_outputs(
            &manual("export-b1", coord(), 30),
            &id("b"),
            export_request(&slot_b, "lane-w2", 1_000),
        )
        .unwrap();
    let again = f
        .store
        .export_outputs(
            &manual("export-b2", coord(), 40),
            &id("b"),
            export_request(&slot_b, "lane-w2", 2_000),
        )
        .unwrap();
    assert_eq!(again.status, ExportStatus::Refused, "{again:?}");
    assert_eq!(
        refusal_names(&again),
        ["output-expiry-shorter-than-requested"]
    );
    // Asking for what the record already grants still deduplicates.
    let same = f
        .store
        .export_outputs(
            &manual("export-b3", coord(), 50),
            &id("b"),
            export_request(&slot_b, "lane-w2", 1_000),
        )
        .unwrap();
    assert_eq!(same.status, ExportStatus::Exported, "{same:?}");
    assert_eq!(same.exported[0].expires_at, at(1_000));

    // The slot stayed, which is what makes a longer window reachable at
    // all: a prune proves the expired bytes gone, and a fresh attempt
    // lands the slot's copy under the expiry it asks for.
    let prune = f
        .store
        .prune_outputs(&manual("prune-1", coord(), 151))
        .unwrap();
    assert_eq!(prune.pruned.len(), 2, "{prune:?}");
    let fresh = f
        .store
        .export_outputs(
            &manual("export-3", coord(), 160),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(fresh.status, ExportStatus::Exported, "{fresh:?}");
    assert!(
        fresh
            .exported
            .iter()
            .all(|output| output.expires_at == at(100_000)),
        "{fresh:?}"
    );
    assert_eq!(tree_bytes(&tree, &fresh.exported[0]), b"the handoff\n");
    assert_eq!(cold_bytes(&cold, &fresh.exported[1]), b"evidence bytes");
    // Both records stand in the fold now, and the pruned one doesn't
    // answer for the attempt that landed the bytes again.
    let reading = f.store.export_status(&op("export-3")).unwrap();
    assert_eq!(reading.status, ExportStatus::Exported, "{reading:?}");
    assert_reading_allows_no_teardown(&reading);
}

#[test]
fn exported_an_empty_or_garbage_file_isnt_a_present_rescue() {
    // The cold review's P4. Nothing checked a rescue bundle on its
    // face, so a zero-byte file left by a `git bundle create` nobody
    // checked, and a file of plain words, both answered exported with
    // teardown allowed.
    let f = Fixture::new();
    let (_tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    let attempt = |name: &str, bundle: &[u8], proof: bool| {
        f.dispatch_with(name, |facts| {
            facts.outputs = vec![
                declared("handoff", OutputKind::CoordinationText, "handoff.md"),
                declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
            ];
        });
        let slot = slot_with(
            &f,
            &format!("slot-{name}"),
            &[("handoff.md", b"hi\n"), ("rescue.bundle", bundle)],
        );
        let mut request = export_request(&slot, "lane-w1", 100_000);
        request.rescue = RescueRequirement::Required;
        if proof {
            request.empty_rescue = Some(proven_empty());
            request.deadline = Some(teardown_deadline());
        }
        f.store
            .export_outputs(
                &manual(&format!("export-{name}"), coord(), 30),
                &id(name),
                request,
            )
            .unwrap()
    };
    for (name, bundle, proof) in [
        ("empty", b"".as_slice(), false),
        ("garbage", b"not a git bundle at all".as_slice(), false),
        // A file claiming to carry the work doesn't get waved through by
        // a clean proof beside it. The two readings contradict each
        // other, and the channel can't pick the convenient one.
        ("garbage-proof", b"not a git bundle at all".as_slice(), true),
        ("v4", b"# v4 git bundle\nwork".as_slice(), false),
        ("headless", b"# v3 git bundle work".as_slice(), false),
    ] {
        let receipt = attempt(name, bundle, proof);
        assert_eq!(receipt.status, ExportStatus::Refused, "{name}: {receipt:?}");
        assert!(!receipt.teardown_allowed, "{name}");
        assert!(receipt.exported.is_empty(), "{name}: {receipt:?}");
        assert!(
            refusal_names(&receipt).contains(&"rescue-bundle-malformed"),
            "{name}: {receipt:?}"
        );
        assert!(receipt.empty_rescue.is_none(), "{name}");
    }
    assert!(snapshot(&cold).is_empty(), "no malformed bytes travelled");

    // Both spellings git writes stand, and the bytes read back whole.
    // What the header can't say is whether the rest is truncated, which
    // is why the hook has the reaper run `git bundle verify` first.
    for (name, bundle) in [
        ("v2", b"# v2 git bundle\nunpushed work".as_slice()),
        ("v3", b"# v3 git bundle\nunpushed work".as_slice()),
    ] {
        let receipt = attempt(name, bundle, false);
        assert_eq!(
            receipt.status,
            ExportStatus::Exported,
            "{name}: {receipt:?}"
        );
        assert_eq!(cold_bytes(&cold, &receipt.exported[1]), bundle);
    }
}

#[cfg(unix)]
#[test]
fn exported_a_bundle_standing_in_any_shape_blocks_a_clean_proof() {
    // A malformed bundle beside a clean proof already refused, because
    // the two readings contradict each other. A symlink, a directory,
    // and a bundle nobody can read stood in exactly that contradiction
    // and still exported, since only the malformed name counted as
    // standing. An absence is the only thing a proof may fill, so
    // every other shape refuses the export whole under its own name.
    use std::os::unix::fs::{symlink, PermissionsExt};
    let f = Fixture::new();
    let (_tree, cold) = configure_outputs(&f, 10_000, 100_000, 10_000);
    // Root reads through a 0o000 file and directory, so there's no
    // unreadable bundle to stage there.
    let probe = f.work_root().join("probe");
    fs::write(&probe, "probe").unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o000)).unwrap();
    let reads_anyway = fs::read(&probe).is_ok();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o644)).unwrap();
    let attempt = |name: &str, rescue_path: &str, slot: &Path, proof: bool| {
        f.dispatch_with(name, |facts| {
            facts.outputs = vec![
                declared("handoff", OutputKind::CoordinationText, "handoff.md"),
                declared("rescue", OutputKind::RescueBundle, rescue_path),
            ];
        });
        let mut request = export_request(slot, "lane-w1", 100_000);
        request.rescue = RescueRequirement::Required;
        if proof {
            request.empty_rescue = Some(proven_empty());
            request.deadline = Some(teardown_deadline());
        }
        f.store
            .export_outputs(
                &manual(&format!("export-{name}"), coord(), 30),
                &id(name),
                request,
            )
            .unwrap()
    };
    let mut standing = vec![
        ("linked", "rescue.bundle", "output-symlink"),
        ("directory", "rescue.bundle", "output-not-a-file"),
        ("escaping", "elsewhere/rescue.bundle", "output-escapes-slot"),
        ("malformed", "rescue.bundle", "rescue-bundle-malformed"),
    ];
    if !reads_anyway {
        standing.push(("unreadable", "rescue.bundle", "output-unreadable"));
        // The metadata call itself fails here rather than the read. A
        // refusal to look isn't an absence, so this mustn't borrow the
        // missing name a proof can fill.
        standing.push(("inaccessible", "private/rescue.bundle", "output-unreadable"));
    }
    for (name, rescue_path, expected) in standing {
        let slot = slot_with(
            &f,
            &format!("slot-{name}"),
            &[("handoff.md", b"hi\n".as_slice())],
        );
        match name {
            "linked" => symlink("handoff.md", slot.join("rescue.bundle")).unwrap(),
            "directory" => fs::create_dir(slot.join("rescue.bundle")).unwrap(),
            "escaping" => {
                let outside = f.work_root().join("outside-escaping");
                fs::create_dir_all(&outside).unwrap();
                fs::write(outside.join("rescue.bundle"), BUNDLE).unwrap();
                symlink(&outside, slot.join("elsewhere")).unwrap();
            }
            "malformed" => fs::write(slot.join("rescue.bundle"), "not a bundle").unwrap(),
            "unreadable" => {
                fs::write(slot.join("rescue.bundle"), BUNDLE).unwrap();
                fs::set_permissions(
                    slot.join("rescue.bundle"),
                    fs::Permissions::from_mode(0o000),
                )
                .unwrap();
            }
            "inaccessible" => {
                fs::create_dir(slot.join("private")).unwrap();
                fs::write(slot.join("private/rescue.bundle"), BUNDLE).unwrap();
                fs::set_permissions(slot.join("private"), fs::Permissions::from_mode(0o000))
                    .unwrap();
            }
            other => panic!("unshaped case {other}"),
        }
        let receipt = attempt(name, rescue_path, &slot, true);
        if name == "unreadable" {
            fs::set_permissions(
                slot.join("rescue.bundle"),
                fs::Permissions::from_mode(0o644),
            )
            .unwrap();
        }
        if name == "inaccessible" {
            fs::set_permissions(slot.join("private"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(receipt.status, ExportStatus::Refused, "{name}: {receipt:?}");
        assert!(!receipt.teardown_allowed, "{name}");
        assert!(receipt.exported.is_empty(), "{name}: {receipt:?}");
        assert!(receipt.empty_rescue.is_none(), "{name}: {receipt:?}");
        // The standing bundle keeps its own name, the way a malformed
        // one always did. Calling it missing would send the reaper
        // looking for a bundle that's standing right there, and the
        // handoff beside it is the half that doesn't land either.
        assert_eq!(
            refusal_names(&receipt),
            ["rescue-missing", expected],
            "{name}: {receipt:?}"
        );
        assert_eq!(
            receipt.refused[1]
                .output_id
                .as_ref()
                .map(|output| output.as_str()),
            Some("rescue"),
            "{name}"
        );
    }
    assert!(snapshot(&cold).is_empty(), "nothing standing travelled");

    // The name doesn't depend on a proof arriving. Without one, a
    // symlink is still a symlink rather than a bundle that's missing.
    let slot = slot_with(
        &f,
        "slot-linked-alone",
        &[("handoff.md", b"hi\n".as_slice())],
    );
    symlink("handoff.md", slot.join("rescue.bundle")).unwrap();
    let receipt = attempt("linked-alone", "rescue.bundle", &slot, false);
    assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
    assert_eq!(
        refusal_names(&receipt),
        ["rescue-missing", "output-symlink"]
    );

    // The root itself gets the same judgement. A slot behind a
    // directory nobody can traverse isn't a slot that isn't there, so
    // its rescue doesn't go to the proof the way a gone slot's does.
    if !reads_anyway {
        let parent = f.work_root().join("private-parent");
        let slot = parent.join("slot");
        fs::create_dir_all(&slot).unwrap();
        fs::write(slot.join("handoff.md"), b"hi\n").unwrap();
        fs::write(slot.join("rescue.bundle"), BUNDLE).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
        let receipt = attempt("unreadable-root", "rescue.bundle", &slot, true);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
        assert!(!receipt.teardown_allowed);
        assert!(receipt.empty_rescue.is_none(), "{receipt:?}");
        assert_eq!(
            refusal_names(&receipt),
            ["slot-root-unreadable", "slot-root-unreadable"],
            "{receipt:?}"
        );
    }

    // The two readings a proof is allowed to sit beside. Nothing
    // standing is what it proves, so the clean lane exports on it.
    let slot = slot_with(&f, "slot-missing", &[("handoff.md", b"hi\n".as_slice())]);
    let receipt = attempt("missing", "rescue.bundle", &slot, true);
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert!(receipt.teardown_allowed);
    assert_eq!(receipt.empty_rescue, Some(proven_empty()));
    assert_eq!(receipt.exported.len(), 1);
    // A collectable bundle wins over the record, unchanged: the bytes
    // travel and no proof is recorded for a lane that had work.
    let slot = slot_with(
        &f,
        "slot-good",
        &[
            ("handoff.md", b"hi\n".as_slice()),
            ("rescue.bundle", BUNDLE),
        ],
    );
    let receipt = attempt("good", "rescue.bundle", &slot, true);
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert!(receipt.teardown_allowed);
    assert!(receipt.empty_rescue.is_none());
    assert_eq!(receipt.exported.len(), 2);
    assert_eq!(cold_bytes(&cold, &receipt.exported[1]), BUNDLE);
}

#[test]
fn exported_a_bundle_refused_for_its_expiry_still_blocks_a_clean_proof() {
    // The collector isn't the only place a rescue can fail. A
    // collectable bundle whose record expires sooner than the request
    // asks for lands in neither the prepared nor the exported list, so
    // counting only those two let a second, missing bundle invite a
    // clean proof in beside work that was standing right there. The
    // reading then skipped every rescue on that proof.
    let f = Fixture::new();
    configure_outputs(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("rescue-a", OutputKind::RescueBundle, "a.bundle"),
            declared("rescue-b", OutputKind::RescueBundle, "b.bundle"),
        ];
    });
    let slot = slot_with(&f, "slot-a", &[("a.bundle", BUNDLE)]);
    let first = f
        .store
        .export_outputs(
            &manual("export-1", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100),
        )
        .unwrap();
    assert_eq!(first.status, ExportStatus::Partial, "{first:?}");
    assert_eq!(first.exported.len(), 1);

    fs::write(slot.join("handoff.md"), b"hi\n").unwrap();
    let mut request = export_request(&slot, "lane-w1", 100_000);
    request.rescue = RescueRequirement::Required;
    request.empty_rescue = Some(proven_empty());
    request.deadline = Some(teardown_deadline());
    let receipt = f
        .store
        .export_outputs(&manual("export-2", coord(), 40), &id("a"), request)
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
    assert!(!receipt.teardown_allowed);
    assert!(receipt.empty_rescue.is_none(), "{receipt:?}");
    assert_eq!(
        refusal_names(&receipt),
        [
            "output-expiry-shorter-than-requested",
            "rescue-missing",
            "rescue-missing"
        ],
        "{receipt:?}"
    );
    let reading = f.store.export_status(&op("export-2")).unwrap();
    assert!(reading.empty_rescue.is_none(), "{reading:?}");
    assert_eq!(
        remaining_names(&reading),
        ["output-not-held", "rescue-missing", "rescue-missing"],
        "{reading:?}"
    );
}

#[test]
fn exported_a_clean_head_alone_doesnt_prove_the_rescue_empty() {
    // The cold review's P6 and P7. Without a deadline there was no
    // freshness bound at all, `HEAD` settled the rescue by comparing the
    // branch with itself, and the record said nothing about another
    // branch's unpushed commits or a stash.
    let f = Fixture::new();
    configure_outputs(&f, 10_000, 100_000, 10_000);
    // Proofs ride as JSON here the way the reaper sends them, so a
    // missing typed field is a case this test can actually spell.
    let proof = |change: &dyn Fn(&mut serde_json::Value)| -> EmptyRescue {
        let mut value = serde_json::to_value(proven_empty()).unwrap();
        value["unpushed_refs"] = serde_json::json!(0);
        value["stash_entries"] = serde_json::json!(0);
        change(&mut value);
        serde_json::from_value(value).unwrap()
    };
    let attempt = |name: &str, proof: EmptyRescue, deadline: Option<ExportDeadline>, when: i64| {
        f.dispatch_with(name, |facts| {
            facts.outputs = vec![
                declared("handoff", OutputKind::CoordinationText, "handoff.md"),
                declared("rescue", OutputKind::RescueBundle, "rescue.bundle"),
            ];
        });
        let slot = slot_with(&f, &format!("slot-{name}"), &[("handoff.md", b"hi\n")]);
        let mut request = export_request(&slot, "lane-w1", 1_000_000);
        request.rescue = RescueRequirement::Required;
        request.empty_rescue = Some(proof);
        request.deadline = deadline;
        f.store
            .export_outputs(
                &manual(&format!("export-{name}"), coord(), when),
                &id(name),
                request,
            )
            .unwrap()
    };
    let some = Some(teardown_deadline());
    let unproven = [
        // Captured at 28, exported three days later, no timeline at all.
        ("no-deadline", proof(&|_| {}), None, 259_228, "deadline"),
        // A timeline doesn't help once the attempt is past its end,
        // because the lane the proof read has had days to run on.
        ("late", proof(&|_| {}), some, 259_228, "deadline"),
        (
            "head-upstream",
            proof(&|v| v["upstream"] = serde_json::json!("HEAD")),
            some,
            30,
            "<remote>/<branch>",
        ),
        (
            "bare-branch",
            proof(&|v| v["upstream"] = serde_json::json!("main")),
            some,
            30,
            "<remote>/<branch>",
        ),
        (
            "local-remote",
            proof(&|v| v["upstream"] = serde_json::json!("./main")),
            some,
            30,
            "<remote>/<branch>",
        ),
        (
            "other-branch",
            proof(&|v| v["unpushed_refs"] = serde_json::json!(1)),
            some,
            30,
            "unpushed",
        ),
        (
            "stash",
            proof(&|v| v["stash_entries"] = serde_json::json!(2)),
            some,
            30,
            "stash",
        ),
        (
            "no-refs-field",
            proof(&|v| {
                v.as_object_mut().unwrap().remove("unpushed_refs");
            }),
            some,
            30,
            "unpushed_refs",
        ),
        (
            "no-stash-field",
            proof(&|v| {
                v.as_object_mut().unwrap().remove("stash_entries");
            }),
            some,
            30,
            "stash_entries",
        ),
    ];
    for (name, proof, deadline, when, why) in unproven {
        let receipt = attempt(name, proof, deadline, when);
        assert_eq!(receipt.status, ExportStatus::Refused, "{name}: {receipt:?}");
        assert!(!receipt.teardown_allowed, "{name}");
        assert!(receipt.empty_rescue.is_none(), "{name}");
        assert!(
            refusal_names(&receipt)
                .iter()
                .all(|problem| *problem == "rescue-missing"),
            "{name}: {receipt:?}"
        );
        assert!(
            receipt
                .refused
                .iter()
                .any(|problem| problem.detail.contains(why)),
            "{name} should name {why:?}: {receipt:?}"
        );
        assert!(
            f.store.show(&id(name)).unwrap().export_operations[0]
                .empty_rescue
                .is_none(),
            "{name}: the journal settled nothing"
        );
    }

    // A remote branch with slashes of its own is still one upstream, and
    // a complete proof inside its timeline settles the rescue.
    let receipt = attempt(
        "clean",
        proof(&|v| v["upstream"] = serde_json::json!("origin/team/main")),
        some,
        30,
    );
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    assert!(receipt.teardown_allowed);
    assert!(receipt.empty_rescue.is_some());
}

#[test]
fn exported_operations_name_every_frame_in_journal_order() {
    // A coordinator that probed `export:<incarnation>:<n>` forward and
    // stopped after a few empty ids could only report a floor. The
    // listing has to cross a wider gap than that, keep the attempts
    // that didn't export, and give each one the reading a single query
    // would give it.
    let f = Fixture::new();
    configure_outputs(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "h.md"),
            declared("evidence", OutputKind::LargeEvidence, "e.bin"),
        ];
    });
    let slot = slot_with(&f, "slot-a", &[("h.md", b"handoff\n")]);
    let attempt = |name: &str, operation: &str, when: i64, slot: &Path| {
        f.store
            .export_outputs(
                &manual(operation, coord(), when),
                &id(name),
                export_request(slot, "lane-w1", 100_000),
            )
            .unwrap()
    };

    // Partial first, then the same id again once the evidence exists.
    // The reuse is spent and collects nothing, so it mustn't add an
    // entry or settle the entry that's there. The clocks and the ids
    // both run against the journal on purpose: attempt 10 carries an
    // earlier clock than attempt 9 and sorts before it as text, and
    // neither fact gets to reorder the list.
    let receipt = attempt("a", "export:inc-1:9", 90, &slot);
    assert_eq!(receipt.status, ExportStatus::Partial, "{receipt:?}");
    assert_eq!(refusal_names(&receipt), ["output-missing"]);
    fs::write(slot.join("e.bin"), b"evidence").unwrap();
    let receipt = attempt("a", "export:inc-1:9", 95, &slot);
    assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
    assert_eq!(refusal_names(&receipt), ["export-operation-spent"]);
    let receipt = attempt("a", "export:inc-1:10", 30, &slot);
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    // Nine ids nobody used sit between this attempt and the last one,
    // and the slot root wasn't there, so nothing landed under it.
    let receipt = attempt("a", "export:inc-1:20", 40, &f.work_root().join("slot-gone"));
    assert_eq!(receipt.status, ExportStatus::Refused, "{receipt:?}");
    assert!(refusal_names(&receipt)
        .iter()
        .all(|name| *name == "slot-root-missing"));
    // A longer incarnation that starts with the first one's text, and
    // another assignment using the first incarnation's spelling. The
    // prefix and the assignment each have to keep one of these out.
    let receipt = attempt("a", "export:inc-10:1", 50, &slot);
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot_b = slot_with(&f, "slot-b", &[("h.md", b"other\n")]);
    attempt("b", "export:inc-1:99", 60, &slot_b);
    f.dispatch_with("c", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });

    let report = f.store.export_operations(&id("a"), None).unwrap();
    assert_eq!(report.assignment_id, id("a"));
    assert_eq!(report.op_prefix, None);
    assert_eq!(
        report
            .operations
            .iter()
            .map(|reading| reading.operation_id.as_str())
            .collect::<Vec<_>>(),
        [
            "export:inc-1:9",
            "export:inc-1:10",
            "export:inc-1:20",
            "export:inc-10:1"
        ],
        "every frame once, in journal order, gap and spent reuse included"
    );
    assert_eq!(
        report
            .operations
            .iter()
            .map(|reading| reading.status)
            .collect::<Vec<_>>(),
        [
            ExportStatus::Partial,
            ExportStatus::Exported,
            ExportStatus::Refused,
            ExportStatus::Exported
        ]
    );
    // The spent operation reads as what its one attempt holds. The
    // evidence that later attempts landed doesn't answer for it.
    let partial = &report.operations[0];
    assert_reading_allows_no_teardown(partial);
    assert_eq!(
        partial
            .exported
            .iter()
            .map(|output| output.output_id.as_str())
            .collect::<Vec<_>>(),
        ["handoff"]
    );
    assert_eq!(remaining_names(partial), ["output-not-held"]);
    assert_eq!(
        partial.remaining[0]
            .output_id
            .as_ref()
            .map(|id| id.as_str()),
        Some("evidence")
    );
    assert!(report.operations[2].exported.is_empty());
    assert_eq!(
        remaining_names(&report.operations[2]),
        ["output-not-held", "output-not-held"]
    );
    // Each entry is the single-operation reading whole, so a caller
    // needs neither a follow-up call nor a second parser.
    for reading in &report.operations {
        assert_reading_allows_no_teardown(reading);
        assert_eq!(reading.assignment_id, Some(id("a")));
        assert_eq!(
            serde_json::to_value(reading).unwrap(),
            serde_json::to_value(f.store.export_status(&reading.operation_id).unwrap()).unwrap(),
            "{}",
            reading.operation_id
        );
    }

    // The separator is part of the prefix. `inc-1:` doesn't leak
    // `inc-10`, and another assignment's `inc-1:99` stays out however
    // well its spelling matches.
    let report = f
        .store
        .export_operations(&id("a"), Some("export:inc-1:"))
        .unwrap();
    assert_eq!(report.op_prefix.as_deref(), Some("export:inc-1:"));
    assert_eq!(
        report
            .operations
            .iter()
            .map(|reading| reading.operation_id.as_str())
            .collect::<Vec<_>>(),
        ["export:inc-1:9", "export:inc-1:10", "export:inc-1:20"]
    );
    let report = f
        .store
        .export_operations(&id("a"), Some("export:inc-10:"))
        .unwrap();
    assert_eq!(report.operations.len(), 1);
    assert_eq!(
        report.operations[0].operation_id.as_str(),
        "export:inc-10:1"
    );
    assert!(f
        .store
        .export_operations(&id("a"), Some("export:inc-2:"))
        .unwrap()
        .operations
        .is_empty());

    // Empty belongs to work that exists. An assignment this store
    // doesn't hold errors instead, with or without a prefix, because
    // an empty list would let a mistyped id read as reconciled.
    let report = f.store.export_operations(&id("c"), None).unwrap();
    assert_eq!(report.assignment_id, id("c"));
    assert!(report.operations.is_empty());
    error_named(
        f.store.export_operations(&id("nope"), None),
        "no assignment nope in this store",
    );
    error_named(
        f.store
            .export_operations(&id("nope"), Some("export:inc-1:")),
        "no assignment nope in this store",
    );
    error_named(
        f.store.export_operations(&id("a"), Some("")),
        "invalid operation id prefix",
    );

    // An unreadable frame refuses the whole listing. A list that's
    // quietly short by one operation is the floor again.
    edit_event_json(&f, "a", "output-export-started", true, |raw| {
        raw["event"]["kind"] = serde_json::json!("parked")
    });
    error_named(
        f.store.export_operations(&id("a"), None),
        "unreadable-event",
    );
}

#[test]
fn exported_readings_disagree_without_any_of_them_allowing_teardown() {
    // A reading used to print the same teardown licence as a fresh
    // receipt, although it can see neither the slot nor the clock. The
    // first attempt below really does hold everything it collected,
    // and that still isn't permission to delete the lane that ran on
    // afterwards. Expired bytes nobody pruned read the same way.
    let f = Fixture::new();
    configure_outputs(&f, 10_000, 100_000, 10_000);
    f.dispatch_with("a", |facts| {
        facts.outputs = vec![
            declared("handoff", OutputKind::CoordinationText, "handoff.md"),
            declared("evidence", OutputKind::LargeEvidence, "evidence.bin"),
        ];
    });
    let slot = slot_with(
        &f,
        "slot-a",
        &[
            ("handoff.md", b"handoff v1\n".as_slice()),
            ("evidence.bin", b"evidence bytes"),
        ],
    );
    let first = f
        .store
        .export_outputs(
            &manual("export:inc-1:1", coord(), 30),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(first.status, ExportStatus::Exported, "{first:?}");
    assert!(first.teardown_allowed);
    assert_eq!(
        serde_json::to_value(&first).unwrap()["teardown_allowed"],
        true,
        "the fresh receipt is the one answer that carries it"
    );

    // The lane runs on, rewrites its handoff, and loses the evidence.
    // A fresh attempt reads the slot as it stands and comes back
    // partial, so its own receipt keeps the slot.
    fs::write(slot.join("handoff.md"), b"handoff v2\n").unwrap();
    fs::remove_file(slot.join("evidence.bin")).unwrap();
    let second = f
        .store
        .export_outputs(
            &manual("export:inc-1:2", coord(), 40),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(second.status, ExportStatus::Partial, "{second:?}");
    assert!(!second.teardown_allowed);
    assert_eq!(refusal_names(&second), ["output-missing"]);
    assert_eq!(
        serde_json::to_value(&second).unwrap()["teardown_allowed"],
        false
    );

    // Both attempts stand in the listing and they disagree, because
    // the first attempt's destinations still hash correctly. Neither
    // entry carries the key at all: the first isn't permission to
    // delete today's slot, a false on it would say its bytes never
    // landed, and the later partial doesn't govern on its own either.
    let report = f
        .store
        .export_operations(&id("a"), Some("export:inc-1:"))
        .unwrap();
    assert_eq!(
        report
            .operations
            .iter()
            .map(|reading| (reading.operation_id.as_str(), reading.status))
            .collect::<Vec<_>>(),
        [
            ("export:inc-1:1", ExportStatus::Exported),
            ("export:inc-1:2", ExportStatus::Partial)
        ]
    );
    for reading in &report.operations {
        assert_reading_allows_no_teardown(reading);
        assert_eq!(reading.expires_at, Some(at(100_000)), "{reading:?}");
    }
    assert_eq!(report.operations[0].recorded_at, Some(at(30)));
    assert_eq!(report.operations[0].exported.len(), 2);
    assert!(report.operations[0].remaining.is_empty());
    assert_eq!(report.operations[1].recorded_at, Some(at(40)));
    assert_eq!(
        report.operations[1]
            .exported
            .iter()
            .map(|output| output.output_id.as_str())
            .collect::<Vec<_>>(),
        ["handoff"]
    );
    assert_eq!(remaining_names(&report.operations[1]), ["output-not-held"]);
    // One operation at a time answers the same way, key included in
    // its absence, so a coordinator can't get a licence by asking the
    // narrower question.
    for reading in &report.operations {
        let single = f.store.export_status(&reading.operation_id).unwrap();
        assert_reading_allows_no_teardown(&single);
        assert_eq!(
            serde_json::to_value(&single).unwrap(),
            serde_json::to_value(reading).unwrap(),
            "{}",
            reading.operation_id
        );
    }

    // Bytes can also expire without going anywhere. This attempt asked
    // to keep its handoff until 100 and nobody prunes it, while the
    // fresh export below doesn't happen until 150.
    f.dispatch_with("b", |facts| {
        facts.outputs = vec![declared("handoff", OutputKind::CoordinationText, "h.md")];
    });
    let slot_b = slot_with(&f, "slot-b", &[("h.md", b"short lived\n".as_slice())]);
    let receipt = f
        .store
        .export_outputs(
            &manual("export-b1", coord(), 30),
            &id("b"),
            export_request(&slot_b, "lane-w2", 100),
        )
        .unwrap();
    assert_eq!(receipt.status, ExportStatus::Exported, "{receipt:?}");

    // Restoring the evidence doesn't revive either old reading into a
    // licence. The coordinator runs a fresh export, and that receipt,
    // which read the slot again, is what allows teardown.
    fs::write(slot.join("evidence.bin"), b"evidence bytes").unwrap();
    let fresh = f
        .store
        .export_outputs(
            &manual("export:inc-1:3", coord(), 150),
            &id("a"),
            export_request(&slot, "lane-w1", 100_000),
        )
        .unwrap();
    assert_eq!(fresh.status, ExportStatus::Exported, "{fresh:?}");
    assert!(fresh.teardown_allowed);
    assert_eq!(
        serde_json::to_value(&fresh).unwrap()["teardown_allowed"],
        true
    );

    // A reading takes no clock, so the expired-but-unpruned handoff
    // still counts as held until a prune proves it gone. Its frame
    // dates are there for a caller to see the closed window, and the
    // teardown key isn't.
    let reading = f.store.export_status(&op("export-b1")).unwrap();
    assert_eq!(reading.status, ExportStatus::Exported, "{reading:?}");
    assert_reading_allows_no_teardown(&reading);
    assert_eq!(reading.recorded_at, Some(at(30)));
    assert_eq!(reading.expires_at, Some(at(100)));
    assert_eq!(reading.exported.len(), 1);
    assert!(reading.remaining.is_empty());
    let listing = f.store.export_operations(&id("b"), None).unwrap();
    assert_eq!(listing.operations.len(), 1);
    assert_reading_allows_no_teardown(&listing.operations[0]);
    assert_eq!(listing.operations[0].expires_at, Some(at(100)));
}
