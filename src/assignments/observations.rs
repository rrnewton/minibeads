//! Capacity, attention, and handoff observations, plus the D50 counters
//! they make answerable.
//!
//! The assignment journal can't say whether ready work sat beside idle
//! workers elsewhere, or what coordinating a partition cost a person. Those
//! are sampled facts about a team, so they live in their own append-only
//! collection under `assignments/observations/`, one record per operation,
//! rather than pretending to be events that move an assignment. A capacity
//! sample is the one kind the store helps write: under the store lock it
//! snapshots this partition's ready work itself, while the caller supplies
//! the idle side, which may name another partition as observed and never as
//! owned. Attention interventions, partition handoffs, and coverage
//! attestations are caller-supplied whole, each with its source.
//!
//! Coverage is what keeps the counters honest. An intervention log with no
//! entries doesn't prove nobody intervened, so a coordinator or reconciler
//! records the period its entries cover, and a threshold reads as uncrossed
//! only when that coverage spans the window. Sparse evidence can still
//! prove a crossing, because the samples that exist are receipts. Without
//! either, the answer is insufficient data, never a healthy zero.

use super::store::{json_files, write_json, Loaded};
use super::*;
use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

/// The trailing window the two-week D50 thresholds run over.
const WINDOW_DAYS: i64 = 14;
const DAY_SECONDS: i64 = 24 * 60 * 60;
/// How much of a window coverage attestations have to span before an
/// absence counts as measured. The missing percent is the gap between
/// recording coverage and asking for counters, not room for a lost week.
const COVERAGE_PERCENT: i64 = 99;

macro_rules! counted {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(
            Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub u64);
        impl $name {
            pub fn get(self) -> u64 {
                self.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

counted!(
    IdleLaneCount,
    "Worker lanes sitting idle in the observed partition at the instant of a sample."
);
counted!(
    LaneCount,
    "Worker lanes the observed partition had in total, when the observer knew."
);
counted!(Minutes, "Whole minutes, as the observer recorded them. Attention and crossing costs don't need a finer clock than the person spending them.");

/// What the config declares the observer's lane to be, derived by the store
/// rather than claimed by the caller. Observing isn't gated the way claim
/// doors are, because a reconciler isn't a lane kind this store configures
/// and an observation moves no work; the provenance travels instead, and
/// counters name the sources behind every number. Actors are self-asserted
/// everywhere in this prototype, so this records somebody rather than
/// authenticating them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObserverKind {
    DeclaredCoordinator,
    DeclaredStanding,
    OtherLane,
}

impl ObserverKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::DeclaredCoordinator => "declared-coordinator",
            Self::DeclaredStanding => "declared-standing",
            Self::OtherLane => "other-lane",
        }
    }
}

/// One ready assignment as a capacity sample found it. The store derives
/// these under its lock at the sample instant, so the ready side of a
/// sample can't be backfilled from memory or invented for work that wasn't
/// ready.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadyWorkSample {
    pub assignment_id: AssignmentId,
    /// When the last precondition this store records became true: the
    /// current epoch starting, a blocker closing, a dependency being
    /// removed, or a claim being released, whichever came latest.
    pub ready_since: Timestamp,
    /// The sample instant minus `ready_since`. Recorded clocks can skew,
    /// so this may be negative, and the counters treat it as the short
    /// wait it plainly is rather than clamping it into a tidier story.
    pub ready_seconds: i64,
    /// The observer said a person is holding this one. Dispatch facts
    /// carry no durable hold, so the hold is a fact of the sample, and
    /// counters exclude held work from the partition's bill.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub human_hold: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Ready work here, beside the idle lanes somebody observed in one
/// partition at the same instant. The sample instant is the record's
/// `recorded_at`, on purpose: there's one clock on the record, supplied by
/// the caller like every clock here, and no second field where a sample
/// could quietly claim a different instant than the one it was taken at.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CapacitySample {
    /// The partition whose ready work the store snapshotted, always the
    /// one this store owns.
    pub store_partition: PartitionId,
    /// The partition the idle lanes were seen in. Another partition here
    /// is observed, not owned, and naming it dispatches nothing.
    pub idle_partition: PartitionId,
    pub idle_lanes: IdleLaneCount,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_lanes: Option<LaneCount>,
    pub source: ObservationSource,
    #[serde(default)]
    pub ready: Vec<ReadyWorkSample>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One time a coordinator had to step in, and what it cost. The reason is
/// required, because a minutes total with no causes can't argue for any
/// particular graduation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AttentionIntervention {
    pub occurred_at: Timestamp,
    /// The partition the work sits in, which may be another one the
    /// coordinator also tends. Attention counts wherever it was spent.
    pub partition: PartitionId,
    pub minutes: Minutes,
    pub reason: String,
    pub source: ObservationSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<AssignmentId>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Work crossing the partition, with what the crossing cost. Either side
/// may be another partition; the counters charge this store only for
/// crossings that touch it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartitionHandoff {
    pub occurred_at: Timestamp,
    pub from_partition: PartitionId,
    pub to_partition: PartitionId,
    /// The work that moved. It needn't exist in this store, since an
    /// incoming handoff is often recorded before the dispatch lands.
    pub assignment_id: AssignmentId,
    pub crossing_minutes: Minutes,
    pub source: ObservationSource,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A counter whose completeness a coverage attestation can vouch for.
/// Capacity isn't one, because its samples are their own coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CoverageCounter {
    CoordinatorAttention,
    PartitionHandoffs,
}

impl CoverageCounter {
    pub fn label(self) -> &'static str {
        match self {
            Self::CoordinatorAttention => "coordinator-attention",
            Self::PartitionHandoffs => "partition-handoffs",
        }
    }
}

impl FromStr for CoverageCounter {
    type Err = AssignmentError;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "coordinator-attention" => Ok(Self::CoordinatorAttention),
            "partition-handoffs" => Ok(Self::PartitionHandoffs),
            _ => Err(invalid(format!(
                "unknown coverage counter {value:?}; expected coordinator-attention or partition-handoffs, the two counters an absence of entries can't speak for"
            ))),
        }
    }
}

/// An observer attesting that its entries for one counter cover a period,
/// including when there weren't any. This is the record that lets counters
/// distinguish a quiet fortnight nobody wrote down from one a reconciler
/// actually watched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObservationCoverage {
    pub counter: CoverageCounter,
    pub covers_from: Timestamp,
    pub covers_until: Timestamp,
    pub source: ObservationSource,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "kebab-case")]
