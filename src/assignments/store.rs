//! Storage and the door: every mutation that claims, edges, sequences, or
//! admits an offline intent runs under the store's existing coarse lock.
//!
//! The journal is the history and the claim file is the current claim
//! authority. A crash between the event append and the claim write leaves a
//! readable store whose doctor names the lagging projection, and the next
//! mutation repairs the projection from the journal before it admits
//! anything, so a lagging claim file can't hand out a second claim.

use super::build::{
    build_marker_value, has_own_build_marker, measure_build_output, walk_build_directory,
    BuildWalk, BUILD_MARKER,
};
use super::fold::would_cycle;
use super::walk::{SectionKind, WalkBudget, WalkLimits};
use super::*;
use crate::lock::Lock;
use crate::transaction::atomic_write;
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The identity every mutation carries: an operation id for idempotency, the
/// actor, an injected clock reading, and optionally the claim generation the
/// caller believes it holds.
#[derive(Clone, Debug)]
pub struct Mutation {
    pub op_id: OpId,
    pub actor: Actor,
    pub at: Timestamp,
    pub expected_claim_generation: Option<ClaimGeneration>,
    /// Unknown envelope fields an offline intent carried, so flush puts
    /// them on the event it admits instead of dropping them with the file.
    pub(crate) event_extra: Map<String, Value>,
    /// Flush replaying a queued intent. A direct mutation under an
    /// operation id the outbox already holds is refused, because the id is
    /// one namespace across the journal, the observations, and the queue;
    /// the replay of the queued intent itself is the one writer allowed to
    /// use it.
    pub(crate) via_outbox: bool,
}

impl Mutation {
    pub fn new(op_id: OpId, actor: Actor, at: Timestamp) -> Self {
        Self {
            op_id,
            actor,
            at,
            expected_claim_generation: None,
            event_extra: Map::new(),
            via_outbox: false,
        }
    }
    pub fn expecting(mut self, generation: ClaimGeneration) -> Self {
        self.expected_claim_generation = Some(generation);
        self
    }
}

#[derive(Clone, Debug)]
pub struct InitRequest {
    pub partition: PartitionId,
    pub at: Timestamp,
    pub op_id: Option<OpId>,
    pub scratch_root: Option<PathBuf>,
    pub lane_exemptions: Vec<LaneExemption>,
    /// The output tree, cold home, and quotas, if this store exports.
    /// A re-init can add them to a store that lacks them; it can't move
    /// the roots or change a quota, because provenance locators are
    /// relative to them and a lane's bound moves only as a coordinator's
    /// recorded raise.
    pub outputs: Option<OutputsConfig>,
}

/// What one `init` call did, so its receipt can't claim more than it wrote.
/// `added` names the config a re-init merged into a store that lacked it,
/// in the order the receipt should read it, and stays empty when the store
/// was created here or nothing changed.
#[derive(Clone, Debug, Serialize)]
pub struct InitOutcome {
    pub config: Config,
    pub created: bool,
    pub added: Vec<String>,
}

/// The exemptions one request really declares. An exemption repeated the
/// same way counts once, while a lane declared as both coordinator and
/// standing keeps both declarations, because the kinds say why a lane is
/// exempt and nothing makes those reasons exclusive.
fn declared_exemptions(requested: Vec<LaneExemption>) -> Vec<LaneExemption> {
    let mut declared: Vec<LaneExemption> = Vec::new();
    for exemption in requested {
        if !declared.contains(&exemption) {
            declared.push(exemption);
        }
    }
    declared
}

#[derive(Clone, Debug, Serialize)]
pub struct ReportOutcome {
    pub kind: String,
    pub accepted: bool,
    pub refusals: Vec<String>,
    /// The `DONE:` / `BLOCKED:` line for prose channels, generated from the
    /// typed record. Prose typed by hand moves nothing.
    pub projection: String,
    pub event_id: EventId,
    pub assignment: AssignmentView,
}

#[derive(Clone, Debug, Serialize)]
pub struct DoctorReport {
    pub partition: PartitionId,
    pub assignments: usize,
    pub events: usize,
    /// Readable capacity, attention, handoff, and coverage observations.
    #[serde(default)]
    pub observations: usize,
    /// Offline intents waiting for `outbox flush`, unreadable outbox files
    /// included. Not a count of queued assignments.
    pub outbox: usize,
    pub conflicts: Vec<Conflict>,
    /// Recorded build bytes per assignment, read from the journal rather
    /// than rescanned: doctor runs under the store lock, and a health
    /// check shouldn't hold every claim while it walks a target tree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_output: Vec<BuildOutputSummary>,
    pub notes: Vec<String>,
}

