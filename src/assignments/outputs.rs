//! Exported outputs: the one bounded channel where declared work leaves a
//! slot before the slot dies (#3486, first slice).
//!
//! A dispatch declares its outputs by name, kind, and slot-relative path.
//! The export door collects only those, writes coordination text and small
//! text to a configured output tree keyed by assignment, sends large
//! evidence through a cold-store interface (a local directory stands in
//! until the coordinators pick a real backend), reads every object back
//! before calling it exported, and records the provenance as typed history.
//! Quotas bound the lane and the aggregate before any byte moves, and
//! expired bytes keep counting until a prune proves they're gone.
//!
//! The receipt is the hook contract a teardown or remote adapter reads:
//! exported, refused, or partial, with `teardown_allowed` true only for the
//! first. This slice deletes no slot and integrates with no teardown. A
//! partial export records the items that read back, names the rest, and a
//! retry under the same operation id attempts only what's missing, so a
//! half-upload neither lands twice nor authorizes pruning anything. There's
//! no lost answer either, because a synchronous call on a vanished node
//! returns nothing at all: the channel records the frame of each operation
//! before it collects a byte, and [`AssignmentStore::export_status`]
//! answers later with what it actually holds under that operation, all of
//! it, some, or nothing, which is what a coordinator records once the
//! platform reports a reservation gone. The hook's deadline belongs to
//! one attempt rather than to the operation, so it rides in that
//! attempt's request and receipt and nowhere in the journal: a retry
//! after a node vanishes comes back under a fresh timeline, and an
//! operation that had kept the first attempt's deadline would refuse
//! it for arriving late to a teardown that's already over.

use super::store::{absolute_path, fp, resolved_path, Authority};
use super::*;
use crate::transaction::atomic_write;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// The default boundary between text the output tree holds and evidence
/// the cold store holds: 2 MiB per object. A store may configure another
/// number, because the coordinators own it, not this code.
pub const DEFAULT_SMALL_TEXT_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// What kind of leavings one declared output is. Code isn't here, because
/// code gets committed and pushed, and unpushed work isn't an output.
/// Build output isn't here either; it belongs in a cache under its routing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputKind {
    /// Handoffs, briefs, packets, claim files: live work a coordinator
    /// has to find by asking the record, never by remembering a path.
    CoordinationText,
    /// Small text that's a deliverable rather than coordination.
    SmallText,
    /// Large or binary evidence. It goes to the cold store, and the
    /// journal keeps the local metadata that points at it.
    LargeEvidence,
    /// A bundle of the checkout's unpushed commits and uncommitted
    /// changes. It travels cold, never as a ref pushed to a public
    /// remote, and it counts against the salvage quota rather than the
    /// evidence bounds, because rescue without its own bound becomes
    /// another scratch and rescue refused for evidence's sake loses work.
    /// The reaper makes it on its side, after quiesce, with `git bundle`
    /// for the commits not on the upstream and a commit object from
    /// `git stash create` for uncommitted tracked changes. This channel
    /// doesn't run git: it accepts the bytes that arrive at the declared
    /// path, verifies them by hash on the read-back, and charges them to
    /// the salvage quota.
    RescueBundle,
}

impl OutputKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CoordinationText => "coordination-text",
            Self::SmallText => "small-text",
            Self::LargeEvidence => "large-evidence",
            Self::RescueBundle => "rescue-bundle",
        }
    }
    fn is_text(self) -> bool {
        matches!(self, Self::CoordinationText | Self::SmallText)
    }
}

impl std::str::FromStr for OutputKind {
    type Err = AssignmentError;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "coordination-text" => Ok(Self::CoordinationText),
            "small-text" => Ok(Self::SmallText),
            "large-evidence" => Ok(Self::LargeEvidence),
            "rescue-bundle" => Ok(Self::RescueBundle),
            _ => Err(invalid(format!(
                "invalid output kind {value:?}; expected coordination-text (a handoff, brief, packet, or claim file), small-text, large-evidence, or rescue-bundle"
            ))),
        }
    }
}

impl fmt::Display for OutputKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One output a dispatch declares, before any of it exists. The path is
/// relative to the slot root the export door is handed, because the
/// assignment travels between checkouts and a slot's absolute path doesn't.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeclaredOutput {
    pub output_id: OutputId,
    pub kind: OutputKind,
    pub path: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl DeclaredOutput {
    pub fn new(output_id: OutputId, kind: OutputKind, path: impl Into<String>) -> Self {
        Self {
            output_id,
            kind,
            path: path.into(),
            extra: Map::new(),
        }
    }
}

/// Where a store's exported outputs live and what bounds them.
///
/// There's no default home and no default quota, on purpose: both are open
/// coordinator decisions, so a store that exports has to have said where
/// and how much. Relative roots resolve against the beads directory, the
/// same way a scratch root does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputsConfig {
    /// The output tree, keyed by assignment inside.
    pub root: PathBuf,
    /// The local directory standing in for cold storage.
    pub cold_root: PathBuf,
    /// Bytes one owner record (one lane) may hold, expired included.
    pub lane_quota_bytes: u64,
    /// Bytes every lane together may hold, expired included. A cold
    /// object two lanes share counts once here, since the disk spent it
    /// once, and in full against each lane, since a lane's quota is its
    /// entitlement rather than its share of a deduplication win.
    pub aggregate_quota_bytes: u64,
    /// Rescue bundles together, under a bound of their own. Lane and
    /// aggregate evidence quotas don't see them.
    pub salvage_quota_bytes: u64,
    pub small_text_max_bytes: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl OutputsConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.root.as_os_str().is_empty() || self.cold_root.as_os_str().is_empty() {
            return Err(invalid(
                "an outputs config needs both an output tree and a cold root; name directories of their own",
            ));
        }
        if self.lane_quota_bytes == 0
            || self.aggregate_quota_bytes == 0
            || self.salvage_quota_bytes == 0
            || self.small_text_max_bytes == 0
        {
            return Err(invalid(
                "outputs quotas and the small-text boundary all need to be at least 1 byte; a zero bound would refuse every export by quota instead of saying the store isn't configured for outputs",
            ));
        }
        Ok(())
    }
}

/// Where one exported object actually is. A tree locator is relative to
/// the configured output root and a cold locator is the object's hash, so
/// provenance carries no machine's home directory.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "store", content = "locator", rename_all = "kebab-case")]
pub enum OutputDestination {
    Tree(String),
    Cold(String),
}

impl OutputDestination {
    pub fn label(&self) -> String {
        match self {
            Self::Tree(locator) => format!("tree:{locator}"),
            Self::Cold(locator) => format!("cold:{locator}"),
        }
    }
}

/// The provenance every export records: whose it is, what commit it
/// describes, its hash, where it landed, and when it expires. Nothing
/// exports without all of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportedOutput {
    pub assignment_id: AssignmentId,
    pub output_id: OutputId,
    pub kind: OutputKind,
    pub commit: CommitRef,
    pub sha256: String,
    pub bytes: u64,
    pub destination: OutputDestination,
    pub expires_at: Timestamp,
    /// The owner record this export charges, kept opaque and named until
    /// the admission ledger agrees its shape. This slice doesn't invent
    /// that ledger; it counts quotas from the journal and carries the
    /// reference so bytes stay attributed when the ledger arrives.
    pub owner: OwnerRecordRef,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One exported output as the fold keeps it. An expired record stays here
/// and keeps counting; only a prune that proves the bytes gone stamps
/// `pruned_at`, which is what frees the quota.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedOutput {
    pub output: ExportedOutput,
    pub exported_at: Timestamp,
    pub event_id: EventId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pruned_at: Option<Timestamp>,
}

impl RecordedOutput {
    pub fn is_present(&self) -> bool {
        self.pruned_at.is_none()
    }
}

/// A live record pointing at an exported item, for example a review that
/// still cites the evidence. Expiry doesn't fire while one stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputCitation {
    pub assignment_id: AssignmentId,
    pub output_id: OutputId,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// Whether this export may skip the checkout's rescue. A teardown or
/// remote adapter always says `Required`: local teardown rescues unpushed
/// work before deleting anything, so a remote lane gets no weaker
/// contract, and a clean lane with nothing to bundle proves that with an
/// [`EmptyRescue`] instead. An ordinary mid-task export of a packet may
/// not need one yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RescueRequirement {
    #[default]
    NotRequired,
    Required,
}

impl RescueRequirement {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRequired => "not-required",
            Self::Required => "required",
        }
    }
}