pub enum Observation {
    Capacity(CapacitySample),
    Attention(AttentionIntervention),
    Handoff(PartitionHandoff),
    Coverage(ObservationCoverage),
}

impl Observation {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Capacity(_) => "capacity",
            Self::Attention(_) => "attention",
            Self::Handoff(_) => "handoff",
            Self::Coverage(_) => "coverage",
        }
    }
    pub fn source(&self) -> &ObservationSource {
        match self {
            Self::Capacity(sample) => &sample.source,
            Self::Attention(entry) => &entry.source,
            Self::Handoff(entry) => &entry.source,
            Self::Coverage(entry) => &entry.source,
        }
    }
}

/// The stored envelope, shaped like an event so the same reading habits
/// apply: the operation names the file, the fingerprint excludes the clock
/// so a retry matches, and the hash covers unknown fields at every depth.
/// There's no sequence, because observations don't order each other and
/// the lock has nothing to serialize beyond the append itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObservationRecord {
    pub schema: String,
    pub observation_id: ObservationId,
    pub op_id: OpId,
    pub op_fingerprint: String,
    pub actor: Actor,
    pub observer: ObserverKind,
    pub recorded_at: Timestamp,
    /// An earlier observation of the same kind this one corrects. The
    /// collection only grows, so the mistake stays readable and counters
    /// read the correction instead — a sample taken from a stale list is
    /// exactly the case that earned this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<ObservationId>,
    pub observation: Observation,
    pub hash: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ObservationRecord {
    fn seal(&mut self) -> Result<()> {
        self.hash = String::new();
        self.hash = canonical_hash(&serde_json::to_value(&*self)?);
        Ok(())
    }
    fn hash_holds(&self) -> bool {
        serde_json::to_value(self).is_ok_and(|value| canonical_hash(&value) == self.hash)
    }
}

fn observation_id(op: &OpId) -> ObservationId {
    ObservationId::parse(&format!(
        "obs-{}",
        sha256_hex(format!("{OBSERVATION_SCHEMA}\0{}", op.as_str()).as_bytes())
    ))
    .expect("a derived observation id is portable")
}

/// The idle side of a capacity sample, as the caller observed it. There's
/// no ready side here on purpose: the store derives that under its lock at
/// the sample instant, so a caller can't backfill readiness from memory.
#[derive(Clone, Debug)]
pub struct CapacityRequest {
    pub idle_partition: PartitionId,
    pub idle_lanes: IdleLaneCount,
    pub total_lanes: Option<LaneCount>,
    pub source: ObservationSource,
    /// Ready assignments a person is holding. The store checks each one is
    /// ready at the sample instant, and counters exclude held work.
    pub human_holds: Vec<AssignmentId>,
    pub note: String,
    pub supersedes: Option<ObservationId>,
}

#[derive(Clone, Debug)]
pub struct AttentionRequest {
    pub occurred_at: Timestamp,
    /// `None` means this store's partition. Another partition is where the
    /// coordinator also spent the time; attention counts wherever it went.
    pub partition: Option<PartitionId>,
    pub minutes: Minutes,
    pub reason: String,
    pub source: ObservationSource,
    pub assignment_id: Option<AssignmentId>,
    pub supersedes: Option<ObservationId>,
}

#[derive(Clone, Debug)]
pub struct HandoffRequest {
    pub occurred_at: Timestamp,
    pub from_partition: PartitionId,
    pub to_partition: PartitionId,
    pub assignment_id: AssignmentId,
    pub crossing_minutes: Minutes,
    pub source: ObservationSource,
    pub note: String,
    pub supersedes: Option<ObservationId>,
}

#[derive(Clone, Debug)]
pub struct CoverageRequest {
    pub counter: CoverageCounter,
    pub covers_from: Timestamp,
    pub covers_until: Timestamp,
    pub source: ObservationSource,
    pub note: String,
    pub supersedes: Option<ObservationId>,
}

/// The period one counter ran over, named in the counter itself so a
/// number can't travel without its window.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CounterWindow {
    pub from: Timestamp,
    pub until: Timestamp,
    pub days: i64,
    pub description: String,
}

impl CounterWindow {
    fn trailing(at: Timestamp) -> Self {
        Self {
            from: at.add_seconds(-WINDOW_DAYS * DAY_SECONDS),
            until: at,
            days: WINDOW_DAYS,
            description:
                "trailing 14 days, in fourteen 24-hour buckets ending at the counter clock".into(),
        }
    }
    fn contains(&self, at: Timestamp) -> bool {
        at >= self.from && at <= self.until
    }
    /// Which 24-hour bucket a time falls in, 0 first. The closing
    /// instant belongs to the last bucket rather than a fifteenth day.
    fn day(&self, at: Timestamp) -> Option<usize> {
        self.contains(at).then(|| {
            ((at.unix_seconds() - self.from.unix_seconds()) / DAY_SECONDS).clamp(0, WINDOW_DAYS - 1)
                as usize
        })
    }
}

/// What a threshold comparison can honestly say. There's no healthy zero
/// here: absent evidence is insufficient data until coverage, sampling,
/// or the journal itself spans the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThresholdStatus {
    Crossed,
    NotCrossed,
    InsufficientData,
}

impl ThresholdStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Crossed => "crossed",
            Self::NotCrossed => "not-crossed",
            Self::InsufficientData => "insufficient-data",
        }
    }
}

/// One line of the plan's threshold table, compared. The threshold is the
/// plan's wording, the detail carries the denominator behind the verdict,
/// and the graduation says which larger shape a crossing argues for,
/// because crossing starts a decision rather than winning it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ThresholdReport {
    pub counter: String,
    pub threshold: String,
    pub status: ThresholdStatus,
    pub detail: String,
    pub graduation: String,
}

fn report(
    counter: &str,
    threshold: &str,
    status: ThresholdStatus,
    detail: String,
    graduation: &str,
) -> ThresholdReport {
    ThresholdReport {
        counter: counter.into(),
        threshold: threshold.into(),
        status,
        detail,
        graduation: graduation.into(),
    }
}