/// One declared build tree as counters and doctor can honestly show it.
/// `allocated_bytes` stays absent while nobody has measured the tree,
/// because unmeasured isn't zero, and a kept tree keeps charging its
/// recorded cost until eviction.
#[derive(Clone, Debug, Serialize)]
pub struct BuildDirectorySummary {
    pub path: String,
    /// unmeasured, present, missing, kept, or recycled.
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allocated_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BuildOutputSummary {
    pub assignment_id: AssignmentId,
    pub state: State,
    pub byte_bound: u64,
    /// The sum, once every directory has a recorded number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allocated_bytes: Option<u64>,
    pub directories: Vec<BuildDirectorySummary>,
}

impl DoctorReport {
    /// Live trouble, as opposed to history. A duplicate claim the door
    /// refused last week stays in the conflict list, because that's the
    /// record, but it shouldn't make the store unhealthy forever. A merged
    /// sequence is history in the same way: the fold names the merge, and
    /// whatever in it actually needs a person — competing claims, a cycle,
    /// an event that couldn't apply — carries its own live conflict.
    pub fn needs_attention(&self) -> bool {
        self.conflicts.iter().any(|c| {
            !matches!(
                c.name.as_str(),
                "duplicate-claim"
                    | "stale-claim"
                    | "claim-refused"
                    | "offline-conflict"
                    | "duplicate-sequence"
                    // A settled merge leaves these behind on purpose: the
                    // losing lineage stays in the journal and in the list,
                    // and a duplicate resolution already lost to one that
                    // stands. Neither needs a person forever.
                    | "merge-quarantined-event"
                    | "duplicate-merge-resolution"
            )
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ReadyDuration {
    pub assignment_id: AssignmentId,
    pub ready_at: Timestamp,
    pub claimed_at: Timestamp,
    pub seconds: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Counters {
    pub partition: PartitionId,
    pub states: BTreeMap<String, usize>,
    pub ready_to_claim: Vec<ReadyDuration>,
    pub partition_handoffs: u64,
    pub duplicate_claim_refusals: u64,
    pub stale_claim_refusals: u64,
    pub other_claim_refusals: u64,
    pub finish_refusals: u64,
    pub offline_conflicts: u64,
    /// Assignments frozen on competing claims from a merge, right now.
    pub merge_claim_conflicts: usize,
    /// Resolutions coordinators have recorded in the journal.
    pub merge_resolutions: u64,
    pub outbox_queued: usize,
    /// Recorded build bytes per assignment, kept bytes included until
    /// eviction. History supports this one; no tree gets rescanned.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_output: Vec<BuildOutputSummary>,
    /// The D50 counters with windows, denominators, and threshold
    /// verdicts. Insufficient data is a verdict here, never a zero.
    pub d50: D50Counters,
    /// What history can't tell us yet, named instead of estimated: the
    /// D50 counters whose evidence doesn't span their window.
    pub unavailable: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct FlushReport {
    pub admitted: Vec<String>,
    pub conflicts: Vec<String>,
    pub kept: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PruneReport {
    pub dry_run: bool,
    pub closed_before: Timestamp,
    pub candidates: Vec<AssignmentId>,
    pub note: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecycleEntry {
    pub allocation_id: AllocationId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    pub action: String,
    pub reasons: Vec<String>,
    /// Digest of the directory itself — identity, marker bytes, and every
    /// entry's contents — so a plan hash can't outlive the data it planned
    /// over. Absent when there was nothing readable to digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

/// What a plan would do with one declared build tree. It rides beside
/// the allocation entries rather than inside them, so a plan for an
/// assignment with no build output keeps the shape it always had.
#[derive(Clone, Debug, Serialize)]
pub struct RecycleBuildEntry {
    /// The declared directory, relative to the worktree root.
    pub directory: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// remove, absent, or keep.
    pub action: String,
    /// The coordinator asked to keep this tree, as opposed to a keep
    /// the plan forced. Only the asked-for kind records a cost.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_keep: bool,
    pub reasons: Vec<String>,
    /// Metadata digest of the tree and its marker's bytes, so execution
    /// can tell whether it's still the tree the plan covered without
    /// reading gigabytes under the lock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// The tree as planned, which is the cost an explicit keep records
    /// and the bytes an eviction reports.
    pub measurement: BuildDirectoryMeasurement,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecyclePlan {
    pub assignment_id: AssignmentId,
    pub state: State,
    pub safe: bool,
    pub plan_hash: String,
    pub entries: Vec<RecycleEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_output: Vec<RecycleBuildEntry>,
    pub note: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecycleReport {
    pub removed: Vec<AllocationId>,
    /// Forced keeps, allocations and build trees alike, each named with
    /// its reasons. An explicit build-output keep isn't in here; the
    /// coordinator asked for it, so it doesn't read as trouble.
    pub kept: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_output_removed: Vec<BuildDirectoryMeasurement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub build_output_kept: Vec<BuildDirectoryMeasurement>,
    pub assignment: AssignmentView,
}

/// An intent queued while the serializer is out of reach. Claims aren't in
/// the admissible set: queueing one is refused by name rather than made
/// tentative, because a claim needs the serializer to mean anything.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OfflineIntent {
    pub schema: String,
    pub op_id: OpId,
    pub assignment_id: AssignmentId,
    pub actor: Actor,
    pub recorded_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_claim_generation: Option<ClaimGeneration>,
    pub action: OfflineAction,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "payload", rename_all = "kebab-case")]
pub enum OfflineAction {
    Evidence(Evidence),
    Deliverable(Deliverable),
    DeliverableHead {
        deliverable_id: DeliverableId,
        head: DeliverableHead,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
    Message(LinkedMessage),
    State {
        to: State,
        #[serde(default)]
        reason: String,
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
    ReportFinished(FinishRequest),
    ReportBlocked(BlockedClaim),
    ReportWaiting(WaitingClaim),
    /// Present so the refusal can name it. Queue and flush both refuse it.
    Claim {
        #[serde(default = "default_lease_seconds")]
        lease_seconds: u64,
        #[serde(flatten)]
        extra: Map<String, Value>,
    },
}

fn default_lease_seconds() -> u64 {
    14_400
}

pub(super) struct Loaded {
    pub(super) config: Config,
    pub(super) folded: FoldedStore,
    pub(super) raw_events: Vec<Event>,
    pub(super) claim_files: BTreeMap<AssignmentId, Claim>,
    pub(super) newer: Option<(String, String, &'static str)>,
    /// Event files this mb couldn't read as events at all: git conflict
    /// markers, an unknown kind or enum variant from a newer binary, a
    /// wrapper field it can't carry, a forbidden key. Mutations refuse
    /// while any of these stand, because the store can't know what
    /// authority it's mutating around, and it can't reuse the sequence
    /// the unreadable event already spent.
    pub(super) unreadable: Vec<Conflict>,
    /// Admitted capacity, attention, handoff, and coverage observations,
    /// in the order they were recorded. They live in their own collection
    /// because they describe a team at an instant rather than moving one
    /// assignment, and no assignment fold reads them.
    pub(super) observations: Vec<ObservationRecord>,
    /// Observation files this mb couldn't read. They don't wedge claims —
    /// an observation carries no authority over work — but counters won't
    /// call an observation-based threshold uncrossed while one stands,
    /// because the missing file could be the evidence.
    pub(super) unreadable_observations: Vec<Conflict>,
}

pub struct AssignmentStore {
    beads_dir: PathBuf,
    /// What each locked section may spend walking trees outside the store
    /// (`super::walk`). Fixed at the production bound; only a test asks for
    /// a smaller one.
    walk_limits: WalkLimits,
}

impl AssignmentStore {
    pub fn new(beads_dir: impl Into<PathBuf>) -> Self {
        Self {
            beads_dir: beads_dir.into(),
            walk_limits: WalkLimits::SECTION,
        }
    }
    /// The same store with a smaller walk budget, so a test can prove the
    /// bound holds without building a million-entry tree.
    #[cfg(test)]
    pub(super) fn with_walk_limits(mut self, limits: WalkLimits) -> Self {
        self.walk_limits = limits;
        self
    }
    pub fn beads_dir(&self) -> &Path {
        &self.beads_dir
    }
    pub fn root(&self) -> PathBuf {
        self.beads_dir.join("assignments")
    }
    pub fn is_initialized(&self) -> bool {
        self.root().join("config.json").is_file()
    }
    fn config_path(&self) -> PathBuf {
        self.root().join("config.json")
    }
    pub(super) fn event_path(&self, id: &AssignmentId, event: &EventId) -> PathBuf {
        self.root()
            .join("records")
            .join(id.as_str())
            .join("events")
            .join(format!("{event}.json"))
    }
    fn claim_path(&self, id: &AssignmentId) -> PathBuf {
        self.root().join("claims").join(format!("{id}.json"))
    }
    pub(super) fn outbox_path(&self, op: &OpId) -> PathBuf {
        self.root()
            .join("outbox")
            .join(format!("{}.json", sha256_hex(op.as_str().as_bytes())))
    }

    /// The store lock, without core transaction recovery. Reads get a
    /// consistent snapshot of many small files this way, and no assignment
    /// command — read or mutation, `--readonly` or not — ever rolls back a
    /// human issue: a pending core journal refuses by name until a core
    /// command recovers it.
    ///
    /// What may run under it is budgeted, because every other command waits
    /// behind the holder, reads included. Journal work is small. The long
    /// sections are filesystem walks of trees outside the store: executing
    /// a recycle (two walks, the plan's and the recheck's, each spending its
    /// own section budget of a million entries and 2 GiB of hashed content
    /// across every tree the assignment declares, then the removal of what
    /// they covered) and the check-writable and finish doors' measurements
    /// of declared build trees, each its own section of the same size
    /// (`super::walk`). Those stay inside the lock because their result is
    /// recorded against the journal state they read, so the waiter's budget
    /// is sized past them instead (`crate::lock`); the read-only recycle
    /// plan, which is the walk anyone can ask for at any time, takes its
    /// snapshot under the lock and walks outside it. A few fixed costs sit
    /// outside any budget (probing an absent tree, the writable paths a
    /// caller lists, loading the journal), and the sizing doesn't price them.
    pub(super) fn lock(&self) -> Result<Lock> {
        if !self.is_initialized() {
            return Err(AssignmentError::NotInitialized(self.beads_dir.clone()));
        }
        Self::busy_aware(Lock::acquire_without_recovery(&self.beads_dir))
    }

    /// A wait that elapsed is its own error, so the CLI can answer it with
    /// the retryable exit code; anything else stays what it was.
    fn busy_aware(acquired: anyhow::Result<Lock>) -> Result<Lock> {
        acquired.map_err(|error| match error.downcast::<crate::lock::LockTimeout>() {
            Ok(timeout) => AssignmentError::LockBusy(timeout.to_string()),
            Err(other) => AssignmentError::Other(other),
        })
    }

    /// Opt this store in, or add the config an opted-in store still lacks.
    ///
    /// Init works on a store that already has human issues and doesn't touch
    /// them. Running it again is how a team climbs the layers without
    /// rebuilding anything: a scratch root or a coordinator lane the store
    /// didn't have merges in and the receipt names it, while config that
    /// contradicts what's stored refuses by name and writes nothing at all,
    /// merged lanes in the same call included. Omitted flags keep what's
    /// configured, because they aren't a removal request, so an identical
    /// or partial re-init returns the existing config without writing.
    ///
    /// A relative scratch root stays relative in the config and resolves
    /// against the beads directory — never against whatever directory a
    /// caller happened to run from — which is what makes it safe to commit
    /// in a repository store (`assignments/scratch` travels between
    /// checkouts). An absolute root keeps working exactly as before.
    pub fn init(&self, request: InitRequest) -> Result<InitOutcome> {
        if !self.beads_dir.is_dir() {
            return Err(invalid(format!(
                "no minibeads store at {}; run `mb init` first, because assignments ride on a store instead of creating one",
                self.beads_dir.display()
            )));
        }
        if request
            .scratch_root
            .as_ref()
            .is_some_and(|root| root.as_os_str().is_empty())
        {
            return Err(invalid(
                "a scratch root can't be empty; name a directory, for example assignments/scratch (relative to the beads directory) or an absolute path",
            ));
        }
        let mut request = request;
        request.scratch_root = request.scratch_root.map(|root| stored_scratch_root(&root));
        if let Some(root) = &request.scratch_root {
            let resolved = if root.is_absolute() {
                root.clone()
            } else {
                self.beads_dir.join(root)
            };
            self.expect_scratch_safe(&resolved)?;
        }
        if let Some(outputs) = &mut request.outputs {
            outputs.validate()?;
            outputs.root = stored_scratch_root(&outputs.root);
            outputs.cold_root = outputs
                .cold_root
                .as_ref()
                .map(|root| stored_scratch_root(root));
            self.expect_outputs_safe(outputs, request.scratch_root.as_deref())?;
        }
        let _lock = Self::busy_aware(Lock::acquire_without_recovery(&self.beads_dir))?;
        if self.is_initialized() {
            return self.reinit(request);
        }
        let lane_exemptions = declared_exemptions(request.lane_exemptions);
        for dir in ["records", "claims", "outbox"] {
            fs::create_dir_all(self.root().join(dir))?;
        }
        let config = Config {
            schema: CONFIG_SCHEMA.into(),
            partition: request.partition,
            created_at: request.at,
            created_op: request.op_id,
            retention: RetentionPolicy::default(),
            transition_table_hash: transition_table_hash(),
            lane_exemptions,
            scratch_root: request.scratch_root,
            store_id: Some(
                rand::random::<[u8; 16]>()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
            ),
            outputs: request.outputs,
            extra: Map::new(),
        };
        write_json(&self.config_path(), &config)?;
        Ok(InitOutcome {
            config,
            created: true,
            added: Vec::new(),
        })
    }

    /// The merge half of [`Self::init`], under the same store lock. Every
    /// conflict is settled in memory first, which is what makes a refusal
    /// whole: the config on disk isn't touched until the merged one is
    /// known to be legal, and then one atomic write lands it.
    fn reinit(&self, request: InitRequest) -> Result<InitOutcome> {
        let mut config = self.read_config()?;
        if config.partition != request.partition {
            return Err(conflict(
                "partition-conflict",
                format!(
                    "this store already belongs to partition {}, and one store has one configured partition, so {} can't take it over",
                    config.partition, request.partition
                ),
            ));
        }
        let mut added = Vec::new();
        if let Some(root) = request.scratch_root {
            match &config.scratch_root {
                None => {
                    added.push(scratch_root_label(&root));
                    config.scratch_root = Some(root);
                }
                // Path equality normalizes separators, and stored roots
                // fold `.` and interior `..` away, so the same root spelled
                // another way isn't a contradiction. A relative root is a
                // real configured root now — it resolves against the beads
                // directory — so it gets the same conflict protection as
                // an absolute one rather than being replaceable on sight.
                Some(existing)
                    if stored_scratch_root(existing) == root
                        || self.resolved_scratch(existing) == self.resolved_scratch(&root) =>
                {
                    // The same directory absolute, relative, or through a
                    // link isn't a contradiction. Nothing migrates the
                    // stored spelling, though, so a portable spelling
                    // still takes a hand edit.
                }
                Some(existing) => {
                    return Err(conflict(
                        "scratch-root-conflict",
                        format!(
                            "this store already keeps its scratch allocations under {}, so it won't move them to {}; the allocations and markers under the old root are what recycling recognizes, and no command migrates them yet, so re-run without --scratch-root to keep the configured root",
                            existing.display(),
                            root.display()
                        ),
                    ));
                }
            }
        }
        // Exemptions are a set of declarations, so a lane the store lacks
        // in this kind merges in even when it already holds the other kind.
        for exemption in declared_exemptions(request.lane_exemptions) {
            if config.lane_exemptions.iter().any(|e| {
                e.registry == exemption.registry
                    && e.lane == exemption.lane
                    && e.kind == exemption.kind
            }) {
                continue;
            }
            added.push(exemption.label());
            config.lane_exemptions.push(exemption);
        }
        if let Some(outputs) = request.outputs {
            match &config.outputs {
                None => {
                    added.push(format!(
                        "outputs tree {} with {}, lane quota {} bytes and aggregate {} bytes",
                        outputs.root.display(),
                        outputs.cold_label(),
                        outputs.lane_quota_bytes,
                        outputs.aggregate_quota_bytes
                    ));
                    config.outputs = Some(outputs);
                }
                Some(existing) if self.same_outputs(existing, &outputs) => {}
                Some(existing) => {
                    return Err(conflict(
                        "outputs-config-conflict",
                        format!(
                            "this store already exports to {} ({}, lane quota {} bytes, aggregate {} bytes), so a re-init won't move the roots, switch the cold home, or change a quota; provenance locators are relative to what's configured, and a lane's bound moves only through `mb assignment raise-outputs-lane-bound`, so re-run without the outputs flags to keep what's configured",
                            existing.root.display(),
                            existing.cold_label(),
                            existing.lane_quota_bytes,
                            existing.aggregate_quota_bytes
                        ),
                    ));
                }
            }
        }
        // The roots and the scratch may have arrived in different calls,
        // so judge the config this merge would actually produce.
        if let Some(outputs) = &config.outputs {
            self.expect_outputs_safe(outputs, config.scratch_root.as_deref())?;
        }
        if added.is_empty() {
            return Ok(InitOutcome {
                config,
                created: false,
                added,
            });
        }
        // Only a write needs the schema understood. Reading an unchanged
        // newer config back stays legal, as it was before merging existed.
        check_schema(
            &config.schema,
            "mb-assignment-config",
            CONFIG_SCHEMA,
            "assignments/config.json",
        )?;
        write_json(&self.config_path(), &config)?;
        Ok(InitOutcome {
            config,
            created: false,
            added,
        })
    }

    pub fn config(&self) -> Result<Config> {
        if !self.is_initialized() {
            return Err(AssignmentError::NotInitialized(self.beads_dir.clone()));
        }
        self.read_config()
    }

    fn read_config(&self) -> Result<Config> {
        let text = fs::read_to_string(self.config_path())?;
        // Config is the file two machines most plausibly both edit, so
        // conflict markers here shouldn't surface as a bare serde error
        // with no route out.
        let value: Value = serde_json::from_str(&text).map_err(|error| {
            invalid(format!(
                "assignments/config.json isn't readable JSON ({error}); if a git merge left conflict markers in it, resolve the config by hand — keep one partition and scratch root, and merge the lane exemptions from both sides — because no verb can guess which config the store has"
            ))
        })?;
        refuse_forbidden_keys(&value)?;
        serde_json::from_value(value).map_err(|error| {
            invalid(format!(
                "assignments/config.json doesn't fit {CONFIG_SCHEMA} ({error}); a newer binary may have written a lane or retention kind this one doesn't know, so upgrade mb or resolve the config by hand rather than mutating around it"
            ))
        })
    }

    /// Why a scratch root may not hold allocations, if it may not. A
    /// relative root makes the dangerous spellings short — `assignments/records`
    /// put an allocation beside the journal, and recycling it deleted the
    /// record whole — so the check resolves symlinks and refuses overlap
    /// in either direction with anything the store itself owns. The
    /// portable `assignments/scratch` stays legal, since it overlaps none
    /// of it.
    pub(super) fn scratch_overlap(&self, root: &Path) -> Option<String> {
        let root = resolved_path(root);
        let beads = resolved_path(&self.beads_dir);
        let mut protected: Vec<PathBuf> = [
            "issues",
            "comments",
            "config.yaml",
            "config-minibeads.yaml",
            "issues.jsonl",
            "github-sync-state.json",
            "sync_ancestors",
            "command_history.log",
            "minibeads.lock",
            crate::transaction::JOURNAL,
            ".gitignore",
            ".gitattributes",
            "assignments/records",
            "assignments/claims",
            "assignments/outbox",
            "assignments/config.json",
        ]
        .iter()
        .map(|part| beads.join(part))
        .collect();
        protected.push(resolved_path(&self.work_root()).join(".git"));
        protected
            .into_iter()
            .find(|path| root.starts_with(path) || path.starts_with(&root))
            .map(|path| path.display().to_string())
    }

    fn expect_scratch_safe(&self, root: &Path) -> Result<()> {
        match self.scratch_overlap(root) {
            None => Ok(()),
            Some(path) => Err(conflict(
                "scratch-root-store",
                format!(
                    "scratch root {} overlaps {path}, which the store itself owns; an allocation there would let recycling delete the journal, a claim, or human issues, so name a directory of its own, for example assignments/scratch",
                    root.display()
                ),
            )),
        }
    }

    /// The scratch root as a path this machine can open. A stored absolute
    /// root is itself; a stored relative one resolves against the beads
    /// directory, so it names the same place from every working directory
    /// and stays portable in a committed config. Allocation markers and
    /// recycle plans only ever see this resolved path, so their checks
    /// don't know or care which spelling the config kept.
    fn scratch_root(&self, config: &Config) -> Option<PathBuf> {
        config.scratch_root.as_ref().map(|root| {
            if root.is_absolute() {
                root.clone()
            } else {
                self.beads_dir.join(root)
            }
        })
    }

    fn resolved_scratch(&self, root: &Path) -> PathBuf {
        resolved_path(&if root.is_absolute() {
            root.to_path_buf()
        } else {
            self.beads_dir.join(root)
        })
    }

    /// The worktree build directories are relative to: the beads
    /// directory's parent. A repository store sits at the top of its
    /// checkout, so this needs no configuration and travels with the
    /// checkout, which an absolute root in the config wouldn't. The
    /// price is plain: a store that doesn't live in its worktree bounds
    /// build trees under its own parent and no further, and the check
    /// names the mismatch instead of measuring somewhere else.
    fn work_root(&self) -> PathBuf {
        let beads = absolute_path(&self.beads_dir);
        beads.parent().map(Path::to_path_buf).unwrap_or(beads)
    }
}

/// A path folded lexically, without canonicalizing: a root usually
/// doesn't exist yet, and a symlink in it is the owner's choice. `.` and
/// interior `..` fold away so the same root compares equal however it's
/// spelled, while leading `..` survives a relative path, because only the
/// beads directory it resolves against knows what it climbs out of.
pub(super) fn lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut normals = 0usize;
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if normals > 0 {
                    out.pop();
                    normals -= 1;
                } else if !path.is_absolute() {
                    out.push("..");
                }
            }
            std::path::Component::Normal(name) => {
                out.push(name);
                normals += 1;
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        if path.is_absolute() {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        }
    } else {
        out
    }
}

pub(super) fn absolute_path(path: &Path) -> PathBuf {
    lexical_path(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
}

/// A path with symlinks resolved as far as the filesystem allows: the
/// nearest existing ancestor canonicalizes, and the rest rides lexically
/// behind it, since a scratch root usually doesn't exist yet and a link
/// in its parent still decides where it lands.
pub(super) fn resolved_path(path: &Path) -> PathBuf {
    let absolute = absolute_path(path);
    let mut ancestor = absolute.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(canonical) = ancestor.canonicalize() {
            let mut out = canonical;
            for part in suffix.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) => {
                suffix.push(name.to_owned());
                ancestor = parent;
            }
            _ => return absolute,
        }
    }
}

/// The spelling a config keeps. An absolute root folds lexically, as it
/// always has, and a relative one stays relative: absolutizing it here is
/// what used to bake one machine's home directory into a config a team
/// might commit.
fn stored_scratch_root(path: &Path) -> PathBuf {
    if path.is_absolute() {
        absolute_path(path)
    } else {
        lexical_path(path)
    }
}

/// How a re-init receipt names the root it added. A relative root says
/// what it's relative to in the receipt itself, because that's the one
/// fact a reader can't get from the path alone.
fn scratch_root_label(root: &Path) -> String {
    if root.is_absolute() {
        format!("scratch root {}", root.display())
    } else {
        format!(
            "scratch root {} (relative to the beads directory)",
            root.display()
        )
    }
}

pub(super) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    atomic_write(path, text.as_bytes())?;
    Ok(())
}

pub(super) fn json_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

impl AssignmentStore {
    pub(super) fn load(&self) -> Result<Loaded> {
        if !self.is_initialized() {
            return Err(AssignmentError::NotInitialized(self.beads_dir.clone()));
        }
        let config = self.read_config()?;
        let mut newer = None;
        if let Err(AssignmentError::NewerSchema {
            schema,
            location,
            understood,
        }) = check_schema(
            &config.schema,
            "mb-assignment-config",
            CONFIG_SCHEMA,
            "assignments/config.json",
        ) {
            newer = Some((schema, location, understood));
        }
        let mut conflicts = Vec::new();
        let mut events = Vec::new();
        let records = self.root().join("records");
        let mut record_dirs = Vec::new();
        if let Ok(entries) = fs::read_dir(&records) {
            record_dirs = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            record_dirs.sort();
        }
        for dir in record_dirs {
            for path in json_files(&dir.join("events")) {
                let location = path
                    .strip_prefix(self.root())
                    .map(|p| format!("assignments/{}", p.display()))
                    .unwrap_or_else(|_| path.display().to_string());
                let parsed: std::result::Result<Value, _> = fs::read_to_string(&path)
                    .map_err(|e| e.to_string())
                    .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()));
                let value = match parsed {
                    Ok(value) => value,
                    Err(error) => {
                        conflicts.push(Conflict::new(
                            "unreadable-event",
                            ConflictCategory::Altered,
                            format!("{location} isn't readable JSON ({error}), so a crash mid-write or a hand edit left it behind and the rest of the journal stays readable"),
                        ));
                        continue;
                    }
                };
                let schema = value
                    .get("schema")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if schema != EVENT_SCHEMA {
                    if newer.is_none() {
                        newer = Some((schema.clone(), location.clone(), EVENT_SCHEMA));
                    }
                    conflicts.push(Conflict::new(
                        "newer-schema",
                        ConflictCategory::Schema,
                        format!("{location} uses schema {schema}, which this mb doesn't understand, so mutations refuse by that name"),
                    ));
                    continue;
                }
                if let Some(key) = forbidden_key(&value) {
                    conflicts.push(Conflict::new(
                        "forbidden-key",
                        ConflictCategory::Forbidden,
                        format!(
                            "{location} carries forbidden key {key:?}, so the fold won't apply it"
                        ),
                    ));
                    continue;
                }
                if let Some(key) = value.get("event").and_then(unknown_tag_field) {
                    conflicts.push(Conflict::new(
                        "unknown-field",
                        ConflictCategory::Schema,
                        format!("{location} carries unknown field {key:?} beside `kind` and `payload` in its event, and that wrapper is the one level that can't carry it through a rewrite, so the fold won't apply the event and pretend it kept everything"),
                    ));
                    continue;
                }
                match serde_json::from_value::<Event>(value) {
                    Ok(event) => events.push(event),
                    Err(error) => conflicts.push(Conflict::new(
                        "unreadable-event",
                        ConflictCategory::Altered,
                        format!("{location} doesn't fit {EVENT_SCHEMA} ({error})"),
                    )),
                }
            }
        }
        let mut claim_files = BTreeMap::new();
        for path in json_files(&self.root().join("claims")) {
            let text = fs::read_to_string(&path).unwrap_or_default();
            if let Some(key) = serde_json::from_str::<Value>(&text)
                .ok()
                .as_ref()
                .and_then(forbidden_key)
            {
                conflicts.push(Conflict::new(
                    "claim-forbidden-key",
                    ConflictCategory::Forbidden,
                    format!("{} carries forbidden key {key:?}; the claim file is a projection, so the next mutation rebuilds it from the journal without the key", path.display()),
                ));
                continue;
            }
            match serde_json::from_str::<Claim>(&text) {
                Ok(claim) if claim.schema == CLAIM_SCHEMA => {
                    claim_files.insert(claim.assignment_id.clone(), claim);
                }
                Ok(claim) => {
                    if newer.is_none() {
                        newer = Some((claim.schema.clone(), path.display().to_string(), CLAIM_SCHEMA));
                    }
                }
                Err(error) => conflicts.push(Conflict::new(
                    "unreadable-claim",
                    ConflictCategory::Altered,
                    format!("{} isn't a readable claim ({error}); the journal still carries the claim history", path.display()),
                )),
            }
        }
        // Loader-level failures only. An altered hash is an event this mb
        // can read and quarantine by name, and wedging every mutation on
        // a hand edit at u64::MAX would be its own denial; an event it
        // can't even represent is different, because a newer binary's
        // claim or resolution could be sitting inside it.
        let unreadable: Vec<Conflict> = conflicts
            .iter()
            .filter(|c| {
                matches!(
                    c.name.as_str(),
                    "unreadable-event" | "unknown-field" | "forbidden-key"
                )
            })
            .cloned()
            .collect();
        let mut folded = fold_events(events.clone());
        conflicts.extend(folded.conflicts);
        folded.conflicts = conflicts;
        let (observations, unreadable_observations) = self.load_observations();
        Ok(Loaded {
            config,
            folded,
            raw_events: events,
            claim_files,
            newer,
            unreadable,
            observations,
            unreadable_observations,
        })
    }

    /// Rebuild the claim projection from the journal. The journal is the
    /// authority in both directions: a lagging claim file is rewritten, and
    /// a claim file for work the journal says nobody holds — git markers
    /// from a merge, say — doesn't survive either.
    ///
    /// Callers must have asked [`Self::expect_readable_journal`] first. The
    /// fold only sees events this binary can read, so with an unreadable
    /// event or a newer schema in the store it would treat a claim it
    /// couldn't see as a claim that doesn't exist, and delete or downgrade
    /// the one readable record of who held the work.
    fn repair_projection(&self, loaded: &mut Loaded) -> Result<()> {
        for view in loaded.folded.assignments.values() {
            match &view.claim {
                Some(claim) => {
                    if loaded.claim_files.get(&view.assignment_id) != Some(claim) {
                        write_json(&self.claim_path(&view.assignment_id), claim)?;
                        loaded
                            .claim_files
                            .insert(view.assignment_id.clone(), claim.clone());
                    }
                }
                None => {
                    let path = self.claim_path(&view.assignment_id);
                    if path.exists() {
                        fs::remove_file(&path)?;
                        loaded.claim_files.remove(&view.assignment_id);
                    }
                }
            }
        }
        Ok(())
    }

    /// Load for a mutation: refuse a newer schema or an unreadable journal
    /// by name, and only then repair the claim projection. Nothing new gets
    /// admitted around an event this mb can't read — that event may be
    /// another machine's claim under git conflict markers, or a newer
    /// binary's resolution, and claiming beside it would print "final" over
    /// authority nobody here has seen. The sequence it spent stays spent for
    /// the same reason. The refusal comes before the repair because the
    /// repair writes: a refusal that first deleted the claim file it was
    /// refusing over would clear its own fence after one attempt.
    pub(super) fn load_mutable(&self) -> Result<Loaded> {
        let mut loaded = self.load()?;
        Self::expect_readable_journal(&loaded)?;
        self.repair_projection(&mut loaded)?;
        Ok(loaded)
    }

    /// The newer-schema and unreadable-journal refusals on their own.
    /// Mutations ask this before they repair the claim projection, and
    /// redaction asks it without repairing anything, because rewriting
    /// references admits no event and a dry run or a refusal shouldn't
    /// write a claim file on its way through.
    pub(super) fn expect_readable_journal(loaded: &Loaded) -> Result<()> {
        if let Some((schema, location, understood)) = &loaded.newer {
            return Err(AssignmentError::NewerSchema {
                schema: schema.clone(),
                location: location.clone(),
                understood,
            });
        }
        if let Some(first) = loaded.unreadable.first() {
            return Err(conflict(
                &first.name.clone(),
                format!(
                    "mutations refuse while the journal holds {} event file(s) this mb can't read, starting with: {}; resolve any git conflict markers by hand or upgrade mb, because the unreadable event may carry a claim or resolution and no sequence gets reused around it. Reads, doctor, and recycle plans stay available",
                    loaded.unreadable.len(),
                    first.detail
                ),
            ));
        }
        Ok(())
    }
}

/// Who may take one door. Holder work needs the active holder and its
/// generation; coordinator work needs a lane the config declares; growing
/// records take either, because both sides legitimately write them.
#[derive(Clone, Copy)]
pub(super) enum Authority {
    Holder,
    Coordinator,
    HolderOrCoordinator,
}

pub(super) fn fp(action: &str, m: &Mutation, id: &AssignmentId, payload: Value) -> String {
    let mut value = json!({
        "action": action,
        "assignment_id": id.as_str(),
        "actor": [m.actor.registry.as_str(), m.actor.lane.as_str(), m.actor.agent_generation_digest.as_str()],
        "expected_claim_generation": m.expected_claim_generation.map(|g| g.get()),
        "payload": payload,
    });
    // Unknown fields join the fingerprint only when there are any. A retry
    // of an operation admitted before they were captured keeps its old
    // fingerprint, while an intent carrying them can't be quietly
    // acknowledged by an event that doesn't.
    if !m.event_extra.is_empty() {
        value["event_extra"] = Value::Object(m.event_extra.clone());
    }
    if !m.actor.extra.is_empty() {
        value["actor_extra"] = Value::Object(m.actor.extra.clone());
    }
    fingerprint(&value)
}

/// A struct payload's fingerprint form, with its unknown fields beside the
/// known ones when it has any.
fn with_extra(mut payload: Value, extra: &Map<String, Value>) -> Value {
    if !extra.is_empty() {
        payload["extra"] = Value::Object(extra.clone());
    }
    payload
}

fn value<T: Serialize>(item: &T) -> Value {
    serde_json::to_value(item).unwrap_or(Value::Null)
}

/// The fingerprint a creation admits under. The action names the door, so a
/// backfill operation can't be acknowledged by an ordinary dispatch that
/// happens to carry the same facts, or the other way round. Redaction shares
/// this rather than spelling it again.
pub(super) fn creation_fingerprint(
    m: &Mutation,
    id: &AssignmentId,
    facts: &DispatchFacts,
) -> String {
    fp(
        if facts.backfill.is_some() {
            "backfill"
        } else {
            "create"
        },
        m,
        id,
        value(facts),
    )
}

/// A backfill decision's fingerprint. The evidence record beside the decision
/// derives from the operation and the reason, so the decision alone
/// identifies the intent.
pub(super) fn backfill_decision_fingerprint(
    m: &Mutation,
    id: &AssignmentId,
    decision: &BackfillDecision,
) -> String {
    fp("backfill-decision", m, id, value(decision))
}

/// The fingerprint one queueable action admits under, shared by the direct
/// doors and the outbox so flush can't drift from the doors it's replaying.
/// That sharing is what lets flush tell its own acknowledged intent from a
/// different mutation that already spent the operation.
pub(super) fn action_fingerprint(
    m: &Mutation,
    id: &AssignmentId,
    action: &OfflineAction,
) -> String {
    match action {
        OfflineAction::Evidence(e) => fp("evidence", m, id, value(e)),
        OfflineAction::Deliverable(d) => fp("deliverable", m, id, value(d)),
        OfflineAction::DeliverableHead {
            deliverable_id,
            head,
            extra,
        } => fp(
            "deliverable-head",
            m,
            id,
            with_extra(
                json!({ "deliverable_id": deliverable_id.as_str(), "head": value(head) }),
                extra,
            ),
        ),
        OfflineAction::Message(message) => fp("link-message", m, id, value(message)),
        OfflineAction::State { to, reason, extra } => fp(
            "state",
            m,
            id,
            with_extra(json!({ "to": to.as_str(), "reason": reason }), extra),
        ),
        OfflineAction::DependencyAdded { blocker, extra } => fp(
            "dep-add",
            m,
            id,
            with_extra(json!({ "blocker": blocker.as_str() }), extra),
        ),
        OfflineAction::DependencyRemoved { blocker, extra } => fp(
            "dep-remove",
            m,
            id,
            with_extra(json!({ "blocker": blocker.as_str() }), extra),
        ),
        OfflineAction::ReportFinished(request) => fp("report-finished", m, id, value(request)),
        OfflineAction::ReportBlocked(claim) => fp("report-blocked", m, id, value(claim)),
        OfflineAction::ReportWaiting(claim) => fp("report-waiting", m, id, value(claim)),
        OfflineAction::Claim {
            lease_seconds,
            extra,
        } => fp(
            "claim",
            m,
            id,
            with_extra(json!({ "lease_seconds": lease_seconds }), extra),
        ),
    }
}

/// A lease end the calendar can hold. Four hours is the default and a year
/// is generous; `u64::MAX` used to wrap through a cast into a lease that
/// ended before it started, and `i64::MAX` panicked inside chrono.
fn lease_until(m: &Mutation, lease_seconds: u64) -> Result<Timestamp> {
    const MAX_LEASE_SECONDS: u64 = 366 * 24 * 60 * 60;
    if lease_seconds > MAX_LEASE_SECONDS {
        return Err(invalid(format!(
            "a lease of {lease_seconds} seconds is longer than a year, and claims are meant to become contestable; ask for at most {MAX_LEASE_SECONDS}"
        )));
    }
    if lease_seconds == 0 {
        return Err(invalid(
            "a lease of 0 seconds is expired the instant it's written and contestable at once; ask for at least 1, or release the claim to give the work up",
        ));
    }
    m.at.checked_add_seconds(lease_seconds as i64)
        .ok_or_else(|| invalid("the lease ends outside the calendar this mb can record"))
}

impl AssignmentStore {
    pub(super) fn view_of(loaded: &Loaded, id: &AssignmentId) -> Result<AssignmentView> {
        loaded.folded.get(id).cloned().ok_or_else(|| {
            invalid(format!(
                "no assignment {id} in this store; `mb assignment list` shows what exists"
            ))
        })
    }

    /// The event this operation already admitted, if any. A different payload
    /// under the same operation is a spent-op conflict, and a recorded refusal
    /// replays as the same refusal.
    pub(super) fn prior(loaded: &Loaded, m: &Mutation, fingerprint: &str) -> Result<Option<Event>> {
        Self::prior_any(loaded, m, &[fingerprint.to_owned()])
    }

    /// [`Self::prior`] for an intent whose fingerprint spelling has
    /// changed since some admitted history was written. Every candidate
    /// has to bind the same request, differing only in a field the
    /// operation no longer carries, so an old event still spends its id
    /// against any other request. New events admit under the first,
    /// current spelling alone; the rest only recognize what's stored.
    pub(super) fn prior_any(
        loaded: &Loaded,
        m: &Mutation,
        fingerprints: &[String],
    ) -> Result<Option<Event>> {
        if loaded.observations.iter().any(|r| r.op_id == m.op_id) {
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        // Admitted events only: an altered or forged copy in the raw
        // journal can't spend somebody's operation.
        let Some(event) = loaded.folded.events.iter().find(|e| e.op_id == m.op_id) else {
            return Ok(None);
        };
        if !fingerprints.contains(&event.op_fingerprint) {
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        if let EventKind::ConflictRecorded { name, detail, .. } = &event.event {
            return Err(conflict(name, detail.clone()));
        }
        // A retry usually gets the original result, but a merge can take
        // that result away: the claim this operation admitted may be one of
        // the contenders now, and saying it held would be the coin flip the
        // fold refuses to make.
        // A resolution's own retry is the exception: it already settled
        // its group, and a later freeze on the same assignment shouldn't
        // turn its receipt into a conflict.
        if !matches!(event.event, EventKind::MergeConflictResolved { .. }) {
            if let Some(view) = loaded.folded.get(&event.assignment_id) {
                Self::expect_uncontested(view)?;
            }
        }
        Ok(Some(event.clone()))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn admit(
        &self,
        loaded: &Loaded,
        m: &Mutation,
        fingerprint: String,
        id: &AssignmentId,
        epoch: Epoch,
        generation: ClaimGeneration,
        kind: EventKind,
    ) -> Result<Event> {
        // References are judged here, at the one admission door, and
        // nowhere in reading. Callers settle a prior operation first,
        // so a retry of a record written before this rule still answers,
        // and a refused finish carrying an absolute pointer stores
        // nothing at all rather than keeping the path in its guards.
        kind.check_refs()?;
        // One namespace for operation ids: a direct mutation can't take an
        // id the outbox has queued for a different payload, or the flush
        // that replays the queued intent finds its operation spent.
        if !m.via_outbox && self.outbox_path(&m.op_id).exists() {
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        // Admitted events only, checked: a quarantined hand edit at
        // u64::MAX used to panic the next mutation, and a valid event
        // there refuses by name instead of wrapping.
        let sequence = loaded
            .folded
            .events
            .iter()
            .filter_map(|e| e.sequence.map(|s| s.get()))
            .max()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| {
                conflict(
                    "sequence-exhausted",
                    "the journal already carries the largest sequence there is, so nothing else can be admitted",
                )
            })?;
        // The heads of this assignment's journal, which is what the writer
        // had seen. Ordinarily that's one event; after a merge it's one
        // per lineage, and the next admission joins them. Events written
        // before predecessors existed name none, so the first new event
        // over an old journal lists its old events as heads once.
        let named: std::collections::BTreeSet<&EventId> = loaded
            .folded
            .events
            .iter()
            .filter(|e| &e.assignment_id == id)
            .flat_map(|e| e.causal_predecessors.iter().flatten())
            .collect();
        let causal_predecessors: Vec<EventId> = loaded
            .folded
            .events
            .iter()
            .filter(|e| &e.assignment_id == id && !named.contains(&e.event_id))
            .map(|e| e.event_id.clone())
            .collect();
        let mut event = Event {
            schema: EVENT_SCHEMA.into(),
            event_id: EventId::from_op(&m.op_id),
            op_id: m.op_id.clone(),
            op_fingerprint: fingerprint,
            assignment_id: id.clone(),
            epoch,
            claim_generation: generation,
            sequence: Some(Sequence(sequence)),
            causal_predecessors: Some(causal_predecessors),
            actor: m.actor.clone(),
            recorded_at: m.at,
            transition_table_hash: transition_table_hash(),
            event: kind,
            hash: String::new(),
            extra: m.event_extra.clone(),
        };
        event.seal()?;
        let path = self.event_path(id, &event.event_id);
        if path.exists() {
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        write_json(&path, &event)?;
        Ok(event)
    }

    /// Reload after an append and bring the claim file along. The event lands
    /// first on purpose: the journal can rebuild the projection, not the
    /// other way round.
    fn after(&self, id: &AssignmentId) -> Result<AssignmentView> {
        let loaded = self.load()?;
        let view = Self::view_of(&loaded, id)?;
        if let Some(claim) = &view.claim {
            if loaded.claim_files.get(id) != Some(claim) {
                write_json(&self.claim_path(id), claim)?;
            }
        }
        Ok(view)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_refusal(
        &self,
        loaded: &Loaded,
        m: &Mutation,
        fingerprint: String,
        view: &AssignmentView,
        name: &str,
        detail: String,
        holder: Option<String>,
    ) -> Result<AssignmentError> {
        // The same lane refused for the same reason by the same claim is one
        // fact, however many times it asks. A retry loop waiting out
        // someone's lease wrote one conflict-recorded event per attempt, 117
        // of them behind 128 racing claimants, inside the store lock, and
        // every later command folds them all, so the loop fed the lock
        // timeouts it was reacting to. A refusal with different content (a
        // renewed lease, another generation, another actor) is a new fact
        // and still lands.
        let repeated = loaded.folded.events.iter().any(|e| {
            e.assignment_id == view.assignment_id
                && e.epoch == view.epoch
                && e.claim_generation == view.claim_generation()
                && e.actor.same_agent(&m.actor)
                && matches!(
                    &e.event,
                    EventKind::ConflictRecorded { name: seen, detail: said, .. }
                        if seen == name && *said == detail
                )
        });
        if repeated {
            return Ok(conflict(name, detail));
        }
        self.admit(
            loaded,
            m,
            fingerprint,
            &view.assignment_id,
            view.epoch,
            view.claim_generation(),
            EventKind::ConflictRecorded {
                name: name.to_owned(),
                detail: detail.clone(),
                holder,
                extra: Default::default(),
            },
        )?;
        Ok(conflict(name, detail))
    }

    fn expect_generation(view: &AssignmentView, m: &Mutation) -> Result<()> {
        match m.expected_claim_generation {
            Some(expected) if expected != view.claim_generation() => Err(conflict(
                "stale-generation",
                format!(
                    "the caller expected claim generation {expected} and {} is at generation {}, so a superseded session can't move it",
                    view.assignment_id,
                    view.claim_generation()
                ),
            )),
            _ => Ok(()),
        }
    }

    /// No competing claims waiting on a coordinator. This runs before
    /// authority, because the honest answer to "who holds this" during a
    /// merge conflict is nobody yet, and a holder check would name the
    /// pre-merge state as if it were the whole story. Coordinator verbs
    /// stop too, apart from the resolution itself: closing or abandoning
    /// work whose later history is still quarantined would judge a record
    /// the fold hasn't admitted. Independent assignments keep moving, and
    /// dispatching new work isn't a mutation of this one.
    pub(super) fn expect_uncontested(view: &AssignmentView) -> Result<()> {
        let Some(merge) = &view.merge_conflict else {
            return Ok(());
        };
        let named = merge
            .contenders
            .iter()
            .map(|c| format!("{} (--winner-op {})", c.holder.label(), c.op_id))
            .collect::<Vec<_>>()
            .join(", ");
        if merge.over_creation() {
            return Err(conflict(
                "merge-creation-conflict",
                format!(
                    "{} was created more than once with different dispatch facts ({named}), so no holder or coordinator mutation moves it until a coordinator runs `mb assignment resolve-merge {} --winner-op OP --op OP`; {} events from the competing creations onward are quarantined in the journal rather than discarded, and the facts shown are only the first creation's",
                    view.assignment_id, view.assignment_id, merge.quarantined_events
                ),
            ));
        }
        Err(conflict(
            "merge-claim-conflict",
            format!(
                "{} was claimed more than once for generation {} from divergent lineages ({named}), so no holder or coordinator mutation moves it until a coordinator runs `mb assignment resolve-merge {} --winner-op OP --op OP`; {} events from the competing claims onward are quarantined in the journal rather than discarded",
                view.assignment_id,
                merge.claim_generation,
                view.assignment_id,
                merge.quarantined_events
            ),
        ))
    }

    /// The current holder, saying which generation it holds. Both halves
    /// matter: the digest names one session, but the same session can lose
    /// a claim and win a later one, and only the generation tells its old
    /// intent from its current work. Omitting it used to stamp the current
    /// generation for the caller, which made the fence opt-in.
    fn expect_holder(view: &AssignmentView, m: &Mutation) -> Result<()> {
        match m.expected_claim_generation {
            None => {
                return Err(conflict(
                    "missing-claim-generation",
                    format!(
                        "moving {} as its holder needs --claim-generation {}, the generation the claim handed out, so a superseded session can't just leave the fence off",
                        view.assignment_id,
                        view.claim_generation()
                    ),
                ))
            }
            Some(_) => Self::expect_generation(view, m)?,
        }
        match view.active_claim().and_then(|c| c.holder.as_ref()) {
            Some(holder) if holder.same_agent(&m.actor) => Ok(()),
            Some(holder) => Err(conflict(
                "not-the-holder",
                format!(
                    "{} is held by {}, not by {}",
                    view.assignment_id,
                    holder.label(),
                    m.actor.label()
                ),
            )),
            None => Err(conflict(
                "not-the-holder",
                format!(
                    "{} has no active claim, so claim it before moving it",
                    view.assignment_id
                ),
            )),
        }
    }

    pub(super) fn is_coordinator(config: &Config, actor: &Actor) -> bool {
        config.lane_exemptions.iter().any(|e| {
            e.kind == ExemptionKind::Coordinator
                && e.registry == actor.registry
                && e.lane == actor.lane
        })
    }

    /// A lane the config declares as coordinator. Standing isn't
    /// coordinating, names aren't evidence, and creating an assignment
    /// doesn't make its creator the coordinator. Actors are self-asserted,
    /// so this is the protocol checking somebody, not a security boundary.
    fn expect_coordinator(loaded: &Loaded, view: &AssignmentView, m: &Mutation) -> Result<()> {
        Self::expect_generation(view, m)?;
        if Self::is_coordinator(&loaded.config, &m.actor) {
            return Ok(());
        }
        let declared: Vec<String> = loaded
            .config
            .lane_exemptions
            .iter()
            .filter(|e| e.kind == ExemptionKind::Coordinator)
            .map(|e| e.lane_label())
            .collect();
        Err(conflict(
            "not-the-coordinator",
            if declared.is_empty() {
                format!(
                    "{} isn't a declared coordinator for {}, and this store declares none yet; re-init with --coordinator-lane REGISTRY/LANE to add one, because terminal and dependency decisions need a named lane",
                    m.actor.label(),
                    view.assignment_id
                )
            } else {
                format!(
                    "{} isn't a declared coordinator for {}, and the config declares {}; a worker finishes its own work, while closing, abandoning, reopening, dependency edits, writable-set amendments, backfill decisions, and recycling stay with the coordinator",
                    m.actor.label(),
                    view.assignment_id,
                    declared.join(", ")
                )
            },
        ))
    }

    /// A declared coordinator lane, without an assignment to check a
    /// generation against. Backfilling creates the assignment, so there's
    /// no claim to fence yet; the named lane and the evidence it has to
    /// carry are the authority.
    fn expect_backfiller(loaded: &Loaded, m: &Mutation) -> Result<()> {
        if Self::is_coordinator(&loaded.config, &m.actor) {
            return Ok(());
        }
        let declared: Vec<String> = loaded
            .config
            .lane_exemptions
            .iter()
            .filter(|e| e.kind == ExemptionKind::Coordinator)
            .map(|e| e.lane_label())
            .collect();
        Err(conflict(
            "not-the-coordinator",
            if declared.is_empty() {
                format!(
                    "{} isn't a declared coordinator, and this store declares none yet; re-init with --coordinator-lane REGISTRY/LANE to add one, because backfilling asserts what the journal didn't watch and needs a named lane to stand behind the evidence",
                    m.actor.label()
                )
            } else {
                format!(
                    "{} isn't a declared coordinator, and the config declares {}; a worker claims and finishes its own work, while recording work core created before the journal knew it stays with the coordinator who can name the evidence",
                    m.actor.label(),
                    declared.join(", ")
                )
            },
        ))
    }

    pub(super) fn authorize(
        loaded: &Loaded,
        view: &AssignmentView,
        m: &Mutation,
        authority: Authority,
    ) -> Result<()> {
        match authority {
            Authority::Holder => Self::expect_holder(view, m),
            Authority::Coordinator => Self::expect_coordinator(loaded, view, m),
            // The coordinator records harvest notes, landed heads, and
            // brief links around a claim, so growing records take either
            // side. A coordinator who also holds the claim takes this branch
            // here, while holder-only verbs still demand the generation.
            Authority::HolderOrCoordinator if Self::is_coordinator(&loaded.config, &m.actor) => {
                Self::expect_generation(view, m)
            }
            Authority::HolderOrCoordinator => Self::expect_holder(view, m),
        }
    }

    pub fn list(&self) -> Result<Vec<AssignmentView>> {
        let _lock = self.lock()?;
        Ok(self.load()?.folded.assignments.into_values().collect())
    }
    pub fn show(&self, id: &AssignmentId) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        Self::view_of(&self.load()?, id)
    }
    pub fn ready(&self) -> Result<Vec<AssignmentView>> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        Ok(loaded
            .folded
            .assignments
            .values()
            .filter(|view| loaded.folded.is_ready(view))
            .cloned()
            .collect())
    }
    pub fn events(&self, id: Option<&AssignmentId>) -> Result<Vec<Event>> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        Ok(loaded
            .folded
            .events
            .into_iter()
            .filter(|e| id.is_none_or(|id| &e.assignment_id == id))
            .collect())
    }
}

/// What the human tracker currently says about a referenced issue. This is an
/// observation only: assignment code never writes an issue file, and a deleted
/// issue tombstones the reference instead of recreating the task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TaskObservation {
    Present { closed: bool },
    Missing,
}

impl AssignmentStore {
    pub(super) fn observe_task(&self, task: &TaskRef) -> TaskObservation {
        fn find(dir: &Path, name: &str, depth: usize) -> Option<PathBuf> {
            for entry in fs::read_dir(dir).ok()?.flatten() {
                let path = entry.path();
                if path.is_dir() && depth > 0 {
                    if let Some(found) = find(&path, name, depth - 1) {
                        return Some(found);
                    }
                } else if path.file_name().is_some_and(|n| n == name) {
                    return Some(path);
                }
            }
            None
        }
        let name = format!("{}.md", task.as_str());
        match find(&self.beads_dir.join("issues"), &name, 3) {
            None => TaskObservation::Missing,
            Some(path) => {
                let closed = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| crate::format::markdown_to_issue(task.as_str(), &text).ok())
                    .is_some_and(|issue| issue.status == crate::types::Status::Closed);
                TaskObservation::Present { closed }
            }
        }
    }

    /// Prepare the build trees this store can honestly call its own.
    ///
    /// A missing or empty directory gets this store's marker, and that's
    /// the only kind recycling will ever remove. A tree that already
    /// holds bytes — this worktree's two-gigabyte debug target is the
    /// motivating case — is declared for the bound and nothing more:
    /// planting a marker in it would fabricate an ownership the store
    /// never had, and a shared cache mustn't become deletable because a
    /// dispatch named it. Links on the way to a declared tree refuse the
    /// dispatch by name, since the coordinator can declare the real
    /// place instead.
    fn prepare_build_output(
        &self,
        config: &Config,
        id: &AssignmentId,
        facts: &DispatchFacts,
        already_prepared: &[String],
    ) -> Result<Vec<String>> {
        let Some(build) = &facts.build_output else {
            return Ok(Vec::new());
        };
        let root = self.work_root().canonicalize().map_err(|error| {
            invalid(format!(
                "the worktree root {} couldn't be resolved, so no build directory can sit under it ({error})",
                self.work_root().display()
            ))
        })?;
        let beads = self
            .beads_dir
            .canonicalize()
            .unwrap_or_else(|_| absolute_path(&self.beads_dir));
        let scratch = self.scratch_root(config).map(|root| resolved_path(&root));
        #[derive(PartialEq)]
        enum Prep {
            Create,
            Mark,
            /// This store prepared it earlier and the journal or the lone
            /// marker still proves that, so it stays prepared.
            Own,
            Leave,
        }
        // Preflight every tree before touching any of them, the same way
        // allocations do, so a refusal on the second leaves no marker
        // from the first behind.
        let mut planned = Vec::new();
        for directory in &build.directories {
            let declared = &directory.path;
            let dir = root.join(declared);
            let overlaps = |other: &Path| dir.starts_with(other) || other.starts_with(&dir);
            if overlaps(&beads) {
                return Err(conflict(
                    "build-output-store",
                    format!(
                        "build directory {declared} overlaps the assignment store itself, and the journal isn't build output"
                    ),
                ));
            }
            if overlaps(&root.join(".git")) {
                return Err(conflict(
                    "build-output-store",
                    format!(
                        "build directory {declared} overlaps the checkout's .git, and repository internals aren't build output a lane may fill or recycling may remove"
                    ),
                ));
            }
            if scratch.as_deref().is_some_and(overlaps) {
                return Err(conflict(
                    "build-output-scratch",
                    format!(
                        "build directory {declared} overlaps the scratch root, whose allocations already own that tree; a build tree and an allocation can't be the same bytes"
                    ),
                ));
            }
            let mut ancestor = root.clone();
            if let Some(parent) = Path::new(declared).parent() {
                for part in parent.components() {
                    ancestor.push(part.as_os_str());
                    match fs::symlink_metadata(&ancestor) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                        Err(error) => return Err(error.into()),
                        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                            return Err(conflict(
                                "build-output-symlink",
                                format!(
                                    "build directory {declared} sits behind {}, which isn't a plain directory, so the tree wouldn't be where the dispatch declared it",
                                    ancestor.display()
                                ),
                            ));
                        }
                        Ok(_) => {}
                    }
                }
            }
            let prep = match fs::symlink_metadata(&dir) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Prep::Create,
                Err(error) => return Err(error.into()),
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    return Err(conflict(
                        "build-output-symlink",
                        format!(
                            "build directory {declared} already exists and isn't a plain directory, so the dispatch won't bound or claim whatever it points at"
                        ),
                    ));
                }
                Ok(_) => {
                    if dir.canonicalize().ok().as_deref() != Some(dir.as_path()) {
                        return Err(conflict(
                            "build-output-symlink",
                            format!(
                                "build directory {declared} doesn't resolve to exactly its own place under {}",
                                root.display()
                            ),
                        ));
                    }
                    let entries: Vec<String> = fs::read_dir(&dir)?
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect();
                    if entries.is_empty() {
                        Prep::Mark
                    } else if has_own_build_marker(&dir, config, id, declared)
                        && (entries == [BUILD_MARKER]
                            || already_prepared.iter().any(|p| p == declared))
                    {
                        // A lone marker is a crash between preparing and
                        // admitting. Data beside the marker only stays own
                        // when the journal already recorded the preparation,
                        // because a marker planted into a shared tree after
                        // dispatch mustn't launder itself at a reopening.
                        Prep::Own
                    } else {
                        Prep::Leave
                    }
                }
            };
            planned.push((dir, declared.clone(), prep));
        }
        let mut created: Vec<PathBuf> = Vec::new();
        let mut markers: Vec<PathBuf> = Vec::new();
        let mut prepared: Vec<String> = Vec::new();
        for (dir, declared, prep) in planned {
            if prep != Prep::Leave {
                prepared.push(declared.clone());
            }
            let outcome = (|| -> Result<()> {
                match prep {
                    Prep::Leave | Prep::Own => Ok(()),
                    Prep::Create => {
                        if let Some(parent) = dir.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        fs::create_dir(&dir)?;
                        created.push(dir.clone());
                        write_json(
                            &dir.join(BUILD_MARKER),
                            &build_marker_value(config, id, &declared),
                        )
                    }
                    Prep::Mark => {
                        let marker = dir.join(BUILD_MARKER);
                        markers.push(marker.clone());
                        write_json(&marker, &build_marker_value(config, id, &declared))
                    }
                }
            })();
            if let Err(error) = outcome {
                for marker in markers {
                    let _ = fs::remove_file(marker);
                }
                for dir in created {
                    let _ = fs::remove_dir_all(dir);
                }
                return Err(error);
            }
        }
        Ok(prepared)
    }

    fn prepare_allocations(
        &self,
        config: &Config,
        id: &AssignmentId,
        facts: &DispatchFacts,
    ) -> Result<()> {
        let Some(root) = self.scratch_root(config) else {
            return Ok(());
        };
        // A hand-edited config bypasses init, and the config carries no
        // hash, so the allocation door judges the root again.
        self.expect_scratch_safe(&root)?;
        // Preflight every allocation before creating any of them, so a
        // refusal on the second doesn't leave the first one's marker
        // poisoning that id for every other assignment.
        let mut wanted = Vec::new();
        for allocation in &facts.allocations {
            let dir = root.join(allocation.as_str());
            match fs::symlink_metadata(&dir) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    wanted.push((dir, allocation.clone()))
                }
                Err(error) => return Err(error.into()),
                Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                    return Err(conflict(
                        "unknown-allocation",
                        format!(
                            "{} already exists and isn't a plain directory this prototype made, so unsure data is kept and the dispatch won't claim it",
                            dir.display()
                        ),
                    ))
                }
                Ok(_) => {
                    // The one adoption that's legitimate: a crash between
                    // preparing and admitting leaves a directory holding
                    // only this store's marker for this dispatch, and a
                    // retry claims it. Data beside the marker, a legacy
                    // marker, or another store's marker all mean somebody
                    // else's directory.
                    let only_marker = fs::read_dir(&dir).is_ok_and(|entries| {
                        let names: Vec<_> = entries
                            .flatten()
                            .map(|e| e.file_name().to_string_lossy().into_owned())
                            .collect();
                        names == [".mb-assignment-allocation.json"]
                    });
                    if marker_state(&dir, config, id, allocation) == MarkerState::Own
                        && only_marker
                    {
                        continue;
                    }
                    return Err(conflict(
                        "unknown-allocation",
                        format!(
                            "{} already exists without this store's lone marker for {id}/{allocation}, so unsure data is kept and the dispatch won't claim it",
                            dir.display()
                        ),
                    ));
                }
            }
        }
        fs::create_dir_all(&root)?;
        let mut created: Vec<PathBuf> = Vec::new();
        for (dir, allocation) in wanted {
            let outcome = fs::create_dir(&dir)
                .map_err(AssignmentError::from)
                .and_then(|()| {
                    created.push(dir.clone());
                    write_json(
                        &dir.join(".mb-assignment-allocation.json"),
                        &marker_value(config, id, &allocation),
                    )
                });
            if let Err(error) = outcome {
                for dir in created {
                    let _ = fs::remove_dir_all(dir);
                }
                return Err(error);
            }
        }
        Ok(())
    }