/// The reaper's proof that a required rescue had nothing to carry.
///
/// A clean lane with nothing unpushed has no bundle to make, so required
/// means present or proven empty, and this small record is the second
/// half: HEAD, how it compares with the upstream, and the porcelain
/// status captured after quiesce. The channel doesn't run git, so it
/// can't remake the comparison; what it verifies is that the record
/// proves what it claims on its face. HEAD has to be the commit the
/// export names, it can't be ahead of the upstream, the porcelain status
/// has to be clean, and the capture can't predate the quiesce. Being
/// behind is fine, since the upstream may have moved while the lane sat
/// frozen. The record isn't charged to any quota, because the journal
/// holds it rather than the cold store.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EmptyRescue {
    pub head: CommitRef,
    pub upstream: UpstreamRef,
    /// Commits HEAD carries that the upstream doesn't. Anything but zero
    /// is work a bundle should have carried.
    pub ahead: u64,
    pub behind: u64,
    /// `git status --porcelain` as the reaper read it. Clean is empty,
    /// which is the only spelling the channel accepts as proof.
    pub porcelain_status: String,
    pub quiesced_at: Timestamp,
    pub captured_at: Timestamp,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl EmptyRescue {
    /// Why this record doesn't prove the rescue empty, if it doesn't.
    /// The detail rides inside a `rescue-missing` refusal rather than
    /// standing as a name of its own, because a dirty or stale record
    /// leaves the export exactly where no record at all would: with
    /// neither a bundle nor a proof.
    pub(crate) fn problem(
        &self,
        commit: &CommitRef,
        deadline: Option<ExportDeadline>,
        at: Timestamp,
    ) -> Option<String> {
        if &self.head != commit {
            return Some(format!(
                "the empty rescue names HEAD {} and the export names commit {}, so the proof describes another checkout reading than the one being torn down",
                self.head, commit
            ));
        }
        if check_portable_ref("empty rescue upstream", self.upstream.as_str()).is_err() {
            return Some(format!(
                "the empty rescue names its upstream as {}, which carries a local path another checkout can't read",
                self.upstream
            ));
        }
        if self.ahead != 0 {
            return Some(format!(
                "the empty rescue puts HEAD {} commit(s) ahead of {}, and commits the upstream doesn't have are exactly what a bundle should have carried",
                self.ahead, self.upstream
            ));
        }
        if !self.porcelain_status.is_empty() {
            return Some(
                "the empty rescue carries a porcelain status that isn't clean, so uncommitted or untracked work stood in the checkout when the reaper read it".into(),
            );
        }
        if self.captured_at < self.quiesced_at {
            return Some(format!(
                "the empty rescue was captured at {}, before the quiesce it claims at {}, and a reading taken while the lane could still write proves nothing about what it left",
                self.captured_at, self.quiesced_at
            ));
        }
        if let Some(deadline) = deadline {
            if self.quiesced_at < deadline.t0 {
                return Some(format!(
                    "the empty rescue quiesced at {}, before this teardown started at {}, so it belongs to an earlier reading of the lane",
                    self.quiesced_at, deadline.t0
                ));
            }
        }
        if self.captured_at > at {
            return Some(format!(
                "the empty rescue was captured at {}, after this export at {at}, so the clocks or the record can't both be right",
                self.captured_at
            ));
        }
        None
    }
}

/// When one attempt of the hook has to be done, as the timeline states
/// it: teardown starts at `t0`, quiesce runs first, and the export's
/// deadline is `t0 + quiesce + export`. The door records no clock during
/// a copy, so it can't interrupt itself at the deadline; the adapter
/// owns the timer, and this type is what keeps both sides computing one
/// instant.
///
/// It isn't part of the operation. The operation id is stable per
/// incarnation, while every attempt gets its own timeline, so the
/// deadline rides in the request and the receipt for the attempt that
/// carried it and stays out of the stored frame, the fingerprints that
/// spend the id, and a later status reading, which isn't an attempt at
/// all. A retry after a vanished node therefore can't inherit a dead
/// deadline, and a later one doesn't read as a different request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportDeadline {
    pub t0: Timestamp,
    pub quiesce_seconds: u64,
    pub export_seconds: u64,
}

impl ExportDeadline {
    pub fn at(self) -> Option<Timestamp> {
        let seconds = i64::try_from(self.quiesce_seconds.checked_add(self.export_seconds)?).ok()?;
        self.t0.checked_add_seconds(seconds)
    }
}

/// What the adapter hands the export door: the slot to collect from, the
/// commit the lane produced, the owner record to charge, and the expiry
/// (for remote placement, the end of the salvage window).
#[derive(Clone, Debug)]
pub struct ExportRequest {
    pub slot_root: PathBuf,
    pub commit: CommitRef,
    pub owner: OwnerRecordRef,
    pub expires_at: Timestamp,
    pub rescue: RescueRequirement,
    /// The reaper's proof that a required rescue had nothing to carry,
    /// when the lane was clean. A bundle that actually arrives wins over
    /// it, because exporting bytes that exist is always the safer reading
    /// of a caller that sent both.
    pub empty_rescue: Option<EmptyRescue>,
    /// This attempt's deadline, and only this attempt's. The receipt
    /// resolves it to one instant; nothing stores it.
    pub deadline: Option<ExportDeadline>,
}

/// One export operation as the journal frames it, admitted before the
/// channel collects a byte.
///
/// The slot root isn't here. It's a path on one machine, and assignment
/// records travel between checkouts, so it rides only in the operation's
/// fingerprint, where it keeps a retry honest without being stored. The
/// declared outputs aren't copied either, although the fingerprint
/// carries them too: a status reading judges the operation against the
/// assignment's own declarations, so a hand-written frame can't shrink
/// the list it's measured against. The deadline isn't here in either
/// place, because it belongs to an attempt and the operation outlives
/// every attempt of it. Neither is a destination, which the store's
/// configuration decides when an object lands rather than the request
/// naming one.
///
/// A frame written before the deadline left still carries the field, and
/// it reads back through `extra` like any other field this binary
/// doesn't define. Keeping it there rather than dropping it is what
/// holds the event's canonical hash together, since the hash covers the
/// re-serialized event, unknown fields and all. Nothing acts on it
/// again: [`ExportOperation::same_request`] doesn't let it tell two
/// frames of one operation apart, a status reading doesn't report it,
/// and a retry recognizes the old fingerprint spelling that bound it
/// without having to arrive under it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportOperation {
    pub operation_id: OpId,
    pub commit: CommitRef,
    pub owner: OwnerRecordRef,
    pub expires_at: Timestamp,
    pub rescue: RescueRequirement,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ExportOperation {
    /// Whether two frames name one request. A deadline an old frame
    /// still carries in `extra` isn't part of the request any more, so
    /// it can't be the difference that makes a merge keep one frame and
    /// conflict the other; every other unknown field still counts,
    /// because this binary can't say what a newer one meant by it.
    pub(crate) fn same_request(&self, other: &Self) -> bool {
        let without_deadline = |operation: &Self| {
            let mut extra = operation.extra.clone();
            extra.remove("deadline");
            extra
        };
        self.operation_id == other.operation_id
            && self.commit == other.commit
            && self.owner == other.owner
            && self.expires_at == other.expires_at
            && self.rescue == other.rescue
            && without_deadline(self) == without_deadline(other)
    }

    /// The deadline an old frame stored, as the JSON its fingerprints
    /// bound, or null where there wasn't one. A retry reads it only to
    /// recognize those fingerprints; the attempt's own deadline never
    /// has to match it.
    fn legacy_deadline(&self) -> Value {
        self.extra.get("deadline").cloned().unwrap_or(Value::Null)
    }
}

/// An export operation as the fold keeps it, with the empty rescue the
/// channel accepted for it once one arrives.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordedExportOperation {
    pub operation: ExportOperation,
    pub recorded_at: Timestamp,
    pub event_id: EventId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_rescue: Option<EmptyRescue>,
}

/// The three answers an export can give, and the same three a later
/// status reading can give about it.
///
/// Lost isn't one of them. A synchronous call on a vanished node returns
/// nothing, so a fourth answer here would only ever have described a live
/// call whose slot root wasn't there, which is a refusal by name
/// (`slot-root-missing`) and says nothing about the node. What the
/// channel holds after a node vanishes is a reconciliation question, and
/// [`AssignmentStore::export_status`] is where a coordinator asks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExportStatus {
    Exported,
    Refused,
    Partial,
}

impl ExportStatus {
    /// Which of the three a set of held objects, remaining names, and an
    /// accepted empty rescue comes to. The proof counts as something
    /// held, because a clean lane whose handoff refused has still
    /// settled its rescue, and calling that a plain refusal would send
    /// the reaper back for a bundle nobody can make.
    fn of(exported: &[ExportedOutput], remaining: &[OutputRefusal], empty: bool) -> Self {
        if remaining.is_empty() {
            Self::Exported
        } else if exported.is_empty() && !empty {
            Self::Refused
        } else {
            Self::Partial
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exported => "exported",
            Self::Refused => "refused",
            Self::Partial => "partial",
        }
    }
}

/// One output the door couldn't export, refused by name. The name is what
/// a script matches on; the detail tells a person what to do about it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputRefusal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_id: Option<OutputId>,
    pub name: String,
    pub detail: String,
}

/// The hook's answer, in three shapes and no prose to interpret. Only
/// `exported` allows teardown to delete the slot. Refused and partial
/// keep the slot, because deleting half a harvest is how evidence
/// disappears.
#[derive(Clone, Debug, Serialize)]
pub struct ExportReceipt {
    pub assignment_id: AssignmentId,
    pub operation_id: OpId,
    pub status: ExportStatus,
    pub teardown_allowed: bool,
    pub exported: Vec<ExportedOutput>,
    pub refused: Vec<OutputRefusal>,
    /// The proof that a required rescue had nothing to carry, when the
    /// lane was clean and no bundle arrived. The declared rescue output
    /// stands in neither list then, since there are no bytes to export
    /// and nothing refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_rescue: Option<EmptyRescue>,
    /// The deadline this attempt's request carried, resolved to one
    /// instant. It's here and nowhere in the journal, so the next
    /// attempt answers under its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline: Option<Timestamp>,
    /// What happened to everything the assignment didn't declare, said
    /// out loud rather than left for the caller to assume.
    pub undeclared: String,
}

