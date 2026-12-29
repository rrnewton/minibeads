//! Typed assignments: opt-in operational dispatch records beside the human
//! issue tracker, never inside it.
//!
//! The layers are a contract. Core minibeads (human issues in `issues/`)
//! doesn't name assignments anywhere. Assignments may point at a human issue
//! through `task_ref`, never the reverse. Disk declarations (a writable set,
//! scratch allocations, recycling) are optional per-assignment facts, so an
//! assignment without them is complete and no store migration adds them.
//!
//! Nothing exists until `mb assignment init` creates `assignments/` in a
//! store, and that init works on a store that already has human issues. Each
//! assignment is an append-only journal of typed events, one admitted event
//! per file, folded deterministically by sequence. Clocks and arrival order
//! settle nothing. The store's existing coarse [`crate::lock::Lock`]
//! serializes claims, dependency edges, sequence assignment, and outbox
//! admission, which is what makes those operations safe within one partition
//! on one machine; cross-machine visibility still waits for a git push.
//!
//! Every stored struct and every event or outbox payload below carries a
//! flattened `extra` map, because an unknown field from a known schema
//! version has to survive a rewrite wherever it sits, and an event's hash
//! has to cover it. Capturing only the envelope wasn't enough: the hash
//! runs after deserialization, so a dropped nested field left the original
//! hash verifying and the tamper invisible. The one level that can't carry
//! them is the `kind`/`payload` wrapper serde builds for a tagged enum, and
//! the readers refuse an unknown field there by name instead.

mod build;
mod fold;
mod observations;
mod outputs;
mod redact;
mod store;
#[cfg(test)]
mod tests;
mod walk;

pub use fold::{
    fold_events, ready_ids, AssignmentView, BackfillVerification, Conflict, ConflictCategory,
    FoldedStore, MergeClaimConflict, MergeContender, RecordedBackfillDecision,
    VerifiedBackfillClaim, WritableCheck,
};
pub use observations::{
    AttentionCounter, AttentionIntervention, AttentionRequest, CapacityCounter, CapacityRequest,
    CapacitySample, CounterWindow, CoverageCounter, CoverageRequest, D50Counters,
    DuplicateClaimCounter, HandoffCounter, HandoffRequest, IdleLaneCount, LaneCount, Minutes,
    Observation, ObservationCoverage, ObservationRecord, ObserverKind, PartitionHandoff,
    ReadyToClaimCounter, ReadyWorkSample, ThresholdReport, ThresholdStatus,
};
pub use outputs::{
    DeclaredOutput, EmptyRescue, ExportDeadline, ExportOperation, ExportOperationsReport,
    ExportReceipt, ExportRequest, ExportStatus, ExportStatusReport, ExportedOutput, KeptOutput,
    ManifoldConfig, OutputCitation, OutputDestination, OutputKind, OutputLaneBoundRaise,
    OutputPruneReport, OutputRefusal, OutputsConfig, PrunedOutput, RecordedExportOperation,
    RecordedOutput, RescueRequirement, DEFAULT_SMALL_TEXT_MAX_BYTES,
};
pub use redact::{RedactReport, RedactedEvent, RedactionChange};
pub use store::{
    AssignmentStore, BuildDirectorySummary, BuildOutputSummary, Counters, DoctorReport,
    FlushReport, InitOutcome, InitRequest, Mutation, OfflineAction, OfflineIntent, PruneReport,
    ReadyDuration, RecycleBuildEntry, RecycleEntry, RecyclePlan, RecycleReport, ReportOutcome,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

pub const EVENT_SCHEMA: &str = "mb-assignment-event/1";
pub const CONFIG_SCHEMA: &str = "mb-assignment-config/1";
pub const CLAIM_SCHEMA: &str = "mb-assignment-claim/1";
pub const OUTBOX_SCHEMA: &str = "mb-assignment-outbox/1";
pub const OBSERVATION_SCHEMA: &str = "mb-assignment-observation/1";

#[derive(Debug, thiserror::Error)]
pub enum AssignmentError {
    #[error(
        "assignments aren't initialized in {0}, so there's no assignment state to read or change; \
         run `mb assignment init --partition NAME` to opt this store in"
    )]
    NotInitialized(PathBuf),
    #[error(
        "newer assignment schema {schema} in {location}; this mb understands {understood}, \
         so it refuses to mutate the store rather than guess at the new meaning"
    )]
    NewerSchema {
        schema: String,
        location: String,
        understood: &'static str,
    },
    #[error(
        "forbidden key {key:?}: assignment records don't carry topic keys, successors, \
         reuse claims, or donation (fresh disposable sessions are the default, and the only \
         continuity is revival for the same recorded deliverable)"
    )]
    ForbiddenKey { key: String },
    #[error(
        "spent-op: operation {op_id} already admitted a different payload, so this one is \
         refused instead of being applied under the same identity"
    )]
    SpentOp { op_id: OpId },
    #[error("{name}: {detail}")]
    Conflict { name: String, detail: String },
    #[error("{0}")]
    Invalid(String),
    /// The store lock stayed with a live holder for the whole wait. Nothing
    /// was written, and the CLI gives it its own exit code so a caller can
    /// retry the same operation instead of treating it as a failure.
    #[error("{0}")]
    LockBusy(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type Result<T> = std::result::Result<T, AssignmentError>;

pub(crate) fn invalid(message: impl Into<String>) -> AssignmentError {
    AssignmentError::Invalid(message.into())
}

pub(crate) fn conflict(name: &str, detail: impl Into<String>) -> AssignmentError {
    AssignmentError::Conflict {
        name: name.to_owned(),
        detail: detail.into(),
    }
}

/// A timestamp the caller supplies. The library never reads a clock on its
/// own, which keeps tests free of wall-clock budgets and keeps the fold honest
/// about never ordering by time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(DateTime<Utc>);

impl Timestamp {
    pub fn now() -> Self {
        Self(Utc::now())
    }
    pub fn parse(value: &str) -> Result<Self> {
        DateTime::parse_from_rfc3339(value)
            .map(|time| Self(time.with_timezone(&Utc)))
            .map_err(|_| {
                invalid(format!(
                    "invalid timestamp {value:?}; expected RFC 3339, for example 2026-12-23T12:00:00Z"
                ))
            })
    }
    pub fn from_unix_seconds(seconds: i64) -> Self {
        Self(DateTime::from_timestamp(seconds, 0).expect("a representable timestamp"))
    }
    pub fn checked_add_seconds(self, seconds: i64) -> Option<Self> {
        let duration = chrono::Duration::try_seconds(seconds)?;
        self.0.checked_add_signed(duration).map(Self)
    }
    /// Saturating addition for display arithmetic. The door uses the checked
    /// form, because a lease that lands outside the calendar should refuse
    /// by name rather than clamp quietly.
    pub fn add_seconds(self, seconds: i64) -> Self {
        self.checked_add_seconds(seconds).unwrap_or({
            if seconds < 0 {
                Self(DateTime::<Utc>::MIN_UTC)
            } else {
                Self(DateTime::<Utc>::MAX_UTC)
            }
        })
    }
    pub fn unix_seconds(self) -> i64 {
        self.0.timestamp()
    }
    pub fn seconds_until(self, later: Timestamp) -> i64 {
        later.unix_seconds().saturating_sub(self.unix_seconds())
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.to_rfc3339())
    }
}

impl FromStr for Timestamp {
    type Err = AssignmentError;
    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

fn validate_portable(what: &str, value: &str) -> Result<()> {
    let ok = !value.is_empty()
        && value.len() <= 128
        && !matches!(value, "." | "..")
        && !value.ends_with('.')
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "invalid {what} {value:?}; expected 1-128 characters from A-Z a-z 0-9 . _ - because it names a path in the store"
        )))
    }
}

fn validate_opaque(what: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
        Err(invalid(format!(
            "invalid {what} {value:?}; expected a non-empty id without control characters"
        )))
    } else {
        Ok(())
    }
}

macro_rules! string_id {
    ($name:ident, $what:literal, $validate:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);
        impl $name {
            pub fn parse(value: &str) -> Result<Self> {
                $validate($what, value)?;
                Ok(Self(value.to_owned()))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl FromStr for $name {
            type Err = AssignmentError;
            fn from_str(value: &str) -> Result<Self> {
                Self::parse(value)
            }
        }
        impl Serialize for $name {
            fn serialize<S: Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Self::parse(&value).map_err(serde::de::Error::custom)
            }
        }
    };
}

string_id!(AssignmentId, "assignment id", validate_portable,
    "Stable identity of one operational dispatch. It never changes, and reopening starts a new epoch over the same id.");
string_id!(OpId, "operation id", validate_opaque,
    "Caller-chosen identity of one mutating operation. A retry reuses it and a different payload under it is a spent-op conflict, with one exception: an export id covers a single attempt, because the filesystem can change between calls, so the next export attempt takes a fresh id.");
string_id!(EventId, "event id", validate_portable,
    "Identity of one admitted event, derived from the operation id alone so a retry is the same event.");