    pub fn create(
        &self,
        m: &Mutation,
        id: Option<AssignmentId>,
        facts: DispatchFacts,
    ) -> Result<AssignmentView> {
        if facts.backfill.is_some() {
            return Err(invalid(
                "an ordinary dispatch can't carry backfill provenance, however it was spelled; `mb assignment backfill` is the named act, and it checks the coordinator lane and stamps who did it rather than taking the caller's word",
            ));
        }
        let _lock = self.lock()?;
        self.create_inner(m, id, facts, false)
    }

    /// Record work core created before the journal knew about it, as the
    /// coordinator and with evidence.
    ///
    /// This is an explicit act rather than a dispatch dressed up as one.
    /// The facts carry the provenance, who backfilled it, where they learned
    /// it, and the registry, lane, and generation they assert, so the fold
    /// can tell the record from code-watched work forever. Nobody claims
    /// anything here: a claim by whoever does the paperwork would name the
    /// wrong holder, and the subject becoming holder on somebody else's
    /// say-so would be worse. The assignment starts queued and held, which
    /// means it isn't ready work, no finish is accepted over it, and
    /// recycling and pruning keep their hands off until the subject's
    /// verified claim or a person's decision. An archived subject can't be
    /// claimed at all while the hold stands, so backfilling one can't make
    /// it finished.
    ///
    /// The rest follows the ordinary doors from there. Declaring
    /// an allocation or a build tree prepares only what dispatch would have
    /// prepared — a tree that already holds bytes is bound and never
    /// claimed — and the hold is what keeps those declarations from making
    /// core's work deletable on a coordinator's assertion alone.
    pub fn backfill(
        &self,
        m: &Mutation,
        id: Option<AssignmentId>,
        mut facts: DispatchFacts,
        request: BackfillRequest,
    ) -> Result<AssignmentView> {
        if m.expected_claim_generation.is_some() {
            return Err(invalid(
                "a backfill creates the assignment and holds no claim, so --claim-generation has nothing to fence; drop it and let the coordinator lane carry the authority",
            ));
        }
        if facts.backfill.is_some() {
            return Err(invalid(
                "the dispatch facts already carry backfill provenance, and the backfill door stamps its own from the coordinator who is actually here",
            ));
        }
        facts.backfill = Some(BackfillFacts {
            provenance: BackfillProvenance::Backfilled,
            backfilled_by: m.actor.clone(),
            source: request.source,
            subject: request.subject,
            asserted_state: request.asserted_state,
            evidence_refs: request.evidence_refs,
            extra: Map::new(),
        });
        let _lock = self.lock()?;
        self.create_inner(m, id, facts, true)
    }

    /// Create from raw JSON facts, which is where forbidden reuse keys get
    /// refused by name before any typed parsing can drop them.
    pub fn create_from_json(
        &self,
        m: &Mutation,
        id: Option<AssignmentId>,
        mut facts_json: Value,
    ) -> Result<AssignmentView> {
        refuse_forbidden_keys(&facts_json)?;
        if let Value::Object(map) = &mut facts_json {
            if !map.contains_key("partition") {
                map.insert("partition".into(), json!(self.config()?.partition.as_str()));
            }
        }
        let facts: DispatchFacts = serde_json::from_value(facts_json)?;
        self.create(m, id, facts)
    }

    fn create_inner(
        &self,
        m: &Mutation,
        id: Option<AssignmentId>,
        facts: DispatchFacts,
        backfilling: bool,
    ) -> Result<AssignmentView> {
        let loaded = self.load_mutable()?;
        let id = match id {
            Some(id) => id,
            None => AssignmentId::parse(&format!(
                "asg-{}",
                &sha256_hex(m.op_id.as_str().as_bytes())[..16]
            ))?,
        };
        let fingerprint = creation_fingerprint(m, &id, &facts);
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            return Self::view_of(&loaded, &prior.assignment_id);
        }
        if backfilling {
            Self::expect_backfiller(&loaded, m)?;
        }
        if let Some(existing) = loaded.folded.get(&id) {
            if existing.facts == facts {
                return Ok(existing.clone());
            }
            return Err(conflict(
                "duplicate-assignment",
                format!("{id} already exists with different dispatch facts, so a repeated create won't replace them"),
            ));
        }
        facts.validate()?;
        if facts.partition != loaded.config.partition {
            return Err(conflict(
                "partition-refusal",
                format!(
                    "this task is owned by partition {} and this store dispatches for {}, so the dispatch is refused by name instead of being claimed across partitions",
                    facts.partition, loaded.config.partition
                ),
            ));
        }
        if let Some(backfill) = &facts.backfill {
            // One live backfilled assignment per subject generation, unless
            // the lane is declared exempt from the one-assignment default.
            // Two live records for one core generation would leave a roster
            // choosing which one the lane means, and a retry already has
            // its operation id to be recognized by. Terminal work frees the
            // subject, which is also the route out of a mistaken assertion:
            // abandon it, then backfill what the evidence really says.
            let exempt = loaded.config.lane_exemptions.iter().any(|e| {
                e.registry == backfill.subject.registry && e.lane == backfill.subject.lane
            });
            if !exempt {
                if let Some(existing) = loaded.folded.assignments.values().find(|view| {
                    view.state.is_live()
                        && view
                            .facts
                            .backfill
                            .as_ref()
                            .is_some_and(|other| other.subject.same_agent(&backfill.subject))
                }) {
                    return Err(conflict(
                        "backfill-subject-already-recorded",
                        format!(
                            "{} already backfills {}/{} at generation {} and it's {}, so a second live record for one core generation won't be written; a retry reuses its operation id, and a mistaken record gets abandoned first",
                            existing.assignment_id,
                            backfill.subject.registry,
                            backfill.subject.lane,
                            backfill.subject.agent_generation_digest,
                            existing.state
                        ),
                    ));
                }
            }
        }
        for referenced in facts.parent.iter().chain(facts.dependencies.iter()).chain(
            facts
                .continued_deliverables
                .iter()
                .map(|c| &c.previous_assignment_id),
        ) {
            if !loaded.folded.assignments.contains_key(referenced) {
                return Err(conflict(
                    "missing-dependency",
                    format!("the dispatch references {referenced}, which isn't in this store yet; create it first so edges and parents always name real records"),
                ));
            }
            // The freeze runs in the other direction too. A child or an
            // edge attached over quarantined history would judge a record
            // the fold hasn't admitted, and the edge could vanish as a
            // cycle the moment the winning lineage replays.
            Self::expect_uncontested(&loaded.folded.assignments[referenced])?;
        }
        if let Some(parent_id) = &facts.parent {
            let parent = Self::view_of(&loaded, parent_id)?;
            if parent.state.is_terminal() {
                return Err(conflict(
                    "terminal-parent",
                    format!("{parent_id} is {}, so a new live child can't attach to it after the finish door already judged its reports", parent.state),
                ));
            }
            // A stranger's child would block the manager's finish, so the
            // parent edge needs the coordinator or the parent's own holder
            // at the generation it holds.
            if !Self::is_coordinator(&loaded.config, &m.actor) {
                Self::expect_holder(&parent, m)?;
            }
        }
        for continued in &facts.continued_deliverables {
            let previous = Self::view_of(&loaded, &continued.previous_assignment_id)?;
            if previous.deliverable(&continued.deliverable_id).is_none() {
                return Err(conflict(
                    "missing-deliverable",
                    format!(
                        "revival is only for the same recorded deliverable, and {} never recorded {}",
                        continued.previous_assignment_id, continued.deliverable_id
                    ),
                ));
            }
        }
        let task_present = facts
            .task_ref
            .as_ref()
            .is_some_and(|task| self.observe_task(task) != TaskObservation::Missing);
        let prepared_build_directories =
            self.prepare_build_output(&loaded.config, &id, &facts, &[])?;
        self.prepare_allocations(&loaded.config, &id, &facts)?;
        self.admit(
            &loaded,
            m,
            fingerprint,
            &id,
            Epoch(1),
            ClaimGeneration(0),
            EventKind::Created {
                facts: Box::new(facts),
                task_ref_present_at_dispatch: task_present,
                prepared_build_directories,
                extra: Default::default(),
            },
        )?;
        self.after(&id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MarkerState {
    /// This store's marker for this assignment and allocation.
    Own,
    /// The three-string marker written before markers named their store.
    /// Create never adopts one, which is what makes it safe for recycling
    /// to honor the ones the journal already records.
    Legacy,
    Unknown,
}

fn marker_value(config: &Config, id: &AssignmentId, allocation: &AllocationId) -> Value {
    json!({
        "schema": "mb-assignment-allocation/2",
        "assignment_id": id.as_str(),
        "allocation_id": allocation.as_str(),
        "partition": config.partition.as_str(),
        // Unkeyed, because actors share a user and this isn't a security
        // boundary. What it stops is guessing a marker from the ids alone
        // and two stores sharing a scratch root owning each other's data.
        "binding": sha256_hex(format!(
            "mb-assignment-allocation/2\0{}\0{}\0{}\0{}",
            config.store_identity(), config.partition, id, allocation
        ).as_bytes()),
    })
}

pub(super) fn marker_state(
    dir: &Path,
    config: &Config,
    id: &AssignmentId,
    allocation: &AllocationId,
) -> MarkerState {
    let path = dir.join(".mb-assignment-allocation.json");
    if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
        return MarkerState::Unknown;
    }
    let Some(marker) = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    else {
        return MarkerState::Unknown;
    };
    if marker == marker_value(config, id, allocation) {
        return MarkerState::Own;
    }
    let legacy = marker.as_object().is_some_and(|map| map.len() == 3)
        && marker.get("schema").and_then(Value::as_str) == Some("mb-assignment-allocation/1")
        && marker.get("assignment_id").and_then(Value::as_str) == Some(id.as_str())
        && marker.get("allocation_id").and_then(Value::as_str) == Some(allocation.as_str());
    if legacy {
        MarkerState::Legacy
    } else {
        MarkerState::Unknown
    }
}

impl AssignmentStore {
    fn lane_busy(loaded: &Loaded, m: &Mutation, target: &AssignmentId) -> Option<AssignmentId> {
        let exempt = loaded
            .config
            .lane_exemptions
            .iter()
            .any(|e| e.registry == m.actor.registry && e.lane == m.actor.lane);
        if exempt {
            return None;
        }
        loaded
            .folded
            .assignments
            .values()
            .find(|view| {
                &view.assignment_id != target
                    && view.state.is_live()
                    && (view
                        .active_claim()
                        .and_then(|c| c.holder.as_ref())
                        .is_some_and(|holder| holder.same_lane(&m.actor))
                        // A contender for a frozen assignment may be handed
                        // it by the resolution, so its lane isn't free in
                        // the meantime.
                        || view.merge_conflict.as_ref().is_some_and(|merge| {
                            // A creation's writer is a coordinator, not
                            // a claimant, so its lane stays free.
                            merge
                                .contenders
                                .iter()
                                .any(|c| c.kind != "created" && c.holder.same_lane(&m.actor))
                        }))
            })
            .map(|view| view.assignment_id.clone())
    }