/// What the channel holds under one operation, asked after the fact.
///
/// This is the reconciliation reading rather than a replayed receipt. A
/// coordinator calls it once the platform reports a reservation gone,
/// when the export that would have answered may never have returned, and
/// records whether the channel holds all of it, some, or nothing. An
/// object counts as held only while the journal still carries it and its
/// destination still produces the same hash, so a prune, a deletion
/// nobody recorded, or a corrupt cold object all move it to `remaining`
/// by name. The names there say what's missing now rather than why an
/// attempt refused it then, because the attempt that could have said so
/// may be the one that never returned. There's no deadline here for the
/// same reason: a reading isn't an attempt, the operation doesn't carry
/// one, and reporting the first attempt's would hand a coordinator a
/// timeline that's already over.
#[derive(Clone, Debug, Serialize)]
pub struct ExportStatusReport {
    pub operation_id: OpId,
    /// Absent only when the channel never saw the operation, which is
    /// also the reading for a call that vanished before it arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<AssignmentId>,
    pub status: ExportStatus,
    pub teardown_allowed: bool,
    pub exported: Vec<ExportedOutput>,
    pub remaining: Vec<OutputRefusal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_rescue: Option<EmptyRescue>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PrunedOutput {
    pub assignment_id: AssignmentId,
    pub output_id: OutputId,
    pub sha256: String,
    pub bytes: u64,
    pub destination: OutputDestination,
}

/// An expired item a prune kept, with the name of why.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeptOutput {
    pub assignment_id: AssignmentId,
    pub output_id: OutputId,
    pub name: String,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct OutputPruneReport {
    pub operation_id: OpId,
    pub at: Timestamp,
    pub pruned: Vec<PrunedOutput>,
    pub kept: Vec<KeptOutput>,
}

/// Cold storage, as little of it as the export door needs: put an object
/// under its hash, read it back, say whether it's there, and delete it.
/// The real backend is an open coordinator decision, so this slice ships
/// a local directory behind the same interface a fake uses in tests.
pub(crate) trait ColdStore {
    fn put(&self, sha256: &str, bytes: &[u8]) -> Result<String>;
    fn get(&self, locator: &str) -> Result<Option<Vec<u8>>>;
    fn contains(&self, locator: &str) -> bool;
    fn delete(&self, locator: &str) -> Result<()>;
}

/// A locator is a hash this code minted. Anything else is refused rather
/// than joined onto a root, because a hand-edited journal shouldn't be
/// able to point a prune at the rest of the disk.
fn cold_locator_ok(locator: &str) -> bool {
    locator.len() == 64
        && locator
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// A tree locator is one this code minted: assignment, output, hash.
/// Anything else out of a hand-edited journal doesn't get joined onto
/// the output root, for a read any more than for a prune.
fn tree_locator_ok(locator: &str) -> bool {
    let parts: Vec<&str> = locator.split('/').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && *part != "." && *part != ".." && !part.contains('\\'))
        && cold_locator_ok(parts[2])
}

/// What a destination produces now, if it produces anything. The export
/// door reads an object back this way before calling it exported, and a
/// status reading asks the same question later, so the two can't
/// disagree about what counts as held.
fn destination_bytes(
    tree: &Path,
    cold: &dyn ColdStore,
    destination: &OutputDestination,
) -> Option<Vec<u8>> {
    match destination {
        OutputDestination::Tree(locator) if tree_locator_ok(locator) => {
            fs::read(tree.join(locator)).ok()
        }
        OutputDestination::Tree(_) => None,
        OutputDestination::Cold(locator) => cold.get(locator).ok().flatten(),
    }
}

pub(crate) struct LocalColdStore {
    root: PathBuf,
}

impl LocalColdStore {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }
    fn path(&self, locator: &str) -> Result<PathBuf> {
        if !cold_locator_ok(locator) {
            return Err(conflict(
                "cold-locator-invalid",
                format!("cold locator {locator:?} isn't a sha256 hash, so the local cold store won't join it onto its root"),
            ));
        }
        Ok(self.root.join(locator))
    }
}

