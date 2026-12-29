//! The deterministic fold from admitted events to assignment views.
//!
//! The fold orders by sequence, which the serializer assigned under the store
//! lock, and by nothing else. Shuffled arrival, duplicated delivery, and
//! skewed clocks therefore produce the same views. An event the fold can't
//! apply becomes a named conflict and the last legal state stays readable;
//! timestamps never settle a conflict.
//!
//! Two machines that wrote from one base produce duplicate sequences when
//! git merges their event files, but sequence is store-global, so it can't
//! say what contends with what: one unrelated dispatch offsets every later
//! sequence on that machine. Contention is a causal fact instead. Claim
//! generations name it — two different agents can't both legitimately hold
//! generation N of one assignment, whenever their claims were sequenced —
//! and each event's `causal_predecessors` name the lineage under a claim.
//! Independent assignments and growing records fold in a deterministic
//! order, while competing claims take hold for neither side. The assignment
//! stays at its pre-merge state, its later events stay quarantined, and a
//! coordinator's `merge-conflict-resolved` event is what lets the fold
//! replay the chosen lineage under a fresh generation.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictCategory {
    Stale,
    Duplicate,
    Altered,
    Missing,
    Cyclic,
    Illegal,
    Forbidden,
    Schema,
    TaskRef,
    Claim,
    Offline,
}

/// A named problem with a lane to ask where one exists, so a person knows who
/// can settle it. The fold names conflicts instead of picking a winner by clock.
///
/// `holder` is the lane to ask. For a journal problem that is usually whoever
/// wrote the offending event. For a refused attempt (`conflict-recorded`) it is
/// the claim's real holder, never the caller, and the caller is `attempted_by`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Conflict {
    pub name: String,
    pub category: ConflictCategory,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<AssignmentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<EventId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<OpId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    /// Who made a refused attempt. Only a refusal the journal recorded has
    /// one; it can be the holder (a duplicate claim on work the caller already
    /// holds) or a stranger, so it's kept apart from `holder`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempted_by: Option<String>,
    pub detail: String,
}

impl Conflict {
    pub(crate) fn new(name: &str, category: ConflictCategory, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            category,
            assignment_id: None,
            event_id: None,
            op_id: None,
            holder: None,
            attempted_by: None,
            detail: detail.into(),
        }
    }
    pub(crate) fn on(mut self, event: &Event) -> Self {
        self.assignment_id = Some(event.assignment_id.clone());
        self.event_id = Some(event.event_id.clone());
        self.op_id = Some(event.op_id.clone());
        self
    }
    pub(crate) fn held_by(mut self, holder: impl Into<String>) -> Self {
        self.holder = Some(holder.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WritableCheck {
    pub paths: Vec<String>,
    pub violations: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_total: Option<u64>,
    pub passed: bool,
    pub recorded_at: Timestamp,
    /// Generation that recorded the check, from the event envelope. A
    /// later holder rechecks its own outputs rather than finishing over
    /// somebody else's verdict.
    #[serde(default)]
    pub claim_generation: ClaimGeneration,
    /// The build trees this check measured, when the dispatch declared
    /// any and the checking binary knew to look. A check from before
    /// build output existed has none, which the finish door treats as
    /// unmeasured rather than as zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_output: Option<BuildOutputCheck>,
    /// Which guard owns which violation, typed rather than spelled. A
    /// check from before the split has neither list, and the finish door
    /// charges its violations conservatively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_violations: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_violations: Option<Vec<String>>,
    /// Digest of the writable set the check judged. See
    /// [`WritableCheck::judged`] for how the finish door reads it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub judged_set: Option<String>,
}

impl WritableCheck {
    /// Whether this check judged the writable set the assignment stands on
    /// now. A check that names its set is current exactly when the digests
    /// agree, which is why an amendment retires every earlier verdict in
    /// either direction: a widening can't be answered by a check that
    /// refused the new path, and a narrowing can't be waved through by one
    /// that passed it. A check that names nothing predates amendments, so it
    /// stays current until one lands and is then unprovable, which fails
    /// closed. An assignment with no source set has nothing to amend.
    pub(crate) fn judged(&self, view: &AssignmentView) -> bool {
        match (&self.judged_set, &view.facts.writable_set) {
            (Some(judged), Some(set)) => *judged == set.digest(),
            (Some(_), None) => false,
            (None, _) => view.writable_amendments.is_empty(),
        }
    }
}

/// One applied amendment of a writable set, as the fold recorded it: who
/// changed what, and why. The set itself lives in `facts.writable_set`, so
/// every reader sees what is in force without replaying anything; this is
/// the provenance beside it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WritableAmendment {
    pub event_id: EventId,
    pub op_id: OpId,
    pub amended_by: Actor,
    pub recorded_at: Timestamp,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub reason: String,
}

/// One claim in a merge conflict, named well enough for a coordinator to
/// choose between the contenders without opening event files.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MergeContender {
    pub event_id: EventId,
    pub op_id: OpId,
    pub kind: String,
    pub holder: Actor,
    pub generation: ClaimGeneration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Timestamp>,
}

/// Competing claims for one claim generation, and how much history is
/// waiting on a coordinator's choice. The view stays at its pre-merge
/// state while this is present, because showing either claimant as holder
/// would be a coin flip presented as a resolution. `sequence` is the
/// earliest contender's, kept for people reading the journal; the
/// generation is what the claims actually contend over.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MergeClaimConflict {
    pub sequence: Sequence,
    #[serde(default)]
    pub claim_generation: ClaimGeneration,
    pub contenders: Vec<MergeContender>,
    pub quarantined_events: usize,
    /// Resolutions that disagree with each other, when the freeze is one
    /// level up: two coordinators settled the same merged store
    /// differently, and only a resolution that saw both can end it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub competing_resolutions: Vec<OpId>,
}

impl MergeClaimConflict {
    /// The contenders are creations with different dispatch facts, at the
    /// generation before any claim exists, rather than claims.
    pub fn over_creation(&self) -> bool {
        self.claim_generation.get() == 0
            && !self.contenders.is_empty()
            && self.contenders.iter().all(|c| c.kind == "created")
    }
}

/// The subject's own claim, matched against every part of the identity a
/// backfill asserted. A claim by the same lane at another generation is a
/// different session, and the paperwork lane claiming its own record proves
/// nothing about the work, so neither one appears here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VerifiedBackfillClaim {
    pub actor: Actor,
    pub claim_generation: ClaimGeneration,
    pub recorded_at: Timestamp,
    pub event_id: EventId,
}

/// A coordinator's decision as the fold recorded it, with the event that
/// carries the evidence record beside it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedBackfillDecision {
    pub decided_by: Actor,
    pub reason: String,
    pub evidence_refs: Vec<String>,
    pub recorded_at: Timestamp,
    pub event_id: EventId,
}

/// Whether automation may act on backfilled work yet.
///
/// `automation_held` is the field a roster or a stricter level reads: while
/// it holds, the assignment isn't ready work, a finish won't be accepted,
/// recycling keeps every allocation and build tree, pruning doesn't offer
/// it, and nothing should auto-retire its lane. Only the subject's verified
/// claim or a person's recorded decision clears it. Clearing the hold
/// doesn't satisfy any of those bars by itself, though — a verified claim
/// still has to finish through the typed door, and a decision over archived
/// work doesn't collect outputs nobody collected.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackfillVerification {
    pub automation_held: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_claim: Option<VerifiedBackfillClaim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_decision: Option<RecordedBackfillDecision>,
}

impl BackfillVerification {
    fn held() -> Self {
        Self {
            automation_held: true,
            verified_claim: None,
            person_decision: None,
        }
    }
    fn refresh(&mut self) {
        self.automation_held = self.verified_claim.is_none() && self.person_decision.is_none();
    }
}

/// One assignment as the fold sees it. Readiness isn't stored here, because
/// it's derived from the blockers' states at query time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AssignmentView {
    pub assignment_id: AssignmentId,
    pub state: State,
    pub epoch: Epoch,
    pub facts: DispatchFacts,
    pub task_ref_present_at_dispatch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Claim>,
    pub dependencies: Vec<AssignmentId>,
    pub evidence: Vec<Evidence>,
    pub deliverables: Vec<Deliverable>,
    pub messages: Vec<LinkedMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish: Option<FinishRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<BlockedClaim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<WaitingClaim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writable_check: Option<WritableCheck>,
    /// Amendments a coordinator applied to the writable set, oldest first.
    /// Skipped while empty, so an assignment nobody amended keeps its exact
    /// shape; `facts.writable_set` is the set as amended.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writable_amendments: Vec<WritableAmendment>,
    pub recycled_allocations: Vec<AllocationId>,
    /// Build trees recycling evicted in this epoch, with the bytes each
    /// held just before. Skipped while empty, so a view from before
    /// build output existed keeps its exact shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_output_removed: Vec<BuildDirectoryMeasurement>,
    /// Build trees a coordinator explicitly kept, at their recorded
    /// cost. A later eviction takes the directory out of this list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_output_kept: Vec<BuildDirectoryMeasurement>,
    /// Build directories the journal records this store preparing, at
    /// dispatch or at a reopening. Recycling requires the record and the
    /// marker together, since either one alone can be planted or stale.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prepared_build_directories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_conflict: Option<MergeClaimConflict>,
    /// Present only for backfilled work, so an ordinary assignment's view
    /// keeps its exact shape and a reader doesn't have to guess what an
    /// absent hold means.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backfill_verification: Option<BackfillVerification>,
    /// Declared outputs that read back from their destination, oldest
    /// first, pruned ones included at their recorded cost until a reader
    /// filters on `pruned_at`. Skipped while empty, so an assignment that
    /// never exported keeps its exact shape.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exported_outputs: Vec<RecordedOutput>,
    /// Export operations the channel framed for this assignment, oldest
    /// first, each with the empty rescue accepted for it. An operation
    /// stands here even when nothing under it landed, which is what lets
    /// a status reading name what's remaining instead of reporting an
    /// operation it never saw.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub export_operations: Vec<RecordedExportOperation>,
    /// Other assignments' exported items this record points at. An
    /// item's expiry waits while a citing record like this one is live.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_citations: Vec<OutputCitation>,
    /// Raises of a lane's output bound a coordinator recorded on this
    /// assignment, oldest first. The bound follows the owner record
    /// across assignments, so the export door reads these from every
    /// view rather than only its own. Skipped while empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_lane_bound_raises: Vec<OutputLaneBoundRaise>,
    pub history: Vec<EventId>,
    pub created_at: Timestamp,
    pub created_by: Actor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<Timestamp>,
    pub finish_refusals: u64,
}

impl AssignmentView {
    pub fn active_claim(&self) -> Option<&Claim> {
        self.claim.as_ref().filter(|claim| claim.is_active())
    }
    pub fn claim_generation(&self) -> ClaimGeneration {
        self.claim
            .as_ref()
            .map(|claim| claim.generation)
            .unwrap_or_default()
    }
    pub fn deliverable(&self, id: &DeliverableId) -> Option<&Deliverable> {
        self.deliverables.iter().find(|d| &d.deliverable_id == id)
    }
    /// Harvest means an accepted finish that collected the declared outputs.
    /// Evidence whose kind merely says "harvest" is a note about collection,
    /// not the fact of it, so recycling won't run on the word alone.
    /// Backfilled work nobody has verified yet. Consumers read this rather
    /// than re-deriving it from claims, because the fold is where a claim
    /// an older binary admitted for the wrong lane gets told apart from the
    /// subject's own.
    pub fn automation_held(&self) -> bool {
        self.backfill_verification
            .as_ref()
            .is_some_and(|verification| verification.automation_held)
    }
    pub fn harvested(&self) -> bool {
        self.finish
            .as_ref()
            .is_some_and(|finish| finish.request.declared_outputs_collected)
    }
}