    fn new_claim(view: &AssignmentView, m: &Mutation, until: Timestamp) -> Result<Claim> {
        Ok(Claim {
            schema: CLAIM_SCHEMA.into(),
            assignment_id: view.assignment_id.clone(),
            holder: Some(m.actor.clone()),
            generation: view.claim_generation().checked_next().ok_or_else(|| {
                conflict(
                    "generation-exhausted",
                    format!(
                        "{} is at claim generation {} and there's no next generation to fence with",
                        view.assignment_id,
                        view.claim_generation()
                    ),
                )
            })?,
            claimed_at: Some(m.at),
            until: Some(until),
            op_id: m.op_id.clone(),
            extra: Map::new(),
        })
    }

    /// Why this caller can't establish a claim over held backfilled work.
    ///
    /// Only the front of the recovery is narrow. While the hold stands a
    /// listed subject claims its own record — registry, lane, and generation
    /// digest all matching, since the same lane at another generation is a
    /// different session — and an archived record takes no claim at all,
    /// because there's no live lane behind it to verify anything. Once a
    /// verified claim or a person's decision clears the hold, ordinary
    /// claim, takeover, and release rules apply again, so work the subject
    /// verified and then gave up isn't stranded with one dead session.
    fn backfill_claim_problem(view: &AssignmentView, m: &Mutation) -> Option<String> {
        if !view.automation_held() {
            return None;
        }
        let backfill = view.facts.backfill.as_ref()?;
        match backfill.asserted_state {
            AssertedSubjectState::Archived => Some(format!(
                "{} backfills an archived {}/{} record, so nobody can claim it while the hold stands and backfilling it can't make it finished; a coordinator may record a person decision with `mb assignment backfill-decision`, abandon it, or dispatch fresh work",
                view.assignment_id, backfill.subject.registry, backfill.subject.lane
            )),
            AssertedSubjectState::Listed if m.actor.same_agent(&backfill.subject) => None,
            AssertedSubjectState::Listed => Some(format!(
                "{} was backfilled for {}/{} at generation {} and the caller is {} at generation {}, so this claim would name the wrong holder; the subject verifies it by claiming it, or a coordinator records a person decision with `mb assignment backfill-decision`",
                view.assignment_id,
                backfill.subject.registry,
                backfill.subject.lane,
                backfill.subject.agent_generation_digest,
                m.actor.label(),
                m.actor.agent_generation_digest
            )),
        }
    }

    /// Claim an unclaimed assignment. The claim is final inside the partition
    /// the moment the atomic write lands; another machine sees it only after
    /// a git push, which the CLI says plainly.
    pub fn claim(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        lease_seconds: u64,
    ) -> Result<AssignmentView> {
        let until = lease_until(m, lease_seconds)?;
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp("claim", m, id, json!({ "lease_seconds": lease_seconds }));
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            return Self::view_of(&loaded, &prior.assignment_id);
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        let refuse = |store: &Self, name: &str, detail: String, holder: Option<String>| {
            store.record_refusal(&loaded, m, fingerprint.clone(), &view, name, detail, holder)
        };
        // On a claim, `--claim-generation` names the generation the claim
        // hands out, the same number every holder verb after it carries and
        // the one the dispatch brief tells a worker it will hold. It used to
        // name the generation the assignment was at before the claim, which
        // no worker ever means: two lanes passed the 1 they were about to
        // hold to an unclaimed generation-0 assignment and were refused as
        // stale, enough for the duplicate-and-stale counter to cross on
        // refusals that were never a lost race. Fencing on the handed-out
        // number keeps the fence exact, because a claim that would hand out
        // another generation than the caller read is still a world that moved.
        // An exhausted generation is `new_claim`'s refusal to name.
        if let Some(expected) = m.expected_claim_generation {
            if let Some(handed_out) = view.claim_generation().checked_next() {
                if expected != handed_out {
                    return Err(refuse(
                        self,
                        "stale-claim",
                        format!(
                            "the caller expected its claim on {id} to hand out generation {expected}, and a claim now would hand out {handed_out} because {id} is at generation {}; on a claim, --claim-generation is the generation you will hold, or omit it to take whichever comes next",
                            view.claim_generation()
                        ),
                        Some(m.actor.label()),
                    )?);
                }
            }
        }
        if let Some(claim) = view.active_claim() {
            let holder = claim.holder.as_ref().map(Actor::label).unwrap_or_default();
            let detail = if claim.is_expired(m.at) {
                format!("{id} is held by {holder} at generation {} and the lease expired at {}, which makes it contestable rather than free; use takeover with the expected generation", claim.generation, claim.until.map(|t| t.to_string()).unwrap_or_default())
            } else {
                format!(
                    "{id} is already held by {holder} at generation {} until {}",
                    claim.generation,
                    claim.until.map(|t| t.to_string()).unwrap_or_default()
                )
            };
            return Err(refuse(self, "duplicate-claim", detail, Some(holder))?);
        }
        if view.state.is_terminal() {
            return Err(refuse(
                self,
                "claim-refused",
                format!("{id} is {}, so there's nothing live to claim", view.state),
                Some(m.actor.label()),
            )?);
        }
        if let Some(problem) = Self::backfill_claim_problem(&view, m) {
            return Err(refuse(
                self,
                "claim-refused",
                problem,
                Some(m.actor.label()),
            )?);
        }
        let unclosed: Vec<String> = view
            .dependencies
            .iter()
            .filter(|blocker| {
                !loaded
                    .folded
                    .get(blocker)
                    .is_some_and(|b| b.state == State::Closed)
            })
            .map(|b| b.to_string())
            .collect();
        if !unclosed.is_empty() {
            // A cycle holds every member back for good, so it says so and
            // names who can end it, rather than reading like a blocker
            // that will close by itself.
            let why = match loaded.folded.cycle_of(id) {
                Some(cycle) => format!("{id} sits in a dependency cycle: {}; a coordinator must remove an edge before anyone can claim it", cycle.explain()),
                None => format!("{id} waits on {}, and readiness needs every blocker closed rather than merely finished", unclosed.join(", ")),
            };
            return Err(refuse(self, "claim-refused", why, Some(m.actor.label()))?);
        }
        if let Some(busy) = Self::lane_busy(&loaded, m, id) {
            return Err(refuse(self, "claim-refused", format!("lane {}/{} already holds live assignment {busy}, and one active assignment per lane is the default unless config declares a coordinator or standing exemption", m.actor.registry, m.actor.lane), Some(m.actor.label()))?);
        }
        let claim = Self::new_claim(&view, m, until)?;
        let generation = claim.generation;
        self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            generation,
            EventKind::Claimed {
                claim: Box::new(claim),
                to_state: (view.state == State::Queued).then_some(State::Working),
                extra: Default::default(),
            },
        )?;
        self.after(id)
    }

    /// Take over an expired claim at the generation the caller expects. The
    /// generation rises, which fences everything the old session may still try.
    pub fn takeover(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        expected: ClaimGeneration,
        lease_seconds: u64,
    ) -> Result<AssignmentView> {
        let until = lease_until(m, lease_seconds)?;
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp(
            "takeover",
            m,
            id,
            json!({ "expected": expected.get(), "lease_seconds": lease_seconds }),
        );
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            return Self::view_of(&loaded, &prior.assignment_id);
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        let refuse = |store: &Self, name: &str, detail: String, holder: Option<String>| {
            store.record_refusal(&loaded, m, fingerprint.clone(), &view, name, detail, holder)
        };
        let Some(claim) = view.active_claim().cloned() else {
            return Err(refuse(
                self,
                "claim-refused",
                format!("{id} has no active claim to take over; claim it instead"),
                Some(m.actor.label()),
            )?);
        };
        if expected != claim.generation {
            return Err(refuse(self, "stale-claim", format!("the takeover expected generation {expected} and {id} is at generation {}, so somebody else moved it first", claim.generation), Some(m.actor.label()))?);
        }
        if !claim.is_expired(m.at) {
            let holder = claim.holder.as_ref().map(Actor::label).unwrap_or_default();
            return Err(refuse(self, "claim-refused", format!("{id} is held by {holder} until {} and the lease hasn't expired, so it isn't contestable yet", claim.until.map(|t| t.to_string()).unwrap_or_default()), Some(holder))?);
        }
        if let Some(problem) = Self::backfill_claim_problem(&view, m) {
            return Err(refuse(
                self,
                "claim-refused",
                problem,
                Some(m.actor.label()),
            )?);
        }
        if let Some(busy) = Self::lane_busy(&loaded, m, id) {
            return Err(refuse(
                self,
                "claim-refused",
                format!(
                    "lane {}/{} already holds live assignment {busy}",
                    m.actor.registry, m.actor.lane
                ),
                Some(m.actor.label()),
            )?);
        }
        let new_claim = Self::new_claim(&view, m, until)?;
        let generation = new_claim.generation;
        self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            generation,
            EventKind::ClaimTakenOver {
                claim: Box::new(new_claim),
                previous_generation: claim.generation,
                previous_holder: claim.holder.clone().map(Box::new),
                extra: Default::default(),
            },
        )?;
        self.after(id)
    }

    pub fn renew(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        lease_seconds: u64,
    ) -> Result<AssignmentView> {
        let until = lease_until(m, lease_seconds)?;
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp("renew", m, id, json!({ "lease_seconds": lease_seconds }));
        if Self::prior(&loaded, m, &fingerprint)?.is_some() {
            return Self::view_of(&loaded, id);
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        Self::expect_holder(&view, m)?;
        // Renewing extends. A heartbeat that asks for a shorter lease than
        // the one already running used to cut the lease down to it: a 4 hour
        // claim renewed with --lease-seconds 10 ended 10 seconds later and
        // another lane could take the work. The holder gets the claim as it
        // stands and no event, because nothing changed; giving a lease up
        // early is `release`.
        if view
            .claim
            .as_ref()
            .and_then(|claim| claim.until)
            .is_some_and(|current| until <= current)
        {
            return Ok(view);
        }
        self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            view.claim_generation(),
            EventKind::ClaimRenewed {
                until,
                extra: Default::default(),
            },
        )?;
        self.after(id)
    }

    pub fn release_claim(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        reason: &str,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp("release-claim", m, id, json!({ "reason": reason }));
        if Self::prior(&loaded, m, &fingerprint)?.is_some() {
            return Self::view_of(&loaded, id);
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        Self::expect_holder(&view, m)?;
        let to_state = matches!(
            view.state,
            State::Working | State::WaitingEvent | State::BlockedActor
        )
        .then_some(State::Queued);
        self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            view.claim_generation(),
            EventKind::ClaimReleased {
                to_state,
                reason: reason.to_owned(),
                extra: Default::default(),
            },
        )?;
        self.after(id)
    }
    /// Settle competing claims a merge brought in, as the coordinator.
    ///
    /// The resolution is an ordinary journal event, which is what makes the
    /// choice part of the history rather than a hand edit of it. The fold
    /// replays the chosen claim and the work that followed it, keeps growing
    /// records from either side, and then fences every token from before the
    /// merge at a fresh generation, so the loser's generation is stale and
    /// the winner has to learn the new one from the claim. An assignment the
    /// winner already finished or released stays finished or released.
    pub fn resolve_merge(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        winner_op: &OpId,
        lease_seconds: u64,
        reason: &str,
    ) -> Result<AssignmentView> {
        let until = lease_until(m, lease_seconds)?;
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp(
            "resolve-merge",
            m,
            id,
            json!({
                "winner_op": winner_op.as_str(),
                "lease_seconds": lease_seconds,
                "reason": reason,
            }),
        );
        if Self::prior(&loaded, m, &fingerprint)?.is_some() {
            return Self::view_of(&loaded, id);
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_coordinator(&loaded, &view, m)?;
        let Some(merge) = &view.merge_conflict else {
            return Err(conflict(
                "no-merge-conflict",
                format!("{id} has no competing claims waiting on a coordinator, so there's no merge to resolve"),
            ));
        };
        let Some(winner) = merge.contenders.iter().find(|c| &c.op_id == winner_op) else {
            return Err(conflict(
                "merge-winner-not-a-contender",
                format!(
                    "{winner_op} isn't one of the {} competing for {id} at generation {}; choose {}",
                    if merge.over_creation() { "creations" } else { "claims" },
                    merge.claim_generation,
                    merge
                        .contenders
                        .iter()
                        .map(|c| format!("{} ({})", c.op_id, c.holder.label()))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        };
        // Past every generation this assignment has ever carried, including
        // the quarantined history: a takeover in the winning lineage mustn't
        // leave the fence below a token somebody still holds.
        let highest = loaded
            .folded
            .events
            .iter()
            .filter(|e| &e.assignment_id == id)
            .flat_map(|e| {
                let claimed = match &e.event {
                    EventKind::Claimed { claim, .. } | EventKind::ClaimTakenOver { claim, .. } => {
                        Some(claim.generation.get())
                    }
                    _ => None,
                };
                [Some(e.claim_generation.get()), claimed]
            })
            .flatten()
            .chain([view.claim_generation().get()])
            .max()
            .unwrap_or(0);
        let generation = ClaimGeneration(highest.checked_add(1).ok_or_else(|| {
            conflict(
                "generation-exhausted",
                format!("{id} is at claim generation {highest} and there's no next generation to fence the merge with"),
            )
        })?);
        let kind = EventKind::MergeConflictResolved {
            sequence: merge.sequence,
            winner_event_id: winner.event_id.clone(),
            winner_op_id: winner.op_id.clone(),
            loser_event_ids: merge
                .contenders
                .iter()
                .filter(|c| c.event_id != winner.event_id)
                .map(|c| c.event_id.clone())
                .collect(),
            generation,
            until,
            reason: reason.to_owned(),
            extra: Map::new(),
        };
        self.admit(&loaded, m, fingerprint, id, view.epoch, generation, kind)?;
        self.after(id)
    }
}

impl AssignmentStore {
    /// One growing or coordinator operation: check the operation, let `plan`
    /// decide whether anything changes, and append only a real change. That
    /// last part is why re-encoding unchanged facts writes nothing.
    pub(super) fn simple(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        fingerprint: String,
        authority: Authority,
        plan: impl FnOnce(&Loaded, &AssignmentView) -> Result<Option<EventKind>>,
    ) -> Result<AssignmentView> {
        let loaded = self.load_mutable()?;
        if Self::prior(&loaded, m, &fingerprint)?.is_some() {
            return Self::view_of(&loaded, id);
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        Self::authorize(&loaded, &view, m, authority)?;
        match plan(&loaded, &view)? {
            None => Ok(view),
            Some(kind) => {
                let epoch = if matches!(kind, EventKind::Reopened { .. }) {
                    view.epoch.checked_next().ok_or_else(|| {
                        conflict(
                            "epoch-exhausted",
                            format!(
                                "{id} is in epoch {} and there's no next epoch to reopen into",
                                view.epoch
                            ),
                        )
                    })?
                } else {
                    view.epoch
                };
                self.admit(
                    &loaded,
                    m,
                    fingerprint,
                    id,
                    epoch,
                    view.claim_generation(),
                    kind,
                )?;
                self.after(id)
            }
        }
    }

    pub fn dep_add(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        blocker: &AssignmentId,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.dep_add_inner(m, id, blocker, Map::new())
    }
    fn dep_add_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        blocker: &AssignmentId,
        extra: Map<String, Value>,
    ) -> Result<AssignmentView> {
        let fingerprint = action_fingerprint(
            m,
            id,
            &OfflineAction::DependencyAdded {
                blocker: blocker.clone(),
                extra: extra.clone(),
            },
        );
        self.simple(m, id, fingerprint, Authority::Coordinator, |loaded, view| {
            if view.dependencies.contains(blocker) {
                return Ok(None);
            }
            let Some(blocking) = loaded.folded.assignments.get(blocker) else {
                return Err(conflict("missing-dependency", format!("{blocker} isn't in this store, so {id} can't depend on it yet")));
            };
            Self::expect_uncontested(blocking)?;
            if would_cycle(&loaded.folded, id, blocker) {
                return Err(conflict("cyclic-dependency", format!("{id} depending on {blocker} would close a cycle; edges are admitted under the same lock as claims so this check can't race another edge")));
            }
            Ok(Some(EventKind::DependencyAdded { blocker: blocker.clone(), extra }))
        })
    }

    pub fn dep_remove(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        blocker: &AssignmentId,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.dep_remove_inner(m, id, blocker, Map::new())
    }
    fn dep_remove_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        blocker: &AssignmentId,
        extra: Map<String, Value>,
    ) -> Result<AssignmentView> {
        let fingerprint = action_fingerprint(
            m,
            id,
            &OfflineAction::DependencyRemoved {
                blocker: blocker.clone(),
                extra: extra.clone(),
            },
        );
        self.simple(
            m,
            id,
            fingerprint,
            Authority::Coordinator,
            |loaded, view| {
                if let Some(blocking) = loaded.folded.assignments.get(blocker) {
                    Self::expect_uncontested(blocking)?;
                }
                Ok(view
                    .dependencies
                    .contains(blocker)
                    .then(|| EventKind::DependencyRemoved {
                        blocker: blocker.clone(),
                        extra,
                    }))
            },
        )
    }

    pub fn add_evidence(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        evidence: Evidence,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.add_evidence_inner(m, id, evidence)
    }
    fn add_evidence_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        evidence: Evidence,
    ) -> Result<AssignmentView> {
        let fingerprint = action_fingerprint(m, id, &OfflineAction::Evidence(evidence.clone()));
        self.simple(m, id, fingerprint, Authority::HolderOrCoordinator, |_, view| {
            match view.evidence.iter().find(|e| e.evidence_id == evidence.evidence_id) {
                Some(existing) if *existing == evidence => Ok(None),
                Some(_) => Err(conflict("duplicate-evidence", format!("evidence {} on {id} already exists with different content; add a correction that supersedes it", evidence.evidence_id))),
                None if evidence.supersedes.as_ref().is_some_and(|old| {
                    !view.evidence.iter().any(|e| &e.evidence_id == old)
                }) =>
                {
                    Err(conflict("missing-evidence", format!("evidence {} supersedes {}, which {id} never recorded", evidence.evidence_id, evidence.supersedes.as_ref().expect("checked"))))
                }
                None => Ok(Some(EventKind::EvidenceAdded { evidence, backfill_decision: None, extra: Default::default(), })),
            }
        })
    }

    /// Record a person's decision that a backfilled record is accurate, as
    /// the coordinator and with evidence.
    ///
    /// Lifting the hold is all this does. The state doesn't move, an archived
    /// lane doesn't become finished, and no output counts as collected;
    /// ordinary claim, finish, close, and recycling bars simply apply again
    /// on their own facts. That's what makes it the salvage route for work
    /// whose subject can't claim it, rather than a second finish door with
    /// weaker guards. A decision may land in any state, including after an
    /// older binary finished the work for the wrong lane, because reviewing
    /// that record is exactly when a coordinator needs it.
    pub fn backfill_decision(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        reason: &str,
        evidence_refs: Vec<String>,
    ) -> Result<AssignmentView> {
        let decision = BackfillDecision {
            decided_by: m.actor.clone(),
            reason: reason.to_owned(),
            evidence_refs,
            extra: Map::new(),
        };
        decision.validate()?;
        let evidence = Evidence {
            evidence_id: EvidenceId::parse(&format!(
                "ev-backfill-decision-{}",
                &sha256_hex(m.op_id.as_str().as_bytes())[..12]
            ))?,
            kind: EvidenceKind::parse("backfill-decision")?,
            // The pointers live on the decision itself. Copying one of them
            // here would leave two records of the same fact to drift apart,
            // and a reader of the evidence list still gets the reason.
            reference: String::new(),
            text: reason.to_owned(),
            supersedes: None,
            extra: Map::new(),
        };
        let _lock = self.lock()?;
        let fingerprint = backfill_decision_fingerprint(m, id, &decision);
        self.simple(m, id, fingerprint, Authority::Coordinator, |_, view| {
            if view.facts.backfill.is_none() {
                return Err(conflict(
                    "not-backfilled",
                    format!("{id} entered the journal as an ordinary dispatch, so there's no backfill hold for a person to lift"),
                ));
            }
            if let Some(standing) = view
                .backfill_verification
                .as_ref()
                .and_then(|v| v.person_decision.as_ref())
            {
                return Err(conflict(
                    "backfill-already-decided",
                    format!(
                        "{} already decided {id} at {}, so a second decision won't replace the judgment that's standing; new evidence belongs in an ordinary evidence record",
                        standing.decided_by.label(),
                        standing.recorded_at
                    ),
                ));
            }
            if view
                .evidence
                .iter()
                .any(|e| e.evidence_id == evidence.evidence_id)
            {
                return Err(conflict(
                    "duplicate-evidence",
                    format!(
                        "evidence {} on {id} already exists, so this decision can't take its identity",
                        evidence.evidence_id
                    ),
                ));
            }
            Ok(Some(EventKind::EvidenceAdded {
                evidence,
                backfill_decision: Some(decision),
                extra: Default::default(),
            }))
        })
    }

    pub fn add_deliverable(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        deliverable: Deliverable,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.add_deliverable_inner(m, id, deliverable)
    }
    fn add_deliverable_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        deliverable: Deliverable,
    ) -> Result<AssignmentView> {
        let fingerprint =
            action_fingerprint(m, id, &OfflineAction::Deliverable(deliverable.clone()));
        self.simple(m, id, fingerprint, Authority::HolderOrCoordinator, |_, view| {
            match view.deliverable(&deliverable.deliverable_id) {
                Some(existing)
                    if (!deliverable.kind.is_empty() && deliverable.kind != existing.kind)
                        || (!deliverable.description.is_empty() && deliverable.description != existing.description) =>
                {
                    Err(conflict("duplicate-deliverable", format!("deliverable {} on {id} already exists; heads append to its stable id instead of redefining it", deliverable.deliverable_id)))
                }
                Some(existing) if deliverable.heads.iter().all(|h| existing.heads.contains(h)) => Ok(None),
                _ => Ok(Some(EventKind::DeliverableAdded { deliverable , extra: Default::default(), })),
            }
        })
    }

    pub fn add_deliverable_head(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        deliverable_id: &DeliverableId,
        head: DeliverableHead,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.add_head_inner(m, id, deliverable_id, head, Map::new())
    }
    fn add_head_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        deliverable_id: &DeliverableId,
        head: DeliverableHead,
        extra: Map<String, Value>,
    ) -> Result<AssignmentView> {
        let fingerprint = action_fingerprint(
            m,
            id,
            &OfflineAction::DeliverableHead {
                deliverable_id: deliverable_id.clone(),
                head: head.clone(),
                extra: extra.clone(),
            },
        );
        self.simple(m, id, fingerprint, Authority::HolderOrCoordinator, |_, view| match view.deliverable(deliverable_id) {
            None => Err(conflict("missing-deliverable", format!("{id} has no deliverable {deliverable_id}; add the deliverable before its heads"))),
            Some(existing) if existing.heads.contains(&head) => Ok(None),
            Some(_) => Ok(Some(EventKind::DeliverableHeadAdded { deliverable_id: deliverable_id.clone(), head, extra })),
        })
    }

    pub fn link_message(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        message: LinkedMessage,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.link_message_inner(m, id, message)
    }
    fn link_message_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        message: LinkedMessage,
    ) -> Result<AssignmentView> {
        let fingerprint = action_fingerprint(m, id, &OfflineAction::Message(message.clone()));
        self.simple(
            m,
            id,
            fingerprint,
            Authority::HolderOrCoordinator,
            |_, view| {
                Ok(
                    (!view.messages.contains(&message)).then_some(EventKind::MessageLinked {
                        message,
                        extra: Default::default(),
                    }),
                )
            },
        )
    }
}