string_id!(
    DeliverableId,
    "deliverable id",
    validate_portable,
    "Stable identity of a deliverable. It isn't a commit SHA; heads append to it as work moves."
);
string_id!(
    PartitionId,
    "partition id",
    validate_portable,
    "The one configured partition that owns dispatch in this store."
);
string_id!(AllocationId, "allocation id", validate_portable,
    "Identity of a declared scratch allocation. Recycling only touches allocations this prototype created.");
string_id!(
    EvidenceId,
    "evidence id",
    validate_portable,
    "Identity of one evidence record, which only grows; corrections supersede by pointer."
);
string_id!(LaneId, "lane id", validate_portable,
    "Stable lane a holder works in, distinct from its display name and from one session generation.");
string_id!(
    RegistryId,
    "registry id",
    validate_opaque,
    "Registry an actor belongs to, for example a host-qualified agent registry name."
);
string_id!(
    GenerationDigest,
    "agent generation digest",
    validate_opaque,
    "Digest identifying one agent generation. Never a raw token or session id."
);
string_id!(TaskRef, "task reference", validate_opaque,
    "Optional pointer to a human issue. The assignment points at the issue; the issue never points back.");
string_id!(
    InboxId,
    "inbox id",
    validate_opaque,
    "Inbox a linked message lives in. Mail itself stays out of minibeads."
);
string_id!(
    MessageId,
    "message id",
    validate_opaque,
    "Message identity shared with the inbox that owns the text."
);
string_id!(
    WaitEventId,
    "waiting event id",
    validate_opaque,
    "A real external event a waiting assignment is waiting for."
);
string_id!(
    EvidenceKind,
    "evidence kind",
    validate_opaque,
    "What an evidence record is, for example harvest, gate, or handoff."
);
string_id!(ObservationId, "observation id", validate_portable,
    "Identity of one admitted observation, derived from the operation id alone so a retry is the same observation.");
string_id!(
    BackfillSource,
    "backfill source",
    validate_opaque,
    "Where a coordinator learned what a backfill asserts, for example an agent registry listing, an archived record, or a named roster command. Provenance without a source can't be weighed."
);
string_id!(OutputId, "output id", validate_portable,
    "Identity of one declared output within its assignment, for example handoff or gate-evidence. It names a directory in the output tree.");
string_id!(
    OwnerRecordRef,
    "owner record",
    validate_opaque,
    "The owner record an export charges, kept as an opaque name until the admission ledger agrees its shape. One lane's quota rides on it, so a lane keeps the same reference across exports."
);
string_id!(
    CommitRef,
    "commit",
    validate_opaque,
    "The commit an exported output describes, as the exporter names it. This layer doesn't run git, so it's provenance rather than a verified head."
);
string_id!(
    UpstreamRef,
    "upstream",
    validate_opaque,
    "The upstream an empty rescue compared HEAD against, as the reaper names it, for example origin/main. This layer doesn't run git, so it records the reaper's comparison rather than making its own."
);
string_id!(
    ObservationSource,
    "observation source",
    validate_opaque,
    "Where an observation came from, for example a roster command, a reconciler, or a named self-report. Counters carry it, because sampled evidence without provenance can't be weighed."
);

impl EventId {
    /// Derived from the operation id alone, on purpose. A retry of one
    /// operation therefore names the same event file, and a different payload
    /// can't quietly become a second event.
    pub fn from_op(op: &OpId) -> Self {
        Self(format!(
            "evt-{}",
            sha256_hex(format!("{EVENT_SCHEMA}\0{}", op.as_str()).as_bytes())
        ))
    }
}

macro_rules! numeric_id {
    ($name:ident, $doc:literal) => {
        #[doc = $doc]
        #[derive(
            Clone,
            Copy,
            Debug,
            Default,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            Serialize,
            Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(pub u64);
        impl $name {
            pub fn get(self) -> u64 {
                self.0
            }
            pub fn checked_next(self) -> Option<Self> {
                self.0.checked_add(1).map(Self)
            }
            /// Saturating, for the fold: a hand-edited maximum must become a
            /// named conflict, never a panic. The door uses `checked_next`.
            pub fn next(self) -> Self {
                Self(self.0.saturating_add(1))
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
        impl FromStr for $name {
            type Err = AssignmentError;
            fn from_str(value: &str) -> Result<Self> {
                value.parse::<u64>().map(Self).map_err(|_| {
                    invalid(format!(
                        "invalid {} {value:?}; expected a non-negative integer",
                        stringify!($name)
                    ))
                })
            }
        }
    };
}

numeric_id!(Epoch, "Which life of an assignment an event belongs to. Reopening increments it and keeps the evidence.");
numeric_id!(ClaimGeneration, "Claim fencing token. It only grows, and events under a superseded generation can't move the assignment.");
numeric_id!(Sequence, "Store-wide admission order, assigned by the serializer under the store lock. The fold orders by this and nothing else.");

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Assignment states. `parked` and `freed` describe sessions and slots, not
/// assignments, so they don't appear here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Queued,
    Working,
    WaitingEvent,
    BlockedActor,
    ReadyReview,
    ReadyGate,
    Landing,
    Finished,
    Closed,
    Released,
    Abandoned,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Working => "working",
            Self::WaitingEvent => "waiting-event",
            Self::BlockedActor => "blocked-actor",
            Self::ReadyReview => "ready-review",
            Self::ReadyGate => "ready-gate",
            Self::Landing => "landing",
            Self::Finished => "finished",
            Self::Closed => "closed",
            Self::Released => "released",
            Self::Abandoned => "abandoned",
        }
    }
    /// Live work: a manager with live direct reports can't finish.
    pub fn is_live(self) -> bool {
        !matches!(
            self,
            Self::Finished | Self::Closed | Self::Released | Self::Abandoned
        )
    }
    pub fn is_terminal(self) -> bool {
        !self.is_live()
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for State {
    type Err = AssignmentError;
    fn from_str(value: &str) -> Result<Self> {
        [
            Self::Queued, Self::Working, Self::WaitingEvent, Self::BlockedActor, Self::ReadyReview,
            Self::ReadyGate, Self::Landing, Self::Finished, Self::Closed, Self::Released, Self::Abandoned,
        ].into_iter().find(|state| state.as_str() == value)
        .ok_or_else(|| invalid(format!("invalid assignment state {value:?}; expected queued, working, waiting-event, blocked-actor, ready-review, ready-gate, landing, finished, closed, released, or abandoned")))
    }
}

/// The transition table as data. The door that admits events and the fold
/// that replays them consult this one table, and its hash is recorded in the
/// config and in every event so a reader can tell which rules admitted a
/// history. Reopening is the `-> queued` edge out of a terminal state, and
/// only a `reopened` event may take it; finishing likewise only happens
/// through the typed finish door.
pub const TRANSITIONS: &[(State, State)] = {
    use State::*;
    &[
        (Queued, Working),
        (Queued, WaitingEvent),
        (Queued, BlockedActor),
        (Queued, Released),
        (Queued, Abandoned),
        (Working, Queued),
        (Working, WaitingEvent),
        (Working, BlockedActor),
        (Working, ReadyReview),
        (Working, ReadyGate),
        (Working, Landing),
        (Working, Finished),
        (Working, Released),
        (Working, Abandoned),
        (WaitingEvent, Working),
        (WaitingEvent, BlockedActor),
        (WaitingEvent, Queued),
        (WaitingEvent, Released),
        (WaitingEvent, Abandoned),
        (BlockedActor, Working),
        (BlockedActor, WaitingEvent),
        (BlockedActor, Queued),
        (BlockedActor, Released),
        (BlockedActor, Abandoned),
        (ReadyReview, Working),
        (ReadyReview, ReadyGate),
        (ReadyReview, WaitingEvent),
        (ReadyReview, BlockedActor),
        (ReadyReview, Finished),
        (ReadyReview, Abandoned),
        (ReadyGate, Working),
        (ReadyGate, ReadyReview),
        (ReadyGate, Landing),
        (ReadyGate, WaitingEvent),
        (ReadyGate, BlockedActor),
        (ReadyGate, Finished),
        (ReadyGate, Abandoned),
        (Landing, Working),
        (Landing, BlockedActor),
        (Landing, Finished),
        (Landing, Abandoned),
        (Finished, Closed),
        (Finished, Queued),
        (Closed, Queued),
        (Released, Closed),
        (Released, Queued),
        (Abandoned, Closed),
        (Abandoned, Queued),
    ]
};

pub fn transition_allowed(from: State, to: State) -> bool {
    TRANSITIONS.contains(&(from, to))
}

pub fn transition_table_hash() -> String {
    let mut text = String::from("mb-assignment-transitions/1\n");
    for (from, to) in TRANSITIONS {
        text.push_str(&format!("{}>{}\n", from.as_str(), to.as_str()));
    }
    sha256_hex(text.as_bytes())
}

/// Who acted. A lane names the stable place the work sits, the generation
/// digest names one session in it, and the display name is for people only.
/// Records never carry a raw token or session id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Actor {
    pub registry: RegistryId,
    pub lane: LaneId,
    pub agent_generation_digest: GenerationDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Actor {
    pub fn new(registry: &str, lane: &str, digest: &str) -> Result<Self> {
        Ok(Self {
            registry: RegistryId::parse(registry)?,
            lane: LaneId::parse(lane)?,
            agent_generation_digest: GenerationDigest::parse(digest)?,
            display_name: None,
            extra: Map::new(),
        })
    }
    /// Identity ignores the display name, because names are presentation.
    pub fn same_agent(&self, other: &Actor) -> bool {
        self.registry == other.registry
            && self.lane == other.lane
            && self.agent_generation_digest == other.agent_generation_digest
    }
    pub fn same_lane(&self, other: &Actor) -> bool {
        self.registry == other.registry && self.lane == other.lane
    }
    pub fn label(&self) -> String {
        match &self.display_name {
            Some(name) => format!("{} ({}/{})", one_line(name), self.registry, self.lane),
            None => format!("{}/{}", self.registry, self.lane),
        }
    }
}

/// Free text as one printable line. What's stored stays exact — the laws
/// round-trip newlines and tabs — but a summary carrying `\nDONE: forged`
/// mustn't print as a second projection line, because anything scraping
/// `DONE:` would believe it.
pub(crate) fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExemptionKind {
    Coordinator,
    Standing,
}

impl ExemptionKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Standing => "standing",
        }
    }
}