#[derive(Clone, Debug, Default)]
pub struct FoldedStore {
    pub assignments: BTreeMap<AssignmentId, AssignmentView>,
    pub conflicts: Vec<Conflict>,
    /// Deduplicated admitted events in sequence order, including ones the
    /// fold quarantined as conflicts.
    pub events: Vec<Event>,
    /// Groups of unclosed assignments that wait on each other, as the fold
    /// leaves them. Empty is the healthy case.
    pub cycles: Vec<DependencyCycle>,
}

/// One dependency edge inside a standing cycle, with whoever wrote it so a
/// coordinator knows who to ask before choosing which edge to remove.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CycleEdge {
    pub assignment_id: AssignmentId,
    pub blocker: AssignmentId,
    /// The operation that wrote the edge. Absent only when the writing event
    /// is no longer in the view's history, which the fold doesn't expect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op_id: Option<OpId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writer: Option<Actor>,
}

/// Unclosed assignments that each wait, directly or not, on every other one.
/// Concurrent edges can close one when two machines each admitted an edge
/// without seeing the other's. Neither edge outranks the other, and nothing
/// in it can become ready until a coordinator removes an edge.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DependencyCycle {
    /// Sorted, so the same cycle reads the same from any merge direction.
    pub members: Vec<AssignmentId>,
    /// Every edge between members, sorted by assignment then blocker.
    pub edges: Vec<CycleEdge>,
}

impl DependencyCycle {
    pub fn contains(&self, id: &AssignmentId) -> bool {
        self.members.contains(id)
    }

    fn members_label(&self) -> String {
        self.members
            .iter()
            .map(|m| m.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Who wrote which edge and the verb that ends it, for the claim door
    /// and doctor alike.
    pub fn explain(&self) -> String {
        let edges = self
            .edges
            .iter()
            .map(|e| {
                let by = match (&e.op_id, &e.writer) {
                    (Some(op), Some(writer)) => format!(" (op {op} by {})", writer.label()),
                    _ => String::new(),
                };
                format!("{} waits on {}{by}", e.assignment_id, e.blocker)
            })
            .collect::<Vec<_>>()
            .join("; ");
        format!(
            "{} wait on each other ({edges}), so none of them can become ready and neither edge outranks the other by fold order",
            self.members_label()
        )
    }

    fn conflict(&self) -> Conflict {
        let mut writers: Vec<String> = self
            .edges
            .iter()
            .filter_map(|e| e.writer.as_ref().map(Actor::label))
            .collect();
        writers.sort();
        writers.dedup();
        let first = &self.edges[0];
        let mut conflict = Conflict::new(
            "cyclic-dependency",
            ConflictCategory::Cyclic,
            format!(
                "{}; a coordinator removes an edge with `mb assignment dep remove ID BLOCKER --op OP` (here `mb assignment dep remove {} {} --op OP`, or any other edge listed); that ends the cycle the edge sits on, and this conflict ends when no cycle remains in the group. Settle it on one machine and merge before another coordinator looks: two who each break it from the same merged store remove different edges and leave none",
                self.explain(),
                first.assignment_id,
                first.blocker
            ),
        );
        conflict.assignment_id = Some(self.members[0].clone());
        if !writers.is_empty() {
            conflict.holder = Some(writers.join(", "));
        }
        conflict
    }
}

impl FoldedStore {
    pub fn get(&self, id: &AssignmentId) -> Option<&AssignmentView> {
        self.assignments.get(id)
    }
    /// The standing cycle an assignment sits in, if any.
    pub fn cycle_of(&self, id: &AssignmentId) -> Option<&DependencyCycle> {
        self.cycles.iter().find(|c| c.contains(id))
    }
    /// Readiness is derived, never stored: queued, no active claim, and every
    /// blocker closed. A finished blocker isn't enough, because nobody has
    /// accepted its work yet, and work frozen on competing claims isn't
    /// ready for a third lane to claim.
    pub fn is_ready(&self, view: &AssignmentView) -> bool {
        view.state == State::Queued
            // Backfilled work isn't a pool a dispatcher can hand to
            // anybody: a listed subject already has it, and an archived
            // record is history. It joins the ready list only once a
            // person's decision makes ordinary claim rules apply again.
            && !view.automation_held()
            && view.merge_conflict.is_none()
            && view.active_claim().is_none()
            && view.dependencies.iter().all(|blocker| {
                self.assignments
                    .get(blocker)
                    .is_some_and(|b| b.state == State::Closed)
            })
    }
}

pub fn ready_ids(folded: &FoldedStore) -> Vec<AssignmentId> {
    folded
        .assignments
        .values()
        .filter(|view| folded.is_ready(view))
        .map(|view| view.assignment_id.clone())
        .collect()
}

fn reaches(
    graph: &BTreeMap<AssignmentId, BTreeSet<AssignmentId>>,
    from: &AssignmentId,
    target: &AssignmentId,
) -> bool {
    let mut seen = BTreeSet::new();
    let mut stack = vec![from.clone()];
    while let Some(id) = stack.pop() {
        if &id == target {
            return true;
        }
        if seen.insert(id.clone()) {
            if let Some(next) = graph.get(&id) {
                stack.extend(next.iter().cloned());
            }
        }
    }
    false
}

/// Add one edge. An assignment waiting on itself can't come from two
/// machines writing from one base, so that edge is quarantined as an illegal
/// write. Any other edge stands, including one that closes a cycle: two
/// machines each admitted an edge under a lock that couldn't see the other,
/// and keeping only whichever folds second would let event-id order pick
/// which coordinator's intent wins. Both edges stay, the members of the
/// cycle can't become ready, and `standing_cycles` names it until a
/// coordinator removes an edge.
fn add_edge(
    graph: &mut BTreeMap<AssignmentId, BTreeSet<AssignmentId>>,
    conflicts: &mut Vec<Conflict>,
    event: &Event,
    blocker: &AssignmentId,
) -> bool {
    let id = &event.assignment_id;
    if id == blocker {
        conflicts.push(
            Conflict::new(
                "cyclic-dependency",
                ConflictCategory::Cyclic,
                format!("{id} can't depend on itself, so the edge is quarantined"),
            )
            .on(event)
            .held_by(event.actor.label()),
        );
        return false;
    }
    graph.entry(id.clone()).or_default().insert(blocker.clone());
    true
}

pub(crate) fn would_cycle(folded: &FoldedStore, id: &AssignmentId, blocker: &AssignmentId) -> bool {
    let graph: BTreeMap<_, _> = folded
        .assignments
        .values()
        .map(|v| {
            (
                v.assignment_id.clone(),
                v.dependencies.iter().cloned().collect(),
            )
        })
        .collect();
    id == blocker || reaches(&graph, blocker, id)
}

/// Every node `start` reaches through `next`, itself included, staying
/// inside `within`.
fn reach_within<'a>(
    start: &'a AssignmentId,
    next: &BTreeMap<&'a AssignmentId, BTreeSet<&'a AssignmentId>>,
    within: &BTreeSet<&'a AssignmentId>,
) -> BTreeSet<&'a AssignmentId> {
    let mut seen = BTreeSet::new();
    let mut stack = vec![start];
    while let Some(id) = stack.pop() {
        if seen.insert(id) {
            stack.extend(
                next.get(id)
                    .into_iter()
                    .flatten()
                    .filter(|n| within.contains(*n)),
            );
        }
    }
    seen
}

/// The latest event that wrote the edge `view -> blocker` and still applied,
/// read from the view's own history so a quarantined write never gets the
/// credit.
fn edge_writer<'a>(
    view: &AssignmentView,
    blocker: &AssignmentId,
    by_id: &BTreeMap<&EventId, &'a Event>,
) -> Option<&'a Event> {
    view.history
        .iter()
        .rev()
        .filter_map(|id| by_id.get(id).copied())
        .find(|event| match &event.event {
            EventKind::DependencyAdded { blocker: b, .. } => b == blocker,
            EventKind::Created { facts, .. } => facts.dependencies.contains(blocker),
            _ => false,
        })
}

/// Cycles among unclosed assignments in the final dependency sets. A closed
/// blocker never holds anything back, so only a cycle whose every member is
/// still open can deadlock, and one that a close has broken isn't trouble
/// anymore. The check peels everything that can't sit on a cycle first, so
/// the healthy case costs one pass over the edges.
fn standing_cycles(
    assignments: &BTreeMap<AssignmentId, AssignmentView>,
    admitted: &[Event],
) -> Vec<DependencyCycle> {
    let open = |id: &AssignmentId| {
        assignments
            .get(id)
            .is_some_and(|v| v.state != State::Closed)
    };
    let mut succ: BTreeMap<&AssignmentId, BTreeSet<&AssignmentId>> = BTreeMap::new();
    let mut pred: BTreeMap<&AssignmentId, BTreeSet<&AssignmentId>> = BTreeMap::new();
    for view in assignments.values().filter(|v| v.state != State::Closed) {
        for blocker in view.dependencies.iter().filter(|b| open(b)) {
            succ.entry(&view.assignment_id).or_default().insert(blocker);
            pred.entry(blocker).or_default().insert(&view.assignment_id);
        }
    }
    let mut core: BTreeSet<&AssignmentId> = succ.keys().chain(pred.keys()).copied().collect();
    let mut out_degree: BTreeMap<&AssignmentId, usize> = core
        .iter()
        .map(|n| (*n, succ.get(n).map_or(0, BTreeSet::len)))
        .collect();
    let mut in_degree: BTreeMap<&AssignmentId, usize> = core
        .iter()
        .map(|n| (*n, pred.get(n).map_or(0, BTreeSet::len)))
        .collect();
    let mut peel: Vec<&AssignmentId> = core
        .iter()
        .copied()
        .filter(|n| out_degree[n] == 0 || in_degree[n] == 0)
        .collect();
    while let Some(node) = peel.pop() {
        if !core.remove(node) {
            continue;
        }
        for next in succ
            .get(node)
            .into_iter()
            .flatten()
            .filter(|n| core.contains(*n))
        {
            let degree = in_degree
                .get_mut(next)
                .expect("every core node has a degree");
            *degree -= 1;
            if *degree == 0 {
                peel.push(next);
            }
        }
        for before in pred
            .get(node)
            .into_iter()
            .flatten()
            .filter(|n| core.contains(*n))
        {
            let degree = out_degree
                .get_mut(before)
                .expect("every core node has a degree");
            *degree -= 1;
            if *degree == 0 {
                peel.push(before);
            }
        }
    }

    // What's left is every cycle plus the nodes on paths between cycles,
    // which belong to no strongly connected group of their own.
    let mut cycles = Vec::new();
    let mut placed: BTreeSet<&AssignmentId> = BTreeSet::new();
    let mut by_id: Option<BTreeMap<&EventId, &Event>> = None;
    for &start in &core {
        if placed.contains(start) {
            continue;
        }
        let forward = reach_within(start, &succ, &core);
        let backward = reach_within(start, &pred, &core);
        let members: BTreeSet<&AssignmentId> = forward.intersection(&backward).copied().collect();
        placed.extend(members.iter().copied());
        if members.len() < 2 {
            continue;
        }
        let events =
            by_id.get_or_insert_with(|| admitted.iter().map(|e| (&e.event_id, e)).collect());
        let edges = members
            .iter()
            .flat_map(|id| {
                let view = &assignments[*id];
                let members = &members;
                view.dependencies
                    .iter()
                    .filter(move |b| members.contains(*b))
                    .map(move |blocker| (view, blocker))
            })
            .map(|(view, blocker)| {
                let written = edge_writer(view, blocker, events);
                CycleEdge {
                    assignment_id: view.assignment_id.clone(),
                    blocker: blocker.clone(),
                    op_id: written.map(|e| e.op_id.clone()),
                    writer: written.map(|e| e.actor.clone()),
                }
            })
            .collect();
        cycles.push(DependencyCycle {
            members: members.into_iter().cloned().collect(),
            edges,
        });
    }
    cycles
}