impl AssignmentStore {
    /// An intermediate move by the holder, or `released` by a coordinator.
    /// Finishing, blocking, and waiting have typed claims, so this verb
    /// refuses them and names the door that carries the facts.
    pub fn set_state(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        to: State,
        reason: &str,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.set_state_inner(m, id, to, reason, Map::new())
    }
    fn set_state_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        to: State,
        reason: &str,
        extra: Map<String, Value>,
    ) -> Result<AssignmentView> {
        match to {
            State::Finished => return Err(invalid("finishing goes through the typed finish door: `mb assignment report --kind finished`")),
            State::BlockedActor => return Err(invalid("blocking needs a named actor and a need: `mb assignment report --kind blocked`")),
            State::WaitingEvent => return Err(invalid("waiting needs a real event id: `mb assignment report --kind waiting`")),
            State::Closed => return Err(invalid("closing is its own verb: `mb assignment close`")),
            State::Queued => return Err(invalid("an assignment returns to queued by releasing its claim or by reopening, not by a bare state change")),
            State::Abandoned => return Err(invalid("abandoning is its own verb: `mb assignment abandon`")),
            _ => {}
        }
        let fingerprint = action_fingerprint(
            m,
            id,
            &OfflineAction::State {
                to,
                reason: reason.to_owned(),
                extra: extra.clone(),
            },
        );
        // Releasing work outright is the coordinator's call; stepping
        // through review and gate states is the holder's own progress.
        let authority = if to == State::Released {
            Authority::Coordinator
        } else {
            Authority::Holder
        };
        self.simple(m, id, fingerprint, authority, |_, view| {
            if view.state == to {
                return Ok(None);
            }
            if !transition_allowed(view.state, to) {
                return Err(conflict(
                    "illegal-transition",
                    format!(
                        "{id} can't move from {} to {to} under the transition table",
                        view.state
                    ),
                ));
            }
            if to == State::Released {
                return Ok(Some(EventKind::Released {
                    reason: reason.to_owned(),
                    extra,
                }));
            }
            Ok(Some(EventKind::StateChanged {
                from: view.state,
                to,
                reason: reason.to_owned(),
                extra,
            }))
        })
    }

    fn terminal_verb(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        action: &str,
        reason: &str,
        kind: impl FnOnce(&Loaded, &AssignmentView) -> Result<Option<EventKind>>,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        let fingerprint = fp(action, m, id, json!({ "reason": reason }));
        self.simple(m, id, fingerprint, Authority::Coordinator, kind)
    }

    /// Close finished, released, or abandoned work. Only closing unblocks the
    /// assignments that were waiting on it.
    pub fn close(&self, m: &Mutation, id: &AssignmentId, reason: &str) -> Result<AssignmentView> {
        self.terminal_verb(m, id, "close", reason, |loaded, view| {
            if view.state == State::Closed {
                return Ok(None);
            }
            if !transition_allowed(view.state, State::Closed) {
                return Err(conflict(
                    "illegal-transition",
                    format!(
                        "{id} is {} and only finished, released, or abandoned work closes",
                        view.state
                    ),
                ));
            }
            let live = live_children(loaded, id);
            if !live.is_empty() {
                return Err(conflict(
                    "no-live-children",
                    format!("{id} can't close while {} still live; the finish guard was honest when it ran, and closing rechecks rather than trusting it", live.join(", ")),
                ));
            }
            Ok(Some(EventKind::Closed {
                reason: reason.to_owned(),
             extra: Default::default(), }))
        })
    }

    /// Reopen over the same evidence and deliverables, in a new epoch.
    pub fn reopen(&self, m: &Mutation, id: &AssignmentId, reason: &str) -> Result<AssignmentView> {
        self.terminal_verb(m, id, "reopen", reason, |loaded, view| {
            if view.state.is_live() {
                return Err(conflict(
                    "illegal-transition",
                    format!(
                        "{id} is {} and already live, so there's nothing to reopen",
                        view.state
                    ),
                ));
            }
            // The new epoch rechecks its build trees, so a tree recycling
            // evicted comes back prepared and marked rather than as an
            // unowned directory the next build happens to fill.
            let prepared_build_directories = self.prepare_build_output(
                &loaded.config,
                id,
                &view.facts,
                &view.prepared_build_directories,
            )?;
            Ok(Some(EventKind::Reopened {
                reason: reason.to_owned(),
                prepared_build_directories,
                extra: Default::default(),
            }))
        })
    }

    pub fn abandon(&self, m: &Mutation, id: &AssignmentId, reason: &str) -> Result<AssignmentView> {
        self.terminal_verb(m, id, "abandon", reason, |_, view| {
            if view.state == State::Abandoned {
                return Ok(None);
            }
            if !transition_allowed(view.state, State::Abandoned) {
                return Err(conflict(
                    "illegal-transition",
                    format!("{id} is {} and can't be abandoned from there", view.state),
                ));
            }
            Ok(Some(EventKind::Abandoned {
                reason: reason.to_owned(),
                extra: Default::default(),
            }))
        })
    }

    /// Change the source prefixes of an assignment's writable set, as the
    /// coordinator and with a reason.
    ///
    /// The set is the bound a coordinator put on a lane, so only the
    /// coordinator moves it: a holder who could widen its own bound would
    /// have no bound. It goes both ways. Widening is the case that earned
    /// the verb, a lane whose version bump needed `Cargo.lock` and had no
    /// way to say so, but a widen-only verb is a one-way ratchet, and a
    /// mistaken widening could then be undone only by abandoning a lane that
    /// has live work. Narrowing strands nothing the lane has recorded: it
    /// changes what the finish door will accept, which is exactly what the
    /// coordinator means to do, and the check it retires has to be run
    /// again.
    ///
    /// Only the prefixes. The byte bound, build trees, and allocations are
    /// other bounds with other consequences (a smaller bound than the bytes
    /// already spent, a tree that was prepared and marked), and none of them
    /// blocked anybody. Only live work: an accepted finish or a close isn't
    /// re-judged by a later amendment, and reopening is how work comes back
    /// under a bound. Only a set that exists: adding a bound to a lane that
    /// has been working without one would change what its finish needs
    /// mid-flight, which is a redispatch, not an amendment.
    ///
    /// Removing a prefix the set doesn't hold refuses by name, because the
    /// likely cause is a typo, and a silent no-op would leave the
    /// coordinator believing a path was shut. When a broader prefix still
    /// covers it, the refusal says that, since narrowing `ext/minibeads` to
    /// `ext/minibeads/src` is removing one and adding the other. Adding a
    /// prefix the set already holds is already true and writes nothing.
    pub fn amend_writable_set(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        add: Vec<String>,
        remove: Vec<String>,
        reason: &str,
    ) -> Result<AssignmentView> {
        if reason.trim().is_empty() {
            return Err(invalid(
                "an amendment needs a reason: the holder reads it in the finish refusal that tells them to recheck, and a later reader reads it to learn why the bound moved",
            ));
        }
        let added = distinct_prefixes(add);
        let removed = distinct_prefixes(remove);
        if added.is_empty() && removed.is_empty() {
            return Err(invalid(
                "an amendment names something to change: --add-prefix, --remove-prefix, or both",
            ));
        }
        if let Some(both) = added
            .iter()
            .find(|a| removed.iter().any(|r| same_prefix(a, r)))
        {
            return Err(invalid(format!(
                "{both} is named to be added and removed in one amendment; a set can't both gain and lose a prefix"
            )));
        }
        // Only what goes in has to be a plain relative path. What comes out
        // is matched against the set as it stands, so a prefix recorded
        // before prefixes were validated can still be removed by name.
        for prefix in &added {
            if let Some(problem) = lexical_path_problem("writable prefix", prefix, true) {
                return Err(invalid(problem));
            }
        }
        let _lock = self.lock()?;
        let fingerprint = fp(
            "amend",
            m,
            id,
            json!({ "added": added, "removed": removed, "reason": reason }),
        );
        self.simple(m, id, fingerprint, Authority::Coordinator, |_, view| {
            if !view.state.is_live() {
                return Err(conflict(
                    "not-live",
                    format!("{id} is {}, and an accepted finish or a close isn't re-judged by a later amendment; reopen it to put it back under a bound", view.state),
                ));
            }
            let Some(set) = &view.facts.writable_set else {
                return Err(conflict(
                    "no-writable-set",
                    format!("{id} declares no writable set, so there's nothing to amend; a lane that has worked without one needs a redispatch to be bounded"),
                ));
            };
            for prefix in &removed {
                if set.prefixes.iter().any(|have| same_prefix(have, prefix)) {
                    continue;
                }
                let covering: Vec<&str> = set
                    .prefixes
                    .iter()
                    .map(String::as_str)
                    .filter(|have| path_within(prefix, have))
                    .collect();
                return Err(conflict(
                    "prefix-not-in-set",
                    if covering.is_empty() {
                        format!("{prefix} isn't a prefix of {id}'s writable set [{}], and a prefix comes out by the spelling it went in with", set.prefixes.join(", "))
                    } else {
                        format!("{prefix} isn't a prefix of {id}'s writable set [{}], but {} still covers it; to narrow a broader prefix, remove it and add the narrower ones", set.prefixes.join(", "), covering.join(", "))
                    },
                ));
            }
            let next = set.amended(&added, &removed);
            next.validate().map_err(|e| {
                invalid(format!(
                    "the amended set for {id} wouldn't stand: {e}"
                ))
            })?;
            if let Some(build) = &view.facts.build_output {
                build.validate(Some(&next)).map_err(|e| {
                    invalid(format!(
                        "the amended set for {id} wouldn't stand: {e}"
                    ))
                })?;
            }
            if next.prefixes == set.prefixes {
                return Ok(None);
            }
            // What changed, not what was asked: a prefix the set already
            // held was already true, and the record shouldn't claim the
            // amendment put it there.
            let added: Vec<String> = added
                .iter()
                .filter(|prefix| !set.prefixes.iter().any(|have| same_prefix(have, prefix)))
                .cloned()
                .collect();
            Ok(Some(EventKind::WritableSetAmended {
                added,
                removed: removed.clone(),
                reason: reason.to_owned(),
                extra: Default::default(),
            }))
        })
    }

    /// Check declared outputs against the writable set and record the
    /// verdict. The store measures the files itself under `root`, because a
    /// verdict it didn't verify isn't one: missing paths, directories, and
    /// symlinks are named violations, the byte total is what the files
    /// actually weigh, and there's no way to hand the door a number instead.
    /// The list names declared outputs, so a deletion doesn't belong in it.
    ///
    /// Declared build trees get measured in the same check, by walking
    /// them rather than by listing them, and a missing tree records zero
    /// bytes with a note instead of passing silently. Walking happens
    /// under the store lock, which is the price of a verdict that can't
    /// race a claim; the walk reads metadata only, so even a large
    /// target costs a listing rather than a read of its contents.
    pub fn check_writable(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        root: &Path,
        paths: Vec<String>,
    ) -> Result<WritableCheck> {
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp(
            "check-writable",
            m,
            id,
            json!({ "paths": paths, "root": absolute_path(root).display().to_string() }),
        );
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            // The operation's own verdict, not whatever check came later.
            if let EventKind::WritableSetChecked {
                paths,
                violations,
                byte_total,
                passed,
                build_output,
                source_violations,
                build_violations,
                judged_set,
                ..
            } = &prior.event
            {
                return Ok(WritableCheck {
                    paths: paths.clone(),
                    violations: violations.clone(),
                    byte_total: *byte_total,
                    passed: *passed,
                    recorded_at: prior.recorded_at,
                    claim_generation: prior.claim_generation,
                    build_output: build_output.clone(),
                    source_violations: source_violations.clone(),
                    build_violations: build_violations.clone(),
                    judged_set: judged_set.clone(),
                });
            }
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        Self::expect_holder(&view, m)?;
        if view.facts.writable_set.is_none() && view.facts.build_output.is_none() {
            return Err(invalid(format!(
                "{id} has no writable-set declaration and no build output, which is a complete assignment without the disk layer; declare one at dispatch to check paths against it"
            )));
        }
        let (mut source_violations, byte_total) = match &view.facts.writable_set {
            Some(set) => {
                let (filesystem, byte_total) = measure_writable(set, root, &paths);
                let mut violations = set.violations(&paths, Some(byte_total));
                violations.extend(filesystem);
                (violations, Some(byte_total))
            }
            // Build output alone is a complete disk declaration. The
            // check takes no listed paths then, because there's no
            // source set for them to sit inside.
            None => {
                let violations = paths
                    .iter()
                    .map(|path| {
                        format!(
                            "{path} was listed, and this assignment declares build output without a source writable set for outputs to sit inside"
                        )
                    })
                    .collect();
                (violations, None)
            }
        };
        // A listed output inside a build tree would count those bytes as
        // deliverable and as build output at once. The tree walk already
        // covers the file, so the list loses it by name.
        if let Some(build) = &view.facts.build_output {
            for path in &paths {
                for directory in build.paths() {
                    if path_within(path, directory) {
                        source_violations.push(format!(
                            "{path} sits inside build directory {directory}, whose bytes the build walk already counts"
                        ));
                    }
                }
            }
        }
        let mut build_violations: Vec<String> = Vec::new();
        let build_output = view.facts.build_output.as_ref().map(|build| {
            let work_root = self.work_root();
            let canonical = work_root.canonicalize().unwrap_or_else(|_| work_root.clone());
            if root.canonicalize().ok().as_deref() != Some(canonical.as_path()) {
                build_violations.push(format!(
                    "build-output: the check root {} isn't the worktree root {}, and one check can't judge source in one tree and build bytes in another",
                    root.display(),
                    canonical.display()
                ));
            }
            let (measured, problems) = measure_build_output(&canonical, build, self.walk_limits);
            build_violations.extend(problems);
            measured
        });
        // The combined list stays for readers and older binaries; the
        // typed halves are what the finish guards judge.
        let violations: Vec<String> = source_violations
            .iter()
            .chain(build_violations.iter())
            .cloned()
            .collect();
        // The set this verdict is about, so a later amendment can tell it
        // apart from a verdict about the set it produced.
        let judged_set = view.facts.writable_set.as_ref().map(WritableSet::digest);
        let check = WritableCheck {
            paths: paths.clone(),
            violations: violations.clone(),
            byte_total,
            passed: violations.is_empty(),
            recorded_at: m.at,
            claim_generation: view.claim_generation(),
            build_output: build_output.clone(),
            source_violations: Some(source_violations.clone()),
            build_violations: Some(build_violations.clone()),
            judged_set: judged_set.clone(),
        };
        self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            view.claim_generation(),
            EventKind::WritableSetChecked {
                paths,
                violations,
                byte_total,
                passed: check.passed,
                build_output,
                source_violations: Some(source_violations),
                build_violations: Some(build_violations),
                judged_set,
                extra: Default::default(),
            },
        )?;
        self.after(id)?;
        Ok(check)
    }
}

/// What the filesystem says about declared outputs, plus their real size.
/// Lexical prefixes don't see symlinks, so containment is judged again on
/// the canonical path relative to the canonical root: `out/up/secret.txt`
/// through a directory link resolves outside `out` and fails there, and a
/// prefix that's itself a link elsewhere can't smuggle its target in.
fn measure_writable(set: &WritableSet, root: &Path, paths: &[String]) -> (Vec<String>, u64) {
    let mut violations = Vec::new();
    let Ok(root) = root.canonicalize() else {
        return (
            vec![format!(
                "the check root {} doesn't exist, so no declared output could be measured",
                root.display()
            )],
            0,
        );
    };
    let mut total = 0u64;
    let mut counted = std::collections::BTreeSet::new();
    for path in paths {
        if lexical_path_problem("path", path, false).is_some() {
            continue; // the lexical half already named it
        }
        let candidate = root.join(path);
        let meta = match fs::symlink_metadata(&candidate) {
            Ok(meta) => meta,
            Err(_) => {
                violations.push(format!(
                    "{path} doesn't exist under the worktree root, so it can't be a declared output"
                ));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            violations.push(format!(
                "{path} is a symlink, and declared outputs are plain files inside the set"
            ));
            continue;
        }
        if !meta.is_file() {
            violations.push(format!(
                "{path} isn't a regular file, so listing it verifies nothing about the outputs under it"
            ));
            continue;
        }
        let Ok(canonical) = candidate.canonicalize() else {
            violations.push(format!(
                "{path} couldn't be resolved under {}",
                root.display()
            ));
            continue;
        };
        match canonical.strip_prefix(&root) {
            Ok(relative) => {
                let relative = relative
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                if !set.contains_lexically(&relative) {
                    // The lexical half already named a plainly out-of-set
                    // path; this line is for links that escape from inside.
                    if set.contains_lexically(path) {
                        violations.push(format!(
                            "{path} resolves to {relative}, outside the declared writable set [{}]",
                            set.prefixes.join(", ")
                        ));
                    }
                    continue;
                }
            }
            Err(_) => {
                violations.push(format!(
                    "{path} resolves outside the check root {}",
                    root.display()
                ));
                continue;
            }
        }
        if counted.insert(canonical) {
            total = total.saturating_add(meta.len());
        } else {
            violations.push(format!(
                "{path} is the same file as an earlier declared output"
            ));
        }
    }
    (violations, total)
}

/// The prefixes a caller named, each once. `out` and `out/` are one place,
/// so naming both is naming it twice.
fn distinct_prefixes(named: Vec<String>) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    for prefix in named {
        if !seen.iter().any(|have| same_prefix(have, &prefix)) {
            seen.push(prefix);
        }
    }
    seen
}

fn live_children(loaded: &Loaded, id: &AssignmentId) -> Vec<String> {
    loaded
        .folded
        .assignments
        .values()
        .filter(|child| child.facts.parent.as_ref() == Some(id) && child.state.is_live())
        .map(|child| format!("{} ({})", child.assignment_id, child.state))
        .collect()
}

/// What a refusal says when the recorded check judged a writable set a
/// coordinator has since amended. It names the amendment, because the holder
/// is the one reader who didn't make it and has to learn from this line that
/// the set moved and why.
fn amended_past_words(view: &AssignmentView, judged: &str) -> String {
    let amendment = match view.writable_amendments.last() {
        Some(last) => format!(
            "the coordinator amended it ({}: {})",
            last.op_id,
            one_line(&last.reason)
        ),
        None => "it was amended".to_owned(),
    };
    format!(
        "the recorded check judged the writable set as it stood before {amendment}, and a check doesn't carry over an amendment in either direction, so run `check-writable` again against the amended set to judge the {judged} this holder produced"
    )
}

fn guard(
    name: &str,
    status: GuardStatus,
    holder: Option<&str>,
    detail: impl Into<String>,
) -> Guard {
    Guard {
        name: name.to_owned(),
        status,
        holder: holder.map(str::to_owned),
        detail: detail.into(),
        extra: Default::default(),
    }
}