/// A lane allowed more than one active assignment, declared in config. The
/// exemption is never inferred from a name.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LaneExemption {
    pub registry: RegistryId,
    pub lane: LaneId,
    pub kind: ExemptionKind,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl LaneExemption {
    /// The lane itself, whatever kind of exemption it holds.
    pub fn lane_label(&self) -> String {
        format!("{}/{}", self.registry, self.lane)
    }
    /// How a receipt names this declaration, for example
    /// `coordinator lane reg/coord`.
    pub fn label(&self) -> String {
        format!("{} lane {}", self.kind.label(), self.lane_label())
    }
}

/// A path count as a person reads it: `1 path`, never `1 paths`.
pub(crate) fn path_count_label(count: usize) -> String {
    if count == 1 {
        "1 path".to_owned()
    } else {
        format!("{count} paths")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RetentionPolicy {
    /// Closed assignments stay until an explicit prune names a cutoff.
    pub closed: String,
    /// Slice 1 ships prune as a report only, and says so in its output.
    pub prune: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            closed: "explicit-prune".into(),
            prune: "report-only".into(),
            extra: Map::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub schema: String,
    pub partition: PartitionId,
    pub created_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_op: Option<OpId>,
    #[serde(default)]
    pub retention: RetentionPolicy,
    pub transition_table_hash: String,
    #[serde(default)]
    pub lane_exemptions: Vec<LaneExemption>,
    /// Where this prototype creates its own scratch allocations, if anywhere.
    /// Absent means allocations are declarations only and recycling refuses them.
    /// A relative path stays relative here and resolves against the beads
    /// directory, so a committed config doesn't carry one machine's home
    /// directory; an absolute path means itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch_root: Option<PathBuf>,
    /// Random identity minted at init, so allocation markers can name the
    /// store that created them. Absent in stores written before it existed;
    /// those derive one from their creation facts instead of migrating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_id: Option<String>,
    /// Where exported outputs live and what bounds them, if this store
    /// has said. Absent means the export door refuses by name, because
    /// the quotas and the cold home are coordinator decisions rather
    /// than defaults this code invents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<OutputsConfig>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Config {
    pub(crate) fn store_identity(&self) -> String {
        match &self.store_id {
            Some(id) if !id.is_empty() => id.clone(),
            _ => sha256_hex(
                format!(
                    "mb-assignment-store/1\0{}\0{}\0{}\0{}",
                    self.partition,
                    self.created_at,
                    self.created_op.as_ref().map(|op| op.as_str()).unwrap_or(""),
                    self.transition_table_hash
                )
                .as_bytes(),
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Retention {
    Pinned,
    #[default]
    Ephemeral,
}

impl FromStr for Retention {
    type Err = AssignmentError;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "pinned" => Ok(Self::Pinned),
            "ephemeral" => Ok(Self::Ephemeral),
            _ => Err(invalid(format!(
                "invalid retention {value:?}; expected pinned or ephemeral"
            ))),
        }
    }
}

/// What session the dispatch expects. Fresh and disposable is the default.
/// Revival exists only for the same recorded deliverable, recorded as such.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FreshSession {
    #[default]
    Fresh,
    RevivalSameDeliverable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeliverableContinuation {
    pub deliverable_id: DeliverableId,
    pub previous_assignment_id: AssignmentId,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A bounded writable set as policy data: path prefixes, an optional byte
/// bound, and an optional lease end. Slice 1 enforces it by checking a path
/// list and refusing the finish door, not by sandboxing a process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WritableSet {
    pub prefixes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_bound: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_until: Option<Timestamp>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A relative path this prototype is willing to reason about lexically:
/// no absolute root, no backslashes, and no `.`/`..`/empty segments.
/// Prefixes may end in one slash, because people write `out/`.
pub(crate) fn lexical_path_problem(
    kind: &str,
    raw: &str,
    allow_trailing_slash: bool,
) -> Option<String> {
    let trimmed = if allow_trailing_slash {
        raw.strip_suffix('/').unwrap_or(raw)
    } else {
        raw
    };
    if trimmed.is_empty() {
        return Some(format!(
            "{kind} {raw:?} is empty, and an empty prefix would admit every path"
        ));
    }
    if trimmed.starts_with('/') || trimmed.contains('\\') || trimmed.chars().any(char::is_control) {
        return Some(format!(
            "{kind} {raw:?} isn't a plain relative path with forward slashes"
        ));
    }
    if trimmed
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Some(format!(
            "{kind} {raw:?} carries an empty, `.`, or `..` segment, so it doesn't name one place inside the root"
        ));
    }
    None
}

/// Whether a typed reference carries an absolute local path, on its own or
/// inside a command.
///
/// References travel between checkouts and machines, so the door refuses
/// an absolute one instead of relativizing it. Relativizing only works for
/// a path under the worktree, and the first real cases weren't: a seam
/// handoff sat in a scratch tree outside the checkout entirely, which has
/// no portable spelling relative to the store, since `../../..` encodes
/// where one machine keeps its directories. A silent rewrite would also
/// change what the caller named, while a refusal lets them choose the
/// portable fact they mean — a path relative to the repository or store, a
/// URL, a stable id, or a command that doesn't embed a local path.
///
/// This runs at admission, never during deserialization or the fold, so a
/// record written before the rule stays readable byte for byte. URLs keep
/// working, `file://` excepted, because that scheme is an absolute local
/// path wearing a URL's clothes.
pub(crate) fn carries_absolute_path(value: &str) -> bool {
    !absolute_path_spans(value).is_empty()
}

/// Where one absolute-path token ends. A quoted path runs to its quote,
/// spaces and all, because the quote is what the writer used to say so. An
/// unquoted one can't hold a space or a list separator, so whitespace,
/// quotes, and the punctuation that joins commands end it, and a colon
/// ends it where another path starts (`/a:/b` is two paths, not one with a
/// colon in it) — the scheme colon of `file:` and the drive colon excepted.
/// Sentence punctuation right behind the token stays with the sentence.
fn absolute_path_end(value: &str, start: usize) -> usize {
    let bytes = value.as_bytes();
    if start > 0 && matches!(bytes[start - 1], b'"' | b'\'' | b'`') {
        let quote = bytes[start - 1];
        return (start..bytes.len())
            .find(|&index| bytes[index] == quote || bytes[index] == b'\n')
            .unwrap_or(bytes.len());
    }
    let mut end = start;
    while end < bytes.len() {
        let byte = bytes[end];
        if byte.is_ascii_whitespace()
            || matches!(
                byte,
                b'"' | b'\'' | b'`' | b'<' | b'>' | b'|' | b';' | b',' | b')' | b']' | b'}'
            )
        {
            break;
        }
        if byte == b':'
            && end != start + 1
            && !(end == start + 4 && bytes[start..end].eq_ignore_ascii_case(b"file"))
            && bytes
                .get(end + 1)
                .is_some_and(|next| matches!(next, b'/' | b'~'))
        {
            break;
        }
        end += 1;
    }
    while end > start + 1 && matches!(bytes[end - 1], b'.' | b'!' | b'?') {
        end -= 1;
    }
    end
}

/// Every absolute local path in one typed reference, as byte spans. The door
/// only needs to know whether there's one, while redaction needs to replace
/// each token and keep the command around it, and the two have to agree on
/// what a path is or redaction would leave behind exactly what the door
/// refuses. That's why this is one scanner rather than two.
pub(crate) fn absolute_path_spans(value: &str) -> Vec<(usize, usize)> {
    let bytes = value.as_bytes();
    let boundary = |index: usize| {
        index == 0
            || matches!(
                bytes[index - 1],
                b' ' | b'\t'
                    | b'\r'
                    | b'\n'
                    | b'"'
                    | b'\''
                    | b'`'
                    | b'('
                    | b'['
                    | b'{'
                    | b'='
                    | b':'
                    | b','
                    | b';'
                    | b'<'
                    | b'>'
                    | b'|'
            )
    };
    let mut spans = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !boundary(index) {
            index += 1;
            continue;
        }
        let rest = &value[index..];
        // A URL token is one portable reference; its slashes aren't a
        // local root. `file:` is the exception, in every spelling.
        if let Some(colon) = rest.find("://") {
            let scheme = &rest[..colon];
            if scheme
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                && !scheme.eq_ignore_ascii_case("file")
            {
                let end = rest
                    .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>'))
                    .unwrap_or(rest.len());
                index += end.max(1);
                continue;
            }
        }
        let home = rest.strip_prefix('~').is_some_and(|after| {
            // `~`, `~/x` and `~user/x` name a home directory; `~5` is
            // an approximation in a command and stays legal.
            let user: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                .collect();
            after.is_empty()
                || after.starts_with('/')
                || (after.starts_with([' ', '\t', ',', ';', ')', ']', '}']) && user.is_empty())
                || (!user.is_empty() && after[user.len()..].starts_with('/'))
        });
        let raw = rest.as_bytes();
        let absolute = (raw.len() >= 5 && raw[..5].eq_ignore_ascii_case(b"file:"))
            || rest.starts_with('/')
            || rest.starts_with("\\\\")
            || home
            || (raw.len() >= 3
                && raw[0].is_ascii_alphabetic()
                && raw[1] == b':'
                && matches!(raw[2], b'/' | b'\\'));
        if absolute {
            let end = absolute_path_end(value, index);
            spans.push((index, end));
            index = end.max(index + 1);
            continue;
        }
        index += 1;
    }
    spans
}

/// One typed reference, judged at the door that would store it.
pub(crate) fn check_portable_ref(field: &str, value: &str) -> Result<()> {
    if carries_absolute_path(value) {
        return Err(invalid(format!(
            "{field} {value:?} carries an absolute local path, and assignment references travel between checkouts, so it won't be stored; name a path relative to the repository or the store, a URL, a stable id, or a command without a local path in it. The door refuses rather than relativizing, because a path outside the worktree has no portable relative spelling and a silent rewrite would change what you named"
        )));
    }
    Ok(())
}

impl Evidence {
    pub(crate) fn check_refs(&self) -> Result<()> {
        check_portable_ref("evidence reference", &self.reference)
    }
}

impl Deliverable {
    pub(crate) fn check_refs(&self) -> Result<()> {
        for head in &self.heads {
            check_portable_ref("deliverable head", &head.head)?;
        }
        Ok(())
    }
}

impl FinishRequest {
    pub(crate) fn check_refs(&self) -> Result<()> {
        check_portable_ref("handoff_ref", &self.handoff_ref)?;
        for reference in &self.validation_refs {
            check_portable_ref("validation_ref", reference)?;
        }
        if let Some(output) = &self.non_code_output {
            check_portable_ref("non_code_output", output)?;
        }
        Ok(())
    }
}

/// Whether two writable prefixes name one place: `out` and `out/` do, since
/// a prefix may carry a single trailing slash and means the same either way.
pub(crate) fn same_prefix(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

impl WritableSet {
    /// The set an amendment produces, in one place so the door that plans it
    /// and the fold that replays it can't read the same delta two ways.
    /// Removals go first, then additions append in the order given, skipping
    /// a prefix already present, so applying a delta twice changes nothing.
    /// The byte bound, lease, and unknown fields ride along untouched.
    pub(crate) fn amended(&self, added: &[String], removed: &[String]) -> WritableSet {
        let mut next = self.clone();
        next.prefixes
            .retain(|prefix| !removed.iter().any(|gone| same_prefix(prefix, gone)));
        for prefix in added {
            if !next.prefixes.iter().any(|have| same_prefix(have, prefix)) {
                next.prefixes.push(prefix.clone());
            }
        }
        next
    }

    /// What identifies the set a check judged. Order and a trailing slash
    /// don't change what a set permits, so they don't change its digest;
    /// the bound and the lease do. Unknown fields are left out, since they
    /// say nothing this binary enforces.
    pub(crate) fn digest(&self) -> String {
        let mut prefixes: Vec<&str> = self
            .prefixes
            .iter()
            .map(|prefix| prefix.trim_end_matches('/'))
            .collect();
        prefixes.sort_unstable();
        prefixes.dedup();
        fingerprint(&serde_json::json!({
            "prefixes": prefixes,
            "byte_bound": self.byte_bound,
            "lease_until": self.lease_until,
        }))
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.prefixes.is_empty() {
            return Err(invalid(
                "a writable set needs at least one path prefix; a byte bound alone declares nothing writable",
            ));
        }
        for prefix in &self.prefixes {
            if let Some(problem) = lexical_path_problem("writable prefix", prefix, true) {
                return Err(invalid(problem));
            }
        }
        Ok(())
    }

    pub(crate) fn contains_lexically(&self, normalized: &str) -> bool {
        self.prefixes.iter().any(|prefix| {
            if lexical_path_problem("writable prefix", prefix, true).is_some() {
                return false;
            }
            let prefix = prefix.trim_end_matches('/');
            normalized == prefix
                || normalized
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// Lexical half of the guard. The store measures the files themselves
    /// and adds what the filesystem said; nothing here trusts a caller-
    /// supplied total, and an empty list verifies nothing, so it fails.
    pub fn violations(&self, paths: &[String], byte_total: Option<u64>) -> Vec<String> {
        let mut violations = Vec::new();
        for prefix in &self.prefixes {
            if let Some(problem) = lexical_path_problem("writable prefix", prefix, true) {
                violations.push(problem);
            }
        }
        if self.prefixes.is_empty() {
            violations.push("the declared writable set has no prefixes".into());
        }
        if paths.is_empty() {
            violations.push(
                "no paths were listed, so the check verifies nothing and the finish door can't open over it".into(),
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        for path in paths {
            if !seen.insert(path) {
                violations.push(format!("{path} is listed more than once"));
                continue;
            }
            if let Some(problem) = lexical_path_problem("path", path, false) {
                violations.push(problem);
                continue;
            }
            if !self.contains_lexically(path) {
                violations.push(format!(
                    "{path} is outside the declared writable set [{}]",
                    self.prefixes.join(", ")
                ));
            }
        }
        match (self.byte_bound, byte_total) {
            (Some(bound), Some(total)) if total > bound => violations.push(format!(
                "declared outputs total {total} bytes, over the {bound} byte bound"
            )),
            (Some(bound), None) => violations.push(format!(
                "the declared outputs weren't measured, so the {bound} byte bound can't be checked"
            )),
            _ => {}
        }
        violations
    }
}

/// Whether one lexical relative path is another, or sits under it.
pub(crate) fn path_within(path: &str, prefix: &str) -> bool {
    let path = path.trim_end_matches('/');
    let prefix = prefix.trim_end_matches('/');
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|r| r.starts_with('/'))
}

/// One build-output directory, distinct from a source prefix on purpose.
/// Nobody lists its files as declared outputs; the store walks it itself,
/// because a build tree is exactly the part a path list can't be trusted
/// to cover. The path is relative to the worktree root, which is the
/// beads directory's parent, so a committed repository store doesn't
/// carry one machine's home directory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildDirectory {
    pub path: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl BuildDirectory {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            extra: Map::new(),
        }
    }
}

/// The build trees one dispatch may fill, under one shared byte bound.
///
/// The bound is shared rather than per directory because the host cares
/// about the sum, and a lane that needs a bigger debug tree by shrinking
/// its release tree hasn't cost the disk anything. The check still
/// measures every directory separately, so the tree that ballooned gets
/// named. Declaring directories requires the bound: naming a build tree
/// without bounding it would record the bytes that matter and then let
/// them grow without limit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildOutput {
    pub directories: Vec<BuildDirectory>,
    /// Allocated bytes across every declared directory. Allocated, not
    /// apparent, because that's what the disk actually spent; the check
    /// records the apparent size beside it so a sparse file is visible.
    pub byte_bound: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl BuildOutput {
    pub fn paths(&self) -> Vec<&str> {
        self.directories.iter().map(|d| d.path.as_str()).collect()
    }

    pub(crate) fn validate(&self, writable: Option<&WritableSet>) -> Result<()> {
        if self.directories.is_empty() {
            return Err(invalid(
                "build output needs at least one directory; a byte bound alone declares no build tree",
            ));
        }
        if self.byte_bound == 0 {
            return Err(invalid(
                "build output needs a positive byte bound, because even an empty prepared directory spends blocks on itself and its marker",
            ));
        }
        for directory in &self.directories {
            if let Some(problem) = lexical_path_problem("build directory", &directory.path, false) {
                return Err(invalid(problem));
            }
        }
        // Nested or repeated trees would count the same blocks twice and
        // give recycling two owners for one directory.
        for (index, directory) in self.directories.iter().enumerate() {
            for other in &self.directories[index + 1..] {
                if path_within(&directory.path, &other.path)
                    || path_within(&other.path, &directory.path)
                {
                    return Err(invalid(format!(
                        "build directories {} and {} overlap, so their blocks would be counted twice",
                        directory.path, other.path
                    )));
                }
            }
        }
        // A build tree inside a source prefix is ordinary
        // (`ext/minibeads` writable, its `target` the build tree), and the
        // check refuses listed outputs inside it so nothing counts twice.
        // The reverse isn't ordinary: a source prefix inside, or equal to,
        // a build tree asks the store to treat regenerable output as the
        // deliverable.
        if let Some(set) = writable {
            for directory in &self.directories {
                for prefix in &set.prefixes {
                    if path_within(prefix, &directory.path) {
                        return Err(invalid(format!(
                            "writable prefix {prefix} sits inside build directory {}, so declared outputs and build output would be the same bytes",
                            directory.path
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// What a recorded measurement fails to prove, judged from the record
    /// alone. The finish door reruns this rather than trusting a passed
    /// bit, the same way it reruns the lexical half of the source check,
    /// so an old binary's check — which knows nothing about build output
    /// and records none — can't carry a finish here.
    pub(crate) fn check_problems(&self, check: Option<&BuildOutputCheck>) -> Vec<String> {
        let Some(check) = check else {
            return vec![
                "the recorded check carries no build-output measurement, so the declared build trees weren't measured"
                    .into(),
            ];
        };
        let mut problems = Vec::new();
        let measured: Vec<&str> = check.directories.iter().map(|d| d.path.as_str()).collect();
        if measured != self.paths() {
            problems.push(format!(
                "the recorded check measured [{}] and the dispatch declared [{}]",
                measured.join(", "),
                self.paths().join(", ")
            ));
        }
        if check.byte_bound != self.byte_bound {
            problems.push(format!(
                "the recorded check judged build output against {} bytes and the dispatch bound it at {}",
                check.byte_bound, self.byte_bound
            ));
        }
        let sum = check
            .directories
            .iter()
            .try_fold(0u64, |total, d| total.checked_add(d.allocated_bytes));
        if sum != Some(check.allocated_bytes) {
            problems
                .push("the recorded build-output total isn't the sum of its directories".into());
        }
        for directory in &check.directories {
            if !directory.present
                && (directory.allocated_bytes != 0 || directory.apparent_bytes != 0)
            {
                problems.push(format!(
                    "{} was recorded missing with bytes beside the absence",
                    directory.path
                ));
            }
        }
        if check.allocated_bytes > self.byte_bound {
            problems.push(build_over_bound(check));
        }
        problems
    }
}

/// The one spelling of an over-bound refusal, shared by the check that
/// records it and the finish door that rejudges the record, so the two
/// never name different numbers for the same measurement.
pub(crate) fn build_over_bound(check: &BuildOutputCheck) -> String {
    let per_directory: Vec<String> = check
        .directories
        .iter()
        .map(|d| format!("{} {} allocated bytes", d.path, d.allocated_bytes))
        .collect();
    format!(
        "build-output-over-bound: build output totals {} allocated bytes ({}) over the {} byte bound",
        check.allocated_bytes,
        per_directory.join(", "),
        check.byte_bound
    )
}

/// What the store measured in one build directory.
///
/// `allocated_bytes` is `st_blocks * 512` over the directory and
/// everything in it on Unix, deduplicated by device and inode so the
/// hardlinks cargo leaves between `deps/` and the final binary count
/// once. `apparent_bytes` sums regular-file lengths, which is what makes
/// a sparse file's claim visible beside the blocks it really spent. A
/// missing directory is `present: false` with zero bytes and a note,
/// never a silent pass.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildDirectoryMeasurement {
    pub path: String,
    pub present: bool,
    pub allocated_bytes: u64,
    pub apparent_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One check's build-output measurement, recorded in the journal beside
/// the source verdict so a finish, a counter, and a recycle plan all
/// read the same numbers instead of rescanning a tree under the lock.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildOutputCheck {
    pub directories: Vec<BuildDirectoryMeasurement>,
    pub allocated_bytes: u64,
    pub byte_bound: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// How an assignment entered the journal when core created the work first.
/// The field exists only inside [`BackfillFacts`], and it says the provenance
/// in the facts themselves rather than leaving a reader to infer it from
/// which optional fields happen to be present.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackfillProvenance {
    Backfilled,
}

/// What state the subject's core record was in when a coordinator backfilled
/// it. This deliberately isn't an assignment [`State`]: a listed lane may be
/// working or blocked, and an archived record doesn't say whether its work
/// finished, so asserting a journal state here would invent the fact the
/// backfill is supposed to leave unverified. The assignment itself starts
/// queued either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AssertedSubjectState {
    Listed,
    Archived,
}

impl AssertedSubjectState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Listed => "listed",
            Self::Archived => "archived",
        }
    }
}

impl fmt::Display for AssertedSubjectState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AssertedSubjectState {
    type Err = AssignmentError;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "listed" => Ok(Self::Listed),
            "archived" => Ok(Self::Archived),
            _ => Err(invalid(format!(
                "invalid asserted subject state {value:?}; expected listed or archived, which name the core record rather than a journal state a backfill can't verify"
            ))),
        }
    }
}

/// Evidence pointers a named act has to carry. At least one real, portable
/// pointer is the bar: an act with none asks later readers to trust a
/// conclusion whose grounds nobody recorded, and a blank or repeated pointer
/// only makes the list look longer than the evidence is.
pub(crate) fn validate_evidence_refs(what: &str, references: &[String]) -> Result<()> {
    if references.is_empty() {
        return Err(invalid(format!(
            "{what} needs at least one evidence pointer, because a person asserting what the journal didn't watch has to record what they read"
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for reference in references {
        if reference.trim().is_empty() {
            return Err(invalid(format!(
                "{what} carries a blank evidence pointer, which points at nothing"
            )));
        }
        if !seen.insert(reference) {
            return Err(invalid(format!(
                "{what} lists evidence pointer {reference:?} more than once"
            )));
        }
        check_portable_ref("evidence reference", reference)?;
    }
    Ok(())
}

/// Provenance for work core created before the journal knew about it.
///
/// The subject is a full [`Actor`] — registry, lane, and generation digest —
/// because a lane name alone can't tell the generations under it apart, and a
/// verified claim has to match all three. The store stamps `backfilled_by`
/// from the mutation's own actor, so the paperwork can't name somebody else,
/// and the subject never becomes the holder just because a coordinator wrote
/// the record down. That's the whole reason this isn't an ordinary dispatch
/// plus a claim.
///
/// The facts nest inside `created` rather than arriving as a new event kind.
/// An older binary captures `backfill` as an unknown field in the dispatch
/// facts, hashes it, and folds the assignment as queued, while a new kind
/// would read as `unreadable-event`, lose the assignment from its view, and
/// fence every mutation in the store. Preservation still isn't enforcement,
/// since that binary doesn't know the claim or automation bars beneath it;
/// the README names that gap exactly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackfillFacts {
    pub provenance: BackfillProvenance,
    pub backfilled_by: Actor,
    pub source: BackfillSource,
    pub subject: Actor,
    pub asserted_state: AssertedSubjectState,
    pub evidence_refs: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl BackfillFacts {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.source.as_str().trim().is_empty() {
            return Err(invalid(
                "a backfill needs a source naming where the coordinator learned what it asserts",
            ));
        }
        validate_evidence_refs("a backfill", &self.evidence_refs)
    }

    /// Why these facts can't substantiate a backfill in the fold, if they
    /// can't. The door checks this at admission, but a sealed event can
    /// still be hand-written, and the hash is unkeyed — so the fold asks
    /// again rather than holding automation over a record with no evidence.
    /// Absolute references stay readable here for the usual reason: reading
    /// never judges what the door refused to store.
    pub(crate) fn unsubstantiated(&self, actor: &Actor) -> Option<String> {
        if !self.backfilled_by.same_agent(actor) {
            return Some(format!(
                "the facts name {} as who backfilled it and the event's actor is {}",
                self.backfilled_by.label(),
                actor.label()
            ));
        }
        if self.source.as_str().trim().is_empty() {
            return Some("the facts name no source".into());
        }
        if self.evidence_refs.is_empty() || self.evidence_refs.iter().any(|r| r.trim().is_empty()) {
            return Some("the facts carry no evidence pointer".into());
        }
        None
    }
}

/// What a coordinator asserts at the backfill door. Provenance and who did
/// the backfilling aren't in here, because the store stamps both itself.
#[derive(Clone, Debug)]
pub struct BackfillRequest {
    pub subject: Actor,
    pub asserted_state: AssertedSubjectState,
    pub source: BackfillSource,
    pub evidence_refs: Vec<String>,
}

/// A person's decision that a backfilled record is accurate enough for
/// ordinary automation bars to apply again.
///
/// The decision changes no assignment state by itself. It doesn't finish an
/// archived lane, claim anything, or collect outputs; it only lifts the hold
/// a backfill starts under, after which the ordinary claim, finish, and
/// recycling guards still have to pass on their own facts. The record rides
/// in an `evidence-added` payload rather than a new event kind for the same
/// older-binary reason the backfill facts nest in `created`, but the fold
/// doesn't treat it as an ordinary growing record: a decision is authority,
/// so a merge quarantines one written under a claim that didn't stand.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BackfillDecision {
    pub decided_by: Actor,
    pub reason: String,
    pub evidence_refs: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl BackfillDecision {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.reason.trim().is_empty() {
            return Err(invalid(
                "a backfill decision needs a reason, because lifting the hold is a person's judgment and later readers need to know what settled it",
            ));
        }
        validate_evidence_refs("a backfill decision", &self.evidence_refs)
    }

    pub(crate) fn unsubstantiated(&self, actor: &Actor) -> Option<String> {
        if !self.decided_by.same_agent(actor) {
            return Some(format!(
                "the decision names {} and the event's actor is {}",
                self.decided_by.label(),
                actor.label()
            ));
        }
        if self.reason.trim().is_empty() {
            return Some("the decision gives no reason".into());
        }
        if self.evidence_refs.is_empty() || self.evidence_refs.iter().any(|r| r.trim().is_empty()) {
            return Some("the decision carries no evidence pointer".into());
        }
        None
    }
}

/// The dispatch facts carried by `created`. There's no topic key, successor,
/// reuse flag, or donation field, and the door refuses those keys by name in
/// raw input so unknown-field capture can't smuggle them in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DispatchFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_ref: Option<TaskRef>,
    pub partition: PartitionId,
    #[serde(default = "default_role")]
    pub role: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<AssignmentId>,
    #[serde(default)]
    pub retention: Retention,
    /// Standing is separate from retention: a standing lane can still hold
    /// ephemeral assignments, and a pinned assignment isn't a standing lane.
    #[serde(default)]
    pub standing: bool,
    #[serde(default)]
    pub fresh_session: FreshSession,
    #[serde(default)]
    pub deliverables_owned: Vec<DeliverableId>,
    #[serde(default)]
    pub continued_deliverables: Vec<DeliverableContinuation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writable_set: Option<WritableSet>,
    /// Build trees this dispatch may fill, bounded together. Absent on
    /// every record written before they existed, and skipped when absent,
    /// so old records keep their exact bytes and fold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_output: Option<BuildOutput>,
    #[serde(default)]
    pub allocations: Vec<AllocationId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocation_lease_until: Option<Timestamp>,
    #[serde(default)]
    pub dependencies: Vec<AssignmentId>,
    /// Provenance when core created the work before the journal knew it.
    /// Only the backfill door writes this, and an ordinary dispatch carrying
    /// one refuses rather than dressing itself up as a named act. Absent on
    /// every ordinary record and skipped when absent, so old records and old
    /// views keep their exact shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backfill: Option<BackfillFacts>,
    /// The outputs this dispatch may export, by name, kind, and
    /// slot-relative path. The export door collects only these, so this
    /// list is the one record of what may leave the slot; anything else
    /// stays behind and dies with it. Skipped while empty, so a record
    /// written before outputs existed keeps its exact shape, and an
    /// older binary captures the field as unknown rather than enforcing
    /// it (the exported event itself is a new kind, which fences that
    /// binary instead).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<DeclaredOutput>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_role() -> String {
    "worker".into()
}

impl DispatchFacts {
    pub fn new(partition: PartitionId, role: impl Into<String>) -> Self {
        Self {
            task_ref: None,
            partition,
            role: role.into(),
            summary: String::new(),
            parent: None,
            retention: Retention::Ephemeral,
            standing: false,
            fresh_session: FreshSession::Fresh,
            deliverables_owned: Vec::new(),
            continued_deliverables: Vec::new(),
            writable_set: None,
            build_output: None,
            allocations: Vec::new(),
            allocation_lease_until: None,
            dependencies: Vec::new(),
            backfill: None,
            outputs: Vec::new(),
            extra: Map::new(),
        }
    }
    pub fn has_disk_declarations(&self) -> bool {
        self.writable_set.is_some() || self.build_output.is_some() || !self.allocations.is_empty()
    }
    pub(crate) fn validate(&self) -> Result<()> {
        if self.role.trim().is_empty() {
            return Err(invalid("a dispatch needs a role"));
        }
        // Before any disk preparation, because the store validates the
        // facts before it creates an allocation or marks a build tree: a
        // refused evidence pointer shouldn't leave a directory behind.
        if let Some(backfill) = &self.backfill {
            backfill.validate()?;
        }
        if let Some(set) = &self.writable_set {
            set.validate()?;
        }
        if let Some(build) = &self.build_output {
            build.validate(self.writable_set.as_ref())?;
        }
        outputs::validate_declared(&self.outputs, self.build_output.as_ref())?;
        match (self.fresh_session, self.continued_deliverables.is_empty()) {
            (FreshSession::RevivalSameDeliverable, true) => Err(invalid(
                "revival is only for the same recorded deliverable, so a revival dispatch must name the continued deliverable and its previous assignment",
            )),
            (FreshSession::Fresh, false) => Err(invalid(
                "continuing a deliverable is a revival and must be recorded as one; a fresh dispatch doesn't carry continued deliverables",
            )),
            _ => Ok(()),
        }
    }
}

/// The mutable claim. The claim file is the current authority and only
/// changes under the store lock; events keep its history. Releasing a claim
/// clears the holder but keeps the generation, because the generation is the
/// fence that keeps a superseded session from moving the assignment later.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Claim {
    pub schema: String,
    pub assignment_id: AssignmentId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<Actor>,
    pub generation: ClaimGeneration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<Timestamp>,
    pub op_id: OpId,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Claim {
    pub fn is_active(&self) -> bool {
        self.holder.is_some()
    }
    pub fn is_expired(&self, at: Timestamp) -> bool {
        self.is_active() && self.until.is_some_and(|until| at >= until)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub evidence_id: EvidenceId,
    pub kind: EvidenceKind,
    #[serde(default)]
    pub reference: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<EvidenceId>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeliverableHead {
    pub head: String,
    #[serde(default)]
    pub note: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Deliverable {
    pub deliverable_id: DeliverableId,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub heads: Vec<DeliverableHead>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MessagePurpose {
    Brief,
    BlockerAnswer,
    Revocation,
    Report,
}

impl FromStr for MessagePurpose {
    type Err = AssignmentError;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "brief" => Ok(Self::Brief),
            "blocker-answer" => Ok(Self::BlockerAnswer),
            "revocation" => Ok(Self::Revocation),
            "report" => Ok(Self::Report),
            _ => Err(invalid(format!(
                "invalid message purpose {value:?}; expected brief, blocker-answer, revocation, or report"
            ))),
        }
    }
}

/// A link to mail that lives elsewhere. Shared ids plus durable inboxes let a
/// roster query join the two, and recovery replays the outbox without
/// resending a message whose id is already linked.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LinkedMessage {
    pub inbox_id: InboxId,
    pub message_id: MessageId,
    pub purpose: MessagePurpose,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuardStatus {
    Passed,
    Failed,
    /// The prototype couldn't check this honestly. It records the pointer and
    /// who holds it, and never calls it passed.
    Unverified,
    NotApplicable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Guard {
    pub name: String,
    pub status: GuardStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<String>,
    #[serde(default)]
    pub detail: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// What a worker claims at the finish door. Validation is pointers, not
/// outcomes, because a pointer can be checked later and a claimed outcome
/// can't.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FinishRequest {
    #[serde(default)]
    pub deliverables: Vec<DeliverableId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub non_code_output: Option<String>,
    #[serde(default)]
    pub handoff_ref: String,
    #[serde(default)]
    pub validation_refs: Vec<String>,
    #[serde(default)]
    pub declared_outputs_collected: bool,
    #[serde(default)]
    pub summary: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reachability {
    Alive,
    Dead,
    Unknown,
}

impl FromStr for Reachability {
    type Err = AssignmentError;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "alive" => Ok(Self::Alive),
            "dead" => Ok(Self::Dead),
            "unknown" => Ok(Self::Unknown),
            _ => Err(invalid(format!(
                "invalid reachability {value:?}; expected alive, dead, or unknown"
            ))),
        }
    }
}

impl fmt::Display for Reachability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Alive => "alive",
            Self::Dead => "dead",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimerPolicy {
    pub after_seconds: u64,
    pub action: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BlockedClaim {
    /// The named actor who can unblock this, not a vague dependency.
    pub actor_needed: String,
    pub need: String,
    pub reachability: Reachability,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timer: Option<TimerPolicy>,
    #[serde(default)]
    pub summary: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WaitingClaim {
    pub event_id: WaitEventId,
    #[serde(default)]
    pub summary: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The accepted or refused finish claim kept in history for one epoch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FinishRecord {
    pub request: FinishRequest,
    pub guards: Vec<Guard>,
    pub actor: Actor,
    pub recorded_at: Timestamp,
}

/// One typed event payload. Named transitions carry the verbs the table
/// governs, and `state-changed` covers the intermediate moves.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "kebab-case")]
pub enum EventKind {
    Created {
        facts: Box<DispatchFacts>,
        task_ref_present_at_dispatch: bool,
        /// Build directories dispatch itself prepared and marked, as
        /// opposed to trees that already held bytes. Recycling needs this
        /// journal record beside the marker, because a marker planted
        /// later from committed config values isn't ownership. Absent on
        /// records written before the decision was recorded, and those
        /// trees are kept rather than trusted on a marker alone.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        prepared_build_directories: Vec<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    DependencyAdded {
        blocker: AssignmentId,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    DependencyRemoved {
        blocker: AssignmentId,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Claimed {
        claim: Box<Claim>,
        to_state: Option<State>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    ClaimRenewed {
        until: Timestamp,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    ClaimReleased {
        to_state: Option<State>,
        reason: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    ClaimTakenOver {
        claim: Box<Claim>,
        previous_generation: ClaimGeneration,
        previous_holder: Option<Box<Actor>>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    StateChanged {
        from: State,
        to: State,
        reason: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    EvidenceAdded {
        evidence: Evidence,
        /// A coordinator's decision lifting a backfill hold, when this
        /// evidence records one. Nested in a kind that already existed, so
        /// an older binary captures it as an unknown payload field — hashed
        /// and preserved — instead of quarantining the event. The evidence
        /// record beside it keeps the decision readable as history either
        /// way, and an ordinary evidence intent can't carry the field at
        /// all, which keeps the offline outbox out of this door.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backfill_decision: Option<BackfillDecision>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    DeliverableAdded {
        deliverable: Deliverable,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    DeliverableHeadAdded {
        deliverable_id: DeliverableId,
        head: DeliverableHead,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    WritableSetChecked {
        paths: Vec<String>,
        violations: Vec<String>,
        byte_total: Option<u64>,
        passed: bool,
        /// The build trees the same check measured. Nested in the event
        /// kind that already existed, rather than a new kind, so an older
        /// binary captures it as an unknown payload field — hashed and
        /// preserved — instead of quarantining the event as unreadable.
        /// It won't enforce what it preserved, though; the README says
        /// exactly where that line falls.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build_output: Option<BuildOutputCheck>,
        /// Violations owned by the source guard, typed as their own list.
        /// Splitting the combined `violations` by a string prefix let a
        /// writable prefix spelled `build-output/` hide its own failures
        /// from both guards. Absent on older checks, whose violations the
        /// finish door charges conservatively instead of guessing.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_violations: Option<Vec<String>>,
        /// Violations owned by the build-output guard.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build_violations: Option<Vec<String>>,
        /// Digest of the writable set this check judged against
        /// ([`WritableSet::digest`]). An amendment changes the set, and the
        /// finish door counts a check as current only when it judged the set
        /// now in force, so a verdict from before an amendment can't carry a
        /// finish whichever machine wrote it or in what order the journal
        /// folds. Absent on checks from before amendments existed and on
        /// build-output-only assignments, which have no source set to amend.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        judged_set: Option<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    FinishClaimed {
        request: FinishRequest,
        guards: Vec<Guard>,
        accepted: bool,
        refusals: Vec<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    BlockedClaimed {
        claim: BlockedClaim,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    WaitingClaimed {
        claim: WaitingClaim,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    ConflictRecorded {
        name: String,
        detail: String,
        holder: Option<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// A coordinator's choice between claims that compete for one claim
    /// generation from divergent lineages. `sequence` names the earliest
    /// contender for people; it doesn't identify the group, because
    /// sequence is store-global and unrelated work offsets it freely.
    /// The winner and loser event ids identify the group instead. The
    /// fold replays the winner's lineage and then fences every token from
    /// before the merge at `generation`.
    MergeConflictResolved {
        sequence: Sequence,
        winner_event_id: EventId,
        winner_op_id: OpId,
        loser_event_ids: Vec<EventId>,
        generation: ClaimGeneration,
        until: Timestamp,
        reason: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    MessageLinked {
        message: LinkedMessage,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// A coordinator's change to the source prefixes a lane may write,
    /// recorded as the delta it made rather than the set it produced.
    ///
    /// A new kind rather than a field nested in an old one, on purpose. An
    /// older binary that merely preserved the amendment would keep judging
    /// finishes against the creation-time set: it would go on refusing the
    /// path a widening was meant to free, and it would accept the path a
    /// narrowing was meant to shut. An older binary meets an unreadable
    /// kind instead, which fences every mutation on the store by name, and
    /// that is the safe answer for an event that moves authority.
    ///
    /// Deltas keep concurrent amendments from one base from contradicting
    /// each other: each door refuses to remove a prefix its own view lacks,
    /// so two machines can't disagree about the same spelling, and what they
    /// add and remove composes in either order.
    WritableSetAmended {
        /// Prefixes this amendment put into the set, in the spelling given.
        added: Vec<String>,
        /// Prefixes this amendment took out, matched ignoring one trailing
        /// slash.
        removed: Vec<String>,
        reason: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Reopened {
        reason: String,
        /// Build directories reopening prepared afresh, for the same
        /// reason `created` records its own: the marker alone isn't the
        /// ownership record.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        prepared_build_directories: Vec<String>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Closed {
        reason: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Released {
        reason: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Abandoned {
        reason: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Recycled {
        removed: Vec<AllocationId>,
        kept: Vec<String>,
        /// Build trees this recycle evicted, with the bytes each held
        /// just before removal. An absent tree records zero, which is
        /// the eviction accounting catching up with the disk.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        build_output_removed: Vec<BuildDirectoryMeasurement>,
        /// Build trees a coordinator explicitly kept, with their cost.
        /// Kept bytes stay in counters and doctor until eviction; they
        /// aren't offered to another assignment, because there's no
        /// warm pool here.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        build_output_kept: Vec<BuildDirectoryMeasurement>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// The frame of one export operation, admitted before the channel
    /// collects a byte. A call that crashes or vanishes mid-export
    /// returns nothing, so the frame is what lets a later
    /// `export_status(operation_id)` name the assignment, the declared
    /// outputs, and the rescue requirement beside whatever objects
    /// actually landed. The event's own operation is the export's
    /// operation, which spends that id in the journal's one namespace.
    OutputExportStarted {
        operation: Box<ExportOperation>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// The reaper's proof that a required rescue had nothing to carry:
    /// HEAD, its remote-branch comparison, a clean porcelain status
    /// captured after quiesce, and zero unpushed refs and stash entries.
    /// It belongs to the one attempt that carried it, and that attempt's
    /// status reading is the only later answer it can settle.
    OutputExportRescueProvenEmpty {
        operation_id: OpId,
        empty_rescue: Box<EmptyRescue>,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// One declared output that read back from its destination, with its
    /// provenance. A new kind rather than a field nested in an old one,
    /// for the amendment's reason: an older binary that merely preserved
    /// an export would count no quota, honor no citation, and recycle a
    /// slot over bytes it couldn't see, so it meets an unreadable kind
    /// and fences mutations by name instead. One event per output is
    /// what lets a partial export stand as history, and a fresh attempt
    /// deduplicates an object only after its destination reads the hash
    /// back; `operation_id` is that top-level operation, and the event's
    /// own operation derives from it and the output.
    OutputExported {
        output: Box<ExportedOutput>,
        operation_id: OpId,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// An expired output a prune proved gone. Expiry alone writes
    /// nothing and frees nothing, because expired bytes count until
    /// they're provably gone; this event is that proof's record.
    OutputPruned {
        output_id: OutputId,
        sha256: String,
        destination: OutputDestination,
        operation_id: OpId,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// This assignment pointing at another's exported item, for example
    /// a review citing evidence. The item's expiry waits while the
    /// citing record is live.
    OutputCited {
        citation: OutputCitation,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    /// A coordinator raising one lane's output bound, with the bound
    /// that stood and the reason. A new kind rather than a config edit,
    /// because the raise is history a lane and a later reader both need,
    /// and an older binary that merely preserved it would go on refusing
    /// exports the coordinator already freed. It isn't a growing record
    /// either: exported bytes are facts, while a bound is authority, so
    /// a raise written under a claim that didn't stand quarantines with
    /// the other coordinator verbs.
    OutputLaneBoundRaised {
        owner: OwnerRecordRef,
        previous_bound_bytes: u64,
        bound_bytes: u64,
        reason: String,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
}

impl EventKind {
    /// Typed references this event would store. Prose isn't judged here,
    /// and neither is a writable-set violation, since recording the path
    /// a check refused is that event's whole job.
    pub(crate) fn check_refs(&self) -> Result<()> {
        match self {
            Self::Created { facts, .. } => facts.backfill.as_ref().map_or(Ok(()), |backfill| {
                validate_evidence_refs("a backfill", &backfill.evidence_refs)
            }),
            Self::EvidenceAdded {
                evidence,
                backfill_decision,
                ..
            } => {
                evidence.check_refs()?;
                backfill_decision.as_ref().map_or(Ok(()), |decision| {
                    validate_evidence_refs("a backfill decision", &decision.evidence_refs)
                })
            }
            Self::DeliverableAdded { deliverable, .. } => deliverable.check_refs(),
            Self::DeliverableHeadAdded { head, .. } => {
                check_portable_ref("deliverable head", &head.head)
            }
            Self::FinishClaimed { request, .. } => request.check_refs(),
            Self::OutputExportStarted { operation, .. } => {
                check_portable_ref("export operation commit", operation.commit.as_str())?;
                check_portable_ref("export operation owner record", operation.owner.as_str())
            }
            Self::OutputExportRescueProvenEmpty { empty_rescue, .. } => {
                check_portable_ref("empty rescue head", empty_rescue.head.as_str())?;
                check_portable_ref("empty rescue upstream", empty_rescue.upstream.as_str())
            }
            Self::OutputExported { output, .. } => {
                check_portable_ref("exported output commit", output.commit.as_str())?;
                check_portable_ref("exported output owner record", output.owner.as_str())
            }
            Self::OutputLaneBoundRaised { owner, .. } => {
                check_portable_ref("raised lane owner record", owner.as_str())
            }
            _ => Ok(()),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Created { .. } => "created",
            Self::DependencyAdded { .. } => "dependency-added",
            Self::DependencyRemoved { .. } => "dependency-removed",
            Self::Claimed { .. } => "claimed",
            Self::ClaimRenewed { .. } => "claim-renewed",
            Self::ClaimReleased { .. } => "claim-released",
            Self::ClaimTakenOver { .. } => "claim-taken-over",
            Self::StateChanged { .. } => "state-changed",
            Self::EvidenceAdded { .. } => "evidence-added",
            Self::DeliverableAdded { .. } => "deliverable-added",
            Self::DeliverableHeadAdded { .. } => "deliverable-head-added",
            Self::WritableSetChecked { .. } => "writable-set-checked",
            Self::FinishClaimed { .. } => "finish-claimed",
            Self::BlockedClaimed { .. } => "blocked-claimed",
            Self::WaitingClaimed { .. } => "waiting-claimed",
            Self::ConflictRecorded { .. } => "conflict-recorded",
            Self::MergeConflictResolved { .. } => "merge-conflict-resolved",
            Self::MessageLinked { .. } => "message-linked",
            Self::WritableSetAmended { .. } => "writable-set-amended",
            Self::Reopened { .. } => "reopened",
            Self::Closed { .. } => "closed",
            Self::Released { .. } => "released",
            Self::Abandoned { .. } => "abandoned",
            Self::Recycled { .. } => "recycled",
            Self::OutputExportStarted { .. } => "output-export-started",
            Self::OutputExportRescueProvenEmpty { .. } => "output-export-rescue-proven-empty",
            Self::OutputExported { .. } => "output-exported",
            Self::OutputPruned { .. } => "output-pruned",
            Self::OutputCited { .. } => "output-cited",
            Self::OutputLaneBoundRaised { .. } => "output-lane-bound-raised",
        }
    }
}

/// The event envelope. `sequence` comes from the serializer under the lock
/// and is absent while an intent sits in the outbox. `recorded_at` is for
/// people; the fold never orders by it, so skewed clocks change nothing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub schema: String,
    pub event_id: EventId,
    pub op_id: OpId,
    /// Hash of the operation's intent, which excludes the clock. A retry at a
    /// later time still matches, and a different payload doesn't.
    pub op_fingerprint: String,
    pub assignment_id: AssignmentId,
    pub epoch: Epoch,
    pub claim_generation: ClaimGeneration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<Sequence>,
    /// The heads of this assignment's journal when the serializer admitted
    /// the event: what the writer had actually seen. Sequence can't carry
    /// this, since it's store-global and one unrelated dispatch offsets it,
    /// so competing claims and the lineage under each one are causal facts
    /// here rather than sequence coincidences. `None` marks an event
    /// written before predecessors were recorded, which is different from
    /// `Some(vec![])`, the first event of an assignment that saw nothing.
    /// An older binary captures the field as an unknown envelope field and
    /// its hash covers it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causal_predecessors: Option<Vec<EventId>>,
    pub actor: Actor,
    pub recorded_at: Timestamp,
    pub transition_table_hash: String,
    pub event: EventKind,
    pub hash: String,
    /// Unknown envelope fields from a known schema version. Nested structs
    /// and payloads each keep their own, and forbidden keys never land in
    /// any of them, because the door refuses those by name and the fold
    /// quarantines a hand-edited one at any depth.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Event {
    pub fn compute_hash(&self) -> Result<String> {
        Ok(canonical_hash(&serde_json::to_value(self)?))
    }
    pub fn seal(&mut self) -> Result<()> {
        self.hash = String::new();
        self.hash = self.compute_hash()?;
        Ok(())
    }
}

/// A JSON value rebuilt with object keys sorted at every depth.
///
/// This is the guard a Cargo.toml pin can't be. Cargo has no way to pin
/// `serde_json`'s preserve_order feature off — feature unification means
/// any future dependency could turn it on — so canonical order can't rest
/// on whichever map serde_json happens to be built with. Sorting here
/// gives the same bytes either way, and those bytes are the ones the
/// sorted map already produced, so no existing hash moves.
fn canonical_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = Map::new();
            for key in keys {
                out.insert(key.clone(), canonical_value(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_value).collect()),
        other => other.clone(),
    }
}

/// The compact canonical encoding every hash and fingerprint covers.
pub(crate) fn canonical_json(value: &Value) -> String {
    serde_json::to_string(&canonical_value(value)).unwrap_or_default()
}

/// Canonical SHA-256 of a JSON value without its `hash` field. Unknown
/// fields at any depth are still in the value when a stored record is
/// re-serialized for this, which is what makes editing one break the hash.
pub fn canonical_hash(value: &Value) -> String {
    let mut value = value.clone();
    if let Value::Object(map) = &mut value {
        map.remove("hash");
    }
    sha256_hex(canonical_json(&value).as_bytes())
}

pub(crate) fn fingerprint(value: &Value) -> String {
    sha256_hex(canonical_json(value).as_bytes())
}

/// An unknown field beside `kind` and `payload`, if the wrapper carries one.
///
/// Serde's adjacently tagged enum has nowhere to put such a field, and
/// `deny_unknown_fields` on the enum would refuse the payload's captured
/// fields along with it, so the readers check the raw JSON at this one
/// level and refuse by name. Everything inside the payload is captured.
pub(crate) fn unknown_tag_field(value: &Value) -> Option<String> {
    value.as_object().and_then(|map| {
        let mut keys: Vec<&String> = map
            .keys()
            .filter(|key| key.as_str() != "kind" && key.as_str() != "payload")
            .collect();
        keys.sort();
        keys.first().map(|key| (*key).clone())
    })
}

/// Refuse a `kind`/`payload` wrapper carrying a field it can't keep.
pub fn refuse_unknown_tag_fields(value: &Value, level: &str) -> Result<()> {
    match unknown_tag_field(value) {
        Some(key) => Err(conflict(
            "unknown-field",
            format!(
                "{level} carries unknown field {key:?} beside `kind` and `payload`, and that wrapper is the one level that can't carry it through a rewrite; move it inside the payload, where unknown fields are captured, or use a schema version that defines it"
            ),
        )),
        None => Ok(()),
    }
}

/// Exact names, plus stems the normalized key may not contain anywhere.
/// An exact list alone left the plurals and `_id` forms open — `topic_keys`,
/// `successor_assignment_id`, `cache_donation`, `warm_pool`, `donated`, and
/// `reuse_request` all sailed through — and a denylist that needs every
/// spelling enumerated will always miss the next one. The stems name the
/// concepts themselves, so a key carrying one is reuse planning whatever
/// it's decorated with.
const FORBIDDEN_KEYS: &[&str] = &["topic"];
const FORBIDDEN_STEMS: &[&str] = &[
    "topickey",
    "successor",
    "reuse",
    "donat",
    "warmcache",
    "warmpool",
];

pub fn forbidden_key(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let normalized: String = key
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                if FORBIDDEN_KEYS.contains(&normalized.as_str())
                    || FORBIDDEN_STEMS.iter().any(|stem| normalized.contains(stem))
                {
                    return Some(key.clone());
                }
                if let Some(found) = forbidden_key(child) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(forbidden_key),
        _ => None,
    }
}

pub fn refuse_forbidden_keys(value: &Value) -> Result<()> {
    match forbidden_key(value) {
        Some(key) => Err(AssignmentError::ForbiddenKey { key }),
        None => Ok(()),
    }
}

/// The version after the slash in a schema name, if it's one of ours.
pub(crate) fn schema_version(schema: &str, family: &str) -> Option<u64> {
    schema.strip_prefix(family)?.strip_prefix('/')?.parse().ok()
}

pub(crate) fn check_schema(
    schema: &str,
    family: &str,
    understood: &'static str,
    location: &str,
) -> Result<()> {
    match schema_version(schema, family) {
        Some(1) => Ok(()),
        Some(_) | None => Err(AssignmentError::NewerSchema {
            schema: schema.to_owned(),
            location: location.to_owned(),
            understood,
        }),
    }
}