fn stale(conflicts: &mut Vec<Conflict>, event: &Event, detail: String) {
    conflicts.push(
        Conflict::new("stale-generation", ConflictCategory::Stale, detail)
            .on(event)
            .held_by(event.actor.label()),
    );
}

fn illegal(conflicts: &mut Vec<Conflict>, event: &Event, from: State, to: State) {
    conflicts.push(
        Conflict::new(
            "illegal-transition",
            ConflictCategory::Illegal,
            format!(
                "{} can't move {} from {from} to {to} under the transition table, so it stays {from}",
                event.event.name(),
                event.assignment_id
            ),
        )
        .on(event)
        .held_by(event.actor.label()),
    );
}

fn holder_ok(view: &AssignmentView, event: &Event) -> std::result::Result<(), String> {
    match view.active_claim() {
        None => Err(format!(
            "{} has no active claim, so {} can't move it",
            view.assignment_id,
            event.actor.label()
        )),
        Some(claim) if event.claim_generation != claim.generation => Err(format!(
            "event carries claim generation {} and the current generation is {}, so a superseded session can't move {} whenever its event arrives",
            event.claim_generation, claim.generation, view.assignment_id
        )),
        Some(claim)
            if !claim
                .holder
                .as_ref()
                .is_some_and(|holder| holder.same_agent(&event.actor)) =>
        {
            Err(format!(
                "{} is held by {}, not by {}",
                view.assignment_id,
                claim.holder.as_ref().map(Actor::label).unwrap_or_default(),
                event.actor.label()
            ))
        }
        Some(_) => Ok(()),
    }
}

fn generation_ok(view: &AssignmentView, event: &Event) -> std::result::Result<(), String> {
    if event.claim_generation == view.claim_generation() {
        Ok(())
    } else {
        Err(format!(
            "event carries claim generation {} and the current generation is {}, so it doesn't apply to {}",
            event.claim_generation,
            view.claim_generation(),
            view.assignment_id
        ))
    }
}

fn clear_holder(view: &mut AssignmentView) {
    if let Some(claim) = &mut view.claim {
        claim.holder = None;
        claim.until = None;
    }
}

/// Fold admitted events into views and named conflicts. Pure: the same set of
/// events always gives the same result, whatever order they arrived in and
/// whatever their clocks said.
/// Why one copy of an event can't be admitted, if it can't. Classifying
/// every copy before choosing between them is what makes the fold
/// deterministic: a tampered copy can keep the genuine hash field, sequence,
/// and id, so sorting on those fields alone left the winner to directory
/// order.
pub(crate) fn event_rejection(event: &Event) -> Option<Conflict> {
    if event.schema != EVENT_SCHEMA {
        return Some(
            Conflict::new(
                "newer-schema",
                ConflictCategory::Schema,
                format!(
                    "event {} uses schema {}, which this mb doesn't understand",
                    event.event_id, event.schema
                ),
            )
            .on(event),
        );
    }
    // The whole re-serialized event, not just the envelope: nested capture
    // must not become a smuggling route at a depth the door didn't see.
    if let Some(key) = forbidden_key(&serde_json::to_value(event).unwrap_or(Value::Null)) {
        return Some(
            Conflict::new(
                "forbidden-key",
                ConflictCategory::Forbidden,
                format!("event {} carries forbidden key {key:?}, so the fold quarantines it instead of letting unknown fields smuggle in reuse planning", event.event_id),
            )
            .on(event)
            .held_by(event.actor.label()),
        );
    }
    if event.event_id != EventId::from_op(&event.op_id) {
        return Some(
            Conflict::new(
                "altered-event-id",
                ConflictCategory::Altered,
                format!("event {} isn't the id operation {} derives, so one operation can't become two events under forged ids", event.event_id, event.op_id),
            )
            .on(event)
            .held_by(event.actor.label()),
        );
    }
    if event.compute_hash().ok().as_deref() != Some(event.hash.as_str()) {
        return Some(
            Conflict::new(
                "altered-event-hash",
                ConflictCategory::Altered,
                format!("event {} doesn't match its canonical hash, so its payload was altered after admission and the fold won't apply it", event.event_id),
            )
            .on(event)
            .held_by(event.actor.label()),
        );
    }
    if event.sequence.is_none() {
        return Some(
            Conflict::new(
                "missing-sequence",
                ConflictCategory::Missing,
                format!(
                    "event {} has no sequence, so the serializer never admitted it",
                    event.event_id
                ),
            )
            .on(event),
        );
    }
    None
}

fn claim_establishing(event: &Event) -> Option<&Claim> {
    match &event.event {
        EventKind::Claimed { claim, .. } | EventKind::ClaimTakenOver { claim, .. }
            if claim.holder.is_some() =>
        {
            Some(claim)
        }
        _ => None,
    }
}

fn contender(event: &Event) -> MergeContender {
    let Some(claim) = claim_establishing(event) else {
        // A creation contends as its creator at generation 0, the
        // generation before any claim exists.
        assert!(
            matches!(event.event, EventKind::Created { .. }),
            "contenders establish claims or creations"
        );
        return MergeContender {
            event_id: event.event_id.clone(),
            op_id: event.op_id.clone(),
            kind: event.event.name().to_owned(),
            holder: event.actor.clone(),
            generation: ClaimGeneration(0),
            until: None,
        };
    };
    MergeContender {
        event_id: event.event_id.clone(),
        op_id: event.op_id.clone(),
        kind: event.event.name().to_owned(),
        holder: claim.holder.clone().expect("checked above"),
        generation: claim.generation,
        until: claim.until,
    }
}

/// The dispatch facts a creation carries, as the one value two creations
/// are compared on. Writable set, allocations, dependencies, and the
/// build trees dispatch prepared are all in it, because those are the
/// facts a claim acts under and recycling later judges against.
fn creation_facts(event: &Event) -> Option<Value> {
    match &event.event {
        EventKind::Created {
            facts,
            task_ref_present_at_dispatch,
            prepared_build_directories,
            ..
        } => Some(serde_json::json!({
            "facts": facts,
            "task_ref_present_at_dispatch": task_ref_present_at_dispatch,
            "prepared_build_directories": prepared_build_directories,
        })),
        _ => None,
    }
}

/// Claims competing for one claim generation of one assignment, plus the
/// resolution that settles them when exactly one choice stands. The same
/// agent claiming twice isn't contention over authority, and a claim with
/// no holder establishes nothing.
///
/// Generation is the right key and sequence isn't. A claim always takes
/// the generation after the one its writer saw, so two different agents
/// holding generation N both wrote from a state at N-1 that neither had
/// seen the other move — divergent lineages, by construction. Their
/// sequences say only how much unrelated work each machine did first,
/// which is why keying groups by sequence let one unrelated dispatch
/// escape the freeze entirely and handed authority to whichever machine
/// had done less other work.
struct ContestedGroup {
    assignment_id: AssignmentId,
    generation: ClaimGeneration,
    contenders: Vec<Event>,
    resolution: Option<Event>,
    competing_resolutions: Vec<Event>,
}

impl ContestedGroup {
    /// Two creations of one assignment with different dispatch facts. No
    /// claim has generation 0, so the creation group never collides with a
    /// claim group, and it sorts ahead of every one of them.
    fn over_creation(&self) -> bool {
        self.generation.get() == 0
    }
    fn earliest_sequence(&self) -> Sequence {
        self.contenders
            .iter()
            .filter_map(|c| c.sequence)
            .min()
            .unwrap_or_default()
    }
}

/// What the merge pre-scan settled: which group freezes each assignment,
/// which events a resolution quarantined, which growing records replay
/// after the main fold, and the conflicts naming all of it.
#[derive(Default)]
struct MergeAnalysis {
    frozen: BTreeMap<AssignmentId, ContestedGroup>,
    also_unresolved: Vec<ContestedGroup>,
    chosen_resolutions: BTreeSet<EventId>,
    excluded: BTreeSet<EventId>,
    deferred_growing: Vec<Event>,
    conflicts: Vec<Conflict>,
}

/// The causal graph of the admitted journal. Edges run from an event to
/// the assignment heads its writer had seen; an event written before
/// predecessors were recorded has no edges, and the analysis treats its
/// lineage as unknown rather than guessing one from sequence.
struct CausalGraph<'a> {
    by_id: BTreeMap<EventId, &'a Event>,
    children: BTreeMap<EventId, Vec<EventId>>,
}

impl<'a> CausalGraph<'a> {
    fn new(admitted: &'a [Event]) -> Self {
        let by_id: BTreeMap<EventId, &Event> =
            admitted.iter().map(|e| (e.event_id.clone(), e)).collect();
        let mut children: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
        for event in admitted {
            for predecessor in event.causal_predecessors.iter().flatten() {
                // Predecessors name this assignment's own heads. A
                // hand-written edge to another assignment, or to nothing,
                // establishes no lineage here.
                if by_id
                    .get(predecessor)
                    .is_some_and(|p| p.assignment_id == event.assignment_id)
                {
                    children
                        .entry(predecessor.clone())
                        .or_default()
                        .push(event.event_id.clone());
                }
            }
        }
        Self { by_id, children }
    }

    fn walk(
        &self,
        roots: &[EventId],
        barriers: &BTreeSet<EventId>,
        forward: bool,
    ) -> BTreeSet<EventId> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<EventId> = roots.to_vec();
        while let Some(id) = stack.pop() {
            if barriers.contains(&id) && !roots.contains(&id) {
                continue;
            }
            if !seen.insert(id.clone()) {
                continue;
            }
            if forward {
                if let Some(next) = self.children.get(&id) {
                    stack.extend(next.iter().cloned());
                }
            } else if let Some(event) = self.by_id.get(&id) {
                stack.extend(event.causal_predecessors.iter().flatten().cloned());
            }
        }
        seen
    }

    /// The event and everything its writer had seen, directly or not.
    fn ancestors(&self, id: &EventId) -> BTreeSet<EventId> {
        self.walk(std::slice::from_ref(id), &BTreeSet::new(), false)
    }

    /// The roots and everything written after seeing them, without
    /// crossing a barrier. A resolution is the barrier that matters: work
    /// after it belongs to the settled history, not to either lineage the
    /// resolution chose between, even though the resolution itself
    /// descends from both.
    fn descendants(&self, roots: &[EventId], barriers: &BTreeSet<EventId>) -> BTreeSet<EventId> {
        self.walk(roots, barriers, true)
    }
}

fn growing_record(event: &Event) -> bool {
    // Evidence carrying a backfill decision isn't in here. Ordinary evidence
    // replays from a lineage that didn't stand because it isn't authority,
    // while a decision lifts an automation hold — so one written under a
    // losing claim quarantines with the other coordinator verbs, and a
    // coordinator who still means it reissues it over the settled history.
    matches!(
        event.event,
        EventKind::EvidenceAdded {
            backfill_decision: None,
            ..
        } | EventKind::DeliverableAdded { .. }
            | EventKind::DeliverableHeadAdded { .. }
            | EventKind::MessageLinked { .. }
            // Exported bytes, a prune's proof, and a citation are facts
            // about bytes rather than authority over work, so one written
            // under a claim that didn't stand still stands. Quotas may
            // read over their bound after such a merge, which is the
            // honest sum of what two machines spent. An operation's
            // frame and its empty rescue belong with them, since a status
            // reading that lost the frame couldn't name the objects.
            | EventKind::OutputExportStarted { .. }
            | EventKind::OutputExportRescueProvenEmpty { .. }
            | EventKind::OutputExported { .. }
            | EventKind::OutputPruned { .. }
            | EventKind::OutputCited { .. }
    )
}