/// Ready work beside idle capacity, from capacity samples. Only samples
/// whose idle lanes sat in another partition can qualify, since the
/// threshold is about capacity the partition couldn't reach; own-partition
/// samples still count in the denominator a reader sees.
#[derive(Clone, Debug, Serialize)]
pub struct CapacityCounter {
    pub window: CounterWindow,
    pub samples: usize,
    pub elsewhere_samples: usize,
    /// Day buckets holding at least one elsewhere sample, out of 14.
    pub sampled_days: usize,
    pub qualifying_days_by_week: Vec<usize>,
    /// Ready assignments a person was holding, summed over samples and
    /// excluded from every qualifying judgement.
    pub human_holds_excluded: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub longest_unheld_ready_seconds: Option<i64>,
    pub sources: Vec<String>,
    pub threshold: ThresholdReport,
}

/// Coordinator attention, from intervention entries and the coverage that
/// vouches for their completeness.
#[derive(Clone, Debug, Serialize)]
pub struct AttentionCounter {
    pub window: CounterWindow,
    pub interventions: usize,
    pub total_minutes: u64,
    /// The denominator under both averages.
    pub days: i64,
    pub covered_seconds: i64,
    pub window_seconds: i64,
    pub sources: Vec<String>,
    pub threshold: ThresholdReport,
}

/// Ready to claim, from the journal alone. The threshold also asks whether
/// the partition explains a slow p90, and nothing records that
/// attribution yet, so a slow p90 reads as insufficient data with the
/// missing fact named instead of a crossing the evidence didn't earn.
#[derive(Clone, Debug, Serialize)]
pub struct ReadyToClaimCounter {
    pub window: CounterWindow,
    /// Claimed dispatches with a duration, which is the denominator the
    /// threshold's 50 counts.
    pub claimed_dispatches: usize,
    pub dispatches: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub p90_seconds: Option<i64>,
    pub partition_attribution: String,
    pub threshold: ThresholdReport,
}

/// Handoffs across the partition, from handoff entries over the dispatches
/// the journal recorded in the same window.
#[derive(Clone, Debug, Serialize)]
pub struct HandoffCounter {
    pub window: CounterWindow,
    pub crossings: usize,
    pub crossing_assignments: usize,
    /// Assignments created in the window, the crossing share's denominator.
    pub dispatches: usize,
    /// Seconds rather than fractional minutes, so an even count's median
    /// stays exact without a float.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_crossing_seconds: Option<u64>,
    pub covered_seconds: i64,
    pub window_seconds: i64,
    pub sources: Vec<String>,
    pub threshold: ThresholdReport,
}

/// Duplicate and stale claims, from refusals the door recorded in the
/// journal. A duplicate active execution would be a defect on its own, and
/// this store can't see execution, so the counter says so rather than
/// reporting a reassuring zero for it.
#[derive(Clone, Debug, Serialize)]
pub struct DuplicateClaimCounter {
    pub window: CounterWindow,
    pub rejected_tentative_claims: usize,
    pub rejected_by_week: Vec<usize>,
    pub successful_claims: usize,
    /// Successful claims plus rejections, which is what the percentage
    /// runs over.
    pub claim_attempts: usize,
    pub duplicate_active_execution: String,
    pub threshold: ThresholdReport,
}

/// The five D50 counters, each with its window, denominator, and threshold
/// verdict. `unreadable_observations` rides along because a torn or newer
/// observation file is exactly the evidence a not-crossed verdict would
/// have needed.
#[derive(Clone, Debug, Serialize)]
pub struct D50Counters {
    pub capacity: CapacityCounter,
    pub ready_to_claim: ReadyToClaimCounter,
    pub handoffs: HandoffCounter,
    pub duplicate_claims: DuplicateClaimCounter,
    pub attention: AttentionCounter,
    /// Readable observations counters read, corrections applied.
    pub observations: usize,
    pub superseded_observations: usize,
    pub unreadable_observations: Vec<String>,
}

impl D50Counters {
    pub fn thresholds(&self) -> Vec<&ThresholdReport> {
        vec![
            &self.capacity.threshold,
            &self.ready_to_claim.threshold,
            &self.handoffs.threshold,
            &self.duplicate_claims.threshold,
            &self.attention.threshold,
        ]
    }
}

fn observer_kind(config: &Config, actor: &Actor) -> ObserverKind {
    if AssignmentStore::is_coordinator(config, actor) {
        return ObserverKind::DeclaredCoordinator;
    }
    if config.lane_exemptions.iter().any(|e| {
        e.kind == ExemptionKind::Standing && e.registry == actor.registry && e.lane == actor.lane
    }) {
        return ObserverKind::DeclaredStanding;
    }
    ObserverKind::OtherLane
}

fn observation_fingerprint(m: &Mutation, kind: &str, payload: Value) -> String {
    let mut value = json!({
        "action": format!("observe-{kind}"),
        "actor": [m.actor.registry.as_str(), m.actor.lane.as_str(), m.actor.agent_generation_digest.as_str()],
        "payload": payload,
    });
    if !m.actor.extra.is_empty() {
        value["actor_extra"] = Value::Object(m.actor.extra.clone());
    }
    fingerprint(&value)
}

fn check_minutes(minutes: Minutes, what: &str) -> Result<()> {
    if minutes.get() > 366 * 24 * 60 {
        return Err(invalid(format!(
            "{what} of {} minutes is longer than a year, so it reads as a unit mistake rather than an observation",
            minutes.get()
        )));
    }
    Ok(())
}

fn check_not_future(occurred: Timestamp, recorded: Timestamp, what: &str) -> Result<()> {
    if occurred > recorded {
        return Err(invalid(format!(
            "{what} at {occurred} is after the recording clock {recorded}, and an observation can't report what hasn't happened yet"
        )));
    }
    Ok(())
}

impl AssignmentStore {
    pub(super) fn observation_path(&self, op: &OpId) -> PathBuf {
        self.root()
            .join("observations")
            .join(format!("{}.json", observation_id(op)))
    }