fn finish_projection(
    id: &AssignmentId,
    request: &FinishRequest,
    accepted: bool,
    refusals: &[String],
) -> String {
    if !accepted {
        return format!(
            "BLOCKED: {id} finish refused, so it stays open: {}",
            one_line(&refusals.join("; "))
        );
    }
    let mut line = format!("DONE: {id}");
    if !request.summary.is_empty() {
        line.push_str(&format!(" {}", one_line(&request.summary)));
    }
    if !request.deliverables.is_empty() {
        line.push_str(&format!(
            " (deliverables: {})",
            request
                .deliverables
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    line
}

impl AssignmentStore {
    pub fn report_finished(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        request: FinishRequest,
    ) -> Result<ReportOutcome> {
        let _lock = self.lock()?;
        self.report_finished_inner(m, id, request)
    }

    /// The finish guards, judged without writing anything. Flush asks
    /// this before admitting a queued finish, because a refusal spends the
    /// operation and a deliverable queued beside it should land first.
    fn evaluate_finish(
        &self,
        loaded: &Loaded,
        m: &Mutation,
        id: &AssignmentId,
        view: &AssignmentView,
        request: &FinishRequest,
    ) -> (Vec<String>, Vec<Guard>) {
        let mut refusals: Vec<String> = Vec::new();
        let mut guards = Vec::new();

        if view.finish.is_some() || matches!(view.state, State::Finished | State::Closed) {
            refusals.push(format!(
                "duplicate-finish: {id} already finished in epoch {} (held by {}), so a second different finish is a named conflict",
                view.epoch,
                view.finish.as_ref().map(|f| f.actor.label()).unwrap_or_else(|| "an earlier session".into())
            ));
        } else if !transition_allowed(view.state, State::Finished) {
            refusals.push(format!(
                "illegal-transition: {id} is {} and can't finish from there",
                view.state
            ));
        }

        let holder_ok = Self::expect_holder(view, m);
        match &holder_ok {
            Ok(()) => guards.push(guard(
                "claim_generation_current",
                GuardStatus::Passed,
                None,
                format!("generation {}", view.claim_generation()),
            )),
            Err(error) => {
                guards.push(guard(
                    "claim_generation_current",
                    GuardStatus::Failed,
                    Some(&m.actor.label()),
                    error.to_string(),
                ));
                refusals.push(format!("claim-generation-current: {error}"));
            }
        }

        // The backfill guard exists only where the facts carry provenance,
        // so an ordinary assignment finishes with exactly the guard list it
        // always had. A claim this door can see isn't enough on its own: an
        // older binary could have admitted one for the wrong lane, and the
        // fold already told that claim apart from the subject's.
        if let Some(verification) = &view.backfill_verification {
            if verification.automation_held {
                let subject = view
                    .facts
                    .backfill
                    .as_ref()
                    .map(|b| b.subject.label())
                    .unwrap_or_default();
                guards.push(guard(
                    "backfill_verification",
                    GuardStatus::Failed,
                    Some(&subject),
                    "neither the subject's verified claim nor a person's decision has cleared this backfill",
                ));
                refusals.push(format!(
                    "backfill-verification: {id} was backfilled for {subject} and neither that generation's claim nor a coordinator's `backfill-decision` has verified it, so this claim can't finish it"
                ));
            } else if let Some(claim) = &verification.verified_claim {
                guards.push(guard(
                    "backfill_verification",
                    GuardStatus::Passed,
                    None,
                    format!(
                        "the subject {} claimed it at generation {}",
                        claim.actor.label(),
                        claim.claim_generation
                    ),
                ));
            } else if let Some(decision) = &verification.person_decision {
                guards.push(guard(
                    "backfill_verification",
                    GuardStatus::Passed,
                    None,
                    format!(
                        "{} decided it on evidence: {}",
                        decision.decided_by.label(),
                        decision.evidence_refs.join(", ")
                    ),
                ));
            }
        }

        let live_children = live_children(loaded, id);
        if live_children.is_empty() {
            guards.push(guard(
                "no_live_children",
                GuardStatus::Passed,
                None,
                "no live direct reports",
            ));
        } else {
            guards.push(guard(
                "no_live_children",
                GuardStatus::Failed,
                Some(&m.actor.label()),
                format!("live direct reports: {}", live_children.join(", ")),
            ));
            refusals.push(format!(
                "no-live-children: {} still live, and a manager doesn't finish over live reports",
                live_children.join(", ")
            ));
        }

        let unclosed: Vec<String> = view
            .dependencies
            .iter()
            .filter(|blocker| {
                !loaded
                    .folded
                    .get(blocker)
                    .is_some_and(|b| b.state == State::Closed)
            })
            .map(|b| b.to_string())
            .collect();
        if unclosed.is_empty() {
            guards.push(guard(
                "dependencies_closed",
                GuardStatus::Passed,
                None,
                "every blocker is closed",
            ));
        } else {
            guards.push(guard(
                "dependencies_closed",
                GuardStatus::Failed,
                Some(&m.actor.label()),
                format!("unclosed blockers: {}", unclosed.join(", ")),
            ));
            refusals.push(format!(
                "dependencies-closed: {} isn't closed, and a blocker added or reopened after the claim still counts",
                unclosed.join(", ")
            ));
        }

        // One recorded check carries both disk guards, and each guard
        // judges its own half of it. Source problems don't fail the build
        // guard and an over-bound target doesn't fail the source one,
        // because a coordinator reading the finish needs to know which
        // bytes went wrong.
        let current_check = view.writable_check.as_ref().filter(|check| {
            check.claim_generation == view.claim_generation() && check.judged(view)
        });
        let stale_check = view
            .writable_check
            .as_ref()
            .filter(|check| check.claim_generation != view.claim_generation());
        // A check from this generation that judged a set the coordinator has
        // since amended. It is neither current nor from another session, so
        // it gets its own words: "no check recorded" would be untrue, and
        // the holder just watched its set change.
        let amended_past = view.writable_check.as_ref().is_some_and(|check| {
            check.claim_generation == view.claim_generation() && !check.judged(view)
        });
        match (&view.facts.writable_set, current_check, stale_check) {
            (None, _, _) => guards.push(guard(
                "writable_set",
                GuardStatus::NotApplicable,
                None,
                if view.facts.build_output.is_some() {
                    "no source writable set on this assignment"
                } else {
                    "no disk declaration on this assignment"
                },
            )),
            (Some(_), None, None) if amended_past => {
                guards.push(guard(
                    "writable_set",
                    GuardStatus::Failed,
                    Some(&m.actor.label()),
                    "check judged the set as it stood before an amendment",
                ));
                refusals.push(format!(
                    "writable-set: {}",
                    amended_past_words(view, "outputs")
                ));
            }
            (Some(_), None, None) => {
                guards.push(guard(
                    "writable_set",
                    GuardStatus::Failed,
                    Some(&m.actor.label()),
                    "no check recorded",
                ));
                refusals.push("writable-set: no `check-writable` verdict is recorded, so the door can't tell whether the outputs stayed inside the declared set".into());
            }
            (Some(_), None, Some(check)) => {
                guards.push(guard(
                    "writable_set",
                    GuardStatus::Failed,
                    Some(&m.actor.label()),
                    format!(
                        "check recorded at generation {}, current generation {}",
                        check.claim_generation,
                        view.claim_generation()
                    ),
                ));
                refusals.push(format!(
                    "writable-set: the recorded check belongs to claim generation {} and this finish is generation {}, so recheck the outputs this holder produced",
                    check.claim_generation,
                    view.claim_generation()
                ));
            }
            // The door reruns the lexical half rather than trusting the
            // recorded bit, so a pre-fix empty check or a resealed success
            // can't carry a finish. Recorded filesystem violations count
            // too, whatever the bit beside them says.
            (Some(set), Some(check), _) => {
                // The typed half, never a spelling: a writable prefix
                // called `build-output/` produces source violations that
                // start with exactly the build guard's old prefix. A
                // check from before the split charges every violation
                // here, which can fail a finish twice but can't pass one.
                let mut problems: Vec<String> = check
                    .source_violations
                    .clone()
                    .unwrap_or_else(|| check.violations.clone());
                let mut lexical = set.violations(&check.paths, check.byte_total);
                if let Some(build) = &view.facts.build_output {
                    for path in &check.paths {
                        for directory in build.paths() {
                            if path_within(path, directory) {
                                lexical.push(format!(
                                    "{path} sits inside build directory {directory}, whose bytes the build walk already counts"
                                ));
                            }
                        }
                    }
                }
                if !check.passed && check.violations.is_empty() {
                    lexical.push(
                        "the recorded check failed without naming a violation, so it proves nothing"
                            .into(),
                    );
                }
                for problem in lexical {
                    if !problems.contains(&problem) {
                        problems.push(problem);
                    }
                }
                if problems.is_empty() {
                    guards.push(guard(
                        "writable_set",
                        GuardStatus::Passed,
                        None,
                        format!(
                            "{} inside the declared set",
                            path_count_label(check.paths.len())
                        ),
                    ));
                } else {
                    guards.push(guard(
                        "writable_set",
                        GuardStatus::Failed,
                        Some(&m.actor.label()),
                        problems.join("; "),
                    ));
                    refusals.push(format!("writable-set: {}", problems.join("; ")));
                }
            }
        }

        // The build guard exists only where a dispatch declared build
        // trees, so an assignment from before they existed finishes with
        // exactly the guard list it always had. The door rejudges the
        // recorded check and then walks the trees again, because a bound
        // a lane can satisfy by checking before it builds isn't a bound.
        // The walk reads metadata only and check-writable already pays it
        // under the same lock, so the finish pays it once more.
        if let Some(build) = &view.facts.build_output {
            match (current_check, stale_check) {
                (None, None) if amended_past => {
                    guards.push(guard(
                        "build_output",
                        GuardStatus::Failed,
                        Some(&m.actor.label()),
                        "check judged the set as it stood before an amendment",
                    ));
                    refusals.push(format!(
                        "build-output: {}",
                        amended_past_words(view, "build trees")
                    ));
                }
                (None, None) => {
                    guards.push(guard(
                        "build_output",
                        GuardStatus::Failed,
                        Some(&m.actor.label()),
                        "no check recorded",
                    ));
                    refusals.push(format!(
                        "build-output: no `check-writable` verdict is recorded, so the declared build trees [{}] weren't measured against their {} byte bound",
                        build.paths().join(", "),
                        build.byte_bound
                    ));
                }
                (None, Some(check)) => {
                    guards.push(guard(
                        "build_output",
                        GuardStatus::Failed,
                        Some(&m.actor.label()),
                        format!(
                            "check recorded at generation {}, current generation {}",
                            check.claim_generation,
                            view.claim_generation()
                        ),
                    ));
                    refusals.push(format!(
                        "build-output: the recorded check belongs to claim generation {} and this finish is generation {}, so remeasure the build trees this holder filled",
                        check.claim_generation,
                        view.claim_generation()
                    ));
                }
                (Some(check), _) => {
                    // With no source set there's no other guard to own a
                    // listed path, so a check that failed for one can't
                    // slip past both guards.
                    let mut problems: Vec<String> = match &check.build_violations {
                        Some(typed) => {
                            let mut problems = typed.clone();
                            if view.facts.writable_set.is_none() {
                                problems.extend(check.source_violations.iter().flatten().cloned());
                            }
                            problems
                        }
                        // A check from before the typed split: the colon is
                        // what separates the guard's own lines from a path
                        // that merely starts with the same words, and the
                        // source guard already charged every violation.
                        None => check
                            .violations
                            .iter()
                            .filter(|v| {
                                v.starts_with("build-output:")
                                    || v.starts_with("build-output-over-bound:")
                                    || view.facts.writable_set.is_none()
                            })
                            .cloned()
                            .collect(),
                    };
                    for problem in build.check_problems(check.build_output.as_ref()) {
                        let named = if problem.starts_with("build-output") {
                            problem
                        } else {
                            format!("build-output: {problem}")
                        };
                        if !problems.contains(&named) {
                            problems.push(named);
                        }
                    }
                    // The recorded numbers prove the holder checked; the
                    // fresh walk proves the trees the finish leaves behind
                    // are still inside the bound. A tree that ballooned,
                    // reappeared, or turned into a link after the check
                    // fails here by its current name.
                    let work_root = self.work_root();
                    let canonical = work_root
                        .canonicalize()
                        .unwrap_or_else(|_| work_root.clone());
                    let (fresh, fresh_problems) =
                        measure_build_output(&canonical, build, self.walk_limits);
                    for problem in fresh_problems {
                        let named = format!("{problem} (rewalked at the finish door)");
                        if !problems.iter().any(|p| problem.starts_with(p.as_str())) {
                            problems.push(named);
                        }
                    }
                    if problems.is_empty() {
                        let measured = &fresh;
                        let notes: Vec<&str> = measured
                            .directories
                            .iter()
                            .flat_map(|d| d.notes.iter().map(String::as_str))
                            .collect();
                        guards.push(guard(
                            "build_output",
                            GuardStatus::Passed,
                            None,
                            format!(
                                "{} allocated bytes across {} build {}, bound {}{}",
                                measured.allocated_bytes,
                                measured.directories.len(),
                                if measured.directories.len() == 1 {
                                    "directory"
                                } else {
                                    "directories"
                                },
                                measured.byte_bound,
                                if notes.is_empty() {
                                    String::new()
                                } else {
                                    format!("; {}", notes.join("; "))
                                }
                            ),
                        ));
                    } else {
                        guards.push(guard(
                            "build_output",
                            GuardStatus::Failed,
                            Some(&m.actor.label()),
                            problems.join("; "),
                        ));
                        refusals.extend(problems);
                    }
                }
            }
        }

        if request.deliverables.is_empty()
            && request
                .non_code_output
                .as_deref()
                .is_none_or(|text| text.trim().is_empty())
        {
            refusals.push("deliverables: name at least one recorded deliverable, or say explicitly what the non-code output is".into());
        }
        for deliverable in &request.deliverables {
            if view.deliverable(deliverable).is_none() {
                refusals.push(format!("deliverables: {deliverable} isn't recorded on {id}; add it before finishing over it"));
            }
        }
        if request.handoff_ref.trim().is_empty() {
            refusals.push("handoff-ref: a finish claim needs a handoff pointer".into());
        }
        if request.validation_refs.is_empty()
            || request.validation_refs.iter().any(|r| r.trim().is_empty())
        {
            refusals.push(
                "validation-refs: record at least one validation pointer (pointers, not outcomes)"
                    .into(),
            );
        }
        if !request.declared_outputs_collected {
            refusals.push(
                "declared-outputs-collected: the declared outputs haven't been collected".into(),
            );
        }

        for (name, holder, detail) in [
            (
                "slot_audit",
                "wrkslots",
                "the prototype doesn't audit slots",
            ),
            (
                "queue_emptiness",
                "agentctl",
                "the prototype doesn't read agent queues",
            ),
            (
                "pushed_head",
                "git",
                "the prototype doesn't check a remote head",
            ),
        ] {
            guards.push(guard(
                name,
                GuardStatus::Unverified,
                Some(holder),
                format!(
                    "{detail}; validation pointers: {}",
                    request.validation_refs.join(", ")
                ),
            ));
        }

        (refusals, guards)
    }

    /// The finish door. A refused claim stays in history with the missing fact
    /// named, and the caller exits 75; guards the prototype can't check are
    /// recorded as unverified pointers with holders, never as passed.
    fn report_finished_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        request: FinishRequest,
    ) -> Result<ReportOutcome> {
        let loaded = self.load_mutable()?;
        let fingerprint =
            action_fingerprint(m, id, &OfflineAction::ReportFinished(request.clone()));
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            if let EventKind::FinishClaimed {
                request: prior_request,
                accepted,
                refusals,
                ..
            } = &prior.event
            {
                return Ok(ReportOutcome {
                    kind: "finished".into(),
                    accepted: *accepted,
                    refusals: refusals.clone(),
                    projection: finish_projection(id, prior_request, *accepted, refusals),
                    event_id: prior.event_id.clone(),
                    assignment: Self::view_of(&loaded, id)?,
                });
            }
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        let (refusals, guards) = self.evaluate_finish(&loaded, m, id, &view, &request);
        let accepted = refusals.is_empty();
        let event = self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            view.claim_generation(),
            EventKind::FinishClaimed {
                request: request.clone(),
                guards,
                accepted,
                refusals: refusals.clone(),
                extra: Default::default(),
            },
        )?;
        Ok(ReportOutcome {
            kind: "finished".into(),
            accepted,
            projection: finish_projection(id, &request, accepted, &refusals),
            refusals,
            event_id: event.event_id,
            assignment: self.after(id)?,
        })
    }

    pub fn report_blocked(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        claim: BlockedClaim,
    ) -> Result<ReportOutcome> {
        let _lock = self.lock()?;
        self.report_blocked_inner(m, id, claim)
    }
    fn report_blocked_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        claim: BlockedClaim,
    ) -> Result<ReportOutcome> {
        if claim.actor_needed.trim().is_empty() || claim.need.trim().is_empty() {
            return Err(invalid(
                "a blocked claim names the actor who can unblock it and what's needed",
            ));
        }
        let projection = format!(
            "BLOCKED: {id} needs {} (actor: {}, reachability: {}){}",
            one_line(&claim.need),
            one_line(&claim.actor_needed),
            claim.reachability,
            if claim.summary.is_empty() {
                String::new()
            } else {
                format!(" {}", one_line(&claim.summary))
            }
        );
        self.holder_report(
            m,
            id,
            action_fingerprint(m, id, &OfflineAction::ReportBlocked(claim.clone())),
            State::BlockedActor,
            EventKind::BlockedClaimed {
                claim,
                extra: Default::default(),
            },
            "blocked",
            projection,
        )
    }

    pub fn report_waiting(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        claim: WaitingClaim,
    ) -> Result<ReportOutcome> {
        let _lock = self.lock()?;
        self.report_waiting_inner(m, id, claim)
    }
    fn report_waiting_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        claim: WaitingClaim,
    ) -> Result<ReportOutcome> {
        let projection = format!(
            "WAITING: {id} waits for event {}{}",
            claim.event_id,
            if claim.summary.is_empty() {
                String::new()
            } else {
                format!(" {}", one_line(&claim.summary))
            }
        );
        self.holder_report(
            m,
            id,
            action_fingerprint(m, id, &OfflineAction::ReportWaiting(claim.clone())),
            State::WaitingEvent,
            EventKind::WaitingClaimed {
                claim,
                extra: Default::default(),
            },
            "waiting",
            projection,
        )
    }

    /// Blocked and waiting aren't finished, and a waiting manager keeps its
    /// reports, so neither runs the finish guards.
    #[allow(clippy::too_many_arguments)]
    fn holder_report(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        fingerprint: String,
        to: State,
        kind: EventKind,
        label: &str,
        projection: String,
    ) -> Result<ReportOutcome> {
        let loaded = self.load_mutable()?;
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            return Ok(ReportOutcome {
                kind: label.into(),
                accepted: true,
                refusals: Vec::new(),
                projection,
                event_id: prior.event_id,
                assignment: Self::view_of(&loaded, id)?,
            });
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        Self::expect_holder(&view, m)?;
        if view.state != to && !transition_allowed(view.state, to) {
            return Err(conflict(
                "illegal-transition",
                format!("{id} can't move from {} to {to}", view.state),
            ));
        }
        let event = self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            view.claim_generation(),
            kind,
        )?;
        Ok(ReportOutcome {
            kind: label.into(),
            accepted: true,
            refusals: Vec::new(),
            projection,
            event_id: event.event_id,
            assignment: self.after(id)?,
        })
    }
}

/// An unknown intent field flush couldn't put on the event, if there is
/// one. Envelope fields are the journal's to assign — an intent claiming a
/// `sequence` isn't a hint — and a queued state move can't name the `from`
/// the door reads out of the journal when it admits the move.
fn intent_extra_problem(intent: &OfflineIntent) -> Option<String> {
    const EVENT_KEYS: &[&str] = &[
        "schema",
        "event_id",
        "op_id",
        "op_fingerprint",
        "assignment_id",
        "epoch",
        "claim_generation",
        "sequence",
        "causal_predecessors",
        "actor",
        "recorded_at",
        "transition_table_hash",
        "event",
        "hash",
    ];
    if let Some(key) = intent
        .extra
        .keys()
        .find(|key| EVENT_KEYS.contains(&key.as_str()))
    {
        return Some(format!(
            "carries unknown field {key:?}, which is a journal envelope field the serializer assigns, so flush can't carry it into the event"
        ));
    }
    if matches!(&intent.action, OfflineAction::State { extra, .. } if extra.contains_key("from")) {
        return Some(
            "carries unknown field \"from\" in a queued state move, and the door reads that from the journal when it admits the move"
                .into(),
        );
    }
    None
}