fn distinct_agents(contenders: &[Event]) -> usize {
    let mut agents: Vec<&Actor> = Vec::new();
    for event in contenders {
        let holder = claim_establishing(event)
            .and_then(|claim| claim.holder.as_ref())
            .expect("contenders establish claims");
        if !agents.iter().any(|seen| seen.same_agent(holder)) {
            agents.push(holder);
        }
    }
    agents.len()
}

fn resolution_fields(event: &Event) -> Option<(&EventId, &OpId, &[EventId], ClaimGeneration)> {
    match &event.event {
        EventKind::MergeConflictResolved {
            winner_event_id,
            winner_op_id,
            loser_event_ids,
            generation,
            ..
        } => Some((winner_event_id, winner_op_id, loser_event_ids, *generation)),
        _ => None,
    }
}

/// Which merge groups need a person, and what each resolution settles.
///
/// Groups run in generation order per assignment, because an earlier
/// resolution quarantines the losing lineage and a later group only
/// contends over what survived it — the loser's takeover doesn't compete
/// with the winner's. A valid resolution names a real group by its winner,
/// lists exactly the other contenders, fences past the contested
/// generation, sits after every contender, and, when its predecessors are
/// recorded, actually saw them all.
///
/// Resolutions can compete too, and that case gets the same answer one
/// level up. Among the valid resolutions nobody later saw, agreement on
/// one winner settles the group, while disagreement keeps the assignment
/// frozen: picking between coordinators by op hash or by who did less
/// unrelated work first is the coin flip the freeze exists to remove. A
/// resolution written after seeing both is the only maximal one left, so
/// re-running `resolve-merge` over the merged store is how a person ends
/// it, and work written under a contested resolution stays quarantined
/// beside the loser's rather than merging into the winner's view.
fn analyze_merges(admitted: &[Event]) -> MergeAnalysis {
    let graph = CausalGraph::new(admitted);
    let mut analysis = MergeAnalysis::default();
    let mut grouped: BTreeMap<(AssignmentId, u64), Vec<Event>> = BTreeMap::new();
    for event in admitted {
        if let Some(claim) = claim_establishing(event) {
            grouped
                .entry((event.assignment_id.clone(), claim.generation.get()))
                .or_default()
                .push(event.clone());
        }
    }
    // Competing creations of one assignment. Two creations that agree on
    // every dispatch fact are a harmless duplicate. Two that disagree
    // leave the writable set, the allocations, and the dependencies to
    // whichever creation sorts first by sequence, which is the coin flip
    // the claim freeze removes: a holder's claim would act under facts its
    // worker never saw. Creation is the authority a claim acts under, so
    // it freezes the assignment for a coordinator the same way.
    let mut creations: BTreeMap<AssignmentId, Vec<Event>> = BTreeMap::new();
    for event in admitted {
        // A creation the fold won't apply (an unsubstantiated backfill)
        // establishes no facts to contend over.
        let substantiated = match &event.event {
            EventKind::Created { facts, .. } => facts
                .backfill
                .as_ref()
                .and_then(|backfill| backfill.unsubstantiated(&event.actor))
                .is_none(),
            _ => false,
        };
        if substantiated {
            creations
                .entry(event.assignment_id.clone())
                .or_default()
                .push(event.clone());
        }
    }
    for (assignment_id, events) in creations {
        let mut facts: Vec<Option<Value>> = events.iter().map(creation_facts).collect();
        facts.sort_by_key(|value| value.as_ref().map(|v| v.to_string()));
        facts.dedup();
        if facts.len() > 1 {
            grouped.insert((assignment_id, 0), events);
        }
    }
    let resolutions: Vec<&Event> = admitted
        .iter()
        .filter(|e| resolution_fields(e).is_some())
        .collect();
    let mut claimed_resolutions: BTreeSet<EventId> = BTreeSet::new();

    for ((assignment_id, generation), all_contenders) in grouped {
        let contenders: Vec<Event> = all_contenders
            .into_iter()
            .filter(|c| !analysis.excluded.contains(&c.event_id))
            .collect();
        if generation == 0 {
            // Creations were grouped on differing facts, not on who wrote
            // them: one coordinator on two machines can disagree with
            // itself as well as anyone.
            if contenders.len() < 2 {
                continue;
            }
        } else if distinct_agents(&contenders) < 2 {
            continue;
        }
        let mut group = ContestedGroup {
            assignment_id: assignment_id.clone(),
            generation: ClaimGeneration(generation),
            contenders,
            resolution: None,
            competing_resolutions: Vec::new(),
        };
        // Every resolution naming one of these contenders as its winner,
        // judged on its own merits. Invalid ones are named even while the
        // assignment stays frozen, because a coordinator whose resolution
        // didn't count needs to know why.
        let mut valid: Vec<Event> = Vec::new();
        for event in &resolutions {
            let (winner_id, winner_op, losers, fence) =
                resolution_fields(event).expect("filtered above");
            if event.assignment_id != assignment_id
                || !group.contenders.iter().any(|c| &c.event_id == winner_id)
            {
                continue;
            }
            claimed_resolutions.insert(event.event_id.clone());
            let winner = group
                .contenders
                .iter()
                .find(|c| &c.event_id == winner_id)
                .expect("checked above");
            let expected_losers: BTreeSet<&EventId> = group
                .contenders
                .iter()
                .map(|c| &c.event_id)
                .filter(|id| *id != winner_id)
                .collect();
            let named: BTreeSet<&EventId> = losers.iter().collect();
            let problem = if &winner.op_id != winner_op {
                Some(format!(
                    "its winner {winner_op} isn't the operation that wrote the contending claim"
                ))
            } else if named != expected_losers {
                Some(
                    "its losers aren't exactly the other contenders, so a claim arrived that it never settled"
                        .into(),
                )
            } else if fence <= group.generation {
                Some(format!(
                    "generation {fence} doesn't fence past the contested generation {}",
                    group.generation
                ))
            } else if event.sequence <= group.contenders.iter().filter_map(|c| c.sequence).max() {
                Some("it sits at or before a claim it claims to settle".into())
            } else if event.causal_predecessors.is_some()
                && !group
                    .contenders
                    .iter()
                    .all(|c| graph.ancestors(&event.event_id).contains(&c.event_id))
            {
                Some("its writer hadn't seen every contending claim".into())
            } else {
                None
            };
            match problem {
                Some(problem) => {
                    analysis.conflicts.push(
                        Conflict::new(
                            "invalid-merge-resolution",
                            ConflictCategory::Illegal,
                            format!(
                                "this resolution of {assignment_id} doesn't count, because {problem}"
                            ),
                        )
                        .on(event)
                        .held_by(event.actor.label()),
                    );
                    analysis.excluded.insert(event.event_id.clone());
                }
                None => valid.push((*event).clone()),
            }
        }

        // The resolutions nobody later saw. A resolution another valid
        // resolution descends from was superseded by somebody who had
        // read it; what's left either agrees or doesn't.
        let maximal: Vec<Event> = valid
            .iter()
            .filter(|candidate| {
                !valid.iter().any(|other| {
                    other.event_id != candidate.event_id
                        && graph
                            .ancestors(&other.event_id)
                            .contains(&candidate.event_id)
                })
            })
            .cloned()
            .collect();
        let winners: BTreeSet<&EventId> = maximal
            .iter()
            .map(|e| resolution_fields(e).expect("a resolution").0)
            .collect();
        if winners.len() > 1 {
            group.competing_resolutions = maximal.clone();
            let named = maximal
                .iter()
                .map(|e| {
                    format!(
                        "{} chose {}",
                        e.op_id,
                        resolution_fields(e).expect("a resolution").1
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            analysis.conflicts.push(
                Conflict::new(
                    "competing-merge-resolutions",
                    ConflictCategory::Claim,
                    format!("coordinators settled {assignment_id} differently from the same merged store ({named}), and neither saw the other, so the assignment stays frozen rather than taking whichever op sorts first; a coordinator who has both runs `mb assignment resolve-merge {assignment_id} --winner-op OP --op OP` again, and that resolution ends it because it saw them both"),
                )
                .on(&maximal[0])
                .held_by(maximal.iter().map(|e| e.actor.label()).collect::<Vec<_>>().join(", ")),
            );
            for event in &valid {
                analysis.excluded.insert(event.event_id.clone());
            }
        } else if let Some(chosen) = maximal
            .iter()
            .max_by(|a, b| {
                let fence = |e: &Event| resolution_fields(e).expect("a resolution").3;
                fence(a)
                    .cmp(&fence(b))
                    .then(a.sequence.cmp(&b.sequence))
                    .then(a.event_id.cmp(&b.event_id))
            })
            .cloned()
        {
            // Agreement isn't a coin flip: the maximal resolutions all
            // picked one winner, so the fence only has to be the highest
            // any of them handed out. The rest are history.
            for event in &valid {
                if event.event_id != chosen.event_id {
                    analysis.conflicts.push(
                        Conflict::new(
                            "duplicate-merge-resolution",
                            ConflictCategory::Duplicate,
                            format!("generation {} on {assignment_id} already has a resolution that stands, so this one doesn't move the assignment again", group.generation),
                        )
                        .on(event)
                        .held_by(event.actor.label()),
                    );
                    analysis.excluded.insert(event.event_id.clone());
                }
            }
            group.resolution = Some(chosen);
        }

        match &group.resolution {
            Some(_) => settle_group(admitted, &graph, &group, &valid, &mut analysis),
            None if analysis.frozen.contains_key(&assignment_id) => {
                analysis.also_unresolved.push(group);
            }
            None => {
                analysis.frozen.insert(assignment_id, group);
            }
        }
    }

    for event in resolutions {
        if !claimed_resolutions.contains(&event.event_id)
            && !analysis.excluded.contains(&event.event_id)
        {
            analysis.conflicts.push(
                Conflict::new(
                    "invalid-merge-resolution",
                    ConflictCategory::Illegal,
                    format!(
                        "this resolution of {} doesn't count, because its winner isn't one of any competing claims in the journal",
                        event.assignment_id
                    ),
                )
                .on(event)
                .held_by(event.actor.label()),
            );
            analysis.excluded.insert(event.event_id.clone());
        }
    }
    analysis
}

/// Replay one lineage and quarantine the rest. The kept history is the
/// winner's ancestors, the work written under the winner before any
/// resolution, and the standing resolution with everything written after
/// seeing it. Everything else on the assignment was predicated on a claim
/// that didn't stand, or on no settled claim at all — the loser's
/// coordinator verbs, its dependency edits, its writable check, its
/// recycle, work under a resolution that didn't stand — so it doesn't
/// cross into the winner's view. Growing records are the exception,
/// because evidence isn't authority and deleting work a lane actually did
/// wouldn't make the record truer; they replay after the main fold, which
/// gives the winner priority under a shared id and keeps a superseded
/// generation from making honest evidence stale.
fn settle_group(
    admitted: &[Event],
    graph: &CausalGraph,
    group: &ContestedGroup,
    valid_resolutions: &[Event],
    analysis: &mut MergeAnalysis,
) {
    let resolution = group.resolution.as_ref().expect("a settled group");
    analysis
        .chosen_resolutions
        .insert(resolution.event_id.clone());
    let (winner_id, _, _, _) = resolution_fields(resolution).expect("a resolution");
    let winner = group
        .contenders
        .iter()
        .find(|c| &c.event_id == winner_id)
        .expect("a valid resolution picks a contender");
    let barriers: BTreeSet<EventId> = valid_resolutions
        .iter()
        .map(|e| e.event_id.clone())
        .collect();
    let mut kept = graph.ancestors(&winner.event_id);
    kept.extend(graph.descendants(std::slice::from_ref(&winner.event_id), &barriers));
    kept.extend(graph.descendants(std::slice::from_ref(&resolution.event_id), &BTreeSet::new()));
    let winner_holder = claim_establishing(winner)
        .and_then(|claim| claim.holder.clone())
        .unwrap_or_else(|| winner.actor.clone());
    let earliest = group.earliest_sequence();

    for event in admitted
        .iter()
        .filter(|e| e.assignment_id == group.assignment_id)
    {
        // A creation that lost keeps its place in the journal and loses
        // its facts, even when the winner's writer had seen it: the fold
        // would otherwise apply whichever creation sorts first and ignore
        // the one the coordinator chose.
        if group.over_creation()
            && matches!(event.event, EventKind::Created { .. })
            && event.event_id != winner.event_id
            && group
                .contenders
                .iter()
                .any(|c| c.event_id == event.event_id)
        {
            analysis.conflicts.push(
                Conflict::new(
                    "merge-quarantined-event",
                    ConflictCategory::Duplicate,
                    format!("this creation of {} lost to {}, so its dispatch facts stay in the journal without being applied; a coordinator who still wants them reissues the changes over the settled history", group.assignment_id, winner.op_id),
                )
                .on(event)
                .held_by(event.actor.label()),
            );
            analysis.excluded.insert(event.event_id.clone());
            continue;
        }
        if kept.contains(&event.event_id)
            || analysis.excluded.contains(&event.event_id)
            || growing_record(event)
                && analysis
                    .deferred_growing
                    .iter()
                    .any(|d| d.event_id == event.event_id)
        {
            continue;
        }
        // Creation and recorded refusals move no authority, and a store
        // that lost its created event to a merge would lose the
        // assignment with it.
        if matches!(
            event.event,
            EventKind::Created { .. } | EventKind::ConflictRecorded { .. }
        ) {
            continue;
        }
        if event.causal_predecessors.is_none() {
            // A journal from before predecessors existed can't say which
            // lineage an event rode. What it can say still counts: work
            // sequenced before every contender predates the divergence,
            // and a holder verb carries its holder, because the door on
            // the other machine wouldn't have admitted the winner's verbs
            // under the loser's claim. The rest — coordinator verbs,
            // takeovers, checks by anybody else — is unattributable, so
            // it quarantines by name for a coordinator to reissue rather
            // than guessing a lineage for it.
            let holder_verb = matches!(
                event.event,
                EventKind::ClaimRenewed { .. }
                    | EventKind::ClaimReleased { .. }
                    | EventKind::StateChanged { .. }
                    | EventKind::BlockedClaimed { .. }
                    | EventKind::WaitingClaimed { .. }
                    | EventKind::FinishClaimed { .. }
                    | EventKind::WritableSetChecked { .. }
            ) && winner_holder.same_agent(&event.actor)
                || growing_record(event) && winner_holder.same_agent(&event.actor);
            if event.sequence.is_some_and(|s| s < earliest) || holder_verb {
                continue;
            }
        }
        if growing_record(event) {
            analysis.deferred_growing.push(event.clone());
        } else if resolution_fields(event).is_none() {
            analysis.conflicts.push(
                Conflict::new(
                    "merge-quarantined-event",
                    ConflictCategory::Claim,
                    format!("{} ({}) was written under a claim or resolution that didn't stand for {}, so the fold keeps it in the journal without applying it; a coordinator who still wants it reissues it over the settled history", event.event.name(), event.op_id, group.assignment_id),
                )
                .on(event)
                .held_by(event.actor.label()),
            );
        }
        analysis.excluded.insert(event.event_id.clone());
    }
}

/// Record what a resolution event settles. The winner's lineage already
/// replayed by the time the fold reaches this event — that's what the
/// pre-scan buys — so what's left is the fence: every claim token from
/// before the merge stops working, whoever holds the assignment now. A
/// finished or released assignment stays that way, because choosing a
/// lineage isn't resurrecting a claim its holder already gave up.
fn apply_resolution(
    assignments: &mut BTreeMap<AssignmentId, AssignmentView>,
    conflicts: &mut Vec<Conflict>,
    event: &Event,
) {
    let EventKind::MergeConflictResolved {
        generation, until, ..
    } = &event.event
    else {
        return;
    };
    let Some(view) = assignments.get_mut(&event.assignment_id) else {
        conflicts.push(
            Conflict::new(
                "missing-created",
                ConflictCategory::Missing,
                format!(
                    "event {} names {}, which has no created event in the journal",
                    event.event_id, event.assignment_id
                ),
            )
            .on(event)
            .held_by(event.actor.label()),
        );
        return;
    };
    // A hand-written fence can name a generation a later takeover already
    // passed. Never lower the fence to meet it.
    let fenced = if *generation > view.claim_generation() {
        *generation
    } else {
        view.claim_generation().next()
    };
    match &mut view.claim {
        Some(claim) => {
            claim.generation = fenced;
            claim.op_id = event.op_id.clone();
            if claim.is_active() {
                claim.until = Some(*until);
            }
        }
        None => {
            view.claim = Some(Claim {
                schema: CLAIM_SCHEMA.into(),
                assignment_id: view.assignment_id.clone(),
                holder: None,
                generation: fenced,
                claimed_at: None,
                until: None,
                op_id: event.op_id.clone(),
                extra: Map::new(),
            });
        }
    }
    view.merge_conflict = None;
    view.history.push(event.event_id.clone());
}

pub fn fold_events(input: Vec<Event>) -> FoldedStore {
    let mut conflicts = Vec::new();
    let mut by_id: BTreeMap<EventId, Vec<Event>> = BTreeMap::new();
    for event in input {
        by_id.entry(event.event_id.clone()).or_default().push(event);
    }
    let mut admitted = Vec::new();
    for (event_id, copies) in by_id {
        // Distinct copies, valid ones first, then by the full canonical
        // bytes. The bytes include the hash field itself, so no two
        // different copies can tie and arrival order decides nothing. Two
        // resealed copies are both valid; the fold picks the canonically
        // first and names the duplicate, which is deterministic even
        // though nobody can say which one a person meant.
        let mut distinct: Vec<(bool, String, Event, Option<Conflict>)> = Vec::new();
        for event in copies {
            let bytes = canonical_json(&serde_json::to_value(&event).unwrap_or(Value::Null));
            if distinct.iter().any(|(_, seen, _, _)| *seen == bytes) {
                continue;
            }
            let rejection = event_rejection(&event);
            distinct.push((rejection.is_some(), bytes, event, rejection));
        }
        distinct.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        if distinct.len() > 1 {
            conflicts.push(
                Conflict::new(
                    "duplicate-event",
                    ConflictCategory::Duplicate,
                    format!("event {event_id} arrived with {} different payloads; the fold keeps a copy that verifies before one that doesn't, breaks any remaining tie on the canonical bytes, and quarantines the rest", distinct.len()),
                )
                .on(&distinct[0].2),
            );
        }
        let mut chosen = None;
        for (_, _, event, rejection) in distinct {
            match rejection {
                Some(conflict) => conflicts.push(conflict),
                None if chosen.is_none() => chosen = Some(event),
                None => {}
            }
        }
        admitted.extend(chosen);
    }
    // Sequence first, as always. Inside one sequence the events are
    // concurrent — two machines wrote them from one base — so epoch and
    // claim generation order them next: work written under an earlier
    // generation was predicated on that authority and shouldn't go stale
    // just because a claim it never saw shares its sequence. A creation
    // leads its batch, and event id breaks what's left, which keeps the
    // fold deterministic without pretending clocks settled anything.
    admitted.sort_by(|a, b| {
        a.sequence
            .cmp(&b.sequence)
            .then(a.epoch.cmp(&b.epoch))
            .then(a.claim_generation.cmp(&b.claim_generation))
            .then(
                (!matches!(a.event, EventKind::Created { .. }))
                    .cmp(&!matches!(b.event, EventKind::Created { .. })),
            )
            .then(a.event_id.cmp(&b.event_id))
    });

    let mut previous: Option<u64> = None;
    for event in &admitted {
        let sequence = event.sequence.expect("checked above").get();
        match previous {
            Some(prev) if prev == sequence => conflicts.push(
                Conflict::new(
                    "duplicate-sequence",
                    ConflictCategory::Duplicate,
                    format!("sequence {sequence} names more than one event written from one base; concurrent events fold in epoch, claim-generation, and event-id order, and competing claims on one assignment become a merge-claim-conflict instead of a coin flip"),
                )
                .on(event)
                .held_by(event.actor.label()),
            ),
            Some(prev) if sequence > prev + 1 => conflicts.push(
                Conflict::new(
                    "missing-sequence",
                    ConflictCategory::Missing,
                    format!("sequences {} to {} are missing from the journal", prev + 1, sequence - 1),
                )
                .on(event),
            ),
            None if sequence > 1 => conflicts.push(
                Conflict::new(
                    "missing-sequence",
                    ConflictCategory::Missing,
                    format!("the journal starts at sequence {sequence}, so its beginning is missing"),
                )
                .on(event),
            ),
            _ => {}
        }
        previous = Some(sequence);
    }

    let analysis = analyze_merges(&admitted);
    conflicts.extend(analysis.conflicts.iter().cloned());
    for group in &analysis.also_unresolved {
        let named = group
            .contenders
            .iter()
            .map(|c| c.op_id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        conflicts.push(
            Conflict::new(
                "merge-claim-conflict",
                ConflictCategory::Claim,
                format!("{} also has competing claims for generation {} ({named}) behind the freeze that comes first, so resolving the earlier group will surface this one rather than settle it by accident", group.assignment_id, group.generation),
            )
            .on(&group.contenders[0]),
        );
    }
    let mut assignments: BTreeMap<AssignmentId, AssignmentView> = BTreeMap::new();
    let mut graph: BTreeMap<AssignmentId, BTreeSet<AssignmentId>> = BTreeMap::new();
    let mut frozen: BTreeSet<AssignmentId> = BTreeSet::new();
    for (index, event) in admitted.iter().enumerate() {
        if frozen.contains(&event.assignment_id) || analysis.excluded.contains(&event.event_id) {
            continue;
        }
        if matches!(event.event, EventKind::MergeConflictResolved { .. }) {
            if analysis.chosen_resolutions.contains(&event.event_id) {
                apply_resolution(&mut assignments, &mut conflicts, event);
            }
            continue;
        }
        if let Some(group) = analysis.frozen.get(&event.assignment_id) {
            let contends = group
                .contenders
                .iter()
                .any(|c| c.event_id == event.event_id);
            if contends && group.over_creation() && !assignments.contains_key(&event.assignment_id)
            {
                // The first competing creation gives the freeze a view to
                // hang its conflict on. Its facts are shown because
                // something has to be, not because they won: nothing is
                // ready, claimable, or mutable until a coordinator picks.
                apply(&mut assignments, &mut graph, &mut conflicts, event);
            }
            if contends && assignments.contains_key(&event.assignment_id) {
                let quarantined = admitted[index..]
                    .iter()
                    .filter(|e| {
                        e.assignment_id == event.assignment_id
                            && !analysis.excluded.contains(&e.event_id)
                    })
                    .count()
                    + group.competing_resolutions.len();
                let contenders: Vec<MergeContender> =
                    group.contenders.iter().map(contender).collect();
                let named = contenders
                    .iter()
                    .map(|c| {
                        format!(
                            "{} by {} (--winner-op {})",
                            c.kind,
                            c.holder.label(),
                            c.op_id
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let (name, category, summary) = if group.over_creation() {
                    (
                        "merge-creation-conflict",
                        ConflictCategory::Duplicate,
                        format!("{} was created more than once with different dispatch facts ({named}), so neither creation takes hold and {quarantined} events from the competing creations onward are quarantined; a coordinator settles it with `mb assignment resolve-merge {} --winner-op OP --op OP`, and the journal keeps both lineages until then", event.assignment_id, event.assignment_id),
                    )
                } else {
                    (
                        "merge-claim-conflict",
                        ConflictCategory::Claim,
                        format!("{} was claimed more than once for generation {} from divergent lineages ({named}), so neither claim takes hold and {quarantined} events from the competing claims onward are quarantined; a coordinator settles it with `mb assignment resolve-merge {} --winner-op OP --op OP`, and the journal keeps both lineages until then", event.assignment_id, group.generation, event.assignment_id),
                    )
                };
                conflicts.push(
                    Conflict::new(name, category, summary).on(event).held_by(
                        contenders
                            .iter()
                            .map(|c| c.holder.label())
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                );
                let view = assignments
                    .get_mut(&event.assignment_id)
                    .expect("checked above");
                view.merge_conflict = Some(MergeClaimConflict {
                    sequence: group.earliest_sequence(),
                    claim_generation: group.generation,
                    contenders,
                    quarantined_events: quarantined,
                    competing_resolutions: group
                        .competing_resolutions
                        .iter()
                        .map(|e| e.op_id.clone())
                        .collect(),
                });
                frozen.insert(event.assignment_id.clone());
                continue;
            }
            // No created event yet: there's no assignment to freeze, and
            // the ordinary missing-created conflicts say so.
        }
        apply(&mut assignments, &mut graph, &mut conflicts, event);
    }
    // Growing records from lineages and resolutions that didn't stand.
    // They land after the settled history, without its epoch or generation
    // checks, because the generation they carry names authority that lost
    // while the evidence itself is still evidence.
    for event in &analysis.deferred_growing {
        if let Some(view) = assignments.get_mut(&event.assignment_id) {
            if apply_growing_record(view, &mut conflicts, event) {
                view.history.push(event.event_id.clone());
            }
        }
    }
    for view in assignments.values_mut() {
        view.dependencies = graph
            .get(&view.assignment_id)
            .map(|deps| deps.iter().cloned().collect())
            .unwrap_or_default();
    }
    let known: BTreeSet<_> = assignments.keys().cloned().collect();
    let mut missing = Vec::new();
    for view in assignments.values() {
        for blocker in &view.dependencies {
            if !known.contains(blocker) {
                missing.push(
                    Conflict::new(
                        "missing-dependency",
                        ConflictCategory::Missing,
                        format!("{} depends on {blocker}, which isn't in the journal, so it can't become ready", view.assignment_id),
                    )
                    .held_by(view.created_by.label()),
                );
                missing.last_mut().expect("just pushed").assignment_id =
                    Some(view.assignment_id.clone());
            }
        }
    }
    conflicts.extend(missing);
    let cycles = standing_cycles(&assignments, &admitted);
    conflicts.extend(cycles.iter().map(DependencyCycle::conflict));
    FoldedStore {
        assignments,
        conflicts,
        events: admitted,
        cycles,
    }
}

fn apply(
    assignments: &mut BTreeMap<AssignmentId, AssignmentView>,
    graph: &mut BTreeMap<AssignmentId, BTreeSet<AssignmentId>>,
    conflicts: &mut Vec<Conflict>,
    event: &Event,
) {
    if let EventKind::Created {
        facts,
        task_ref_present_at_dispatch,
        prepared_build_directories,
        ..
    } = &event.event
    {
        if assignments.contains_key(&event.assignment_id) {
            conflicts.push(
                Conflict::new(
                    "duplicate-created",
                    ConflictCategory::Duplicate,
                    format!("{} was already created, so a second creation doesn't replace its dispatch facts", event.assignment_id),
                )
                .on(event)
                .held_by(event.actor.label()),
            );
            return;
        }
        // The door stamps who backfilled the work and requires a source and
        // evidence, but a sealed hand-written event can skip the door. A
        // backfill the fold can't substantiate doesn't become an assignment
        // at all, the same way an accepted finish without its pointers
        // doesn't finish anything.
        if let Some(problem) = facts
            .backfill
            .as_ref()
            .and_then(|backfill| backfill.unsubstantiated(&event.actor))
        {
            conflicts.push(
                Conflict::new(
                    "backfill-unsubstantiated",
                    ConflictCategory::Illegal,
                    format!("{} claims backfilled provenance and {problem}, so the fold won't record work nobody named evidence for", event.assignment_id),
                )
                .on(event)
                .held_by(event.actor.label()),
            );
            return;
        }
        let mut view = AssignmentView {
            assignment_id: event.assignment_id.clone(),
            state: State::Queued,
            epoch: Epoch(1),
            facts: (**facts).clone(),
            task_ref_present_at_dispatch: *task_ref_present_at_dispatch,
            claim: None,
            dependencies: Vec::new(),
            evidence: Vec::new(),
            deliverables: Vec::new(),
            messages: Vec::new(),
            finish: None,
            blocked: None,
            waiting: None,
            writable_check: None,
            writable_amendments: Vec::new(),
            recycled_allocations: Vec::new(),
            build_output_removed: Vec::new(),
            build_output_kept: Vec::new(),
            prepared_build_directories: prepared_build_directories.clone(),
            merge_conflict: None,
            // Queued and held, whatever core said about the lane. An
            // archived record in particular can't arrive finished, because
            // a stopped lane, an old DONE: line, and a clean slot are core
            // facts and none of them passed a finish guard.
            backfill_verification: facts
                .backfill
                .as_ref()
                .map(|_| BackfillVerification::held()),
            exported_outputs: Vec::new(),
            export_operations: Vec::new(),
            output_citations: Vec::new(),
            output_lane_bound_raises: Vec::new(),
            history: vec![event.event_id.clone()],
            created_at: event.recorded_at,
            created_by: event.actor.clone(),
            closed_at: None,
            finish_refusals: 0,
        };
        if event.epoch != Epoch(1) {
            conflicts.push(
                Conflict::new(
                    "stale-epoch",
                    ConflictCategory::Stale,
                    format!("{} was created at epoch {} and a first life is epoch 1, so the fold reads it in epoch 1", event.assignment_id, event.epoch),
                )
                .on(event)
                .held_by(event.actor.label()),
            );
        }
        view.epoch = Epoch(1);
        assignments.insert(event.assignment_id.clone(), view);
        for blocker in &facts.dependencies {
            add_edge(graph, conflicts, event, blocker);
        }
        return;
    }

    let Some(view) = assignments.get_mut(&event.assignment_id) else {
        conflicts.push(
            Conflict::new(
                "missing-created",
                ConflictCategory::Missing,
                format!(
                    "event {} names {}, which has no created event in the journal",
                    event.event_id, event.assignment_id
                ),
            )
            .on(event)
            .held_by(event.actor.label()),
        );
        return;
    };
    if let EventKind::ConflictRecorded { name, detail, .. } = &event.event {
        let category = if name.contains("offline") {
            ConflictCategory::Offline
        } else if name.contains("stale") {
            ConflictCategory::Stale
        } else if name.contains("duplicate") {
            ConflictCategory::Duplicate
        } else {
            ConflictCategory::Claim
        };
        let mut conflict = Conflict::new(name, category, detail.clone()).on(event);
        // The event's own `holder` is whatever the refusing verb passed, and
        // for a stale claim, a claim on terminal work, or a replayed offline
        // intent that was the caller itself, while a duplicate claim named the
        // real holder, so one column held two different people. The claim as
        // the fold has it at this point in the journal is the only holder
        // there is, and none means unheld work. The caller is the event's
        // actor. Deriving it here also corrects refusals recorded before this
        // fix, which the journal never rewrites.
        conflict.holder = view
            .active_claim()
            .and_then(|claim| claim.holder.as_ref())
            .map(Actor::label);
        conflict.attempted_by = Some(event.actor.label());
        conflicts.push(conflict);
        view.history.push(event.event_id.clone());
        return;
    }
    let expected_epoch = if matches!(event.event, EventKind::Reopened { .. }) {
        match view.epoch.checked_next() {
            Some(next) => next,
            None => {
                conflicts.push(
                    Conflict::new(
                        "epoch-exhausted",
                        ConflictCategory::Stale,
                        format!("{} is in epoch {} and there's no next epoch to reopen into, so it stays {}", view.assignment_id, view.epoch, view.state),
                    )
                    .on(event)
                    .held_by(event.actor.label()),
                );
                return;
            }
        }
    } else {
        view.epoch
    };
    if event.epoch != expected_epoch {
        conflicts.push(
            Conflict::new(
                "stale-epoch",
                ConflictCategory::Stale,
                format!("event {} belongs to epoch {} and {} is in epoch {}, so it doesn't move the current life of the assignment", event.event_id, event.epoch, view.assignment_id, view.epoch),
            )
            .on(event)
            .held_by(event.actor.label()),
        );
        return;
    }
    if apply_event(view, graph, conflicts, event) {
        view.history.push(event.event_id.clone());
    }
}

fn move_to(
    view: &mut AssignmentView,
    conflicts: &mut Vec<Conflict>,
    event: &Event,
    to: State,
) -> bool {
    if view.state == to {
        return true;
    }
    if !transition_allowed(view.state, to) {
        illegal(conflicts, event, view.state, to);
        return false;
    }
    view.state = to;
    true
}

/// Record the subject's own claim when a claim-establishing event really is
/// one. Both the holder and the event's actor have to match the asserted
/// registry, lane, and generation digest, because an older binary doesn't
/// know the backfill bar and can admit a claim for anybody — that claim still
/// applies as a claim, the same way a merged double occupancy does, but it
/// verifies nothing and the hold stays up. A takeover counts too, since the
/// subject taking its own work back from an expired paperwork claim is
/// exactly the recovery this has to allow.
fn record_verified_claim(view: &mut AssignmentView, event: &Event, claim: &Claim) {
    let Some(backfill) = &view.facts.backfill else {
        return;
    };
    if !claim
        .holder
        .as_ref()
        .is_some_and(|holder| holder.same_agent(&backfill.subject))
        || !event.actor.same_agent(&backfill.subject)
    {
        return;
    }
    if let Some(verification) = &mut view.backfill_verification {
        if verification.verified_claim.is_none() {
            verification.verified_claim = Some(VerifiedBackfillClaim {
                actor: event.actor.clone(),
                claim_generation: claim.generation,
                recorded_at: event.recorded_at,
                event_id: event.event_id.clone(),
            });
            verification.refresh();
        }
    }
}

fn apply_event(
    view: &mut AssignmentView,
    graph: &mut BTreeMap<AssignmentId, BTreeSet<AssignmentId>>,
    conflicts: &mut Vec<Conflict>,
    event: &Event,
) -> bool {
    match &event.event {
        EventKind::Created { .. }
        | EventKind::ConflictRecorded { .. }
        | EventKind::MergeConflictResolved { .. } => false,
        EventKind::Claimed {
            claim, to_state, ..
        } => {
            if view.active_claim().is_some() || claim.generation <= view.claim_generation() {
                stale(conflicts, event, format!("{} is already claimed or generation {} doesn't advance past {}, so this claim doesn't take hold", view.assignment_id, claim.generation, view.claim_generation()));
                return false;
            }
            if let Some(to) = to_state {
                if !move_to(view, conflicts, event, *to) {
                    return false;
                }
            }
            view.claim = Some((**claim).clone());
            record_verified_claim(view, event, claim);
            true
        }
        EventKind::ClaimTakenOver {
            claim,
            previous_generation,
            ..
        } => {
            if view.active_claim().is_none()
                || *previous_generation != view.claim_generation()
                || claim.generation <= view.claim_generation()
            {
                stale(conflicts, event, format!("the takeover of {} expected generation {previous_generation} and the current generation is {}, so it doesn't take hold", view.assignment_id, view.claim_generation()));
                return false;
            }
            view.claim = Some((**claim).clone());
            record_verified_claim(view, event, claim);
            true
        }
        EventKind::ClaimRenewed { until, .. } => match holder_ok(view, event) {
            Err(detail) => {
                stale(conflicts, event, detail);
                false
            }
            Ok(()) => {
                if let Some(claim) = &mut view.claim {
                    claim.until = Some(*until);
                    claim.op_id = event.op_id.clone();
                }
                true
            }
        },
        EventKind::ClaimReleased { to_state, .. } => {
            if let Err(detail) = holder_ok(view, event) {
                stale(conflicts, event, detail);
                return false;
            }
            if let Some(to) = to_state {
                if !move_to(view, conflicts, event, *to) {
                    return false;
                }
            }
            clear_holder(view);
            true
        }
        EventKind::StateChanged { from, to, .. } => {
            if let Err(detail) = holder_ok(view, event) {
                stale(conflicts, event, detail);
                return false;
            }
            // Finishing, blocking, waiting, releasing, abandoning, closing,
            // and queueing each have a typed event. A bare state change
            // naming one of them — abandoned with the holder still active
            // was the probe — isn't a door the fold honors, and neither is
            // one that misremembers where it started.
            if *from != view.state
                || !matches!(
                    to,
                    State::Working | State::ReadyReview | State::ReadyGate | State::Landing
                )
            {
                illegal(conflicts, event, view.state, *to);
                return false;
            }
            let moved = move_to(view, conflicts, event, *to);
            if moved && *to != State::BlockedActor {
                view.blocked = None;
            }
            if moved && *to != State::WaitingEvent {
                view.waiting = None;
            }
            moved
        }
        EventKind::BlockedClaimed { claim, .. } => {
            if let Err(detail) = holder_ok(view, event) {
                stale(conflicts, event, detail);
                return false;
            }
            if !move_to(view, conflicts, event, State::BlockedActor) {
                return false;
            }
            view.blocked = Some(claim.clone());
            view.waiting = None;
            true
        }
        EventKind::WaitingClaimed { claim, .. } => {
            if let Err(detail) = holder_ok(view, event) {
                stale(conflicts, event, detail);
                return false;
            }
            if !move_to(view, conflicts, event, State::WaitingEvent) {
                return false;
            }
            view.waiting = Some(claim.clone());
            view.blocked = None;
            true
        }
        EventKind::FinishClaimed {
            request,
            guards,
            accepted,
            refusals,
            ..
        } => {
            if !accepted {
                view.finish_refusals += 1;
                if refusals.iter().any(|r| r.starts_with("duplicate-finish")) {
                    conflicts.push(
                        Conflict::new(
                            "duplicate-finish",
                            ConflictCategory::Duplicate,
                            refusals.join("; "),
                        )
                        .on(event)
                        .held_by(event.actor.label()),
                    );
                }
                return true;
            }
            if view.finish.is_some() {
                conflicts.push(
                    Conflict::new("duplicate-finish", ConflictCategory::Duplicate, format!("{} already finished in epoch {}, so a second finish needs a person to settle it", view.assignment_id, view.epoch))
                        .on(event)
                        .held_by(event.actor.label()),
                );
                return false;
            }
            if view.automation_held() {
                // An older binary can claim backfilled work for the wrong
                // lane and accept its finish, because it never knew the
                // hold. This fold does, so that finish doesn't land here:
                // the work stays where it was until the subject claims it
                // or a person records a decision.
                conflicts.push(
                    Conflict::new("backfill-unverified-finish", ConflictCategory::Illegal, format!("{} was backfilled and neither its subject's verified claim nor a person's decision has cleared it, so the fold won't finish it on this claim", view.assignment_id))
                        .on(event)
                        .held_by(event.actor.label()),
                );
                return false;
            }
            if let Err(detail) = holder_ok(view, event) {
                stale(conflicts, event, detail);
                return false;
            }
            // The hash is unkeyed, so a resealed "accepted" finish is easy
            // to write by hand. The fold rechecks the request facts it can
            // see from here; children and the writable check need the whole
            // store, so those stay the door's guards.
            if (request.deliverables.is_empty()
                && request
                    .non_code_output
                    .as_deref()
                    .is_none_or(|text| text.trim().is_empty()))
                || request.handoff_ref.trim().is_empty()
                || request.validation_refs.is_empty()
                || request.validation_refs.iter().any(|r| r.trim().is_empty())
                || !request.declared_outputs_collected
                || request
                    .deliverables
                    .iter()
                    .any(|d| view.deliverable(d).is_none())
            {
                conflicts.push(
                    Conflict::new("finish-unsubstantiated", ConflictCategory::Illegal, format!("{} carries an accepted finish without the deliverable, handoff, validation, or collected outputs the door requires, so the fold won't finish it", view.assignment_id))
                        .on(event)
                        .held_by(event.actor.label()),
                );
                return false;
            }
            if !move_to(view, conflicts, event, State::Finished) {
                return false;
            }
            view.finish = Some(FinishRecord {
                request: request.clone(),
                guards: guards.clone(),
                actor: event.actor.clone(),
                recorded_at: event.recorded_at,
            });
            view.blocked = None;
            view.waiting = None;
            clear_holder(view);
            true
        }
        other => apply_growing(view, graph, conflicts, event, other),
    }
}

/// Evidence, deliverables, heads, and message links: the records that only
/// grow by id. The main fold reaches these under a generation check, and
/// the merge analysis replays the losing lineage's copies through the same
/// code afterwards, so a shared id can't resolve two different ways.
fn apply_growing_record(
    view: &mut AssignmentView,
    conflicts: &mut Vec<Conflict>,
    event: &Event,
) -> bool {
    match &event.event {
        EventKind::EvidenceAdded { evidence, .. } => {
            match view
                .evidence
                .iter()
                .find(|e| e.evidence_id == evidence.evidence_id)
            {
                Some(existing) if existing == evidence => true,
                Some(_) => {
                    conflicts.push(
                        Conflict::new("duplicate-evidence", ConflictCategory::Duplicate, format!("evidence {} on {} already exists with different content; corrections supersede by pointer instead of rewriting", evidence.evidence_id, view.assignment_id))
                            .on(event).held_by(event.actor.label()),
                    );
                    false
                }
                None => {
                    view.evidence.push(evidence.clone());
                    true
                }
            }
        }
        EventKind::DeliverableAdded { deliverable, .. } => {
            if let Some(existing) = view
                .deliverables
                .iter_mut()
                .find(|d| d.deliverable_id == deliverable.deliverable_id)
            {
                // Heads append to a stable id; redefining what the id means
                // doesn't. A divergent kind or description keeps the
                // standing record and names the other one.
                if (!deliverable.kind.is_empty() && deliverable.kind != existing.kind)
                    || (!deliverable.description.is_empty()
                        && deliverable.description != existing.description)
                {
                    conflicts.push(
                        Conflict::new("duplicate-deliverable", ConflictCategory::Duplicate, format!("deliverable {} on {} already exists as {:?} and this record redefines it as {:?}, so the standing definition stays and only its heads append", deliverable.deliverable_id, view.assignment_id, existing.kind, deliverable.kind))
                            .on(event).held_by(event.actor.label()),
                    );
                }
                for head in &deliverable.heads {
                    if !existing.heads.contains(head) {
                        existing.heads.push(head.clone());
                    }
                }
            } else {
                view.deliverables.push(deliverable.clone());
                view.deliverables
                    .sort_by(|a, b| a.deliverable_id.cmp(&b.deliverable_id));
            }
            true
        }
        EventKind::DeliverableHeadAdded {
            deliverable_id,
            head,
            ..
        } => {
            let Some(deliverable) = view
                .deliverables
                .iter_mut()
                .find(|d| &d.deliverable_id == deliverable_id)
            else {
                conflicts.push(
                    Conflict::new(
                        "missing-deliverable",
                        ConflictCategory::Missing,
                        format!(
                            "{} has no deliverable {deliverable_id} for this head",
                            view.assignment_id
                        ),
                    )
                    .on(event)
                    .held_by(event.actor.label()),
                );
                return false;
            };
            if !deliverable.heads.contains(head) {
                deliverable.heads.push(head.clone());
            }
            true
        }
        EventKind::MessageLinked { message, .. } => {
            if !view.messages.contains(message) {
                view.messages.push(message.clone());
            }
            true
        }
        EventKind::OutputExportStarted { operation, .. } => {
            // The frame's own operation is the export's operation. A
            // sealed hand-written frame naming another id would let one
            // operation's status reading borrow a different request.
            if operation.operation_id != event.op_id {
                conflicts.push(
                    Conflict::new("output-export-operation-mismatch", ConflictCategory::Illegal, format!("{} carries an export frame for {} under operation {}, so the fold won't frame an operation with a request that isn't its own", view.assignment_id, operation.operation_id, event.op_id))
                        .on(event).held_by(event.actor.label()),
                );
                return false;
            }
            match view
                .export_operations
                .iter()
                .find(|recorded| recorded.operation.operation_id == operation.operation_id)
            {
                // Two machines framing one operation the same way is
                // already true. Two different requests under one id
                // aren't, and keeping the first is what stops the second
                // from redefining what a status reading measures. A
                // deadline an old frame still carries isn't part of the
                // request, so it can't be the difference either.
                Some(recorded) if recorded.operation.same_request(operation) => true,
                Some(_) => {
                    conflicts.push(
                        Conflict::new("output-export-operation-mismatch", ConflictCategory::Duplicate, format!("{} already framed export {} with a different request, so the fold keeps the first frame rather than letting a merge redefine the operation", view.assignment_id, operation.operation_id))
                            .on(event).held_by(event.actor.label()),
                    );
                    false
                }
                None => {
                    view.export_operations.push(RecordedExportOperation {
                        operation: (**operation).clone(),
                        recorded_at: event.recorded_at,
                        event_id: event.event_id.clone(),
                        empty_rescue: None,
                    });
                    true
                }
            }
        }
        EventKind::OutputExportRescueProvenEmpty {
            operation_id,
            empty_rescue,
            ..
        } => {
            let Some(recorded) = view
                .export_operations
                .iter_mut()
                .find(|recorded| recorded.operation.operation_id == *operation_id)
            else {
                conflicts.push(
                    Conflict::new("output-export-unknown", ConflictCategory::Missing, format!("{} carries an empty rescue for export {operation_id}, which the journal never framed, so there's no operation for the proof to settle", view.assignment_id))
                        .on(event).held_by(event.actor.label()),
                );
                return false;
            };
            // The same face check the door ran, because a sealed
            // hand-written proof shouldn't settle a rescue the door
            // would have called missing, and one written before the
            // unpushed-ref and stash counts existed proves a clean HEAD
            // rather than an empty checkout. The attempt's deadline
            // isn't in the journal, so the freshness half is the door's
            // alone.
            if recorded.operation.rescue != RescueRequirement::Required
                || empty_rescue
                    .problem(&recorded.operation.commit, event.recorded_at)
                    .is_some()
            {
                conflicts.push(
                    Conflict::new("output-export-rescue-not-empty", ConflictCategory::Illegal, format!("{} carries an empty rescue for export {operation_id} that doesn't prove a required rescue empty, so the fold won't settle the rescue on it", view.assignment_id))
                        .on(event).held_by(event.actor.label()),
                );
                return false;
            }
            match &recorded.empty_rescue {
                Some(existing) if existing == empty_rescue.as_ref() => true,
                Some(_) => {
                    conflicts.push(
                        Conflict::new("output-export-rescue-not-empty", ConflictCategory::Duplicate, format!("{} already settled export {operation_id} with a different empty rescue, so the fold keeps the first proof the channel accepted", view.assignment_id))
                            .on(event).held_by(event.actor.label()),
                    );
                    false
                }
                None => {
                    recorded.empty_rescue = Some((**empty_rescue).clone());
                    true
                }
            }
        }
        EventKind::OutputExported { output, .. } => {
            // The door collects only what the dispatch declared, but a
            // sealed hand-written event can skip the door. Provenance for
            // an output nobody declared, or for another assignment, isn't
            // a record of anything leaving this slot.
            let declared = view
                .facts
                .outputs
                .iter()
                .find(|declared| declared.output_id == output.output_id);
            if output.assignment_id != view.assignment_id
                || declared.is_none_or(|declared| declared.kind != output.kind)
            {
                conflicts.push(
                    Conflict::new("output-not-declared", ConflictCategory::Illegal, format!("{} carries exported provenance for {} ({}) that its dispatch didn't declare that way, so the fold won't count bytes nobody declared", view.assignment_id, output.output_id, output.kind))
                        .on(event).held_by(event.actor.label()),
                );
                return false;
            }
            let present = view.exported_outputs.iter().any(|recorded| {
                recorded.is_present()
                    && recorded.output.output_id == output.output_id
                    && recorded.output.sha256 == output.sha256
                    && recorded.output.destination == output.destination
            });
            if !present {
                view.exported_outputs.push(RecordedOutput {
                    output: (**output).clone(),
                    exported_at: event.recorded_at,
                    event_id: event.event_id.clone(),
                    pruned_at: None,
                });
            }
            true
        }
        EventKind::OutputPruned {
            output_id,
            sha256,
            destination,
            ..
        } => {
            let known = view.exported_outputs.iter().any(|recorded| {
                recorded.output.output_id == *output_id
                    && recorded.output.sha256 == *sha256
                    && recorded.output.destination == *destination
            });
            match view.exported_outputs.iter_mut().find(|recorded| {
                recorded.is_present()
                    && recorded.output.output_id == *output_id
                    && recorded.output.sha256 == *sha256
                    && recorded.output.destination == *destination
            }) {
                Some(recorded) => {
                    recorded.pruned_at = Some(event.recorded_at);
                    true
                }
                // A second prune of the same bytes is already true. A
                // prune of bytes the journal never exported isn't.
                None if known => true,
                None => {
                    conflicts.push(
                        Conflict::new("output-pruned-missing", ConflictCategory::Missing, format!("{} carries a prune for {output_id} at {}, which the journal never exported there, so nothing is freed on it", view.assignment_id, destination.label()))
                            .on(event).held_by(event.actor.label()),
                    );
                    false
                }
            }
        }
        EventKind::OutputCited { citation, .. } => {
            if !view.output_citations.contains(citation) {
                view.output_citations.push(citation.clone());
            }
            true
        }
        _ => false,
    }
}

/// Replay one amendment of a writable set, refusing by name what the door
/// would have refused. The fold can't check that the actor is a declared
/// coordinator, because it doesn't see the config; that limit is the one
/// merge resolutions carry, and the door checks the lane.
///
/// Every refusal leaves the set as it was, so a hand-written or merged
/// amendment that can't stand never leaves a lane under authority nobody
/// granted. A delta that changes nothing, such as two machines adding the
/// same prefix, applies without a record: the journal keeps both events and
/// the view lists one amendment.
fn apply_amendment(
    view: &mut AssignmentView,
    conflicts: &mut Vec<Conflict>,
    event: &Event,
    added: &[String],
    removed: &[String],
    reason: &str,
) -> bool {
    let mut refuse = |name: &str, detail: String| {
        conflicts.push(
            Conflict::new(name, ConflictCategory::Illegal, detail)
                .on(event)
                .held_by(event.actor.label()),
        );
        false
    };
    if reason.trim().is_empty() || (added.is_empty() && removed.is_empty()) {
        return refuse(
            "amendment-unsubstantiated",
            format!("{} carries a writable-set amendment with no reason or no change in it, so the fold won't apply it", view.assignment_id),
        );
    }
    if !view.state.is_live() {
        return refuse(
            "amendment-not-live",
            format!("{} is {} and a finish or a close isn't re-judged by a later amendment, so the set stays as it was; reopen the work first", view.assignment_id, view.state),
        );
    }
    let Some(set) = &view.facts.writable_set else {
        return refuse(
            "amendment-without-set",
            format!(
                "{} declares no writable set, so there's nothing for an amendment to change",
                view.assignment_id
            ),
        );
    };
    let next = set.amended(added, removed);
    let standing = next
        .validate()
        .and_then(|()| match &view.facts.build_output {
            Some(build) => build.validate(Some(&next)),
            None => Ok(()),
        });
    if let Err(problem) = standing {
        return refuse(
            "amendment-invalid",
            format!(
                "the amended set for {} wouldn't stand ({problem}), so the set stays as it was",
                view.assignment_id
            ),
        );
    }
    if next.prefixes == set.prefixes {
        return true;
    }
    view.facts.writable_set = Some(next);
    view.writable_amendments.push(WritableAmendment {
        event_id: event.event_id.clone(),
        op_id: event.op_id.clone(),
        amended_by: event.actor.clone(),
        recorded_at: event.recorded_at,
        added: added.to_vec(),
        removed: removed.to_vec(),
        reason: reason.to_owned(),
    });
    true
}

/// Evidence, deliverables, messages, edges, and the coordinator verbs. These
/// only grow or close a life out, but a superseded generation still can't
/// write them.
fn apply_growing(
    view: &mut AssignmentView,
    graph: &mut BTreeMap<AssignmentId, BTreeSet<AssignmentId>>,
    conflicts: &mut Vec<Conflict>,
    event: &Event,
    kind: &EventKind,
) -> bool {
    if let Err(detail) = generation_ok(view, event) {
        stale(conflicts, event, detail);
        return false;
    }
    if growing_record(event) {
        return apply_growing_record(view, conflicts, event);
    }
    if let EventKind::EvidenceAdded {
        backfill_decision: Some(decision),
        ..
    } = kind
    {
        // The fold can't check that the actor is a declared coordinator,
        // because it doesn't see the config — the same limit merge
        // resolutions carry, and actors are self-asserted either way. What
        // it can check, it does: backfilled work, a decision its own actor
        // made, a reason, evidence, and no decision already standing.
        let problem = if view.facts.backfill.is_none() {
            Some("the assignment wasn't backfilled".to_owned())
        } else if view
            .backfill_verification
            .as_ref()
            .is_some_and(|v| v.person_decision.is_some())
        {
            Some("a person's decision already stands".to_owned())
        } else {
            decision.unsubstantiated(&event.actor)
        };
        if let Some(problem) = problem {
            conflicts.push(
                Conflict::new(
                    "backfill-decision-unsubstantiated",
                    ConflictCategory::Illegal,
                    format!(
                        "{} carries a backfill decision and {problem}, so the fold won't lift anything on it",
                        view.assignment_id
                    ),
                )
                .on(event)
                .held_by(event.actor.label()),
            );
            return false;
        }
        if !apply_growing_record(view, conflicts, event) {
            return false;
        }
        if let Some(verification) = &mut view.backfill_verification {
            verification.person_decision = Some(RecordedBackfillDecision {
                decided_by: decision.decided_by.clone(),
                reason: decision.reason.clone(),
                evidence_refs: decision.evidence_refs.clone(),
                recorded_at: event.recorded_at,
                event_id: event.event_id.clone(),
            });
            verification.refresh();
        }
        return true;
    }
    match kind {
        EventKind::DependencyAdded { blocker, .. } => add_edge(graph, conflicts, event, blocker),
        EventKind::DependencyRemoved { blocker, .. } => {
            if let Some(deps) = graph.get_mut(&view.assignment_id) {
                deps.remove(blocker);
            }
            true
        }
        EventKind::WritableSetChecked {
            paths,
            violations,
            byte_total,
            passed,
            build_output,
            source_violations,
            build_violations,
            judged_set,
            ..
        } => {
            view.writable_check = Some(WritableCheck {
                paths: paths.clone(),
                violations: violations.clone(),
                byte_total: *byte_total,
                passed: *passed,
                recorded_at: event.recorded_at,
                claim_generation: event.claim_generation,
                build_output: build_output.clone(),
                source_violations: source_violations.clone(),
                build_violations: build_violations.clone(),
                judged_set: judged_set.clone(),
            });
            true
        }
        EventKind::WritableSetAmended {
            added,
            removed,
            reason,
            ..
        } => apply_amendment(view, conflicts, event, added, removed, reason),
        EventKind::OutputLaneBoundRaised {
            owner,
            previous_bound_bytes,
            bound_bytes,
            reason,
            ..
        } => {
            // The fold can't check that the actor is a declared
            // coordinator, because it doesn't see the config; that limit
            // is the one amendments and merge resolutions carry, and the
            // door checks the lane. What it can check is the shape, so a
            // sealed hand-written event that lowers a bound or gives no
            // reason frees no room here.
            if reason.trim().is_empty()
                || *previous_bound_bytes == 0
                || bound_bytes <= previous_bound_bytes
            {
                conflicts.push(
                    Conflict::new("output-lane-bound-raise-invalid", ConflictCategory::Illegal, format!("{} carries a lane bound raise for {owner} from {previous_bound_bytes} to {bound_bytes} bytes without a reason or without going up, so the fold won't free room on it", view.assignment_id))
                        .on(event)
                        .held_by(event.actor.label()),
                );
                return false;
            }
            view.output_lane_bound_raises.push(OutputLaneBoundRaise {
                event_id: event.event_id.clone(),
                op_id: event.op_id.clone(),
                raised_by: event.actor.clone(),
                recorded_at: event.recorded_at,
                owner: owner.clone(),
                previous_bound_bytes: *previous_bound_bytes,
                bound_bytes: *bound_bytes,
                reason: reason.clone(),
            });
            true
        }
        EventKind::Recycled {
            removed,
            build_output_removed,
            build_output_kept,
            ..
        } => {
            for id in removed {
                if !view.recycled_allocations.contains(id) {
                    view.recycled_allocations.push(id.clone());
                }
            }
            // A directory's latest explicit decision wins. Keeping a
            // tree again updates its recorded cost, and evicting one a
            // coordinator kept earlier takes it off the kept list, so
            // counters never charge for bytes that are gone.
            for kept in build_output_kept {
                view.build_output_kept.retain(|d| d.path != kept.path);
                view.build_output_removed.retain(|d| d.path != kept.path);
                view.build_output_kept.push(kept.clone());
            }
            for evicted in build_output_removed {
                view.build_output_kept.retain(|d| d.path != evicted.path);
                view.build_output_removed.retain(|d| d.path != evicted.path);
                view.build_output_removed.push(evicted.clone());
            }
            true
        }
        EventKind::Reopened {
            prepared_build_directories,
            ..
        } => {
            if !view.state.is_terminal() || !move_to(view, conflicts, event, State::Queued) {
                if view.state.is_live() {
                    illegal(conflicts, event, view.state, State::Queued);
                }
                return false;
            }
            view.epoch = event.epoch;
            view.finish = None;
            view.blocked = None;
            view.waiting = None;
            view.writable_check = None;
            // A new epoch rechecks its build trees from scratch, and
            // reopening re-prepares a missing or empty one, so last
            // epoch's eviction or kept cost doesn't describe this life.
            view.build_output_removed = Vec::new();
            view.build_output_kept = Vec::new();
            // What this epoch prepared is what its recycling may remove.
            // A tree the last epoch owned and recycling evicted only comes
            // back owned when reopening actually prepared it again.
            view.prepared_build_directories = prepared_build_directories.clone();
            view.closed_at = None;
            clear_holder(view);
            true
        }
        EventKind::Closed { .. } => {
            if !move_to(view, conflicts, event, State::Closed) {
                return false;
            }
            view.closed_at = Some(event.recorded_at);
            clear_holder(view);
            true
        }
        EventKind::Released { .. } => {
            let moved = move_to(view, conflicts, event, State::Released);
            if moved {
                clear_holder(view);
            }
            moved
        }
        EventKind::Abandoned { .. } => {
            let moved = move_to(view, conflicts, event, State::Abandoned);
            if moved {
                clear_holder(view);
            }
            moved
        }
        _ => false,
    }
}