impl ColdStore for LocalColdStore {
    fn put(&self, sha256: &str, bytes: &[u8]) -> Result<String> {
        let path = self.path(sha256)?;
        // Content-addressed: an object that's already there stays as it
        // is, even if it's corrupt. The read-back is what judges it, and
        // quietly overwriting it here would make that check theater.
        if !path.exists() {
            atomic_write(&path, bytes)?;
        }
        Ok(sha256.to_owned())
    }
    fn get(&self, locator: &str) -> Result<Option<Vec<u8>>> {
        let path = self.path(locator)?;
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
    fn contains(&self, locator: &str) -> bool {
        self.path(locator).is_ok_and(|path| path.exists())
    }
    fn delete(&self, locator: &str) -> Result<()> {
        let path = self.path(locator)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

/// What a dispatch may declare. Names and paths are each unique, because
/// two outputs sharing either one would make provenance ambiguous about
/// which bytes left. A path inside a declared build tree is refused too:
/// build output isn't exported, and declaring a file inside one shouldn't
/// become the way around that.
pub(crate) fn validate_declared(
    outputs: &[DeclaredOutput],
    build: Option<&BuildOutput>,
) -> Result<()> {
    let mut names = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for output in outputs {
        if !names.insert(output.output_id.clone()) {
            return Err(invalid(format!(
                "output {} is declared more than once, and one name has to mean one file",
                output.output_id
            )));
        }
        if let Some(problem) = lexical_path_problem("output path", &output.path, false) {
            return Err(invalid(problem));
        }
        if !paths.insert(output.path.clone()) {
            return Err(invalid(format!(
                "output path {} is declared more than once, and the same bytes under two names would count twice",
                output.path
            )));
        }
        if let Some(build) = build {
            for directory in build.paths() {
                if path_within(&output.path, directory) {
                    return Err(invalid(format!(
                        "output {} sits inside build directory {directory}, and build output isn't exported; it belongs in the central cache under its routing",
                        output.output_id
                    )));
                }
            }
        }
    }
    Ok(())
}

impl AssignmentStore {
    fn resolve_root(&self, root: &Path) -> PathBuf {
        if root.is_absolute() {
            root.to_path_buf()
        } else {
            self.beads_dir().join(root)
        }
    }

    /// Whether two outputs configs are one config spelled twice. Roots
    /// compare after resolution, the way a scratch root does, and every
    /// bound has to agree.
    pub(super) fn same_outputs(&self, a: &OutputsConfig, b: &OutputsConfig) -> bool {
        resolved_path(&self.resolve_root(&a.root)) == resolved_path(&self.resolve_root(&b.root))
            && resolved_path(&self.resolve_root(&a.cold_root))
                == resolved_path(&self.resolve_root(&b.cold_root))
            && a.lane_quota_bytes == b.lane_quota_bytes
            && a.aggregate_quota_bytes == b.aggregate_quota_bytes
            && a.salvage_quota_bytes == b.salvage_quota_bytes
            && a.small_text_max_bytes == b.small_text_max_bytes
    }

    /// The output tree and the cold root may not overlap the store, the
    /// scratch, or each other, in either direction and however they're
    /// spelled. Coordination state lives outside every slot and outside
    /// scratch, and a root inside the journal would let a prune delete
    /// history.
    pub(super) fn expect_outputs_safe(
        &self,
        outputs: &OutputsConfig,
        scratch_root: Option<&Path>,
    ) -> Result<()> {
        let roots = [
            ("outputs tree", self.resolve_root(&outputs.root)),
            ("cold root", self.resolve_root(&outputs.cold_root)),
        ];
        for (what, root) in &roots {
            if let Some(path) = self.scratch_overlap(root) {
                return Err(conflict(
                    "outputs-root-store",
                    format!(
                        "{what} {} overlaps {path}, which the store itself owns; exported bytes need a directory of their own, so name one outside the journal, claims, outbox, and human issues",
                        root.display()
                    ),
                ));
            }
        }
        let mut places: Vec<(String, PathBuf)> = roots
            .iter()
            .map(|(what, root)| (what.to_string(), resolved_path(root)))
            .collect();
        if let Some(scratch) = scratch_root {
            places.push((
                "scratch root".into(),
                resolved_path(&self.resolve_root(scratch)),
            ));
        }
        for (index, (what, root)) in places.iter().enumerate() {
            for (other, elsewhere) in &places[index + 1..] {
                if root.starts_with(elsewhere) || elsewhere.starts_with(root) {
                    return Err(conflict(
                        "outputs-root-overlap",
                        format!(
                            "{what} {} overlaps the {other} {}; each needs a directory of its own, because scratch dies with slots and exported bytes must not",
                            root.display(),
                            elsewhere.display()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    fn outputs_config(&self, loaded: &super::store::Loaded) -> Result<OutputsConfig> {
        let outputs = loaded.config.outputs.clone().ok_or_else(|| {
            conflict(
                "outputs-not-configured",
                "this store has no output tree, cold root, or quotas, so nothing can export yet; a coordinator names them with `mb assignment init --outputs-root DIR --cold-root DIR --outputs-lane-quota-bytes N --outputs-aggregate-quota-bytes N`, because where outputs live and how much they may hold aren't defaults this code invents",
            )
        })?;
        outputs.validate()?;
        // A hand-edited config gets the same judgement as one that came
        // through init, the way a scratch root does.
        self.expect_outputs_safe(&outputs, loaded.config.scratch_root.as_deref())?;
        Ok(outputs)
    }
}

/// The operation one output of a larger operation admits under. It derives
/// from the caller's operation and the output's identity alone, so a retry
/// of a partial export finds the items that already landed and attempts
/// only the rest.
fn derived_mutation(m: &Mutation, what: &str, parts: &[&str]) -> Mutation {
    let mut seed = format!("mb-assignment-{what}/1\0{}", m.op_id.as_str());
    for part in parts {
        seed.push('\0');
        seed.push_str(part);
    }
    let mut derived = Mutation::new(
        OpId::parse(&format!("{what}-{}", sha256_hex(seed.as_bytes())))
            .expect("a hash is a valid operation id"),
        m.actor.clone(),
        m.at,
    );
    derived.expected_claim_generation = m.expected_claim_generation;
    derived.event_extra = m.event_extra.clone();
    derived
}

/// Present bytes, by physical object. Expired records are in here on
/// purpose: expiry is a date, and the disk still holds the bytes until a
/// prune proves them gone.
#[derive(Default)]
struct Accounting {
    /// Every distinct object, for the aggregate.
    objects: BTreeMap<OutputDestination, u64>,
    /// Distinct objects per owner record, for the lane quotas. A cold
    /// object two lanes share appears in full under each of them.
    by_owner: BTreeMap<String, BTreeMap<OutputDestination, u64>>,
    /// Rescue bundles, counted apart from both evidence bounds.
    salvage: BTreeMap<OutputDestination, u64>,
}

impl Accounting {
    fn of(loaded: &super::store::Loaded) -> Self {
        let mut accounting = Self::default();
        for view in loaded.folded.assignments.values() {
            for recorded in view.exported_outputs.iter().filter(|r| r.is_present()) {
                let output = &recorded.output;
                if output.kind == OutputKind::RescueBundle {
                    accounting
                        .salvage
                        .insert(output.destination.clone(), output.bytes);
                    continue;
                }
                accounting
                    .objects
                    .insert(output.destination.clone(), output.bytes);
                accounting
                    .by_owner
                    .entry(output.owner.as_str().to_owned())
                    .or_default()
                    .insert(output.destination.clone(), output.bytes);
            }
        }
        accounting
    }
    fn aggregate(&self) -> u64 {
        self.objects.values().copied().sum()
    }
    fn lane(&self, owner: &OwnerRecordRef) -> u64 {
        self.by_owner
            .get(owner.as_str())
            .map(|objects| objects.values().copied().sum())
            .unwrap_or(0)
    }
    /// Bytes a set of new objects would add to one side of the account.
    /// An object that's already counted there adds nothing, which is what
    /// makes deduplication real in the aggregate and a re-export free.
    fn added(present: &BTreeMap<OutputDestination, u64>, new: &[(OutputDestination, u64)]) -> u64 {
        let mut seen = BTreeSet::new();
        new.iter()
            .filter(|(destination, _)| {
                !present.contains_key(destination) && seen.insert(destination.clone())
            })
            .map(|(_, bytes)| *bytes)
            .sum()
    }
}

struct Prepared {
    declared: DeclaredOutput,
    bytes: Vec<u8>,
    sha256: String,
    destination: OutputDestination,
}

fn refusal(output: &DeclaredOutput, name: &str, detail: String) -> OutputRefusal {
    OutputRefusal {
        output_id: Some(output.output_id.clone()),
        name: name.to_owned(),
        detail,
    }
}

/// One declared file as bytes the door is willing to move, or the name of
/// why it isn't. Links aren't followed and containment is judged again on
/// the canonical path, the same way the writable check judges outputs, so
/// a directory link can't smuggle the rest of the disk into the channel.
fn prepare(
    id: &AssignmentId,
    slot: &Path,
    declared: &DeclaredOutput,
    config: &OutputsConfig,
) -> std::result::Result<Prepared, OutputRefusal> {
    let candidate = slot.join(&declared.path);
    let meta = fs::symlink_metadata(&candidate).map_err(|_| {
        refusal(
            declared,
            "output-missing",
            format!(
                "{} doesn't exist under the slot root, so {} can't export it; the slot stays until the lane produces it or a coordinator settles the declaration",
                declared.path, declared.output_id
            ),
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(refusal(
            declared,
            "output-symlink",
            format!(
                "{} is a symlink, and declared outputs are plain files inside the slot",
                declared.path
            ),
        ));
    }
    if !meta.is_file() {
        return Err(refusal(
            declared,
            "output-not-a-file",
            format!(
                "{} isn't a plain file, so there's one object to export or none; declare the files themselves",
                declared.path
            ),
        ));
    }
    let canonical = candidate.canonicalize().map_err(|error| {
        refusal(
            declared,
            "output-unreadable",
            format!("{} couldn't be resolved ({error})", declared.path),
        )
    })?;
    if !canonical.starts_with(slot) {
        return Err(refusal(
            declared,
            "output-escapes-slot",
            format!(
                "{} resolves outside the slot root, and the channel collects only what the slot itself holds",
                declared.path
            ),
        ));
    }
    if declared.kind.is_text() && meta.len() > config.small_text_max_bytes {
        return Err(refusal(
            declared,
            "output-too-large",
            format!(
                "{} is {} bytes of {}, over the {} byte small-text boundary; shrink it, or declare it as large-evidence on a redispatch so it travels cold",
                declared.path,
                meta.len(),
                declared.kind,
                config.small_text_max_bytes
            ),
        ));
    }
    let bytes = fs::read(&canonical).map_err(|error| {
        refusal(
            declared,
            "output-unreadable",
            format!("{} couldn't be read ({error})", declared.path),
        )
    })?;
    if declared.kind.is_text() && bytes.len() as u64 > config.small_text_max_bytes {
        return Err(refusal(
            declared,
            "output-too-large",
            format!(
                "{} grew past the {} byte small-text boundary while it was being read",
                declared.path, config.small_text_max_bytes
            ),
        ));
    }
    if declared.kind.is_text() && std::str::from_utf8(&bytes).is_err() {
        return Err(refusal(
            declared,
            "output-not-text",
            format!(
                "{} was declared {} and isn't UTF-8 text, so it doesn't belong in the output tree; declare binary as large-evidence",
                declared.path, declared.kind
            ),
        ));
    }
    let sha256 = sha256_hex(&bytes);
    let destination = match declared.kind {
        OutputKind::LargeEvidence | OutputKind::RescueBundle => {
            OutputDestination::Cold(sha256.clone())
        }
        // Keyed by assignment, then output, then hash: a coordinator finds
        // the current packet by asking the record, and a newer version of
        // the same handoff doesn't overwrite the one a review cited.
        _ => OutputDestination::Tree(format!("{id}/{}/{sha256}", declared.output_id)),
    };
    Ok(Prepared {
        declared: declared.clone(),
        bytes,
        sha256,
        destination,
    })
}

impl AssignmentStore {
    /// Export every output this assignment declared, and nothing else.
    ///
    /// The holder may export its own work and a coordinator may export
    /// around a claim, which is the growing-record door: salvage after a
    /// finish has no holder left. Quotas are judged over the whole export
    /// before a byte moves, so an over-quota export refuses by name and
    /// keeps the slot rather than landing half of itself and then
    /// noticing. Upload failures are the partial case instead. Each item
    /// that reads back is recorded before the next one starts, and a retry
    /// under the same operation id returns those from the journal and
    /// attempts only what's missing.
    ///
    /// The operation id is stable per incarnation and nothing more: a
    /// teardown happens once per incarnation, so it needs no lease
    /// revision, and a later incarnation exports under its own. The
    /// channel frames the operation in the journal before it collects a
    /// byte, refused attempts included, so one id always means one
    /// request and a later status reading can name what an attempt that
    /// never returned left behind. The answer is exported, refused, or
    /// partial. A slot root that isn't there refuses by name on this
    /// live call, and a vanished node simply never answers, which is
    /// the case [`AssignmentStore::export_status`] reconciles. A
    /// required rescue is present as the bundle the reaper made, or
    /// proven empty by its record of a clean lane; neither one refuses
    /// the export whole as `rescue-missing`.
    ///
    /// The store lock covers the copies, because a quota judged outside it
    /// couldn't race another export any less than a claim could. A real
    /// cold backend will want a reservation phase so a slow upload doesn't
    /// hold every claim; the local directory in this slice doesn't need
    /// one, and the interface doesn't pretend otherwise.
    pub fn export_outputs(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        request: ExportRequest,
    ) -> Result<ExportReceipt> {
        self.export_with(m, id, request, None)
    }

    /// Admit one export event and reload, because the journal moved
    /// under the lock and the next event's sequence and causal
    /// predecessors have to come from what it holds now.
    fn admit_export(
        &self,
        loaded: &mut super::store::Loaded,
        view: &mut AssignmentView,
        m: &Mutation,
        fingerprint: String,
        id: &AssignmentId,
        kind: EventKind,
    ) -> Result<()> {
        self.admit(
            loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            view.claim_generation(),
            kind,
        )?;
        *loaded = self.load_mutable()?;
        *view = Self::view_of(loaded, id)?;
        Ok(())
    }

    /// Record the empty rescue this operation settled its rescue with.
    /// A retry that recaptures the proof doesn't come here at all, since
    /// the recorded proof already stands and a later capture time
    /// shouldn't spend the incarnation's operation.
    fn accept_empty_rescue(
        &self,
        loaded: &mut super::store::Loaded,
        view: &mut AssignmentView,
        m: &Mutation,
        id: &AssignmentId,
        proof: EmptyRescue,
    ) -> Result<EmptyRescue> {
        let derived = derived_mutation(m, "export-empty-rescue", &[id.as_str()]);
        let fingerprint = fp(
            "export-empty-rescue",
            &derived,
            id,
            json!({
                "operation_id": m.op_id.as_str(),
                "empty_rescue": proof,
            }),
        );
        if Self::prior(loaded, &derived, &fingerprint)?.is_none() {
            self.admit_export(
                loaded,
                view,
                &derived,
                fingerprint,
                id,
                EventKind::OutputExportRescueProvenEmpty {
                    operation_id: m.op_id.clone(),
                    empty_rescue: Box::new(proof.clone()),
                    extra: Default::default(),
                },
            )?;
        }
        Ok(proof)
    }

    pub(crate) fn export_with(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        request: ExportRequest,
        cold: Option<&dyn ColdStore>,
    ) -> Result<ExportReceipt> {
        let _lock = self.lock()?;
        let mut loaded = self.load_mutable()?;
        let config = self.outputs_config(&loaded)?;
        if request.expires_at <= m.at {
            return Err(invalid(format!(
                "the expiry {} isn't after the export time {}, and an output born expired would count against quota while already being prunable; name a real lifetime",
                request.expires_at, m.at
            )));
        }
        let deadline = match request.deadline {
            Some(deadline) => Some(deadline.at().ok_or_else(|| {
                invalid("the export deadline falls outside the calendar this mb can record")
            })?),
            None => None,
        };
        if request.empty_rescue.is_some() && request.rescue != RescueRequirement::Required {
            return Err(invalid(
                "an empty rescue arrived with an export that doesn't require the rescue, and a proof nobody asked for would only mislead a later reading; require the rescue, or leave the record off",
            ));
        }
        let mut view = Self::view_of(&loaded, id)?;
        Self::expect_uncontested(&view)?;
        Self::authorize(&loaded, &view, m, Authority::HolderOrCoordinator)?;
        let undeclared = "anything the assignment didn't declare stays in the slot and dies with it; this export copied only the declared outputs".to_owned();
        let receipt = |exported: Vec<ExportedOutput>,
                       refused: Vec<OutputRefusal>,
                       empty_rescue: Option<EmptyRescue>| {
            let status = ExportStatus::of(&exported, &refused, empty_rescue.is_some());
            ExportReceipt {
                assignment_id: id.clone(),
                operation_id: m.op_id.clone(),
                teardown_allowed: status == ExportStatus::Exported,
                status,
                exported,
                refused,
                empty_rescue,
                deadline,
                undeclared: undeclared.clone(),
            }
        };
        // The frame first, before a byte is collected and before any
        // refusal this attempt may give. A crash mid-export or a node
        // that vanishes under the call returns nothing, so this event is
        // what lets a later status reading name the assignment and the
        // rescue requirement beside whatever objects actually landed.
        // Its fingerprint carries the slot root and the declarations
        // without storing either, which keeps one operation id meaning
        // one request even when the first attempt landed nothing. The
        // empty rescue stays out of it on purpose: a retry may supply a
        // proof the first attempt lacked, the way it may find a bundle
        // the reaper has since made.
        let operation = ExportOperation {
            operation_id: m.op_id.clone(),
            commit: request.commit.clone(),
            owner: request.owner.clone(),
            expires_at: request.expires_at,
            rescue: request.rescue,
            extra: Map::new(),
        };
        let frame_fields = json!({
            "slot_root": absolute_path(&request.slot_root).display().to_string(),
            "outputs": view.facts.outputs,
            "commit": request.commit.as_str(),
            "owner": request.owner.as_str(),
            "expires_at": request.expires_at,
            "rescue": request.rescue.as_str(),
        });
        let frame_fingerprint = fp("export-outputs", m, id, frame_fields.clone());
        // A frame written before the deadline left bound it, at whatever
        // value that attempt carried. Recognize that spelling from the
        // stored frame so its operation stays spent against other requests,
        // without making this attempt arrive under a dead deadline.
        let mut frame_spellings = vec![frame_fingerprint.clone()];
        if let Some(recorded) = view
            .export_operations
            .iter()
            .find(|r| r.operation.operation_id == m.op_id)
        {
            let mut legacy = frame_fields;
            legacy["deadline"] = recorded.operation.legacy_deadline();
            frame_spellings.push(fp("export-outputs", m, id, legacy));
        }
        match Self::prior_any(&loaded, m, &frame_spellings)? {
            Some(event) => {
                if !matches!(event.event, EventKind::OutputExportStarted { .. })
                    || event.assignment_id != *id
                {
                    return Err(AssignmentError::SpentOp {
                        op_id: m.op_id.clone(),
                    });
                }
            }
            None => self.admit_export(
                &mut loaded,
                &mut view,
                m,
                frame_fingerprint,
                id,
                EventKind::OutputExportStarted {
                    operation: Box::new(operation),
                    extra: Default::default(),
                },
            )?,
        }
        // The rescue the channel already settled, if it settled one.
        // A fresh record only becomes the candidate when nothing stands,
        // because a retry that recaptures a clean lane at a later time
        // shouldn't argue with the proof the channel accepted.
        let mut empty_rescue = view
            .export_operations
            .iter()
            .find(|recorded| recorded.operation.operation_id == m.op_id)
            .and_then(|recorded| recorded.empty_rescue.clone());
        let (mut candidate, proof_problem) = if empty_rescue.is_some() {
            (None, None)
        } else {
            match request.empty_rescue.clone() {
                Some(proof) => match proof.problem(&request.commit, request.deadline, m.at) {
                    None => (Some(proof), None),
                    Some(problem) => (None, Some(problem)),
                },
                None => (None, None),
            }
        };
        let proof_note = proof_problem
            .as_ref()
            .map(|problem| {
                format!(
                    "; the record that arrived doesn't prove it empty either, because {problem}"
                )
            })
            .unwrap_or_default();
        if view.facts.outputs.is_empty() {
            return Ok(receipt(
                Vec::new(),
                vec![OutputRefusal {
                    output_id: None,
                    name: "no-declared-outputs".into(),
                    detail: format!(
                        "{id} declared no outputs at dispatch, so there's nothing this channel may collect and teardown doesn't get an exported answer from an empty list, proven-empty rescue included"
                    ),
                }],
                empty_rescue,
            ));
        }
        if request.rescue == RescueRequirement::Required
            && !view
                .facts
                .outputs
                .iter()
                .any(|declared| declared.kind == OutputKind::RescueBundle)
        {
            // Nothing declared a bundle, so only the proof can settle
            // the rescue here. Neither one is the whole meaning of
            // `rescue-missing` now.
            if empty_rescue.is_none() {
                match candidate.take() {
                    Some(proof) => {
                        empty_rescue =
                            Some(self.accept_empty_rescue(&mut loaded, &mut view, m, id, proof)?)
                    }
                    None => {
                        return Ok(receipt(
                            Vec::new(),
                            vec![OutputRefusal {
                                output_id: None,
                                name: "rescue-missing".into(),
                                detail: format!(
                                    "this export requires the checkout's rescue and {id} declared no rescue-bundle output and no empty rescue proved the lane clean{proof_note}, so nothing exports without the reaper's bundle or its proof that there was nothing to bundle"
                                ),
                            }],
                            None,
                        ))
                    }
                }
            }
        }
        // What this operation already landed, from the journal rather
        // than from the slot, so a retry works even after the source
        // moved and a different payload under the operation refuses.
        let fingerprint_of = |declared: &DeclaredOutput, derived: &Mutation| {
            fp(
                "export-output",
                derived,
                id,
                json!({
                    "operation_id": m.op_id.as_str(),
                    "output_id": declared.output_id.as_str(),
                    "slot_root": absolute_path(&request.slot_root).display().to_string(),
                    "commit": request.commit.as_str(),
                    "owner": request.owner.as_str(),
                    "expires_at": request.expires_at,
                    "rescue": request.rescue.as_str(),
                }),
            )
        };
        let mut exported: Vec<ExportedOutput> = Vec::new();
        let mut pending: Vec<DeclaredOutput> = Vec::new();
        let mut already_pruned: Vec<OutputRefusal> = Vec::new();
        let mut rescue_pruned = false;
        for declared in &view.facts.outputs {
            // A rescue the channel already proved empty stays settled.
            // Looking for its bundle again would only find the file a
            // clean lane never had, or a stale one nobody should trust
            // over the proof.
            if empty_rescue.is_some() && declared.kind == OutputKind::RescueBundle {
                continue;
            }
            let derived = derived_mutation(
                m,
                "export-output",
                &[id.as_str(), declared.output_id.as_str()],
            );
            match Self::prior(&loaded, &derived, &fingerprint_of(declared, &derived))? {
                Some(event) => match &event.event {
                    EventKind::OutputExported { output, .. } => {
                        // A retry after a prune can't call gone bytes
                        // exported, however honestly they landed once.
                        if view.exported_outputs.iter().any(|recorded| {
                            recorded.is_present()
                                && recorded.output.output_id == output.output_id
                                && recorded.output.destination == output.destination
                        }) {
                            exported.push((**output).clone())
                        } else {
                            rescue_pruned |= declared.kind == OutputKind::RescueBundle;
                            already_pruned.push(refusal(
                                declared,
                                "output-pruned",
                                format!(
                                    "{} exported under this operation and a prune has since proved it gone, so teardown doesn't get an exported answer from it",
                                    declared.output_id
                                ),
                            ))
                        }
                    }
                    _ => {
                        return Err(AssignmentError::SpentOp {
                            op_id: derived.op_id,
                        })
                    }
                },
                None => pending.push(declared.clone()),
            }
        }
        if pending.is_empty() {
            return Ok(receipt(exported, already_pruned, empty_rescue));
        }
        let slot = match request.slot_root.canonicalize() {
            Ok(slot) => slot,
            Err(_) => {
                // The proof still settles the rescue, because the
                // reaper captured it after quiesce and a clean lane has
                // no bundle wherever its slot went. Everything else
                // refuses by name on this live call. That's all this
                // door can honestly say: it can't tell a wrong path from
                // a slot somebody already deleted, and a vanished node
                // wouldn't have returned this answer at all.
                if !rescue_pruned
                    && !exported
                        .iter()
                        .any(|output| output.kind == OutputKind::RescueBundle)
                    && pending
                        .iter()
                        .any(|declared| declared.kind == OutputKind::RescueBundle)
                {
                    if let Some(proof) = candidate.take() {
                        empty_rescue =
                            Some(self.accept_empty_rescue(&mut loaded, &mut view, m, id, proof)?);
                        pending.retain(|declared| declared.kind != OutputKind::RescueBundle);
                    }
                }
                let mut refused: Vec<OutputRefusal> = pending
                    .iter()
                    .map(|declared| {
                        // A required rescue with no bundle to collect and
                        // no proof keeps its own name, so a coordinator
                        // reading the receipt sees the rescue rather
                        // than one more missing file.
                        if request.rescue == RescueRequirement::Required
                            && declared.kind == OutputKind::RescueBundle
                        {
                            refusal(
                                declared,
                                "rescue-missing",
                                format!(
                                    "the slot root {} doesn't exist on this live call, so the required rescue is neither a bundle the channel can collect nor proven empty{proof_note}",
                                    request.slot_root.display()
                                ),
                            )
                        } else {
                            refusal(
                                declared,
                                "slot-root-missing",
                                format!(
                                    "the slot root {} doesn't exist on this live call, so {} can't be collected from it; this says nothing about the node, since a call on a vanished node returns nothing and the coordinator reconciles that case by asking what the channel holds under the operation",
                                    request.slot_root.display(),
                                    declared.output_id
                                ),
                            )
                        }
                    })
                    .collect();
                refused.extend(already_pruned);
                return Ok(receipt(exported, refused, empty_rescue));
            }
        };
        let mut prepared = Vec::new();
        let mut refused = already_pruned;
        let mut deduped: Vec<(DeclaredOutput, ExportedOutput)> = Vec::new();
        let mut rescue_problems: Vec<OutputRefusal> = Vec::new();
        for declared in &pending {
            match prepare(id, &slot, declared, &config) {
                Ok(item) => {
                    // The same bytes already exported for this assignment
                    // under another operation are already true, and
                    // extending an expiry isn't a verb this slice has.
                    // The operation still gets its own event below, since
                    // a status reading has to know this operation holds
                    // the object rather than an earlier version of it;
                    // the fold keeps one provenance record, so nothing
                    // counts twice.
                    match view.exported_outputs.iter().find(|recorded| {
                        recorded.is_present()
                            && recorded.output.output_id == item.declared.output_id
                            && recorded.output.destination == item.destination
                    }) {
                        Some(recorded) => {
                            deduped.push((item.declared.clone(), recorded.output.clone()));
                            exported.push(recorded.output.clone());
                        }
                        None => prepared.push(item),
                    }
                }
                Err(problem)
                    if request.rescue == RescueRequirement::Required
                        && declared.kind == OutputKind::RescueBundle =>
                {
                    rescue_problems.push(problem);
                }
                Err(problem) => refused.push(problem),
            }
        }
        for (declared, output) in deduped {
            let derived = derived_mutation(
                m,
                "export-output",
                &[id.as_str(), declared.output_id.as_str()],
            );
            let fingerprint = fingerprint_of(&declared, &derived);
            if Self::prior(&loaded, &derived, &fingerprint)?.is_none() {
                self.admit_export(
                    &mut loaded,
                    &mut view,
                    &derived,
                    fingerprint,
                    id,
                    EventKind::OutputExported {
                        output: Box::new(output),
                        operation_id: m.op_id.clone(),
                        extra: Default::default(),
                    },
                )?;
            }
        }
        if !rescue_problems.is_empty() {
            // Present or proven empty. A bundle that arrived, or one this
            // operation already holds, wins over the record: the proof
            // only settles a lane with no bundle standing anywhere, and
            // it can't resurrect one a prune proved gone.
            let bundle_standing = rescue_pruned
                || exported
                    .iter()
                    .any(|output| output.kind == OutputKind::RescueBundle)
                || prepared
                    .iter()
                    .any(|item| item.declared.kind == OutputKind::RescueBundle);
            match candidate.take() {
                Some(proof) if !bundle_standing => {
                    empty_rescue =
                        Some(self.accept_empty_rescue(&mut loaded, &mut view, m, id, proof)?);
                }
                _ => {
                    refused.extend(prepared.iter().map(|item| {
                        refusal(
                            &item.declared,
                            "rescue-missing",
                            format!(
                                "{} wasn't exported either, because an export that requires the rescue doesn't land half of itself without it",
                                item.declared.output_id
                            ),
                        )
                    }));
                    refused.extend(rescue_problems.into_iter().map(|problem| OutputRefusal {
                        name: "rescue-missing".into(),
                        detail: format!(
                            "the required rescue is neither a collectable bundle nor proven empty ({}: {}){proof_note}, so this export is refused whole rather than landing evidence over work nobody rescued",
                            problem.name, problem.detail
                        ),
                        ..problem
                    }));
                    return Ok(receipt(exported, refused, empty_rescue));
                }
            }
        }
        // Quotas before copies, judged apart for rescue and for the
        // rest: an evidence bound shouldn't refuse the bundle that saves
        // the work, and a salvage bound shouldn't refuse a handoff.
        // Expired bytes are in both accounts, because they're still on
        // the disk; only a prune's proof frees them.
        let accounting = Accounting::of(&loaded);
        let (rescue, rest): (Vec<Prepared>, Vec<Prepared>) = prepared
            .into_iter()
            .partition(|item| item.declared.kind == OutputKind::RescueBundle);
        let objects = |items: &[Prepared]| -> Vec<(OutputDestination, u64)> {
            items
                .iter()
                .map(|item| (item.destination.clone(), item.bytes.len() as u64))
                .collect()
        };
        let empty = BTreeMap::new();
        let lane_present = accounting
            .by_owner
            .get(request.owner.as_str())
            .unwrap_or(&empty);
        let lane_after =
            accounting.lane(&request.owner) + Accounting::added(lane_present, &objects(&rest));
        let aggregate_after =
            accounting.aggregate() + Accounting::added(&accounting.objects, &objects(&rest));
        let salvage_after = accounting.salvage.values().copied().sum::<u64>()
            + Accounting::added(&accounting.salvage, &objects(&rescue));
        let mut landing = Vec::new();
        if lane_after > config.lane_quota_bytes || aggregate_after > config.aggregate_quota_bytes {
            let (name, detail) = if lane_after > config.lane_quota_bytes {
                (
                    "outputs-lane-quota",
                    format!(
                        "owner {} would hold {lane_after} bytes, over its {} byte lane quota (aggregate {aggregate_after} of {}); expired bytes count until a prune proves them gone, so shrink the evidence, let older items expire and prune them, or ask a coordinator about the bound",
                        request.owner, config.lane_quota_bytes, config.aggregate_quota_bytes
                    ),
                )
            } else {
                (
                    "outputs-aggregate-quota",
                    format!(
                        "every lane together would hold {aggregate_after} bytes, over the {} byte aggregate quota (this lane {lane_after} of {}); expired bytes count until a prune proves them gone, so the slot stays until a prune frees room or a coordinator changes the bound",
                        config.aggregate_quota_bytes, config.lane_quota_bytes
                    ),
                )
            };
            refused.extend(
                rest.iter()
                    .map(|item| refusal(&item.declared, name, detail.clone())),
            );
        } else {
            landing.extend(rest);
        }
        if salvage_after > config.salvage_quota_bytes {
            refused.extend(rescue.iter().map(|item| {
                refusal(
                    &item.declared,
                    "outputs-salvage-quota",
                    format!(
                        "rescue bundles together would hold {salvage_after} bytes, over the {} byte salvage quota, which is its own bound rather than the evidence one; the slot stays until older salvage expires and a prune proves it gone",
                        config.salvage_quota_bytes
                    ),
                )
            }));
        } else {
            landing.extend(rescue);
        }
        let prepared = landing;
        let local = LocalColdStore::new(self.resolve_root(&config.cold_root));
        let cold: &dyn ColdStore = cold.unwrap_or(&local);
        let tree = self.resolve_root(&config.root);
        for item in prepared {
            match self.land(&tree, cold, &item) {
                Ok(()) => {
                    let output = ExportedOutput {
                        assignment_id: id.clone(),
                        output_id: item.declared.output_id.clone(),
                        kind: item.declared.kind,
                        commit: request.commit.clone(),
                        sha256: item.sha256.clone(),
                        bytes: item.bytes.len() as u64,
                        destination: item.destination.clone(),
                        expires_at: request.expires_at,
                        owner: request.owner.clone(),
                        extra: Map::new(),
                    };
                    let derived = derived_mutation(
                        m,
                        "export-output",
                        &[id.as_str(), item.declared.output_id.as_str()],
                    );
                    // Reload between items: the journal moved under the
                    // lock, and sequence and causal predecessors have to
                    // come from what it holds now.
                    let loaded = self.load_mutable()?;
                    let view = Self::view_of(&loaded, id)?;
                    self.admit(
                        &loaded,
                        &derived,
                        fingerprint_of(&item.declared, &derived),
                        id,
                        view.epoch,
                        view.claim_generation(),
                        EventKind::OutputExported {
                            output: Box::new(output.clone()),
                            operation_id: m.op_id.clone(),
                            extra: Default::default(),
                        },
                    )?;
                    exported.push(output);
                }
                Err(problem) => refused.push(problem),
            }
        }
        // Declared order, whatever order the journal, the quota, and the
        // uploads sorted them into along the way.
        let order = |output_id: &OutputId| {
            view.facts
                .outputs
                .iter()
                .position(|declared| &declared.output_id == output_id)
                .unwrap_or(usize::MAX)
        };
        exported.sort_by_key(|output| order(&output.output_id));
        refused.sort_by_key(|problem| problem.output_id.as_ref().map(&order).unwrap_or(usize::MAX));
        Ok(receipt(exported, refused, empty_rescue))
    }

    /// Move one object and read it back. An export whose hash doesn't read
    /// back hasn't happened, so this returns success only after the
    /// destination itself produced the same bytes.
    fn land(
        &self,
        tree: &Path,
        cold: &dyn ColdStore,
        item: &Prepared,
    ) -> std::result::Result<(), OutputRefusal> {
        let read_back = match &item.destination {
            OutputDestination::Tree(locator) => {
                let path = tree.join(locator);
                if !path.exists() {
                    atomic_write(&path, &item.bytes).map_err(|error| {
                        refusal(
                            &item.declared,
                            "output-write-failed",
                            format!(
                                "{} couldn't be written to the output tree ({error})",
                                item.declared.path
                            ),
                        )
                    })?;
                }
                destination_bytes(tree, cold, &item.destination)
            }
            OutputDestination::Cold(locator) => {
                cold.put(locator, &item.bytes).map_err(|error| {
                    refusal(
                        &item.declared,
                        "cold-store-refused",
                        format!(
                            "the cold store didn't take {} ({error}), so the local copy stays and a retry under the same operation attempts it again",
                            item.declared.path
                        ),
                    )
                })?;
                destination_bytes(tree, cold, &item.destination)
            }
        };
        match read_back {
            Some(bytes) if sha256_hex(&bytes) == item.sha256 => Ok(()),
            Some(_) => Err(refusal(
                &item.declared,
                "output-read-back-failed",
                format!(
                    "{} read back from {} with different bytes than it left with, so the export hasn't happened and the slot keeps the local copy",
                    item.declared.path,
                    item.destination.label()
                ),
            )),
            None => Err(refusal(
                &item.declared,
                "output-read-back-failed",
                format!(
                    "{} didn't read back from {} at all, so the export hasn't happened and the slot keeps the local copy",
                    item.declared.path,
                    item.destination.label()
                ),
            )),
        }
    }
}

impl AssignmentStore {
    /// What the channel holds under one export operation, asked after
    /// the fact: all of it, some, or nothing.
    ///
    /// A synchronous export on a vanished node returns nothing, so the
    /// coordinator calls this once the platform reports the reservation
    /// gone and records the reading as the reconciliation. The frame the
    /// channel admitted before it collected a byte names the assignment
    /// and the rescue requirement, the assignment's own declarations say
    /// what the operation set out to collect, and each object counts as
    /// held only while the journal still carries it and its destination
    /// still produces the same hash. An operation the channel never saw
    /// reads as refused with nothing held, since a call that vanished
    /// before it arrived is exactly one of the cases this answers for.
    /// Recording the result belongs to the caller: this door's store
    /// isn't the coordinator's row.
    pub fn export_status(&self, operation_id: &OpId) -> Result<ExportStatusReport> {
        self.export_status_with(operation_id, None)
    }

    pub(crate) fn export_status_with(
        &self,
        operation_id: &OpId,
        cold: Option<&dyn ColdStore>,
    ) -> Result<ExportStatusReport> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        // A reading a coordinator may delete on can't come from a
        // journal this mb couldn't read whole, since the unreadable file
        // could be the frame, an object, or the proof itself.
        Self::expect_readable_journal(&loaded)?;
        let config = self.outputs_config(&loaded)?;
        let report = |assignment_id: Option<AssignmentId>,
                      exported: Vec<ExportedOutput>,
                      remaining: Vec<OutputRefusal>,
                      empty_rescue: Option<EmptyRescue>| {
            let status = ExportStatus::of(&exported, &remaining, empty_rescue.is_some());
            ExportStatusReport {
                operation_id: operation_id.clone(),
                assignment_id,
                teardown_allowed: status == ExportStatus::Exported,
                status,
                exported,
                remaining,
                empty_rescue,
            }
        };
        // This operation's landed objects, by the event that links each
        // one to it. An earlier version of the same handoff under
        // another operation isn't in here, which is what stops it from
        // answering for a lane that vanished before its own copy landed.
        let mut landed: Vec<(AssignmentId, ExportedOutput)> = Vec::new();
        for event in &loaded.folded.events {
            if let EventKind::OutputExported {
                output,
                operation_id: under,
                ..
            } = &event.event
            {
                if under == operation_id {
                    landed.push((event.assignment_id.clone(), (**output).clone()));
                }
            }
        }
        let framed = loaded.folded.assignments.values().find_map(|view| {
            view.export_operations
                .iter()
                .find(|recorded| recorded.operation.operation_id == *operation_id)
                .map(|recorded| (view.clone(), recorded.clone()))
        });
        let (view, rescue, empty_rescue) = match framed {
            Some((view, recorded)) => (
                view,
                recorded.operation.rescue,
                recorded.empty_rescue,
            ),
            None => {
                // An export from before the channel framed operations
                // still has its landed objects, and the declarations say
                // the rest. Nothing at all is the reading for an
                // operation that never arrived here.
                let Some((assignment_id, _)) = landed.first() else {
                    return Ok(report(
                        None,
                        Vec::new(),
                        vec![OutputRefusal {
                            output_id: None,
                            name: "export-operation-unknown".into(),
                            detail: format!(
                                "the channel holds nothing under export {operation_id} and has no frame for it, so the call never arrived here or this is another store; nothing held is the reconciliation reading either way"
                            ),
                        }],
                        None,
                    ));
                };
                if landed.iter().any(|(other, _)| other != assignment_id) {
                    return Err(conflict(
                        "export-operation-ambiguous",
                        format!(
                            "export {operation_id} carries landed objects for more than one assignment and no frame says which request it was, so a status reading won't guess"
                        ),
                    ));
                }
                (
                    Self::view_of(&loaded, assignment_id)?,
                    RescueRequirement::NotRequired,
                    None,
                )
            }
        };
        let local = LocalColdStore::new(self.resolve_root(&config.cold_root));
        let cold: &dyn ColdStore = cold.unwrap_or(&local);
        let tree = self.resolve_root(&config.root);
        let mut exported = Vec::new();
        let mut remaining = Vec::new();
        if view.facts.outputs.is_empty() {
            remaining.push(OutputRefusal {
                output_id: None,
                name: "no-declared-outputs".into(),
                detail: format!(
                    "{} declared no outputs at dispatch, so this operation held nothing to begin with and teardown doesn't get an exported answer from an empty list",
                    view.assignment_id
                ),
            });
        }
        for declared in &view.facts.outputs {
            if empty_rescue.is_some() && declared.kind == OutputKind::RescueBundle {
                continue;
            }
            let Some((_, output)) = landed.iter().rev().find(|(assignment_id, output)| {
                *assignment_id == view.assignment_id && output.output_id == declared.output_id
            }) else {
                remaining.push(if rescue == RescueRequirement::Required
                    && declared.kind == OutputKind::RescueBundle
                {
                    refusal(
                        declared,
                        "rescue-missing",
                        "the channel holds neither the reaper's bundle nor a proof that the lane was clean, so the required rescue isn't settled".into(),
                    )
                } else {
                    refusal(
                        declared,
                        "output-not-held",
                        format!(
                            "no object for {} landed under this operation, whatever the attempt that would have said why did",
                            declared.output_id
                        ),
                    )
                });
                continue;
            };
            let recorded = view.exported_outputs.iter().find(|recorded| {
                recorded.output.output_id == output.output_id
                    && recorded.output.destination == output.destination
                    && recorded.output.sha256 == output.sha256
            });
            match recorded {
                Some(recorded) if !recorded.is_present() => remaining.push(refusal(
                    declared,
                    "output-pruned",
                    format!(
                        "{} landed under this operation and a prune has since proved it gone, so the channel doesn't hold it now",
                        declared.output_id
                    ),
                )),
                Some(_) => match destination_bytes(&tree, cold, &output.destination) {
                    Some(bytes) if sha256_hex(&bytes) == output.sha256 => {
                        exported.push(output.clone())
                    }
                    Some(_) => remaining.push(refusal(
                        declared,
                        "output-read-back-failed",
                        format!(
                            "{} reads back from {} with different bytes than the journal recorded, so the channel can't call it held",
                            declared.output_id,
                            output.destination.label()
                        ),
                    )),
                    None => remaining.push(refusal(
                        declared,
                        "output-not-held",
                        format!(
                            "the journal records {} at {} and that destination produces nothing now, so the bytes went without a prune recording it",
                            declared.output_id,
                            output.destination.label()
                        ),
                    )),
                },
                None => remaining.push(refusal(
                    declared,
                    "output-not-held",
                    format!(
                        "an event links {} to this operation and the fold doesn't carry those bytes as a declared output, so the channel holds nothing on it",
                        declared.output_id
                    ),
                )),
            }
        }
        if !view.facts.outputs.is_empty()
            && rescue == RescueRequirement::Required
            && empty_rescue.is_none()
            && !view
                .facts
                .outputs
                .iter()
                .any(|declared| declared.kind == OutputKind::RescueBundle)
        {
            remaining.push(OutputRefusal {
                output_id: None,
                name: "rescue-missing".into(),
                detail: "this operation required the checkout's rescue, nothing declared a bundle, and no empty rescue proved the lane clean".into(),
            });
        }
        Ok(report(
            Some(view.assignment_id.clone()),
            exported,
            remaining,
            empty_rescue,
        ))
    }

    /// Point this assignment at an exported item, for example a review
    /// citing the evidence it read. The item's expiry waits while the
    /// citing record is live, and it doesn't need an unciting verb:
    /// finishing or closing the review is what lets the expiry fire.
    pub fn cite_output(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        citation: OutputCitation,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        let fingerprint = fp(
            "cite-output",
            m,
            id,
            json!({
                "assignment_id": citation.assignment_id.as_str(),
                "output_id": citation.output_id.as_str(),
            }),
        );
        self.simple(m, id, fingerprint, Authority::HolderOrCoordinator, |loaded, view| {
            if view.output_citations.contains(&citation) {
                return Ok(None);
            }
            let Some(target) = loaded.folded.assignments.get(&citation.assignment_id) else {
                return Err(conflict(
                    "output-citation-missing",
                    format!(
                        "{} isn't in this store, so {id} can't cite its outputs",
                        citation.assignment_id
                    ),
                ));
            };
            Self::expect_uncontested(target)?;
            if !target.exported_outputs.iter().any(|recorded| {
                recorded.is_present() && recorded.output.output_id == citation.output_id
            }) {
                return Err(conflict(
                    "output-citation-missing",
                    format!(
                        "{} has no present exported output {}, and a citation has to point at bytes that read back rather than at a declaration",
                        citation.assignment_id, citation.output_id
                    ),
                ));
            }
            Ok(Some(EventKind::OutputCited {
                citation,
                extra: Default::default(),
            }))
        })
    }

    /// Delete expired exported bytes, and only those.
    ///
    /// Expiry alone frees nothing. An item goes when its date passed, no
    /// live record cites it, and the delete leaves it provably absent;
    /// the journal event records that proof, which is what stops the
    /// bytes counting. A cold object two lanes share stays whole while
    /// any record for it is unexpired or cited, because the bytes aren't
    /// gone while another lane's evidence is those same bytes. Sources
    /// in slots are never touched here.
    pub fn prune_outputs(&self, m: &Mutation) -> Result<OutputPruneReport> {
        self.prune_outputs_with(m, None)
    }

    pub(crate) fn prune_outputs_with(
        &self,
        m: &Mutation,
        cold: Option<&dyn ColdStore>,
    ) -> Result<OutputPruneReport> {
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let config = self.outputs_config(&loaded)?;
        if !Self::is_coordinator(&loaded.config, &m.actor) {
            return Err(conflict(
                "not-the-coordinator",
                format!(
                    "{} isn't a declared coordinator, and deleting expired outputs across lanes stays with the coordinator",
                    m.actor.label()
                ),
            ));
        }
        // What this operation already pruned, so a retry answers for the
        // whole operation rather than only its second half.
        let mut pruned: Vec<PrunedOutput> = Vec::new();
        for event in &loaded.folded.events {
            if let EventKind::OutputPruned {
                output_id,
                sha256,
                destination,
                operation_id,
                ..
            } = &event.event
            {
                if *operation_id == m.op_id {
                    let bytes = loaded
                        .folded
                        .assignments
                        .get(&event.assignment_id)
                        .and_then(|view| {
                            view.exported_outputs.iter().find(|recorded| {
                                recorded.output.output_id == *output_id
                                    && recorded.output.sha256 == *sha256
                            })
                        })
                        .map(|recorded| recorded.output.bytes)
                        .unwrap_or(0);
                    pruned.push(PrunedOutput {
                        assignment_id: event.assignment_id.clone(),
                        output_id: output_id.clone(),
                        sha256: sha256.clone(),
                        bytes,
                        destination: destination.clone(),
                    });
                }
            }
        }
        let live_citations: Vec<(AssignmentId, OutputCitation)> = loaded
            .folded
            .assignments
            .values()
            .filter(|view| view.state.is_live())
            .flat_map(|view| {
                view.output_citations
                    .iter()
                    .map(|citation| (view.assignment_id.clone(), citation.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let present: Vec<ExportedOutput> = loaded
            .folded
            .assignments
            .values()
            .flat_map(|view| view.exported_outputs.iter())
            .filter(|recorded| recorded.is_present())
            .map(|recorded| recorded.output.clone())
            .collect();
        let cited_by = |output: &ExportedOutput| -> Vec<String> {
            live_citations
                .iter()
                .filter(|(_, citation)| {
                    citation.assignment_id == output.assignment_id
                        && citation.output_id == output.output_id
                })
                .map(|(citing, _)| citing.to_string())
                .collect()
        };
        let mut kept = Vec::new();
        let mut eligible = Vec::new();
        for output in present.iter().filter(|output| output.expires_at <= m.at) {
            let citing = cited_by(output);
            if citing.is_empty() {
                eligible.push(output.clone());
            } else {
                kept.push(KeptOutput {
                    assignment_id: output.assignment_id.clone(),
                    output_id: output.output_id.clone(),
                    name: "output-cited".into(),
                    detail: format!(
                        "{} expired at {} and live record(s) {} still cite it, so the expiry waits until they finish or close",
                        output.output_id,
                        output.expires_at,
                        citing.join(", ")
                    ),
                });
            }
        }
        // A shared cold object goes only when every record for it goes.
        let eligible_destinations: BTreeSet<&OutputDestination> =
            eligible.iter().map(|output| &output.destination).collect();
        let shared: BTreeSet<OutputDestination> = present
            .iter()
            .filter(|output| {
                matches!(output.destination, OutputDestination::Cold(_))
                    && eligible_destinations.contains(&output.destination)
                    && !eligible.contains(output)
            })
            .map(|output| output.destination.clone())
            .collect();
        eligible.retain(|output| {
            if shared.contains(&output.destination) {
                kept.push(KeptOutput {
                    assignment_id: output.assignment_id.clone(),
                    output_id: output.output_id.clone(),
                    name: "cold-object-shared".into(),
                    detail: format!(
                        "{} expired, and another lane's record for {} hasn't or is still cited, so the one object stays and keeps counting",
                        output.output_id,
                        output.destination.label()
                    ),
                });
                false
            } else {
                true
            }
        });
        let local = LocalColdStore::new(self.resolve_root(&config.cold_root));
        let cold: &dyn ColdStore = cold.unwrap_or(&local);
        let tree = self.resolve_root(&config.root);
        let mut gone: BTreeMap<OutputDestination, std::result::Result<(), String>> =
            BTreeMap::new();
        for output in eligible {
            let outcome = gone
                .entry(output.destination.clone())
                .or_insert_with(|| delete_object(&tree, cold, &output.destination))
                .clone();
            if let Err(detail) = outcome {
                kept.push(KeptOutput {
                    assignment_id: output.assignment_id.clone(),
                    output_id: output.output_id.clone(),
                    name: "output-still-present".into(),
                    detail,
                });
                continue;
            }
            let derived = derived_mutation(
                m,
                "prune-output",
                &[
                    output.assignment_id.as_str(),
                    output.output_id.as_str(),
                    &output.sha256,
                ],
            );
            let loaded = self.load_mutable()?;
            let view = Self::view_of(&loaded, &output.assignment_id)?;
            self.admit(
                &loaded,
                &derived,
                fp(
                    "prune-output",
                    &derived,
                    &output.assignment_id,
                    json!({
                        "operation_id": m.op_id.as_str(),
                        "output_id": output.output_id.as_str(),
                        "sha256": output.sha256,
                        "destination": output.destination,
                    }),
                ),
                &output.assignment_id,
                view.epoch,
                view.claim_generation(),
                EventKind::OutputPruned {
                    output_id: output.output_id.clone(),
                    sha256: output.sha256.clone(),
                    destination: output.destination.clone(),
                    operation_id: m.op_id.clone(),
                    extra: Default::default(),
                },
            )?;
            pruned.push(PrunedOutput {
                assignment_id: output.assignment_id,
                output_id: output.output_id,
                sha256: output.sha256,
                bytes: output.bytes,
                destination: output.destination,
            });
        }
        pruned.sort_by(|a, b| {
            (&a.assignment_id, &a.output_id).cmp(&(&b.assignment_id, &b.output_id))
        });
        kept.sort_by(|a, b| {
            (&a.assignment_id, &a.output_id).cmp(&(&b.assignment_id, &b.output_id))
        });
        Ok(OutputPruneReport {
            operation_id: m.op_id.clone(),
            at: m.at,
            pruned,
            kept,
        })
    }
}

/// Delete one object and prove it absent. Already absent is gone, which
/// is how a delete that outran its journal write recovers on the next run.
fn delete_object(
    tree: &Path,
    cold: &dyn ColdStore,
    destination: &OutputDestination,
) -> std::result::Result<(), String> {
    match destination {
        OutputDestination::Tree(locator) => {
            if !tree_locator_ok(locator) {
                return Err(format!(
                    "tree locator {locator:?} isn't assignment/output/hash, so a prune won't join it onto the output root"
                ));
            }
            let path = tree.join(locator);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "{} couldn't be deleted ({error}), so its bytes keep counting",
                        destination.label()
                    ))
                }
            }
            if path.exists() {
                return Err(format!(
                    "{} is still present after its delete, so its bytes keep counting",
                    destination.label()
                ));
            }
            Ok(())
        }
        OutputDestination::Cold(locator) => {
            cold.delete(locator).map_err(|error| {
                format!(
                    "{} couldn't be deleted ({error}), so its bytes keep counting",
                    destination.label()
                )
            })?;
            if cold.contains(locator) {
                return Err(format!(
                    "{} is still present after its delete, so its bytes keep counting",
                    destination.label()
                ));
            }
            Ok(())
        }
    }
}