    /// Every readable observation, plus a named conflict for every file
    /// that isn't one. An observation carries no authority over work, so a
    /// torn, altered, or newer-schema file doesn't wedge claims the way
    /// an unreadable event does; it does keep counters from calling an
    /// observation-based threshold uncrossed.
    pub(super) fn load_observations(&self) -> (Vec<ObservationRecord>, Vec<Conflict>) {
        let mut records = Vec::new();
        let mut conflicts = Vec::new();
        for path in json_files(&self.root().join("observations")) {
            let location = path
                .strip_prefix(self.root())
                .map(|p| format!("assignments/{}", p.display()))
                .unwrap_or_else(|_| path.display().to_string());
            let unreadable = |detail: String| {
                Conflict::new("unreadable-observation", ConflictCategory::Altered, detail)
            };
            let parsed: std::result::Result<Value, String> = fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()));
            let value = match parsed {
                Ok(value) => value,
                Err(error) => {
                    conflicts.push(unreadable(format!(
                        "{location} isn't readable JSON ({error}), so a crash mid-write or a hand edit left it behind; claims aren't wedged, but no observation-based threshold reads as uncrossed while it stands"
                    )));
                    continue;
                }
            };
            let schema = value.get("schema").and_then(Value::as_str).unwrap_or("");
            if schema != OBSERVATION_SCHEMA {
                conflicts.push(Conflict::new(
                    "unreadable-observation",
                    ConflictCategory::Schema,
                    format!("{location} uses schema {schema:?}, which this mb doesn't understand ({OBSERVATION_SCHEMA}); the file is kept for a binary that does, and claims aren't wedged by evidence this one can't read"),
                ));
                continue;
            }
            if let Some(key) = forbidden_key(&value) {
                conflicts.push(Conflict::new(
                    "unreadable-observation",
                    ConflictCategory::Forbidden,
                    format!("{location} carries forbidden key {key:?}, so counters won't read it"),
                ));
                continue;
            }
            if let Some(key) = value.get("observation").and_then(unknown_tag_field) {
                conflicts.push(Conflict::new(
                    "unreadable-observation",
                    ConflictCategory::Schema,
                    format!("{location} carries unknown field {key:?} beside `kind` and `payload`, the one level that can't carry it through a rewrite, so counters won't pretend they kept everything"),
                ));
                continue;
            }
            let record = match serde_json::from_value::<ObservationRecord>(value) {
                Ok(record) => record,
                Err(error) => {
                    conflicts.push(unreadable(format!(
                        "{location} doesn't fit {OBSERVATION_SCHEMA} ({error})"
                    )));
                    continue;
                }
            };
            if record.observation_id != observation_id(&record.op_id)
                || self.observation_path(&record.op_id) != path
            {
                conflicts.push(unreadable(format!(
                    "{location} carries operation {}, which belongs in {}, so a hand copy can't count one observation twice",
                    record.op_id,
                    self.observation_path(&record.op_id).display()
                )));
                continue;
            }
            if !record.hash_holds() {
                let mut conflict = unreadable(format!(
                    "{location} has been altered since it was sealed, unknown fields at every depth included, so counters exclude it rather than weigh edited evidence"
                ));
                conflict.op_id = Some(record.op_id.clone());
                conflicts.push(conflict);
                continue;
            }
            records.push(record);
        }
        records.sort_by(|a, b| {
            a.recorded_at
                .cmp(&b.recorded_at)
                .then(a.observation_id.cmp(&b.observation_id))
        });
        (records, conflicts)
    }

    /// The observation this operation already admitted, if any. Operation
    /// ids are one namespace across the journal, the outbox, and this
    /// collection, so an id spent in any of them refuses here instead of
    /// quietly meaning two things.
    fn prior_observation(
        &self,
        loaded: &Loaded,
        m: &Mutation,
        fingerprint: &str,
    ) -> Result<Option<ObservationRecord>> {
        if m.expected_claim_generation.is_some() {
            return Err(invalid(
                "an observation holds no claim, so --claim-generation has nothing to fence; drop it and let the actor identity carry the provenance",
            ));
        }
        if let Some(record) = loaded.observations.iter().find(|r| r.op_id == m.op_id) {
            if record.op_fingerprint == fingerprint {
                return Ok(Some(record.clone()));
            }
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        if loaded.folded.events.iter().any(|e| e.op_id == m.op_id)
            || self.outbox_path(&m.op_id).exists()
            || self.observation_path(&m.op_id).exists()
        {
            // The path case is an unreadable file under this operation:
            // its evidence may be real, so the id stays spent.
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        Ok(None)
    }

    fn append_observation(
        &self,
        loaded: &Loaded,
        m: &Mutation,
        fingerprint: String,
        supersedes: Option<ObservationId>,
        observation: Observation,
    ) -> Result<ObservationRecord> {
        if let Some(earlier) = &supersedes {
            let Some(record) = loaded
                .observations
                .iter()
                .find(|r| &r.observation_id == earlier)
            else {
                return Err(invalid(format!(
                    "no readable observation {earlier} to supersede; a correction names the record it replaces, and an unreadable one stays for a person"
                )));
            };
            if record.observation.name() != observation.name() {
                return Err(invalid(format!(
                    "a {} observation can't supersede a {} one, because the counters would lose evidence of a different kind",
                    observation.name(),
                    record.observation.name()
                )));
            }
        }
        check_portable_ref("observation source", observation.source().as_str())?;
        let mut record = ObservationRecord {
            schema: OBSERVATION_SCHEMA.into(),
            observation_id: observation_id(&m.op_id),
            op_id: m.op_id.clone(),
            op_fingerprint: fingerprint,
            actor: m.actor.clone(),
            observer: observer_kind(&loaded.config, &m.actor),
            recorded_at: m.at,
            supersedes,
            observation,
            hash: String::new(),
            extra: Map::new(),
        };
        refuse_forbidden_keys(&serde_json::to_value(&record)?)?;
        record.seal()?;
        let path = self.observation_path(&m.op_id);
        if path.exists() {
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        write_json(&path, &record)?;
        Ok(record)
    }

    /// Sample ready work here beside the idle lanes the caller observed in
    /// one partition. The store derives the ready side under its lock, so
    /// the sample instant is the recording clock and a retry under the
    /// same operation gets the original sample back even after the work
    /// has moved.
    pub fn observe_capacity(
        &self,
        m: &Mutation,
        request: CapacityRequest,
    ) -> Result<ObservationRecord> {
        if let Some(total) = request.total_lanes {
            if request.idle_lanes.get() > total.get() {
                return Err(invalid(format!(
                    "{} idle lanes out of {} total in {} can't both be true, so the sample is refused rather than averaged later",
                    request.idle_lanes, total, request.idle_partition
                )));
            }
        }
        if request.idle_lanes.get() > 100_000
            || request.total_lanes.is_some_and(|t| t.get() > 100_000)
        {
            return Err(invalid(
                "a lane count over 100000 reads as a unit mistake rather than a roster",
            ));
        }
        let mut holds = request.human_holds.clone();
        holds.sort();
        if holds.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(invalid(
                "one assignment is named as a human hold twice, and the sample records each hold once",
            ));
        }
        let fingerprint = observation_fingerprint(
            m,
            "capacity",
            json!({
                "idle_partition": request.idle_partition.as_str(),
                "idle_lanes": request.idle_lanes.get(),
                "total_lanes": request.total_lanes.map(LaneCount::get),
                "source": request.source.as_str(),
                "human_holds": holds.iter().map(AssignmentId::as_str).collect::<Vec<_>>(),
                "note": request.note,
                "supersedes": request.supersedes.as_ref().map(ObservationId::as_str),
            }),
        );
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        if let Some(record) = self.prior_observation(&loaded, m, &fingerprint)? {
            return Ok(record);
        }
        let ready: Vec<ReadyWorkSample> = loaded
            .folded
            .assignments
            .values()
            .filter(|view| loaded.folded.is_ready(view))
            .map(|view| {
                let ready_since = ready_since(&loaded, view);
                ReadyWorkSample {
                    assignment_id: view.assignment_id.clone(),
                    ready_since,
                    ready_seconds: ready_since.seconds_until(m.at),
                    human_hold: holds.contains(&view.assignment_id),
                    extra: Map::new(),
                }
            })
            .collect();
        if let Some(hold) = holds
            .iter()
            .find(|hold| !ready.iter().any(|r| &r.assignment_id == *hold))
        {
            return Err(invalid(format!(
                "{hold} isn't ready in this store at the sample instant, so it can't be a human hold in this sample; holds name ready work a person is keeping from dispatch"
            )));
        }
        self.append_observation(
            &loaded,
            m,
            fingerprint,
            request.supersedes,
            Observation::Capacity(CapacitySample {
                store_partition: loaded.config.partition.clone(),
                idle_partition: request.idle_partition,
                idle_lanes: request.idle_lanes,
                total_lanes: request.total_lanes,
                source: request.source,
                ready,
                note: request.note,
                extra: Map::new(),
            }),
        )
    }

    pub fn observe_attention(
        &self,
        m: &Mutation,
        request: AttentionRequest,
    ) -> Result<ObservationRecord> {
        if request.reason.trim().is_empty() {
            return Err(invalid(
                "an attention intervention needs a reason, because a minutes total with no causes can't argue for any particular graduation",
            ));
        }
        if request.minutes.get() == 0 {
            return Err(invalid(
                "an intervention records at least one whole minute, rounded up; zero would read as free attention rather than unmeasured time",
            ));
        }
        check_minutes(request.minutes, "an intervention")?;
        check_not_future(request.occurred_at, m.at, "an intervention")?;
        let fingerprint = observation_fingerprint(
            m,
            "attention",
            json!({
                "occurred_at": request.occurred_at.to_string(),
                "partition": request.partition.as_ref().map(PartitionId::as_str),
                "minutes": request.minutes.get(),
                "reason": request.reason,
                "source": request.source.as_str(),
                "assignment_id": request.assignment_id.as_ref().map(AssignmentId::as_str),
                "supersedes": request.supersedes.as_ref().map(ObservationId::as_str),
            }),
        );
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        if let Some(record) = self.prior_observation(&loaded, m, &fingerprint)? {
            return Ok(record);
        }
        self.append_observation(
            &loaded,
            m,
            fingerprint,
            request.supersedes,
            Observation::Attention(AttentionIntervention {
                occurred_at: request.occurred_at,
                partition: request
                    .partition
                    .unwrap_or_else(|| loaded.config.partition.clone()),
                minutes: request.minutes,
                reason: request.reason,
                source: request.source,
                assignment_id: request.assignment_id,
                extra: Map::new(),
            }),
        )
    }

    pub fn observe_handoff(
        &self,
        m: &Mutation,
        request: HandoffRequest,
    ) -> Result<ObservationRecord> {
        if request.from_partition == request.to_partition {
            return Err(invalid(format!(
                "a handoff from {} to itself doesn't cross the partition, so it isn't the crossing the counter charges for",
                request.from_partition
            )));
        }
        check_minutes(request.crossing_minutes, "a crossing")?;
        check_not_future(request.occurred_at, m.at, "a handoff")?;
        let fingerprint = observation_fingerprint(
            m,
            "handoff",
            json!({
                "occurred_at": request.occurred_at.to_string(),
                "from_partition": request.from_partition.as_str(),
                "to_partition": request.to_partition.as_str(),
                "assignment_id": request.assignment_id.as_str(),
                "crossing_minutes": request.crossing_minutes.get(),
                "source": request.source.as_str(),
                "note": request.note,
                "supersedes": request.supersedes.as_ref().map(ObservationId::as_str),
            }),
        );
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        if let Some(record) = self.prior_observation(&loaded, m, &fingerprint)? {
            return Ok(record);
        }
        self.append_observation(
            &loaded,
            m,
            fingerprint,
            request.supersedes,
            Observation::Handoff(PartitionHandoff {
                occurred_at: request.occurred_at,
                from_partition: request.from_partition,
                to_partition: request.to_partition,
                assignment_id: request.assignment_id,
                crossing_minutes: request.crossing_minutes,
                source: request.source,
                note: request.note,
                extra: Map::new(),
            }),
        )
    }

    pub fn observe_coverage(
        &self,
        m: &Mutation,
        request: CoverageRequest,
    ) -> Result<ObservationRecord> {
        if request.covers_from >= request.covers_until {
            return Err(invalid(format!(
                "coverage from {} to {} spans no period, so it can't vouch for an absence",
                request.covers_from, request.covers_until
            )));
        }
        check_not_future(request.covers_until, m.at, "coverage")?;
        let fingerprint = observation_fingerprint(
            m,
            "coverage",
            json!({
                "counter": request.counter.label(),
                "covers_from": request.covers_from.to_string(),
                "covers_until": request.covers_until.to_string(),
                "source": request.source.as_str(),
                "note": request.note,
                "supersedes": request.supersedes.as_ref().map(ObservationId::as_str),
            }),
        );
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        if let Some(record) = self.prior_observation(&loaded, m, &fingerprint)? {
            return Ok(record);
        }
        // Entries take any lane, because provenance travels with them.
        // Coverage is different: it asks readers to trust an absence, so
        // it needs a lane the config declares, and a reconciler gets
        // declared standing rather than vouched for by its own say-so.
        if observer_kind(&loaded.config, &m.actor) == ObserverKind::OtherLane {
            return Err(conflict(
                "not-a-declared-observer",
                format!(
                    "{} isn't a declared coordinator or standing lane, and coverage asks readers to trust an absence; re-init with --standing-lane REGISTRY/LANE for a reconciler, because actors are self-asserted and this checks somebody rather than authenticating them",
                    m.actor.label()
                ),
            ));
        }
        self.append_observation(
            &loaded,
            m,
            fingerprint,
            request.supersedes,
            Observation::Coverage(ObservationCoverage {
                counter: request.counter,
                covers_from: request.covers_from,
                covers_until: request.covers_until,
                source: request.source,
                note: request.note,
                extra: Map::new(),
            }),
        )
    }

    pub fn observations(&self) -> Result<Vec<ObservationRecord>> {
        let _lock = self.lock()?;
        Ok(self.load()?.observations)
    }
}

/// When ready work became ready, from the recorded clocks of the events
/// that made it so. Skew rides along, which is why the sample keeps the
/// signed duration instead of tidying it.
fn ready_since(loaded: &Loaded, view: &AssignmentView) -> Timestamp {
    let mut since = view.created_at;
    for event in loaded
        .folded
        .events
        .iter()
        .filter(|e| e.assignment_id == view.assignment_id)
    {
        if matches!(
            event.event,
            EventKind::Created { .. }
                | EventKind::Reopened { .. }
                | EventKind::DependencyRemoved { .. }
                | EventKind::ClaimReleased { .. }
        ) {
            since = since.max(event.recorded_at);
        }
    }
    for closed in view
        .dependencies
        .iter()
        .filter_map(|b| loaded.folded.get(b).and_then(|b| b.closed_at))
    {
        since = since.max(closed);
    }
    since
}

fn sources<'a>(items: impl Iterator<Item = &'a ObservationSource>) -> Vec<String> {
    items
        .map(|s| s.as_str().to_owned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// How much of the window coverage attestations for one counter span, with
/// overlaps merged and everything clipped to the window.
fn covered_seconds(
    observations: &[ObservationRecord],
    counter: CoverageCounter,
    window: &CounterWindow,
) -> (i64, Vec<String>) {
    let mut spans: Vec<(i64, i64)> = Vec::new();
    let mut named = Vec::new();
    for record in observations {
        if let Observation::Coverage(coverage) = &record.observation {
            if coverage.counter == counter {
                let from = coverage
                    .covers_from
                    .unix_seconds()
                    .max(window.from.unix_seconds());
                let until = coverage
                    .covers_until
                    .unix_seconds()
                    .min(window.until.unix_seconds());
                if from < until {
                    spans.push((from, until));
                    named.push(&coverage.source);
                }
            }
        }
    }
    spans.sort();
    let mut total = 0i64;
    let mut current: Option<(i64, i64)> = None;
    for span in spans {
        match current {
            Some((from, until)) if span.0 <= until => {
                current = Some((from, until.max(span.1)));
            }
            Some((from, until)) => {
                total += until - from;
                current = Some(span);
            }
            None => current = Some(span),
        }
    }
    if let Some((from, until)) = current {
        total += until - from;
    }
    (total, sources(named.into_iter()))
}

fn coverage_full(covered: i64, window: &CounterWindow) -> bool {
    covered * 100 >= (window.until.unix_seconds() - window.from.unix_seconds()) * COVERAGE_PERCENT
}

fn unreadable_note(count: usize) -> String {
    if count == 0 {
        String::new()
    } else {
        format!(", and {count} observation file(s) couldn't be read")
    }
}

/// The five thresholds, compared line by line. Receipts can prove a
/// crossing from sparse evidence where the arithmetic allows it — recorded
/// minutes only grow, a qualifying sample happened — while medians,
/// percentiles, and percentages need the completeness their denominator
/// claims. Uncrossed always needs evidence spanning the window.
pub(super) fn d50_counters(loaded: &Loaded, at: Timestamp, ready: &[ReadyDuration]) -> D50Counters {
    let window = CounterWindow::trailing(at);
    let window_seconds = window.until.unix_seconds() - window.from.unix_seconds();
    let torn = loaded.unreadable_observations.len();
    let journal_complete = loaded.unreadable.is_empty() && loaded.newer.is_none();
    let partition = &loaded.config.partition;
    // Corrections replace what they name, while the mistake stays in the
    // collection for anyone reading the log itself.
    let superseded: BTreeSet<&ObservationId> = loaded
        .observations
        .iter()
        .filter_map(|r| r.supersedes.as_ref())
        .collect();
    let active: Vec<ObservationRecord> = loaded
        .observations
        .iter()
        .filter(|r| !superseded.contains(&r.observation_id))
        .cloned()
        .collect();

    // Ready work beside idle capacity.
    let samples: Vec<(&CapacitySample, usize)> = active
        .iter()
        .filter_map(|record| match &record.observation {
            Observation::Capacity(sample) => {
                window.day(record.recorded_at).map(|day| (sample, day))
            }
            _ => None,
        })
        .collect();
    let elsewhere: Vec<(&CapacitySample, usize)> = samples
        .iter()
        .filter(|(sample, _)| sample.idle_partition != sample.store_partition)
        .copied()
        .collect();
    let sampled_days = elsewhere
        .iter()
        .map(|(_, day)| *day)
        .collect::<BTreeSet<_>>()
        .len();
    let qualifying: BTreeSet<usize> = elsewhere
        .iter()
        .filter(|(sample, _)| {
            sample.idle_lanes.get() >= 2
                && sample
                    .ready
                    .iter()
                    .any(|r| !r.human_hold && r.ready_seconds > 4 * 60 * 60)
        })
        .map(|(_, day)| *day)
        .collect();
    let by_week = vec![
        qualifying.iter().filter(|day| **day < 7).count(),
        qualifying.iter().filter(|day| **day >= 7).count(),
    ];
    let holds: usize = samples
        .iter()
        .map(|(sample, _)| sample.ready.iter().filter(|r| r.human_hold).count())
        .sum();
    let capacity_detail = format!(
        "{} qualifying day(s) in the first week and {} in the second, from {} elsewhere sample(s) over {sampled_days} of 14 days ({} sample(s) in all, {holds} human hold(s) excluded)",
        by_week[0],
        by_week[1],
        elsewhere.len(),
        samples.len()
    );
    let (capacity_status, capacity_detail) = if by_week.iter().all(|days| *days >= 3) {
        (ThresholdStatus::Crossed, capacity_detail)
    } else if sampled_days == 14 && torn == 0 {
        (
            ThresholdStatus::NotCrossed,
            format!("{capacity_detail}; every day was sampled elsewhere, though a daily sample can still miss a wait between samples"),
        )
    } else {
        (
            ThresholdStatus::InsufficientData,
            format!("{capacity_detail}{}; uncrossed needs an elsewhere sample on every day of the window, because an unsampled day isn't a quiet one", unreadable_note(torn)),
        )
    };
    let capacity = CapacityCounter {
        window: window.clone(),
        samples: samples.len(),
        elsewhere_samples: elsewhere.len(),
        sampled_days,
        qualifying_days_by_week: by_week,
        human_holds_excluded: holds,
        longest_unheld_ready_seconds: samples
            .iter()
            .flat_map(|(sample, _)| sample.ready.iter())
            .filter(|r| !r.human_hold)
            .map(|r| r.ready_seconds)
            .max(),
        sources: sources(samples.iter().map(|(sample, _)| &sample.source)),
        threshold: report(
            "ready-beside-idle-capacity",
            "unclaimed over 4 hours beside at least 2 idle workers elsewhere, on 3 or more days a week, two weeks running; human holds excluded",
            capacity_status,
            capacity_detail,
            "waiting beside idle capacity argues for a lead store that serializes claims for the whole team",
        ),
    };

    // Ready to claim, over all history: the threshold counts dispatches,
    // not a fortnight.
    let mut durations: Vec<i64> = ready
        .iter()
        .filter(|d| d.claimed_at <= at)
        .map(|d| d.seconds)
        .collect();
    durations.sort();
    let p90 =
        (!durations.is_empty()).then(|| durations[(durations.len() * 9).div_ceil(10).max(1) - 1]);
    let history = CounterWindow {
        from: loaded.config.created_at.min(at),
        until: at,
        days: (at.unix_seconds() - loaded.config.created_at.min(at).unix_seconds()) / DAY_SECONDS,
        description: "all journal history through the counter clock, because the threshold counts dispatches rather than a fortnight".into(),
    };
    let (ready_status, ready_detail) = if !journal_complete {
        (
            ThresholdStatus::InsufficientData,
            format!("p90 of {} claimed dispatch(es) can't be weighed while journal files are unreadable or newer, since the missing events could move the percentile either way", durations.len()),
        )
    } else if durations.len() < 50 {
        (
            ThresholdStatus::InsufficientData,
            format!(
                "{} claimed dispatch(es) of the 50 the threshold needs ({} dispatch(es) in all{})",
                durations.len(),
                loaded.folded.assignments.len(),
                p90.map(|p| format!(", p90 {p}s so far"))
                    .unwrap_or_default()
            ),
        )
    } else if p90.is_some_and(|p| p <= 60 * 60) {
        (
            ThresholdStatus::NotCrossed,
            format!(
                "p90 {}s over {} claimed dispatches",
                p90.unwrap_or_default(),
                durations.len()
            ),
        )
    } else {
        (
            ThresholdStatus::InsufficientData,
            format!("p90 {}s over {} claimed dispatches is over an hour, but nothing records whether the partition explains it, and the threshold asks for both facts", p90.unwrap_or_default(), durations.len()),
        )
    };
    let ready_to_claim = ReadyToClaimCounter {
        window: history,
        claimed_dispatches: durations.len(),
        dispatches: loaded.folded.assignments.len(),
        p90_seconds: p90,
        partition_attribution: "not recorded: durations carry clock skew and no cause, so a slow p90 stays insufficient data until attribution exists".into(),
        threshold: report(
            "ready-to-claim",
            "a p90 over 1 hour that the partition explains, over at least 50 dispatches",
            ready_status,
            ready_detail,
            "a partition-explained slow p90 argues for a lead store; an unattributed one argues for recording attribution first",
        ),
    };

    // Handoffs across the partition.
    let crossings: Vec<&PartitionHandoff> = active
        .iter()
        .filter_map(|record| match &record.observation {
            Observation::Handoff(entry)
                if window.contains(entry.occurred_at)
                    && (&entry.from_partition == partition || &entry.to_partition == partition) =>
            {
                Some(entry)
            }
            _ => None,
        })
        .collect();
    let crossing_assignments = crossings
        .iter()
        .map(|entry| entry.assignment_id.clone())
        .collect::<BTreeSet<_>>()
        .len();
    let dispatches = loaded
        .folded
        .events
        .iter()
        .filter(|e| matches!(e.event, EventKind::Created { .. }) && window.contains(e.recorded_at))
        .count();
    let mut crossing_seconds: Vec<u64> = crossings
        .iter()
        .map(|entry| entry.crossing_minutes.get() * 60)
        .collect();
    crossing_seconds.sort();
    let median = match crossing_seconds.len() {
        0 => None,
        n if n % 2 == 1 => Some(crossing_seconds[n / 2]),
        n => Some((crossing_seconds[n / 2 - 1] + crossing_seconds[n / 2]) / 2),
    };
    let (handoff_covered, handoff_coverage_sources) =
        covered_seconds(&active, CoverageCounter::PartitionHandoffs, &window);
    let handoff_full = coverage_full(handoff_covered, &window) && torn == 0;
    let handoff_detail = format!(
        "{crossing_assignments} crossing assignment(s) of {dispatches} dispatch(es) in the window ({} crossing(s){}), coverage {handoff_covered} of {window_seconds}s",
        crossings.len(),
        median.map(|m| format!(", median {m}s")).unwrap_or_default()
    );
    let share_crossed =
        journal_complete && dispatches > 0 && crossing_assignments * 100 > 20 * dispatches;
    let (handoff_status, handoff_detail) = if share_crossed {
        (
            ThresholdStatus::Crossed,
            format!("{handoff_detail}; the recorded crossings alone pass 20%, and missing entries could only add more"),
        )
    } else if handoff_full && journal_complete && median.is_some_and(|m| m > 30 * 60) {
        (ThresholdStatus::Crossed, handoff_detail)
    } else if handoff_full && journal_complete && dispatches > 0 {
        (ThresholdStatus::NotCrossed, handoff_detail)
    } else {
        (
            ThresholdStatus::InsufficientData,
            format!("{handoff_detail}{}; a median and an uncrossed share both need coverage spanning the window, a readable journal, and a denominator", unreadable_note(torn)),
        )
    };
    let mut handoff_sources = sources(crossings.iter().map(|entry| &entry.source));
    handoff_sources.extend(handoff_coverage_sources);
    handoff_sources.sort();
    handoff_sources.dedup();
    let handoffs = HandoffCounter {
        window: window.clone(),
        crossings: crossings.len(),
        crossing_assignments,
        dispatches,
        median_crossing_seconds: median,
        covered_seconds: handoff_covered,
        window_seconds,
        sources: handoff_sources,
        threshold: report(
            "partition-handoffs",
            "over 20% of dispatches crossing, or a median crossing over 30 minutes, over two weeks",
            handoff_status,
            handoff_detail,
            "expensive handoffs argue for a lead store that serializes claims for the whole team",
        ),
    };

    // Duplicate and stale claims, from the journal's own refusals.
    let rejected: Vec<usize> = loaded
        .folded
        .events
        .iter()
        .filter(|e| {
            matches!(&e.event, EventKind::ConflictRecorded { name, .. }
                if name == "duplicate-claim" || name == "stale-claim")
        })
        .filter_map(|e| window.day(e.recorded_at))
        .collect();
    let rejected_by_week = vec![
        rejected.iter().filter(|day| **day < 7).count(),
        rejected.iter().filter(|day| **day >= 7).count(),
    ];
    let successful = loaded
        .folded
        .events
        .iter()
        .filter(|e| {
            matches!(
                e.event,
                EventKind::Claimed { .. } | EventKind::ClaimTakenOver { .. }
            ) && window.contains(e.recorded_at)
        })
        .count();
    let attempts = successful + rejected.len();
    let duplicate_detail = format!(
        "{} rejected tentative claim(s) ({} then {} by week) of {attempts} claim attempt(s) in the window",
        rejected.len(),
        rejected_by_week[0],
        rejected_by_week[1]
    );
    let (duplicate_status, duplicate_detail) = if rejected_by_week.iter().any(|week| *week > 2) {
        (ThresholdStatus::Crossed, duplicate_detail)
    } else if journal_complete && attempts > 0 && rejected.len() * 100 > attempts {
        (
                ThresholdStatus::Crossed,
                format!("{duplicate_detail}; that's over 1% of claims on a denominator a reader should weigh, since crossing starts a decision rather than winning it"),
            )
    } else if journal_complete && attempts > 0 && loaded.config.created_at <= window.from {
        (ThresholdStatus::NotCrossed, duplicate_detail)
    } else {
        (
                ThresholdStatus::InsufficientData,
                format!("{duplicate_detail}; the store was created at {} and uncrossed needs the journal itself to span the window with claims in it", loaded.config.created_at),
            )
    };
    let duplicate_claims = DuplicateClaimCounter {
        window: window.clone(),
        rejected_tentative_claims: rejected.len(),
        rejected_by_week,
        successful_claims: successful,
        claim_attempts: attempts,
        duplicate_active_execution: "not observable here: the journal records claims and refusals, not execution, so one duplicate active execution stays a defect a person has to report rather than a zero this counter claims".into(),
        threshold: report(
            "duplicate-and-stale-claims",
            "one duplicate active execution is a defect to fix immediately; otherwise over 2 rejected tentative claims a week, or over 1% of claims",
            duplicate_status,
            duplicate_detail,
            "duplicate claims argue that the partition isn't being obeyed, which a database won't fix on its own",
        ),
    };

    // Coordinator attention.
    let interventions: Vec<&AttentionIntervention> = active
        .iter()
        .filter_map(|record| match &record.observation {
            Observation::Attention(entry) if window.contains(entry.occurred_at) => Some(entry),
            _ => None,
        })
        .collect();
    let total_minutes: u64 = interventions
        .iter()
        .map(|entry| entry.minutes.get())
        .fold(0u64, u64::saturating_add);
    let (attention_covered, attention_coverage_sources) =
        covered_seconds(&active, CoverageCounter::CoordinatorAttention, &window);
    let attention_detail = format!(
        "{total_minutes} minute(s) over {WINDOW_DAYS} days and {} intervention(s) over two weeks, coverage {attention_covered} of {window_seconds}s",
        interventions.len()
    );
    let (attention_status, attention_detail) = if total_minutes > 30 * WINDOW_DAYS as u64
        || interventions.len() > 20
    {
        (
            ThresholdStatus::Crossed,
            format!("{attention_detail}; the recorded entries alone pass the average, and missing entries could only add more"),
        )
    } else if coverage_full(attention_covered, &window) && torn == 0 {
        (ThresholdStatus::NotCrossed, attention_detail)
    } else {
        (
            ThresholdStatus::InsufficientData,
            format!("{attention_detail}{}; an intervention log nobody vouched for doesn't prove nobody intervened", unreadable_note(torn)),
        )
    };
    let mut attention_sources = sources(interventions.iter().map(|entry| &entry.source));
    attention_sources.extend(attention_coverage_sources);
    attention_sources.sort();
    attention_sources.dedup();
    let attention = AttentionCounter {
        window,
        interventions: interventions.len(),
        total_minutes,
        days: WINDOW_DAYS,
        covered_seconds: attention_covered,
        window_seconds,
        sources: attention_sources,
        threshold: report(
            "coordinator-attention",
            "over 30 minutes a day on average, or over 10 interventions a week, over two weeks",
            attention_status,
            attention_detail,
            "heavy coordinator attention argues for moving serialization work into the store; which shape follows depends on the reasons the entries name",
        ),
    };

    D50Counters {
        capacity,
        ready_to_claim,
        handoffs,
        duplicate_claims,
        attention,
        observations: active.len(),
        superseded_observations: loaded.observations.len() - active.len(),
        unreadable_observations: loaded
            .unreadable_observations
            .iter()
            .map(|c| c.detail.clone())
            .collect(),
    }
}