impl AssignmentStore {
    /// Queue an intent without the serializer. This deliberately doesn't take
    /// the store lock or assign a sequence, and it refuses a claim outright
    /// rather than making one tentative. Publication is atomic and
    /// no-clobber, so a concurrent flush never reads half an intent and two
    /// writers can't both think they queued one operation.
    pub fn outbox_queue(&self, intent: OfflineIntent) -> Result<OfflineIntent> {
        if !self.is_initialized() {
            return Err(AssignmentError::NotInitialized(self.beads_dir.clone()));
        }
        if intent.schema != OUTBOX_SCHEMA {
            return Err(AssignmentError::NewerSchema {
                schema: intent.schema.clone(),
                location: "the intent being queued".into(),
                understood: OUTBOX_SCHEMA,
            });
        }
        refuse_forbidden_keys(&value(&intent))?;
        if let Some(problem) = intent_extra_problem(&intent) {
            return Err(conflict(
                "unknown-field",
                format!("the intent being queued {problem}"),
            ));
        }
        if matches!(intent.action, OfflineAction::Claim { .. }) {
            return Err(conflict(
                "offline-claim-refused",
                format!(
                    "a claim on {} needs the serializer, so an offline claim is refused rather than tentative; queue the work and claim on reconnect",
                    intent.assignment_id
                ),
            ));
        }
        // The outbox is a door too: an intent queued here is stored
        // bytes long before flush admits it, so its references are
        // judged now rather than after a reconnect.
        match &intent.action {
            OfflineAction::Evidence(evidence) => evidence.check_refs()?,
            OfflineAction::Deliverable(deliverable) => deliverable.check_refs()?,
            OfflineAction::DeliverableHead { head, .. } => {
                check_portable_ref("deliverable head", &head.head)?
            }
            OfflineAction::ReportFinished(request) => request.check_refs()?,
            _ => {}
        }
        if self.observation_path(&intent.op_id).exists() {
            return Err(AssignmentError::SpentOp {
                op_id: intent.op_id.clone(),
            });
        }
        // Operation ids are one namespace, so an id the journal already
        // spent can't be queued either; before, only flush noticed.
        let event_name = format!("{}.json", EventId::from_op(&intent.op_id));
        let spent_in_journal = fs::read_dir(self.root().join("records"))
            .into_iter()
            .flatten()
            .flatten()
            .any(|record| record.path().join("events").join(&event_name).exists());
        if spent_in_journal {
            return Err(AssignmentError::SpentOp {
                op_id: intent.op_id.clone(),
            });
        }
        let outbox = self.root().join("outbox");
        fs::create_dir_all(&outbox)?;
        let path = self.outbox_path(&intent.op_id);
        use std::io::Write;
        let mut staged = tempfile::Builder::new()
            .prefix(".mb-write-")
            .tempfile_in(&outbox)?;
        staged.write_all(serde_json::to_string_pretty(&intent)?.as_bytes())?;
        staged.write_all(b"\n")?;
        staged.as_file().sync_all()?;
        match fs::hard_link(staged.path(), &path) {
            Ok(()) => Ok(intent),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let existing: OfflineIntent = serde_json::from_str(&fs::read_to_string(&path)?)?;
                if existing == intent {
                    Ok(existing)
                } else {
                    Err(AssignmentError::SpentOp {
                        op_id: intent.op_id.clone(),
                    })
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Every readable intent, plus a named problem for every file that
    /// isn't one. List, flush, and doctor share this reader, so a torn or
    /// newer-schema intent can't be invisible in one and counted in another.
    fn read_outbox(&self) -> (Vec<(PathBuf, OfflineIntent)>, Vec<String>) {
        let mut intents = Vec::new();
        let mut problems = Vec::new();
        for path in json_files(&self.root().join("outbox")) {
            let parsed: std::result::Result<Value, String> = fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()));
            let value = match parsed {
                Ok(value) => value,
                Err(error) => {
                    problems.push(format!(
                        "{} isn't a readable intent ({error}), so it's kept rather than guessed at",
                        path.display()
                    ));
                    continue;
                }
            };
            if let Some(key) = forbidden_key(&value) {
                problems.push(format!(
                    "{} carries forbidden key {key:?}, so flush won't admit it",
                    path.display()
                ));
                continue;
            }
            if let Some(key) = value.get("action").and_then(unknown_tag_field) {
                problems.push(format!(
                    "{} carries unknown field {key:?} beside `kind` and `payload` in its action, and that wrapper is the one level that can't carry it through a rewrite, so the intent stays queued",
                    path.display()
                ));
                continue;
            }
            let schema = value.get("schema").and_then(Value::as_str).unwrap_or("");
            if schema != OUTBOX_SCHEMA {
                problems.push(format!(
                    "{} uses schema {schema:?} and this mb understands {OUTBOX_SCHEMA}, so the intent stays queued for a binary that does",
                    path.display()
                ));
                continue;
            }
            match serde_json::from_value::<OfflineIntent>(value) {
                Ok(intent) if self.outbox_path(&intent.op_id) != path => problems.push(format!(
                    "{} carries operation {}, which belongs in {}, so a hand copy can't queue it twice",
                    path.display(),
                    intent.op_id,
                    self.outbox_path(&intent.op_id).display()
                )),
                Ok(intent) => match intent_extra_problem(&intent) {
                    Some(problem) => problems.push(format!(
                        "{} {problem}, so the intent stays queued",
                        path.display()
                    )),
                    None => intents.push((path, intent)),
                },
                Err(error) => problems.push(format!(
                    "{} doesn't fit {OUTBOX_SCHEMA} ({error})",
                    path.display()
                )),
            }
        }
        intents.sort_by(|a, b| {
            a.1.recorded_at
                .cmp(&b.1.recorded_at)
                .then(a.1.op_id.cmp(&b.1.op_id))
        });
        (intents, problems)
    }

    pub fn outbox_list(&self) -> Result<Vec<OfflineIntent>> {
        if !self.is_initialized() {
            return Err(AssignmentError::NotInitialized(self.beads_dir.clone()));
        }
        let (intents, problems) = self.read_outbox();
        if !problems.is_empty() {
            return Err(invalid(format!(
                "the outbox holds files this mb can't list as intents: {}",
                problems.join("; ")
            )));
        }
        Ok(intents.into_iter().map(|(_, intent)| intent).collect())
    }

    /// One intent through the same door a direct mutation takes, which is
    /// what gives offline work the holder, generation, coordinator, and
    /// spent-operation checks for free. A finish that would refuse defers
    /// while `defer_finish` holds, because recording the refusal spends the
    /// operation and a deliverable queued beside it should land first.
    fn attempt_intent(&self, intent: &OfflineIntent, defer_finish: bool) -> Result<FlushAttempt> {
        let m = Mutation {
            op_id: intent.op_id.clone(),
            actor: intent.actor.clone(),
            at: intent.recorded_at,
            expected_claim_generation: intent.expected_claim_generation,
            event_extra: intent.extra.clone(),
            via_outbox: true,
        };
        let id = &intent.assignment_id;
        {
            // A queued finish would otherwise defer on its guards and then
            // fail the whole flush at the end. Contested work keeps every
            // intent queued until a coordinator resolves the merge.
            let loaded = self.load()?;
            let fingerprint = action_fingerprint(&m, id, &intent.action);
            if Self::prior(&loaded, &m, &fingerprint)?.is_none() {
                if let Some(view) = loaded.folded.get(id) {
                    Self::expect_uncontested(view)?;
                }
            }
        }
        if let OfflineAction::ReportFinished(request) = &intent.action {
            if defer_finish {
                let loaded = self.load()?;
                let fingerprint = action_fingerprint(&m, id, &intent.action);
                if Self::prior(&loaded, &m, &fingerprint)?.is_none() {
                    let view = Self::view_of(&loaded, id)?;
                    let (refusals, _) = self.evaluate_finish(&loaded, &m, id, &view, request);
                    if !refusals.is_empty() {
                        return Ok(FlushAttempt::Deferred);
                    }
                }
            }
            let outcome = self.report_finished_inner(&m, id, request.clone())?;
            return Ok(if outcome.accepted {
                FlushAttempt::Admitted
            } else {
                FlushAttempt::Refused(outcome.refusals)
            });
        }
        match intent.action.clone() {
            OfflineAction::Evidence(e) => self.add_evidence_inner(&m, id, e).map(|_| ()),
            OfflineAction::Deliverable(d) => self.add_deliverable_inner(&m, id, d).map(|_| ()),
            OfflineAction::DeliverableHead {
                deliverable_id,
                head,
                extra,
            } => self
                .add_head_inner(&m, id, &deliverable_id, head, extra)
                .map(|_| ()),
            OfflineAction::Message(message) => self.link_message_inner(&m, id, message).map(|_| ()),
            OfflineAction::State { to, reason, extra } => {
                self.set_state_inner(&m, id, to, &reason, extra).map(|_| ())
            }
            OfflineAction::DependencyAdded { blocker, extra } => {
                self.dep_add_inner(&m, id, &blocker, extra).map(|_| ())
            }
            OfflineAction::DependencyRemoved { blocker, extra } => {
                self.dep_remove_inner(&m, id, &blocker, extra).map(|_| ())
            }
            OfflineAction::ReportBlocked(claim) => {
                self.report_blocked_inner(&m, id, claim).map(|_| ())
            }
            OfflineAction::ReportWaiting(claim) => {
                self.report_waiting_inner(&m, id, claim).map(|_| ())
            }
            OfflineAction::ReportFinished(_) | OfflineAction::Claim { .. } => {
                unreachable!("handled above and before the loop")
            }
        }?;
        Ok(FlushAttempt::Admitted)
    }

    /// Revalidate queued intents under the lock, in the order they were
    /// recorded, deferring whatever isn't ready while other intents still
    /// make progress. Hash-filename order used to flush a deliverable head
    /// before its deliverable and record the head as a conflict; recorded
    /// order says what the lane meant, and the fixpoint repairs equal or
    /// skewed clocks. An intent leaves only when the journal acknowledges
    /// it with its own fingerprint, or when its refusal is recorded there.
    /// Spent operations, missing prerequisites, and unreadable files stay
    /// queued and named, because a conflict event doesn't carry the payload
    /// a person would need to retry them.
    pub fn outbox_flush(&self) -> Result<FlushReport> {
        let _lock = self.lock()?;
        let mut report = FlushReport::default();
        let (intents, problems) = self.read_outbox();
        report.kept.extend(problems);
        // An unreadable journal fences admission, not the report: every
        // intent stays queued with its payload and the reason named,
        // because a conflict event recorded around an unseen claim would
        // spend operations nobody can judge yet.
        let unrepaired = self.load()?;
        if let Some(first) = unrepaired.unreadable.first() {
            for (_, intent) in &intents {
                report.kept.push(format!(
                    "{} stays queued while the journal holds an event this mb can't read ({}: {})",
                    intent.op_id, first.name, first.detail
                ));
            }
            return Ok(report);
        }
        let loaded = self.load_mutable()?;
        let mut pending: Vec<(PathBuf, OfflineIntent, Option<AssignmentError>)> = Vec::new();
        for (path, intent) in intents {
            if matches!(intent.action, OfflineAction::Claim { .. }) {
                report.kept.push(format!(
                    "{} is an offline claim, which flush won't admit",
                    intent.op_id
                ));
            } else if !loaded
                .folded
                .assignments
                .contains_key(&intent.assignment_id)
            {
                report.kept.push(format!(
                    "{} waits for {}, which isn't in this store yet",
                    intent.op_id, intent.assignment_id
                ));
            } else {
                pending.push((path, intent, None));
            }
        }
        while !pending.is_empty() {
            let mut progress = false;
            let mut deferred = Vec::new();
            for (path, intent, _) in pending {
                match self.attempt_intent(&intent, true) {
                    Ok(FlushAttempt::Admitted) => {
                        fs::remove_file(&path)?;
                        report.admitted.push(format!(
                            "{} admitted for {}",
                            intent.op_id, intent.assignment_id
                        ));
                        progress = true;
                    }
                    Ok(FlushAttempt::Refused(refusals)) => {
                        fs::remove_file(&path)?;
                        report.conflicts.push(format!(
                            "{} was refused for {}: {}",
                            intent.op_id,
                            intent.assignment_id,
                            refusals.join("; ")
                        ));
                        progress = true;
                    }
                    Ok(FlushAttempt::Deferred) => deferred.push((path, intent, None)),
                    Err(AssignmentError::SpentOp { .. }) => {
                        // The journal holds a different payload under this
                        // operation. Dropping the intent here is how offline
                        // work used to vanish behind "already in the journal".
                        report.kept.push(format!(
                            "spent-op: {} already admitted a different payload, so the queued intent stays for a person to settle",
                            intent.op_id
                        ));
                        progress = true;
                    }
                    Err(
                        error @ (AssignmentError::Io(_)
                        | AssignmentError::Json(_)
                        | AssignmentError::Other(_)
                        | AssignmentError::NewerSchema { .. }),
                    ) => return Err(error),
                    Err(error) => deferred.push((path, intent, Some(error))),
                }
            }
            pending = deferred;
            if !progress {
                break;
            }
        }
        for (path, intent, error) in pending {
            let Some(error) = error else {
                // A finish no other intent could unblock: admit it once, so
                // history holds the honest refusal with the missing facts.
                match self.attempt_intent(&intent, false)? {
                    FlushAttempt::Admitted | FlushAttempt::Deferred => {
                        fs::remove_file(&path)?;
                        report.admitted.push(format!(
                            "{} admitted for {}",
                            intent.op_id, intent.assignment_id
                        ));
                    }
                    FlushAttempt::Refused(refusals) => {
                        fs::remove_file(&path)?;
                        report.conflicts.push(format!(
                            "{} was refused for {}: {}",
                            intent.op_id,
                            intent.assignment_id,
                            refusals.join("; ")
                        ));
                    }
                }
                continue;
            };
            // A growing record the fence superseded keeps its payload: a
            // resolution moves the generation under evidence both lanes
            // queued in good faith, and turning that into an offline
            // conflict would delete the only copy. State moves still
            // record their refusal, because the journal can say all of it.
            let growing_intent = matches!(
                intent.action,
                OfflineAction::Evidence(_)
                    | OfflineAction::Deliverable(_)
                    | OfflineAction::DeliverableHead { .. }
                    | OfflineAction::Message(_)
            );
            if matches!(
                &error,
                AssignmentError::Conflict { name, .. }
                    if name == "missing-deliverable"
                        || name == "missing-dependency"
                        || name == "merge-claim-conflict"
                        || (growing_intent && name == "stale-generation")
            ) {
                report.kept.push(format!(
                    "{} didn't revalidate yet ({error}), so it stays queued until that settles",
                    intent.op_id
                ));
                continue;
            }
            let m = Mutation {
                op_id: intent.op_id.clone(),
                actor: intent.actor.clone(),
                at: intent.recorded_at,
                expected_claim_generation: intent.expected_claim_generation,
                event_extra: intent.extra.clone(),
                via_outbox: true,
            };
            let fingerprint = action_fingerprint(&m, &intent.assignment_id, &intent.action);
            let loaded = self.load_mutable()?;
            // A flush that died after recording this conflict left both the
            // event and the file; the same fingerprint acknowledges it.
            if loaded.folded.events.iter().any(|e| {
                e.op_id == intent.op_id
                    && e.op_fingerprint == fingerprint
                    && matches!(e.event, EventKind::ConflictRecorded { .. })
            }) {
                fs::remove_file(&path)?;
                report.conflicts.push(format!(
                    "queued intent {} didn't revalidate on reconnect: {error}",
                    intent.op_id
                ));
                continue;
            }
            let view = Self::view_of(&loaded, &intent.assignment_id)?;
            let detail = format!(
                "queued intent {} didn't revalidate on reconnect: {error}",
                intent.op_id
            );
            self.admit(
                &loaded,
                &m,
                fingerprint,
                &intent.assignment_id,
                view.epoch,
                view.claim_generation(),
                EventKind::ConflictRecorded {
                    name: "offline-conflict".into(),
                    detail: detail.clone(),
                    holder: Some(m.actor.label()),
                    extra: Default::default(),
                },
            )?;
            fs::remove_file(&path)?;
            report.conflicts.push(detail);
        }
        Ok(report)
    }
}

enum FlushAttempt {
    Admitted,
    Refused(Vec<String>),
    Deferred,
}

/// Digest of one allocation directory: its own identity, then every entry
/// in sorted order with its type, identity, and contents. Symlinks record
/// their target and aren't followed, a directory reached twice is a loop
/// the plan won't chase, and anything that isn't a file, directory, or
/// symlink keeps the allocation, because opening a FIFO would hang the
/// plan.
///
/// The work is bounded, which a real allocation taught us the hard way: a
/// 1 TiB sparse file among 22,506 honest ones made `recycle-plan` read
/// zeros for over six minutes, under the store lock, before it ever
/// reached the FIFO that would have kept the tree anyway. So the walk
/// classifies every entry before it reads any of them, hashes a file's
/// allocated extents rather than its apparent size where the filesystem
/// can name them, and keeps the allocation by name once the entry or byte
/// budget runs out instead of taking unbounded time to prove a plan.
///
/// The budget isn't this allocation's own. It is the section's
/// (`super::walk`), shared with every other allocation and build tree the
/// same recycle reads, so an assignment can't buy more time under the lock
/// by declaring more trees. Content is charged for the whole tree at once,
/// after every entry is classified and every file's extents are named (a
/// pass that stops once the total passes the whole content limit) and before
/// any byte is read, so a tree whose contents don't fit is refused having
/// read nothing and charged no content. Its entries were listed first and
/// stay charged, which the refusal says.
fn allocation_digest(dir: &Path, budget: &mut WalkBudget) -> std::result::Result<String, String> {
    fn identity(meta: &fs::Metadata) -> String {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            format!("{}:{}", meta.dev(), meta.ino())
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            String::new()
        }
    }
    let root_meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    budget.begin_tree();
    let mut found: Vec<PathBuf> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    let mut visited_dirs: std::collections::BTreeSet<String> =
        [identity(&root_meta)].into_iter().collect();
    while let Some(current) = stack.pop() {
        let entries = fs::read_dir(&current).map_err(|e| format!("{}: {e}", current.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            // DirEntry's type doesn't follow links, so a symlink loop
            // records one line here and the walk never descends into it.
            if entry.file_type().map_err(|e| e.to_string())?.is_dir() {
                let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
                if !identity(&meta).is_empty() && !visited_dirs.insert(identity(&meta)) {
                    return Err(format!(
                        "{} is a directory the walk already reached, so a loop or a bind mount sits inside the allocation and the plan won't chase it",
                        path.strip_prefix(dir).unwrap_or(&path).display()
                    ));
                }
                stack.push(path.clone());
            }
            found.push(path);
            budget.visit(1).map_err(|refusal| {
                format!("{} couldn't be listed in full: {refusal}", dir.display())
            })?;
        }
    }
    found.sort();
    // Classify everything before reading anything, so a FIFO or a socket
    // keeps the tree promptly instead of after the largest file.
    let mut classified: Vec<(PathBuf, String, fs::Metadata)> = Vec::with_capacity(found.len());
    for path in found {
        let relative = path
            .strip_prefix(dir)
            .unwrap_or(&path)
            .display()
            .to_string();
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{relative}: {e}"))?;
        if !meta.file_type().is_symlink() && !meta.is_dir() && !meta.is_file() {
            return Err(format!(
                "{relative} isn't a file, directory, or symlink, so the plan can't cover it"
            ));
        }
        classified.push((path, relative, meta));
    }
    // Name every file's extents before reading any of them. That costs a
    // syscall or two an extent and no content, and it lets the tree's whole
    // content be charged, or refused for free, in one request.
    let mut extents: Vec<Option<Vec<(u64, u64)>>> = Vec::with_capacity(classified.len());
    let mut total: u64 = 0;
    let mut complete = true;
    for (path, relative, meta) in &classified {
        if meta.file_type().is_symlink() || meta.is_dir() {
            extents.push(None);
            continue;
        }
        // The file stops being named at the first extent that takes the
        // tree's total past the whole content limit, inside the file as well
        // as between files, so one fragmented file can't cost a syscall for
        // every extent it has under the lock.
        let named = file_extents(
            path,
            meta.len(),
            budget.content_limit().saturating_sub(total),
        )
        .map_err(|e| format!("{relative}: {e}"))?;
        total = total.saturating_add(named.iter().map(|(start, end)| end - start).sum());
        extents.push(Some(named));
        // Past the whole content limit the tree is refused whatever the
        // files after this one hold, so naming their extents would only
        // spend syscalls, unbudgeted, on a tree that is already named as
        // too big. The charge below refuses it with the total so far.
        if total > budget.content_limit() {
            complete = false;
            break;
        }
    }
    budget.hash(total).map_err(|refusal| refusal.to_string())?;
    if !complete {
        // The early stop above is always refused by the charge, so this is
        // unreachable; but a digest over a partly named tree must never be
        // returned, so a broken assumption keeps the tree instead.
        return Err("its extents were only partly named, so the plan can't cover it".into());
    }
    let mut lines = vec![format!("dir . {}", identity(&root_meta))];
    for ((path, relative, meta), named) in classified.iter().zip(&extents) {
        if meta.file_type().is_symlink() {
            let target = fs::read_link(path).map_err(|e| format!("{relative}: {e}"))?;
            lines.push(format!(
                "symlink {relative} {} -> {}",
                identity(meta),
                target.display()
            ));
        } else if meta.is_dir() {
            lines.push(format!("dir {relative} {}", identity(meta)));
        } else {
            let hash = hash_file_contents(path, meta.len(), named.as_deref().unwrap_or(&[]))
                .map_err(|e| format!("{relative}: {e}"))?;
            lines.push(format!(
                "file {relative} {} {} {hash}",
                identity(meta),
                meta.len()
            ));
        }
    }
    Ok(sha256_hex(lines.join("\n").as_bytes()))
}

/// The byte ranges of one file the disk actually holds. `SEEK_DATA` and
/// `SEEK_HOLE` name the allocated extents on Unix; a filesystem that won't
/// name them gets the whole file as one range, so what is charged is what
/// will be read either way.
///
/// `past` is how many bytes of data the caller still has room for. Naming
/// stops at the first extent that takes the running total past it, and what
/// comes back is then a prefix the caller must not hash, only report as too
/// big.
fn file_extents(path: &Path, len: u64, past: u64) -> std::result::Result<Vec<(u64, u64)>, String> {
    let file = fs::File::open(path).map_err(|e| e.to_string())?;
    Ok(data_extents(&file, len, past).unwrap_or_else(|| vec![(0, len)]))
}

/// One file's contents, hashed over the bytes the disk actually holds. The
/// extents come from [`file_extents`], and their offsets ride in the hash
/// beside the bytes, so a sparse file costs its real data and a hole can't
/// move without changing the digest. The caller has already charged these
/// bytes to its budget, before any read of the tree started.
fn hash_file_contents(
    path: &Path,
    len: u64,
    extents: &[(u64, u64)],
) -> std::result::Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let mut buffer = [0u8; 65_536];
    for &(start, end) in extents {
        hasher.update(start.to_le_bytes());
        hasher.update(end.to_le_bytes());
        file.seek(SeekFrom::Start(start))
            .map_err(|e| e.to_string())?;
        let mut left = end - start;
        while left > 0 {
            let want = left.min(buffer.len() as u64) as usize;
            let read = file.read(&mut buffer[..want]).map_err(|e| e.to_string())?;
            if read == 0 {
                return Err("it shrank while the plan was hashing it".into());
            }
            hasher.update(&buffer[..read]);
            left -= read as u64;
        }
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[cfg(test)]
thread_local! {
    /// How many extents `data_extents` named on this thread, so a test can see
    /// where a stop landed, through the plan, without depending on who runs it.
    pub(super) static EXTENTS_NAMED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The extents `SEEK_DATA` and `SEEK_HOLE` name, stopping at the first one
/// that takes their running total past `past` bytes. A filesystem that won't
/// name extents answers `None`.
#[cfg(unix)]
pub(super) fn data_extents(file: &fs::File, len: u64, past: u64) -> Option<Vec<(u64, u64)>> {
    use std::os::unix::io::AsRawFd;
    if len == 0 {
        return Some(Vec::new());
    }
    let mut extents = Vec::new();
    let mut named: u64 = 0;
    let mut offset: i64 = 0;
    let len_i64 = i64::try_from(len).ok()?;
    while offset < len_i64 {
        // SAFETY: the fd belongs to the open file, and lseek with
        // SEEK_DATA/SEEK_HOLE only reports positions.
        let data = unsafe { libc::lseek(file.as_raw_fd(), offset, libc::SEEK_DATA) };
        if data < 0 {
            // ENXIO means no data from here on; anything else means this
            // filesystem won't name extents and the caller reads plainly.
            return if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENXIO) {
                Some(extents)
            } else {
                None
            };
        }
        let hole = unsafe { libc::lseek(file.as_raw_fd(), data, libc::SEEK_HOLE) };
        if hole <= data {
            return None;
        }
        let end = hole.min(len_i64) as u64;
        extents.push((data as u64, end));
        #[cfg(test)]
        EXTENTS_NAMED.with(|count| count.set(count.get() + 1));
        named = named.saturating_add(end.saturating_sub(data as u64));
        if named > past {
            return Some(extents);
        }
        offset = hole;
    }
    Some(extents)
}

#[cfg(not(unix))]
pub(super) fn data_extents(_file: &fs::File, _len: u64, _past: u64) -> Option<Vec<(u64, u64)>> {
    None
}

impl AssignmentStore {
    /// The filesystem half of a recycle decision, shared by the plan and by
    /// execution's recheck just before removal so the two can't drift. The
    /// store lock doesn't lock the scratch filesystem, which is why the
    /// digest is compared again at the last moment.
    /// Why held backfilled work keeps its disk, in the words a plan shows.
    /// One spelling for allocations and build trees, because a coordinator
    /// reading either half shouldn't have to work out that they're the same
    /// bar.
    fn backfill_hold_problem(view: &AssignmentView) -> Option<String> {
        view.automation_held().then(|| {
            let subject = view
                .facts
                .backfill
                .as_ref()
                .map(|b| b.subject.label())
                .unwrap_or_default();
            format!(
                "{} was backfilled for {subject} and neither that generation's verified claim nor a person's decision has cleared it, so it isn't eligible for recycling and its data is kept",
                view.assignment_id
            )
        })
    }

    /// `cover` says whether the caller could still remove this allocation.
    /// The digest walk is the one costly step, and it only matters to a
    /// removal, so an allocation that is kept regardless (already a problem
    /// of the caller's, or one found here) isn't walked and spends nothing
    /// from the section; the plan names why it stays without it.
    fn inspect_allocation(
        &self,
        config: &Config,
        view: &AssignmentView,
        allocation: &AllocationId,
        budget: &mut WalkBudget,
        cover: bool,
    ) -> (Option<PathBuf>, Vec<String>, Option<String>, MarkerState) {
        let Some(root) = self.scratch_root(config) else {
            return (
                None,
                vec!["no scratch root is configured, so the prototype didn't create this allocation and won't remove it".into()],
                None,
                MarkerState::Unknown,
            );
        };
        // A symlinked scratch root plans the place it actually names, so
        // a coordinator approves what would really go away.
        let shown_root =
            if fs::symlink_metadata(&root).is_ok_and(|meta| meta.file_type().is_symlink()) {
                root.canonicalize().unwrap_or_else(|_| root.clone())
            } else {
                root.clone()
            };
        let path = shown_root.join(allocation.as_str());
        let mut problems = Vec::new();
        if let Some(owned) = self.scratch_overlap(&root) {
            problems.push(format!(
                "the configured scratch root {} overlaps {owned}, which the store itself owns, so nothing under it is recyclable however its marker reads",
                root.display()
            ));
            return (Some(path), problems, None, MarkerState::Unknown);
        }
        match fs::symlink_metadata(&path) {
            Err(_) => problems.push(format!("{} doesn't exist", path.display())),
            Ok(meta) if meta.file_type().is_symlink() => problems.push(format!(
                "{} is a symlink, and recycling a link would claim more than removing it does",
                path.display()
            )),
            Ok(meta) if !meta.is_dir() => {
                problems.push(format!("{} isn't a directory", path.display()))
            }
            Ok(_) => {}
        }
        if !problems.is_empty() {
            return (Some(path), problems, None, MarkerState::Unknown);
        }
        let marker = marker_state(&path, config, &view.assignment_id, allocation);
        if marker == MarkerState::Unknown {
            problems.push(format!(
                "{} has no marker for this store's {}/{allocation}, and unknown or unsure data is kept",
                path.display(),
                view.assignment_id
            ));
        }
        // Equality, not a prefix: the root itself and a sibling allocation
        // both satisfy starts_with, and neither is this allocation.
        let exact = path
            .canonicalize()
            .ok()
            .zip(root.canonicalize().ok())
            .is_some_and(|(path, root)| path == root.join(allocation.as_str()));
        if !exact {
            problems.push(format!(
                "{} doesn't resolve to exactly its own place under the prototype's scratch root",
                path.display()
            ));
        }
        if !cover || !problems.is_empty() {
            return (Some(path), problems, None, marker);
        }
        let digest = match allocation_digest(&path, budget) {
            Ok(digest) => Some(digest),
            Err(problem) => {
                problems.push(format!(
                    "{} couldn't be covered by a plan: {problem}",
                    path.display()
                ));
                None
            }
        };
        (Some(path), problems, digest, marker)
    }

    /// What keeps a present build tree from being removed whatever its
    /// contents say: pinned retention, a tree this store never prepared or
    /// marked, and another dispatch that still holds it. None of it reads
    /// the tree beyond its marker, so it is settled before any walk.
    fn build_removal_blockers(
        &self,
        loaded: &Loaded,
        view: &AssignmentView,
        declared: &str,
        dir: &Path,
    ) -> Vec<String> {
        let mut problems = Vec::new();
        if view.facts.retention == Retention::Pinned {
            problems.push(
                "pinned: quarantined with its holder alarmed, never salvaged or deleted".into(),
            );
        }
        if !view
            .prepared_build_directories
            .iter()
            .any(|p| p == declared)
        {
            problems.push(format!(
                "{} wasn't recorded as prepared by this store at dispatch or reopening; a tree that already held bytes was bound and never claimed, and a marker planted afterwards from committed config values isn't ownership, so shared or unsure data is kept",
                dir.display()
            ));
        }
        if !has_own_build_marker(dir, &loaded.config, &view.assignment_id, declared) {
            problems.push(format!(
                "{} has no marker for this store's {}/{declared}; a tree that already held bytes at dispatch was bound and never claimed, and shared or unsure data is kept",
                dir.display(),
                view.assignment_id
            ));
        }
        for other in loaded.folded.assignments.values() {
            if other.assignment_id == view.assignment_id {
                continue;
            }
            let Some(build) = &other.facts.build_output else {
                continue;
            };
            for path in build.paths() {
                if !path_within(path, declared) && !path_within(declared, path) {
                    continue;
                }
                // Abandoned or released sharers hold no claim on the tree;
                // blocking deletion on them forever helped nobody, since
                // their own bound might be the smaller one.
                let releasable = (matches!(other.state, State::Finished | State::Closed)
                    && other.harvested()
                    || matches!(other.state, State::Abandoned | State::Released))
                    && other.facts.retention != Retention::Pinned
                    && !other.build_output_kept.iter().any(|d| d.path == path);
                if !releasable {
                    problems.push(format!(
                        "{} also declares {path} and is {}, so this tree isn't {}'s to delete",
                        other.assignment_id, other.state, view.assignment_id
                    ));
                }
            }
        }
        problems
    }

    /// What a plan would do with one build tree, shared by planning and
    /// by execution's recheck just before removal so the two can't drift.
    ///
    /// Removal clears the same bar an allocation does — finished and
    /// harvested, ephemeral, this store's own marker, exactly its own
    /// place under the worktree root, a digest the plan covers — plus one
    /// bar allocations never needed, because two dispatches can declare
    /// one target: nobody else may still hold a claim on the tree. An
    /// explicit keep clears a lower bar on purpose, since recording the
    /// cost of a pre-existing shared tree is the whole point of keeping
    /// it, but the measurement itself still has to be honest.
    fn plan_build_entry(
        &self,
        loaded: &Loaded,
        view: &AssignmentView,
        declared: &str,
        keep: bool,
        seen: &mut std::collections::BTreeSet<(u64, u64)>,
        budget: &mut WalkBudget,
    ) -> RecycleBuildEntry {
        let work_root = self.work_root();
        let root = work_root.canonicalize().unwrap_or(work_root);
        let dir = root.join(declared);
        let mut problems = Vec::new();
        problems.extend(Self::backfill_hold_problem(view));
        if !matches!(view.state, State::Finished | State::Closed) {
            problems.push(format!(
                "{} is {}, not terminal in a recyclable way; only finished or closed work whose outputs were collected recycles or keeps its build output",
                view.assignment_id, view.state
            ));
        }
        if !view.harvested() {
            problems.push(
                "no accepted finish collected the declared outputs, and harvest evidence alone doesn't prove collection".into(),
            );
        }
        // Whether a tree is there takes one stat, and a path the door would
        // never have accepted is judged by the walk, which refuses it
        // before it reads anything.
        let lexical_ok = lexical_path_problem("build directory", declared, false).is_none();
        let present = !lexical_ok
            || !fs::symlink_metadata(&dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        let already = view.build_output_removed.iter().any(|d| d.path == declared);
        if already && present {
            problems.push(
                "already recycled, so a directory there now is new data this assignment doesn't own"
                    .into(),
            );
        }
        // What keeps a tree whatever its contents say doesn't need a walk,
        // and the walk is the section's to spend: it would take the
        // neighbours' room for an answer it can't change. An explicit keep
        // is walked, because recording its cost is what keeping it is for,
        // and so is any tree nothing has yet decided to keep.
        let removal_blockers =
            (!keep && present).then(|| self.build_removal_blockers(loaded, view, declared, &dir));
        let skip_walk = lexical_ok
            && present
            && (!problems.is_empty()
                || removal_blockers
                    .as_ref()
                    .is_some_and(|blockers| !blockers.is_empty()));
        let walk = if skip_walk {
            BuildWalk::unwalked(declared)
        } else {
            walk_build_directory(&root, declared, seen, budget)
        };
        problems.extend(walk.problems.iter().cloned());
        if !walk.measurement.present {
            let (action, reasons) = if problems.is_empty() {
                (
                    "absent".to_owned(),
                    vec![format!(
                        "{declared} doesn't exist, so there's nothing to remove and the eviction accounting records zero bytes"
                    )],
                )
            } else {
                ("keep".to_owned(), problems)
            };
            return RecycleBuildEntry {
                directory: declared.to_owned(),
                path: Some(dir),
                action,
                explicit_keep: false,
                reasons,
                digest: None,
                measurement: walk.measurement,
            };
        }
        if keep {
            let (action, explicit_keep, reasons) = if problems.is_empty() {
                (
                    "keep".to_owned(),
                    true,
                    vec![
                        format!(
                            "kept at the coordinator's request, at {} allocated bytes",
                            walk.measurement.allocated_bytes
                        ),
                        "kept bytes stay in counters and doctor until eviction, and they aren't offered to another assignment".into(),
                    ]
                    .into_iter()
                    .chain(walk.uncoverable.iter().cloned())
                    .chain(
                        (view.facts.retention == Retention::Pinned).then(|| {
                            "pinned: quarantined with its holder alarmed, never salvaged or deleted"
                                .into()
                        }),
                    )
                    .collect(),
                )
            } else {
                ("keep".to_owned(), false, problems)
            };
            return RecycleBuildEntry {
                directory: declared.to_owned(),
                path: Some(dir),
                action,
                explicit_keep,
                reasons,
                digest: walk.digest,
                measurement: walk.measurement,
            };
        }
        // Whether the tree is there is the walk's own answer when it ran, so
        // a tree that appeared after the first stat gets judged here.
        problems.extend(
            removal_blockers
                .unwrap_or_else(|| self.build_removal_blockers(loaded, view, declared, &dir)),
        );
        problems.extend(walk.uncoverable.iter().cloned());
        // A tree the plan chose not to walk has no digest because nobody
        // looked, and the reason it is kept is already in `problems`; saying
        // a plan digest "couldn't" cover it reads as an attempt that failed.
        if !skip_walk && walk.digest.is_none() && walk.problems.is_empty() {
            problems.push(format!(
                "{} couldn't be covered by a plan digest",
                dir.display()
            ));
        }
        let bytes = walk.measurement.allocated_bytes;
        let (action, reasons) = if problems.is_empty() {
            (
                "remove".to_owned(),
                vec![
                    format!(
                        "own build directory {declared} prepared by this store under the worktree root, at {bytes} allocated bytes"
                    ),
                    format!("{} is {}", view.assignment_id, view.state),
                    "the accepted finish collected the declared outputs".into(),
                    "the plan digest covers every entry's identity, size, and timestamp, plus the marker's bytes; build output is regenerable, so the plan doesn't read its contents under the lock".into(),
                    "delete and recreate later; there's no warm pool".into(),
                ],
            )
        } else {
            ("keep".to_owned(), problems)
        };
        RecycleBuildEntry {
            directory: declared.to_owned(),
            path: Some(dir),
            action,
            explicit_keep: false,
            reasons,
            digest: walk.digest,
            measurement: walk.measurement,
        }
    }

    fn plan(&self, loaded: &Loaded, view: &AssignmentView, keep_build: bool) -> RecyclePlan {
        // One budget for the whole plan, spent by every allocation and
        // build tree it reads, in declared order.
        let mut budget = WalkBudget::new(self.walk_limits, SectionKind::Recycle);
        let mut entries = Vec::new();
        for allocation in &view.facts.allocations {
            // Keeping build output recycles the allocations beside it, so
            // evicting the tree later has to read a gone allocation as
            // absent rather than as trouble that fails every later plan.
            let gone = self
                .scratch_root(&loaded.config)
                .map(|root| root.join(allocation.as_str()))
                .filter(|path| {
                    view.recycled_allocations.contains(allocation)
                        && fs::symlink_metadata(path)
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                });
            if let Some(path) = gone {
                entries.push(RecycleEntry {
                    allocation_id: allocation.clone(),
                    path: Some(path),
                    action: "absent".into(),
                    reasons: vec!["already recycled, and the directory is gone".into()],
                    digest: None,
                });
                continue;
            }
            let mut problems = Vec::new();
            problems.extend(Self::backfill_hold_problem(view));
            if view.facts.retention == Retention::Pinned {
                problems.push(
                    "pinned: quarantined with its holder alarmed, never salvaged or deleted".into(),
                );
            }
            if !matches!(view.state, State::Finished | State::Closed) {
                problems.push(format!(
                    "{} is {}, not terminal in a recyclable way; only finished or closed work whose outputs were collected recycles",
                    view.assignment_id, view.state
                ));
            }
            if !view.harvested() {
                problems.push(
                    "no accepted finish collected the declared outputs, and harvest evidence alone doesn't prove collection".into(),
                );
            }
            if view.recycled_allocations.contains(allocation) {
                problems.push(
                    "already recycled, so a directory there now is new data this assignment doesn't own"
                        .into(),
                );
            }
            // A directory that's gone with no record of its removal is what
            // a crash between the delete and the journal write leaves. If
            // everything else that clears a removal already holds, the end
            // state is the one a recycle exists to produce, so this recycle
            // records it, the same way an absent build tree records its
            // removal. Without this the retry kept the allocation "because
            // it doesn't exist" and the journal never learned it was gone.
            if problems.is_empty() {
                if let Some(path) = self
                    .scratch_root(&loaded.config)
                    .filter(|root| self.scratch_overlap(root).is_none())
                    .map(|root| root.join(allocation.as_str()))
                    .filter(|path| {
                        fs::symlink_metadata(path)
                            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    })
                {
                    entries.push(RecycleEntry {
                        allocation_id: allocation.clone(),
                        path: Some(path),
                        action: "absent".into(),
                        reasons: vec![
                            "the directory is already gone and the journal doesn't record its removal, as after a crash between the delete and the journal write; recycling records it".into(),
                        ],
                        digest: None,
                    });
                    continue;
                }
            }
            // A tree that stays whatever its digest says isn't walked: the
            // walk can't change the answer, and what it would spend is the
            // neighbours' (a pinned or unfinished assignment's trees
            // otherwise spend the section on data nothing was going to
            // remove).
            let (path, filesystem, digest, marker) = self.inspect_allocation(
                &loaded.config,
                view,
                allocation,
                &mut budget,
                problems.is_empty(),
            );
            problems.extend(filesystem);
            let (action, reasons) = if problems.is_empty() {
                let mut reasons = vec![
                    format!("own allocation {allocation} created by this prototype under its scratch root"),
                    format!("{} is {}", view.assignment_id, view.state),
                    "the accepted finish collected the declared outputs".into(),
                    "the plan digest covers the directory, its marker, and its contents".into(),
                    "delete and recreate later; there's no warm pool".into(),
                ];
                if marker == MarkerState::Legacy {
                    reasons.push(
                        "its marker predates store-bound markers, and the journal records this allocation on this assignment; create no longer adopts such a marker".into(),
                    );
                }
                ("remove".to_owned(), reasons)
            } else {
                ("keep".to_owned(), problems)
            };
            entries.push(RecycleEntry {
                allocation_id: allocation.clone(),
                path,
                action,
                reasons,
                digest,
            });
        }
        let mut seen = std::collections::BTreeSet::new();
        let build_output: Vec<RecycleBuildEntry> = view
            .facts
            .build_output
            .as_ref()
            .map(|build| {
                build
                    .paths()
                    .into_iter()
                    .map(|declared| {
                        self.plan_build_entry(
                            loaded,
                            view,
                            declared,
                            keep_build,
                            &mut seen,
                            &mut budget,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        let safe = !(entries.is_empty() && build_output.is_empty())
            && entries
                .iter()
                .all(|e| matches!(e.action.as_str(), "remove" | "absent"))
            && build_output
                .iter()
                .all(|e| matches!(e.action.as_str(), "remove" | "absent") || e.explicit_keep);
        // A plan with no build trees hashes exactly what it always did,
        // so a hash read before build output existed still matches.
        let mut hashed = json!({
            "assignment_id": view.assignment_id.as_str(),
            "partition": loaded.config.partition.as_str(),
            "store": loaded.config.store_identity(),
            "state": view.state.as_str(),
            "epoch": view.epoch.get(),
            "claim_generation": view.claim_generation().get(),
            "entries": value(&entries),
        });
        if !build_output.is_empty() {
            hashed["build_output"] = value(&build_output);
        }
        let plan_hash = fingerprint(&hashed);
        RecyclePlan {
            assignment_id: view.assignment_id.clone(),
            state: view.state,
            safe,
            plan_hash,
            entries,
            note: if build_output.is_empty() {
                "slice 1 recycles only allocations this prototype itself created under its own scratch root, and execution rechecks this plan and each directory again before removing it".into()
            } else {
                "recycling removes only allocations and build directories this store itself prepared and marked, rechecking this plan and each directory again before removing it; a build tree that already held bytes at dispatch was bound, never claimed, so it's kept and its cost can be recorded with --keep-build-output".into()
            },
            build_output,
        }
    }

    pub fn recycle_plan(&self, id: &AssignmentId) -> Result<RecyclePlan> {
        self.recycle_plan_keeping(id, false)
    }

    /// The plan a coordinator reads before keeping build output on
    /// purpose. The hash covers the intention, because a plan approved
    /// for keeping a tree shouldn't authorize deleting it.
    pub fn recycle_plan_keeping(&self, id: &AssignmentId, keep_build: bool) -> Result<RecyclePlan> {
        // The lock covers the snapshot of the journal and nothing else. The
        // walks that hash allocations and build trees read the scratch and
        // work trees, which the store lock never protected, and a plan
        // writes nothing, so holding the lock through them only made every
        // other command wait on a coordinator who asked for a plan. The
        // plan hash names what the journal and the trees held when it was
        // read, and execution rechecks both under the lock before it
        // removes anything.
        let loaded = {
            let _lock = self.lock()?;
            self.load()?
        };
        Ok(self.plan(&loaded, &Self::view_of(&loaded, id)?, keep_build))
    }

    pub fn recycle(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        expected_plan_hash: Option<&str>,
    ) -> Result<RecycleReport> {
        self.recycle_keeping(m, id, expected_plan_hash, false)
    }

    /// Recycle, optionally keeping the declared build output on purpose.
    /// A kept tree records its measured cost in the journal, and those
    /// bytes stay in counters and doctor until a later recycle evicts
    /// them. Keeping is accounting, not a warm pool: nothing offers the
    /// tree to another assignment.
    pub fn recycle_keeping(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        expected_plan_hash: Option<&str>,
        keep_build: bool,
    ) -> Result<RecycleReport> {
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        // The flag joins the fingerprint only when it's set, so an
        // operation admitted before build output existed still retries
        // as itself instead of reading as spent.
        let mut intent = json!({ "plan_hash": expected_plan_hash });
        if keep_build {
            intent["keep_build_output"] = json!(true);
        }
        let fingerprint = fp("recycle", m, id, intent);
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            if let EventKind::Recycled {
                removed,
                kept,
                build_output_removed,
                build_output_kept,
                ..
            } = &prior.event
            {
                return Ok(RecycleReport {
                    removed: removed.clone(),
                    kept: kept.clone(),
                    build_output_removed: build_output_removed.clone(),
                    build_output_kept: build_output_kept.clone(),
                    assignment: Self::view_of(&loaded, id)?,
                });
            }
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        Self::expect_coordinator(&loaded, &view, m)?;
        let plan = self.plan(&loaded, &view, keep_build);
        if let Some(expected) = expected_plan_hash {
            if expected != plan.plan_hash {
                return Err(conflict(
                    "recycle-plan-changed",
                    format!("the plan rechecked at execution differs from {expected}, because the assignment or the data it covers moved; read a fresh plan before removing anything"),
                ));
            }
        }
        // The recheck reads only what the plan chose to remove, a subset of
        // what the plan read, so a fresh budget of the same size can't run
        // out on a tree the plan covered. It is its own section's budget,
        // not what the plan had left.
        let mut recheck = WalkBudget::new(self.walk_limits, SectionKind::Recycle);
        let mut removed = Vec::new();
        let mut kept = Vec::new();
        for entry in &plan.entries {
            if entry.action == "absent" {
                // Gone already. Record the removal unless the journal has
                // it, so a delete that outran its journal write is
                // recovered by running the recycle again.
                if !view.recycled_allocations.contains(&entry.allocation_id) {
                    removed.push(entry.allocation_id.clone());
                }
                continue;
            }
            if entry.action != "remove" {
                kept.push(format!(
                    "{}: {}",
                    entry.allocation_id,
                    entry.reasons.join("; ")
                ));
                continue;
            }
            let path = entry.path.as_ref().expect("a removable entry has a path");
            // The scratch filesystem isn't under the store lock, so judge
            // the directory once more at the last moment. A same-user
            // process can still swap data after this; closing that window
            // needs a quarantine rename with its own crash states.
            let (_, problems, digest, _) = self.inspect_allocation(
                &loaded.config,
                &view,
                &entry.allocation_id,
                &mut recheck,
                true,
            );
            if !problems.is_empty() || digest != entry.digest {
                kept.push(format!(
                    "{}: the directory changed since the plan ({}), so unsure data is kept",
                    entry.allocation_id,
                    if problems.is_empty() {
                        "its contents digest moved".to_owned()
                    } else {
                        problems.join("; ")
                    }
                ));
                continue;
            }
            match fs::remove_dir_all(path) {
                Ok(()) => removed.push(entry.allocation_id.clone()),
                // Record what did go below rather than aborting with the
                // record still claiming every allocation exists.
                Err(error) => kept.push(format!(
                    "{}: removal failed ({error}), so it's kept and named",
                    entry.allocation_id
                )),
            }
        }
        let mut build_removed = Vec::new();
        let mut build_kept = Vec::new();
        for entry in &plan.build_output {
            if entry.action == "keep" && !entry.explicit_keep {
                kept.push(format!(
                    "build {}: {}",
                    entry.directory,
                    entry.reasons.join("; ")
                ));
                continue;
            }
            // Judge the tree once more at the last moment, the same way
            // allocations are judged. The digest can't see a same-size,
            // same-timestamp content swap, and a same-user process can
            // still race the removal itself; build output is regenerable,
            // so that's the window this prototype accepts and names.
            let mut seen = std::collections::BTreeSet::new();
            let now = self.plan_build_entry(
                &loaded,
                &view,
                &entry.directory,
                keep_build,
                &mut seen,
                &mut recheck,
            );
            if now.action != entry.action
                || now.explicit_keep != entry.explicit_keep
                || now.digest != entry.digest
            {
                kept.push(format!(
                    "build {}: the directory changed since the plan ({}), so unsure data is kept",
                    entry.directory,
                    if now.reasons == entry.reasons {
                        "its metadata digest moved".to_owned()
                    } else {
                        now.reasons.join("; ")
                    }
                ));
                continue;
            }
            match entry.action.as_str() {
                "absent" => {
                    if !view
                        .build_output_removed
                        .iter()
                        .any(|d| d.path == entry.directory)
                    {
                        build_removed.push(entry.measurement.clone());
                    }
                }
                "keep" => build_kept.push(entry.measurement.clone()),
                _ => {
                    let path = entry.path.as_ref().expect("a removable entry has a path");
                    match fs::remove_dir_all(path) {
                        Ok(()) => build_removed.push(entry.measurement.clone()),
                        Err(error) => kept.push(format!(
                            "build {}: removal failed ({error}), so it's kept and named",
                            entry.directory
                        )),
                    }
                }
            }
        }
        if removed.is_empty() && build_removed.is_empty() && build_kept.is_empty() {
            return Ok(RecycleReport {
                removed,
                kept,
                build_output_removed: build_removed,
                build_output_kept: build_kept,
                assignment: view,
            });
        }
        self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            view.claim_generation(),
            EventKind::Recycled {
                removed: removed.clone(),
                kept: kept.clone(),
                build_output_removed: build_removed.clone(),
                build_output_kept: build_kept.clone(),
                extra: Default::default(),
            },
        )?;
        Ok(RecycleReport {
            removed,
            kept,
            build_output_removed: build_removed,
            build_output_kept: build_kept,
            assignment: self.after(id)?,
        })
    }

    /// Closed assignments stay until an explicit prune, and slice 1 ships
    /// prune as a report only. It removes nothing and says so.
    pub fn prune(&self, closed_before: Timestamp) -> Result<PruneReport> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        let candidates = loaded
            .folded
            .assignments
            .values()
            .filter(|v| {
                v.state == State::Closed
                    && !v.automation_held()
                    && v.closed_at.is_some_and(|at| at < closed_before)
            })
            .map(|v| v.assignment_id.clone())
            .collect();
        Ok(PruneReport {
            dry_run: true,
            closed_before,
            candidates,
            note: "report only in slice 1: nothing was removed, because retention deserves an exit review before it deletes history".into(),
        })
    }
}

impl AssignmentStore {
    fn live_conflicts(&self, loaded: &Loaded, at: Timestamp) -> Vec<Conflict> {
        let mut conflicts = Vec::new();
        for view in loaded.folded.assignments.values() {
            let mut add = |mut conflict: Conflict| {
                conflict.assignment_id = Some(view.assignment_id.clone());
                conflicts.push(conflict);
            };
            if let Some(claim) = &view.claim {
                if loaded.claim_files.get(&view.assignment_id) != Some(claim) {
                    add(Conflict::new(
                        "claim-projection-lagging",
                        ConflictCategory::Claim,
                        format!("the claim file for {} doesn't match the journal at generation {}, which a crash between the event append and the claim write leaves behind; the store stays readable and the next mutation repairs the projection before admitting anything", view.assignment_id, claim.generation),
                    ).held_by(claim.holder.as_ref().map(Actor::label).unwrap_or_else(|| view.created_by.label())));
                }
            }
            if view.task_ref_present_at_dispatch {
                if let Some(task) = &view.facts.task_ref {
                    match self.observe_task(task) {
                        TaskObservation::Missing => add(Conflict::new(
                            "task-ref-deleted",
                            ConflictCategory::TaskRef,
                            format!("human issue {task} is gone, so the reference from {} is tombstoned; nothing recreates the task", view.assignment_id),
                        ).held_by(view.created_by.label())),
                        TaskObservation::Present { closed: true } if view.state.is_live() => add(Conflict::new(
                            "task-closed-while-active",
                            ConflictCategory::TaskRef,
                            format!("human issue {task} is closed while {} is {}, which a person should settle; the assignment doesn't edit the issue", view.assignment_id, view.state),
                        ).held_by(view.created_by.label())),
                        TaskObservation::Present { .. } => {}
                    }
                }
            }
            if view.facts.retention == Retention::Pinned
                && view
                    .facts
                    .allocation_lease_until
                    .is_some_and(|until| at >= until)
                && !view.facts.allocations.is_empty()
            {
                add(Conflict::new(
                    "pinned-allocation-expired",
                    ConflictCategory::Claim,
                    format!("pinned allocations for {} passed their lease, so they're quarantined and the holder is alarmed; nothing pinned gets salvaged or deleted", view.assignment_id),
                ).held_by(view.created_by.label()));
            }
        }
        for id in loaded.claim_files.keys() {
            if !loaded.folded.assignments.contains_key(id) {
                let mut conflict = Conflict::new(
                    "claim-projection-orphan",
                    ConflictCategory::Claim,
                    format!("a claim file names {id}, which has no created event in the journal, so the projection is ahead of history and nothing should act on it"),
                );
                conflict.assignment_id = Some(id.clone());
                conflicts.push(conflict);
            }
        }
        // Cross-assignment invariants aren't per-assignment facts, so a
        // merge of disjoint assignments can still break them while every
        // view folds cleanly on its own. Doctor names them here, where
        // the config's lane exemptions are known; a healthy store holding
        // two live assignments on one lane was the worst of these.
        let mut by_lane: BTreeMap<(String, String), Vec<&AssignmentView>> = BTreeMap::new();
        for view in loaded.folded.assignments.values() {
            if !view.state.is_live() {
                continue;
            }
            if let Some(holder) = view.active_claim().and_then(|c| c.holder.as_ref()) {
                let exempt = loaded
                    .config
                    .lane_exemptions
                    .iter()
                    .any(|e| e.registry == holder.registry && e.lane == holder.lane);
                if !exempt {
                    by_lane
                        .entry((
                            holder.registry.as_str().to_owned(),
                            holder.lane.as_str().to_owned(),
                        ))
                        .or_default()
                        .push(view);
                }
            }
            if view.active_claim().is_some() {
                let unclosed: Vec<String> = view
                    .dependencies
                    .iter()
                    .filter(|blocker| {
                        !loaded
                            .folded
                            .get(blocker)
                            .is_some_and(|b| b.state == State::Closed)
                    })
                    .map(|b| b.to_string())
                    .collect();
                if !unclosed.is_empty() {
                    let mut conflict = Conflict::new(
                        "claimed-with-unclosed-dependency",
                        ConflictCategory::Claim,
                        format!("{} is claimed and {} while {} isn't closed, so live work is waiting on a blocker its claim never saw; a coordinator releases the claim, removes the edge, or closes the blocker", view.assignment_id, view.state, unclosed.join(", ")),
                    )
                    .held_by(view.active_claim().and_then(|c| c.holder.as_ref()).map(Actor::label).unwrap_or_default());
                    conflict.assignment_id = Some(view.assignment_id.clone());
                    conflicts.push(conflict);
                }
            }
        }
        for ((registry, lane), views) in by_lane {
            if views.len() > 1 {
                let named = views
                    .iter()
                    .map(|v| v.assignment_id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut conflict = Conflict::new(
                    "lane-double-occupancy",
                    ConflictCategory::Claim,
                    format!("lane {registry}/{lane} holds {} live assignments ({named}), and one active assignment per lane is the default unless config declares a coordinator or standing exemption; a coordinator releases all but one", views.len()),
                )
                .held_by(format!("{registry}/{lane}"));
                conflict.assignment_id = Some(views[0].assignment_id.clone());
                conflicts.push(conflict);
            }
        }
        conflicts
    }

    /// Recorded build bytes, per assignment, from the journal alone.
    /// Rescanning would be fresher and worse: counters and doctor run
    /// under the store lock, and neither should hold every claim on the
    /// store while it lists somebody's target tree. So a tree nobody has
    /// measured shows no number at all, a kept tree keeps charging its
    /// recorded cost, and an evicted one stops.
    fn build_output_summaries(loaded: &Loaded) -> Vec<BuildOutputSummary> {
        loaded
            .folded
            .assignments
            .values()
            .filter_map(|view| {
                let build = view.facts.build_output.as_ref()?;
                let directories: Vec<BuildDirectorySummary> = build
                    .paths()
                    .into_iter()
                    .map(|path| {
                        if view.build_output_removed.iter().any(|d| d.path == path) {
                            return BuildDirectorySummary {
                                path: path.to_owned(),
                                status: "recycled".into(),
                                allocated_bytes: Some(0),
                                notes: Vec::new(),
                            };
                        }
                        if let Some(kept) = view.build_output_kept.iter().find(|d| d.path == path) {
                            return BuildDirectorySummary {
                                path: path.to_owned(),
                                status: "kept".into(),
                                allocated_bytes: Some(kept.allocated_bytes),
                                notes: kept.notes.clone(),
                            };
                        }
                        match view
                            .writable_check
                            .as_ref()
                            .and_then(|check| check.build_output.as_ref())
                            .and_then(|check| check.directories.iter().find(|d| d.path == path))
                        {
                            Some(measured) => BuildDirectorySummary {
                                path: path.to_owned(),
                                status: if measured.present {
                                    "present".into()
                                } else {
                                    "missing".into()
                                },
                                allocated_bytes: Some(measured.allocated_bytes),
                                notes: measured.notes.clone(),
                            },
                            None => BuildDirectorySummary {
                                path: path.to_owned(),
                                status: "unmeasured".into(),
                                allocated_bytes: None,
                                notes: Vec::new(),
                            },
                        }
                    })
                    .collect();
                let allocated_bytes = directories.iter().try_fold(0u64, |total, d| {
                    d.allocated_bytes.map(|bytes| total.saturating_add(bytes))
                });
                Some(BuildOutputSummary {
                    assignment_id: view.assignment_id.clone(),
                    state: view.state,
                    byte_bound: build.byte_bound,
                    allocated_bytes,
                    directories,
                })
            })
            .collect()
    }

    pub fn conflicts(&self, at: Timestamp) -> Result<Vec<Conflict>> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        let mut conflicts = loaded.folded.conflicts.clone();
        conflicts.extend(loaded.unreadable_observations.clone());
        conflicts.extend(self.live_conflicts(&loaded, at));
        Ok(conflicts)
    }

    pub fn doctor(&self, at: Timestamp) -> Result<DoctorReport> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        let mut conflicts = loaded.folded.conflicts.clone();
        conflicts.extend(loaded.unreadable_observations.clone());
        conflicts.extend(self.live_conflicts(&loaded, at));
        let (intents, problems) = self.read_outbox();
        let outbox = intents.len() + problems.len();
        conflicts.extend(
            problems.into_iter().map(|problem| {
                Conflict::new("unreadable-outbox", ConflictCategory::Offline, problem)
            }),
        );
        let mut notes = vec![
            "claims are final inside this partition once the atomic write lands; another machine sees them after a git push".into(),
            "two machines writing from one base merge into duplicate sequences: independent work folds on its own, and competing claims on one assignment freeze it until a coordinator runs resolve-merge".into(),
            "writable sets are enforced by checking paths and refusing the finish door, not by sandboxing processes".into(),
            "deleting assignments/ is prototype rollback for us, not a supported downgrade path".into(),
        ];
        if loaded.config.transition_table_hash != transition_table_hash() {
            notes.push(format!(
                "the config records transition table {} and this mb carries {}, so older events were admitted under different rules",
                loaded.config.transition_table_hash,
                transition_table_hash()
            ));
        }
        if let Some((schema, location, _)) = &loaded.newer {
            notes.push(format!("mutations refuse while {location} uses {schema}"));
        }
        // Held backfills aren't trouble — they're the honest state of work
        // nobody has verified yet — so doctor names them as a note rather
        // than failing the store until a coordinator gets to them.
        let held: Vec<String> = loaded
            .folded
            .assignments
            .values()
            .filter(|v| v.automation_held())
            .map(|v| v.assignment_id.to_string())
            .collect();
        if !held.is_empty() {
            notes.push(format!(
                "{} backfilled assignment(s) are held from automation until the subject's verified claim or a person's decision: {}",
                held.len(),
                held.join(", ")
            ));
        }
        Ok(DoctorReport {
            partition: loaded.config.partition.clone(),
            assignments: loaded.folded.assignments.len(),
            events: loaded.raw_events.len(),
            observations: loaded.observations.len(),
            outbox,
            conflicts,
            build_output: Self::build_output_summaries(&loaded),
            notes,
        })
    }

    /// What history can tell us, plus the counters it can't. Ready-to-claim
    /// durations come from recorded clocks, so they carry whatever skew those
    /// clocks had; the fold itself never uses them.
    /// The clock is injected because the D50 windows end at it; the
    /// library doesn't read a wall clock of its own.
    pub fn counters(&self, at: Timestamp) -> Result<Counters> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        let mut states: BTreeMap<String, usize> = BTreeMap::new();
        for view in loaded.folded.assignments.values() {
            *states.entry(view.state.as_str().to_owned()).or_default() += 1;
        }
        let count = |names: &[&str]| {
            loaded
                .folded
                .events
                .iter()
                .filter(|e| {
                    matches!(&e.event,
                EventKind::ConflictRecorded { name, .. } if names.contains(&name.as_str()))
                })
                .count() as u64
        };
        let mut ready_to_claim = Vec::new();
        for view in loaded.folded.assignments.values() {
            // Backfilled work was never in the ready pool. The lag between a
            // coordinator writing it down and its subject claiming it is
            // paperwork time, and counting it as ready work sitting beside
            // idle lanes would bill the team for adopting the journal.
            if view.facts.backfill.is_some() {
                continue;
            }
            let Some(claimed_at) = loaded
                .folded
                .events
                .iter()
                .find(|e| {
                    e.assignment_id == view.assignment_id
                        && matches!(e.event, EventKind::Claimed { .. })
                })
                .map(|e| e.recorded_at)
            else {
                continue;
            };
            let ready_at = view
                .dependencies
                .iter()
                .filter_map(|b| loaded.folded.get(b).and_then(|b| b.closed_at))
                .max()
                .filter(|at| *at > view.created_at)
                .unwrap_or(view.created_at);
            ready_to_claim.push(ReadyDuration {
                assignment_id: view.assignment_id.clone(),
                ready_at,
                claimed_at,
                seconds: ready_at.seconds_until(claimed_at),
            });
        }
        let d50 = super::observations::d50_counters(&loaded, at, &ready_to_claim);
        let unavailable = d50
            .thresholds()
            .into_iter()
            .filter(|t| t.status == ThresholdStatus::InsufficientData)
            .map(|t| format!("{}: insufficient data: {}", t.counter, t.detail))
            .collect();
        let partition_handoffs = d50.handoffs.crossings as u64;
        Ok(Counters {
            partition: loaded.config.partition.clone(),
            states,
            ready_to_claim,
            partition_handoffs,
            duplicate_claim_refusals: count(&["duplicate-claim"]),
            stale_claim_refusals: count(&["stale-claim"]),
            other_claim_refusals: count(&["claim-refused"]),
            finish_refusals: loaded
                .folded
                .events
                .iter()
                .filter(|e| {
                    matches!(
                        &e.event,
                        EventKind::FinishClaimed {
                            accepted: false,
                            ..
                        }
                    )
                })
                .count() as u64,
            offline_conflicts: count(&["offline-conflict"]),
            merge_claim_conflicts: loaded
                .folded
                .assignments
                .values()
                .filter(|v| v.merge_conflict.is_some())
                .count(),
            merge_resolutions: {
                let standing: std::collections::BTreeSet<&EventId> = loaded
                    .folded
                    .assignments
                    .values()
                    .flat_map(|v| v.history.iter())
                    .collect();
                loaded
                    .folded
                    .events
                    .iter()
                    .filter(|e| {
                        matches!(e.event, EventKind::MergeConflictResolved { .. })
                            && standing.contains(&e.event_id)
                    })
                    .count() as u64
            },
            outbox_queued: json_files(&self.root().join("outbox")).len(),
            build_output: Self::build_output_summaries(&loaded),
            d50,
            unavailable,
        })
    }
}
