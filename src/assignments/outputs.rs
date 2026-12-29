//! Exported outputs: the one bounded channel where declared work leaves a
//! slot before the slot dies (#3486, first slice).
//!
//! A dispatch declares its outputs by name, kind, and slot-relative path.
//! The export door collects only those. Coordination text goes to the
//! project harness's output tree under `ignored/experiments/`, in a
//! subdirectory for its assignment, while small tracked text belongs in
//! `ai_docs` and this channel refuses to quietly become its home. Cold
//! storage is Manifold under a project bucket and prefix the store has to
//! name, since this code has no default for either and invents no
//! credentials. Without a bucket, large evidence and rescue bundles stay
//! local only under the same quotas and the receipt says so plainly. A
//! configured bucket gets no such fallback: this slice ships the client
//! interface and a fake for tests but no real client, so a cold object
//! refuses as `manifold-client-unavailable` rather than landing locally
//! under a Manifold name. Every object that does land reads back before
//! it counts as exported, and the journal records its provenance. Quotas
//! bound the lane and the aggregate before any byte moves, expired bytes
//! keep counting until a prune proves they're gone, and only a declared
//! coordinator may raise a lane's bound, in history.
//!
//! The receipt is the hook contract a teardown or remote adapter reads:
//! exported, refused, or partial, with `teardown_allowed` true only for the
//! first. Only a fresh receipt carries that field at all, because only that
//! call read the slot as it stands; a later reading says what the channel
//! holds for one attempt, and it authorizes nothing. This slice deletes no
//! slot and integrates with no teardown. A
//! partial export records the items that read back and names the rest,
//! and there the operation ends: an export id covers one attempt only,
//! because a slot, its destinations, and a lane that a refusal kept
//! alive can all change before the next call, and a retry answered from
//! the journal would report the old reading as the present one. The next
//! attempt therefore takes a fresh id, re-reads every source and every
//! destination it might deduplicate, and sends a fresh bundle or proof;
//! content addressing is what stops the bytes landing twice. There's no
//! lost answer either, because a synchronous call on a vanished node
//! returns nothing at all: the channel records the frame of each operation
//! before it collects a byte, and [`AssignmentStore::export_status`]
//! answers later with what it actually holds under that operation, all of
//! it, some, or nothing, which is what a coordinator records once the
//! platform reports a reservation gone.
//! [`AssignmentStore::export_operations`] lists every operation framed
//! for an assignment with that same reading each, so a coordinator
//! doesn't have to guess ids forward and report a floor. Those readings
//! can disagree, expired bytes nobody pruned still read as held, and
//! the latest attempt doesn't govern on its own, so a coordinator that
//! wants to delete a slot runs a fresh export and reads its receipt.
//! The hook's
//! deadline belongs to one attempt too, so it rides in that attempt's
//! request and receipt and nowhere in the journal.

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
    /// Small tracked text that's a deliverable rather than coordination.
    /// The variant stays so a journal written before the decision still
    /// reads, but no dispatch may declare it now and the export door
    /// refuses one it finds: that text belongs in `ai_docs`, committed
    /// where a reader looks for it, and the output tree holds only the
    /// coordination a coordinator has to find by asking the record.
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
    /// `git stash create` for uncommitted tracked changes, and it runs
    /// `git bundle verify` before the export call. This channel doesn't
    /// run git, so it can't prove the bundle isn't truncated, but it
    /// refuses on its face any file that isn't a v2 or v3 git bundle,
    /// since an empty file from a failed create mustn't count as a
    /// present rescue. The read-back verifies the bytes by hash, and
    /// the salvage quota charges them.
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
                "invalid output kind {value:?}; expected coordination-text (a handoff, brief, packet, or claim file), large-evidence, or rescue-bundle; small tracked text belongs in ai_docs"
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

/// The Manifold home a project configured for its cold objects.
///
/// Both fields are required and neither has a default. A bucket this
/// code guessed would upload a project's evidence into somebody else's
/// namespace, and a prefix it guessed would scatter it where nobody
/// budgeted for it, so the coordinators name the project bucket and the
/// prefix under it or the store has no Manifold home at all. Missing
/// fields read as empty here rather than failing the config's parse,
/// because the refusal has to name which half is missing. Credentials
/// don't live in this struct: a real client will bring its own, and this
/// slice ships no real client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ManifoldConfig {
    #[serde(default)]
    pub bucket: String,
    /// A plain relative prefix inside the bucket, for example
    /// `agent-utils/outputs`. Objects land under their hash beneath it,
    /// which is what lets two lanes exporting the same evidence share one
    /// object.
    #[serde(default)]
    pub prefix: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ManifoldConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.bucket.trim().is_empty() {
            return Err(conflict(
                "manifold-bucket-required",
                "a Manifold config needs the project bucket, and this code has no default bucket to fall back on; name the bucket the project owns, or leave Manifold out and name a local cold root instead",
            ));
        }
        if self.prefix.trim().is_empty() {
            return Err(conflict(
                "manifold-prefix-required",
                format!(
                    "Manifold bucket {} needs a prefix for this project's cold objects, and this code has no default prefix; name one, for example agent-utils/outputs",
                    self.bucket
                ),
            ));
        }
        if self.bucket != self.bucket.trim()
            || self
                .bucket
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\'))
        {
            return Err(conflict(
                "manifold-bucket-invalid",
                format!(
                    "Manifold bucket {:?} carries spacing, a control character, or a slash, so it doesn't name one bucket; the prefix is where the path inside it goes",
                    self.bucket
                ),
            ));
        }
        if let Some(problem) = lexical_path_problem("Manifold prefix", &self.prefix, false) {
            return Err(conflict("manifold-prefix-invalid", problem));
        }
        Ok(())
    }

    /// The locator one hash lands at: bucket, then the key, which is the
    /// configured prefix with the hash beneath it.
    fn locator(&self, sha256: &str) -> String {
        format!("{}/{}/{sha256}", self.bucket, self.prefix)
    }
}

/// Where a store's exported outputs live and what bounds them.
///
/// The output tree lives in the project harness under
/// `ignored/experiments/`, in a subdirectory of its own, and
/// [`AssignmentStore::expect_outputs_safe`] refuses a tree anywhere
/// else once the path resolves. There's still no default quota, because
/// the aggregate a harness may hold is the coordinators' number, so a
/// store that exports has to have said how much. Relative roots resolve
/// against the beads directory, the same way a scratch root does.
///
/// Cold storage names exactly one home. `manifold` is the project bucket
/// and prefix, while `cold_root` is the local directory large evidence
/// stays in when no bucket is configured. Naming both would invite a
/// quiet local fallback behind a Manifold receipt, and naming neither
/// would leave large evidence with nowhere the store agreed to bound.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputsConfig {
    /// The output tree under the harness's `ignored/experiments/`, keyed
    /// by assignment inside.
    pub root: PathBuf,
    /// The local directory cold objects stay in when no Manifold bucket
    /// is configured. Absent when Manifold is the cold home.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cold_root: Option<PathBuf>,
    /// The project bucket and prefix, if this store configured Manifold.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifold: Option<ManifoldConfig>,
    /// Bytes one owner record (one lane) may hold, expired included. A
    /// coordinator may raise a lane's bound above this, in history.
    pub lane_quota_bytes: u64,
    /// Bytes every lane together may hold, expired included. A cold
    /// object two lanes share counts once here, since the disk spent it
    /// once, and in full against each lane, since a lane's quota is its
    /// entitlement rather than its share of a deduplication win. Raising
    /// a lane doesn't raise this.
    pub aggregate_quota_bytes: u64,
    /// Rescue bundles together, under a bound of their own. Lane and
    /// aggregate evidence quotas don't see them.
    pub salvage_quota_bytes: u64,
    pub small_text_max_bytes: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl OutputsConfig {
    /// How a receipt names the cold home without claiming an upload.
    pub(crate) fn cold_label(&self) -> String {
        match (&self.manifold, &self.cold_root) {
            (Some(manifold), _) => {
                format!(
                    "Manifold bucket {} under {}",
                    manifold.bucket, manifold.prefix
                )
            }
            (None, Some(cold)) => format!("local cold root {} (local only)", cold.display()),
            (None, None) => "no cold home".into(),
        }
    }
    pub(crate) fn validate(&self) -> Result<()> {
        if self.root.as_os_str().is_empty() {
            return Err(invalid(
                "an outputs config needs an output tree under the project harness's ignored/experiments/; name a subdirectory of its own there",
            ));
        }
        match (&self.cold_root, &self.manifold) {
            (Some(cold), None) if cold.as_os_str().is_empty() => {
                return Err(invalid(
                    "a local cold root can't be empty; name the directory large evidence stays in when no Manifold bucket is configured",
                ));
            }
            (Some(_), None) => {}
            (None, Some(manifold)) => manifold.validate()?,
            (Some(_), Some(manifold)) => {
                // Judge the Manifold half first, so a config that names
                // both homes and forgets its prefix hears about the
                // prefix its coordinators have to supply either way.
                manifold.validate()?;
                return Err(conflict(
                    "outputs-cold-ambiguous",
                    format!(
                        "this store names both a local cold root and Manifold bucket {} under {}, and cold objects need exactly one home; a bucket with a local directory beside it would invite a quiet local fallback, so keep the bucket and prefix or keep the local root and say the bytes stay local only",
                        manifold.bucket, manifold.prefix
                    ),
                ));
            }
            (None, None) => {
                return Err(conflict(
                    "outputs-cold-not-configured",
                    "this store names neither a Manifold bucket and prefix nor a local cold root, so large evidence has nowhere bounded to go; name the project bucket and prefix, or name a local cold root and the bytes will stay local only under quota",
                ));
            }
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
/// the configured output root and a local locator is the object's hash,
/// so provenance carries no machine's home directory. A Manifold locator
/// is the bucket and then the key beneath it, since those are the facts
/// a reader needs once the machine that exported the bytes is gone.
///
/// Local and Manifold are different variants on purpose. Bytes that
/// stayed local because no bucket was configured mustn't read later as
/// bytes a project can fetch from cold storage, and `cold` stays only
/// for provenance written before the decision named the two homes apart;
/// this code reads one of those from the local root and mints no new one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "store", content = "locator", rename_all = "kebab-case")]
pub enum OutputDestination {
    Tree(String),
    /// A local cold object from before local and Manifold split.
    Cold(String),
    /// A cold object no bucket was configured for. It stays in this
    /// harness's local cold root, under quota, and nothing uploaded it.
    LocalOnly(String),
    /// `bucket/prefix/hash`, minted only from a configured bucket and
    /// prefix and landed only through a Manifold client.
    Manifold(String),
}

impl OutputDestination {
    pub fn label(&self) -> String {
        match self {
            Self::Tree(locator) => format!("tree:{locator}"),
            Self::Cold(locator) => format!("cold:{locator}"),
            Self::LocalOnly(locator) => format!("local-only:{locator}"),
            Self::Manifold(locator) => format!("manifold:{locator}"),
        }
    }
    fn is_cold(&self) -> bool {
        !matches!(self, Self::Tree(_))
    }
}

/// One coordinator's raise of a lane's output bound, as the fold recorded
/// it. The raise rides on an assignment's history because that's the
/// journal this store has, but it bounds the owner record rather than
/// that one assignment: a lane's quota already counts its bytes across
/// assignments, so a raise that stopped at one assignment would free
/// room the next export couldn't use. There's no lowering verb here. A
/// bound that could shrink under bytes already exported needs its own
/// decision, and this slice doesn't invent one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputLaneBoundRaise {
    pub event_id: EventId,
    pub op_id: OpId,
    pub raised_by: Actor,
    pub recorded_at: Timestamp,
    /// The lane whose bound moved, by the owner record its quota rides on.
    pub owner: OwnerRecordRef,
    pub previous_bound_bytes: u64,
    pub bound_bytes: u64,
    pub reason: String,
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
/// half: HEAD, how it compares with a named remote branch, the porcelain
/// status captured after quiesce, and typed counts saying no other local
/// ref and no stash entry carries work either. The channel doesn't run
/// git, so it can't remake the comparison; what it verifies is that the
/// record proves what it claims on its face, inside the one teardown
/// timeline the attempt carries. A clean HEAD alone was never that proof,
/// because a second branch or a stash dies with the slot just as quietly.
/// Being behind is fine, since the upstream may have moved while the lane
/// sat frozen. The record isn't charged to any quota, because the journal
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
    /// Local refs carrying commits the upstream doesn't have, HEAD's own
    /// branch included. The reaper has to send it, and only zero settles
    /// anything; the option exists solely so a proof written before the
    /// field still reads out of the journal, where the fold then refuses
    /// to settle a rescue on it rather than guessing the count was zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpushed_refs: Option<u64>,
    /// Entries in the checkout's stash, under the same rule as
    /// `unpushed_refs`: the reaper sends the count, and zero is the only
    /// value that proves there's nothing to bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stash_entries: Option<u64>,
    pub quiesced_at: Timestamp,
    pub captured_at: Timestamp,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl EmptyRescue {
    /// Why this record doesn't prove the rescue empty on its face, if it
    /// doesn't. The journal can repeat this check when it folds a proof,
    /// because every fact it judges travels in the record or the frame.
    /// The detail rides inside a `rescue-missing` refusal rather than
    /// standing as a name of its own, because a dirty or stale record
    /// leaves the export exactly where no record at all would: with
    /// neither a bundle nor a proof.
    pub(crate) fn problem(&self, commit: &CommitRef, at: Timestamp) -> Option<String> {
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
        // `<remote>/<branch>`, with a branch free to carry slashes of its
        // own. `HEAD` and a bare `main` used to settle the rescue with
        // ahead: 0, which only compares the branch with itself, and `.`
        // as the remote is the same comparison spelled through git.
        let parts: Vec<&str> = self.upstream.as_str().split('/').collect();
        if parts.len() < 2
            || parts[0] == "HEAD"
            || parts.iter().any(|part| {
                part.is_empty()
                    || matches!(*part, "." | "..")
                    || part
                        .chars()
                        .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
            })
        {
            return Some(format!(
                "the empty rescue names its upstream as {}, and an upstream has to be <remote>/<branch> (for example origin/main), because HEAD or a bare local branch compares the checkout with itself and ahead: 0 then proves nothing",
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
        match self.unpushed_refs {
            Some(0) => {}
            Some(refs) => {
                return Some(format!(
                    "the empty rescue counts {refs} local ref(s) with commits {} doesn't have, and unpushed work on a branch other than HEAD is still work a bundle should have carried",
                    self.upstream
                ))
            }
            None => {
                return Some(
                    "the empty rescue carries no unpushed_refs count, so it says nothing about local branches other than HEAD; the reaper has to send unpushed_refs: 0 before a clean HEAD can prove the checkout empty"
                        .into(),
                )
            }
        }
        match self.stash_entries {
            Some(0) => {}
            Some(entries) => {
                return Some(format!(
                    "the empty rescue counts {entries} stash entr(ies) in the checkout, and a stash dies with the slot unless the bundle carries it"
                ))
            }
            None => {
                return Some(
                    "the empty rescue carries no stash_entries count, so a clean tree is all it proves; the reaper has to send stash_entries: 0 beside it"
                        .into(),
                )
            }
        }
        if self.captured_at < self.quiesced_at {
            return Some(format!(
                "the empty rescue was captured at {}, before the quiesce it claims at {}, and a reading taken while the lane could still write proves nothing about what it left",
                self.captured_at, self.quiesced_at
            ));
        }
        if self.captured_at > at {
            return Some(format!(
                "the empty rescue was captured at {}, after this export at {at}, so the clocks or the record can't both be right",
                self.captured_at
            ));
        }
        None
    }

    /// The door's whole judgement: the record's face, plus the teardown
    /// timeline only this attempt knows. A proof needs that deadline,
    /// because without one there's no freshness bound at all and a
    /// reading from three days ago settles today's export. The quiesce
    /// can't predate teardown, and the attempt itself can't arrive after
    /// the export window closes, since the lane the proof read has had
    /// the whole gap to run on. The deadline stays out of the journal, so
    /// the fold can't repeat this half; it repeats the face check above,
    /// which is the limit a hand-written proof carries.
    pub(crate) fn problem_for_attempt(
        &self,
        commit: &CommitRef,
        deadline: Option<ExportDeadline>,
        at: Timestamp,
    ) -> Option<String> {
        if let Some(problem) = self.problem(commit, at) {
            return Some(problem);
        }
        let Some(deadline) = deadline else {
            return Some(format!(
                "the empty rescue arrived without this attempt's deadline (--t0 with its quiesce and export budgets), so nothing bounds how old a reading captured at {} may be at an export at {at}",
                self.captured_at
            ));
        };
        if self.quiesced_at < deadline.t0 {
            return Some(format!(
                "the empty rescue quiesced at {}, before this teardown started at {}, so it belongs to an earlier reading of the lane",
                self.quiesced_at, deadline.t0
            ));
        }
        match deadline.at() {
            Some(closes) if at > closes => Some(format!(
                "this export at {at} is past the deadline {closes} its own timeline names, so an empty rescue captured at {} inside that teardown can't prove what the lane holds now; quiesce it again and send a fresh proof under a fresh operation",
                self.captured_at
            )),
            Some(_) => None,
            None => Some(
                "the empty rescue's deadline falls outside the calendar this mb can record, so the proof has no timeline anyone can judge it inside".into(),
            ),
        }
    }
}

/// When one attempt of the hook has to be done, as the timeline states
/// it: teardown starts at `t0`, quiesce runs first, and the export's
/// deadline is `t0 + quiesce + export`. The door records no clock during
/// a copy, so it can't interrupt itself at the deadline; the adapter
/// owns the timer, and this type is what keeps both sides computing one
/// instant.
///
/// It isn't stored with the operation. Every attempt gets its own id and
/// its own timeline, so the deadline rides in the request and the receipt
/// for the attempt that carried it and stays out of the stored frame, the
/// fingerprints that spend the id, and a later status reading, which isn't
/// an attempt at all. An empty rescue is the one place the door needs it:
/// a proof without a timeline has no freshness bound, so the reaper
/// always sends the deadline beside one.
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
/// fingerprint, where it tells a reused id apart from a different request
/// without being stored. The declared outputs aren't copied either,
/// although the fingerprint carries them too: a status reading judges
/// the operation against the assignment's own declarations, so a
/// hand-written frame can't shrink the list it's measured against. The
/// deadline isn't here in either place, because the reading that comes
/// later isn't an attempt and shouldn't inherit one's timeline. Neither
/// is a destination, which the store's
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
/// and a reused id still recognizes the old fingerprint spelling that
/// bound it, so it refuses as spent rather than as a new request.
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
    /// bound, or null where there wasn't one. A reused id reads it only
    /// to recognize those fingerprints; nothing has to arrive under it.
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
/// `exported` allows teardown to delete the slot, and this fresh
/// receipt is the only answer that says so, because the call that made
/// it is the only one that read the slot as it stands. Refused and
/// partial keep the slot, because deleting half a harvest is how
/// evidence disappears.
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
    /// Where cold objects go for this store, said out loud on every
    /// receipt. Without a bucket it says the bytes stay local only and
    /// nothing was uploaded, because a destination label alone is too
    /// easy to read as cold storage somewhere else. With a bucket this
    /// mb can't reach, it names the refusal instead.
    pub cold_storage: String,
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
///
/// There's no `teardown_allowed` here either, and that's the point of
/// the type rather than an omission in it. Only a fresh export receipt
/// authorizes teardown, because only that call read the slot as it
/// stands. A reading says what the channel holds for that attempt and
/// nothing about the slot that exists now: a lane a refusal kept alive
/// can rewrite its handoff and delete its evidence while the earlier
/// attempt's objects still hash correctly, so attempts can disagree,
/// and expired bytes nobody has pruned yet still read as held until a
/// prune proves them gone, since a reading takes no clock. The latest
/// attempt doesn't govern on its own either, because nothing here can
/// say whether the slot changed again after it. A coordinator that
/// wants to delete a slot therefore runs a fresh export under a fresh
/// operation and reads that receipt. Reporting `false` instead would
/// lie the other way, since a fully held attempt would look like one
/// whose bytes never landed.
#[derive(Clone, Debug, Serialize)]
pub struct ExportStatusReport {
    pub operation_id: OpId,
    /// Absent only when the channel never saw the operation, which is
    /// also the reading for a call that vanished before it arrived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignment_id: Option<AssignmentId>,
    pub status: ExportStatus,
    /// When the channel framed this attempt, as the frame recorded it.
    /// Absent where no frame stands, which covers an operation the
    /// channel never saw and objects landed before it framed anything,
    /// since inventing a time would be worse than saying there isn't
    /// one. It's the attempt's time rather than the reading's: this
    /// door reads no clock of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<Timestamp>,
    /// When this attempt asked to keep its bytes until, from the same
    /// frame, and absent with it. Expired bytes nobody has pruned still
    /// count as held here, so this date is how a caller can see that
    /// the window it asked for has already closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    pub exported: Vec<ExportedOutput>,
    pub remaining: Vec<OutputRefusal>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_rescue: Option<EmptyRescue>,
    /// The same plain sentence the receipt carries, so a reconciliation
    /// reading can't sound more uploaded than the export was.
    pub cold_storage: String,
}

/// Every export operation the channel framed for one assignment, each
/// with the reading [`AssignmentStore::export_status`] would give it.
///
/// The list is the exact framed set from one locked journal snapshot,
/// in the journal order the fold keeps them. It isn't sorted by
/// operation id or by a clock, since neither one settles what happened
/// first here, and it doesn't stop at a gap in whatever numbering the
/// caller chose for its ids. A coordinator that probed ids forward
/// could only ever report a floor; this report is what lets it stop
/// probing.
///
/// Framed is the honest boundary. An attempt that refused or landed
/// half of itself stands here, because the channel frames an operation
/// before it collects a byte, while a call that never arrived, or one
/// this door refused before the frame, left nothing to list. Reusing
/// a spent id adds no frame either, so that operation appears once,
/// with what its one attempt actually holds rather than with the spent
/// refusal a later call heard. Landed objects from before the channel
/// framed operations aren't invented into frames here; a status
/// reading of a known id can still answer for those. An assignment
/// that exists and framed nothing is an empty list. An assignment
/// that doesn't exist is an error, since an empty list would let a
/// mistyped id read as a clean reconciliation.
///
/// Nothing in the list authorizes teardown, including the last entry.
/// Each reading says what the channel holds for its own attempt, so an
/// exported attempt can stand beside a later partial one once the lane
/// runs on, and expired bytes nobody has pruned still read as held.
/// The list doesn't pick a winner between them, because which reading
/// governs a deletion isn't a question a journal can answer; a fresh
/// export, which reads the slot as it stands, is what answers it.
#[derive(Clone, Debug, Serialize)]
pub struct ExportOperationsReport {
    pub assignment_id: AssignmentId,
    /// The literal operation-id prefix the caller filtered on, when
    /// it named one. Operation ids are opaque to this layer, so the
    /// separator belongs in the prefix: `export:<incarnation>:` names
    /// one incarnation, where the same text without its last colon
    /// would also match a longer incarnation that starts with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_prefix: Option<String>,
    /// One status reading per framed operation, in journal order.
    /// Each entry has exactly the shape a single-operation reading
    /// has, destinations re-read now included, so a caller doesn't
    /// need a second parser or a follow-up call per operation.
    pub operations: Vec<ExportStatusReport>,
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

/// Local cold storage, as little of it as the export door needs: put an
/// object under its hash, read it back, say whether it's there, and
/// delete it. The production form is one directory in the harness, and
/// tests wrap it when they need an upload that lands half its bytes.
pub(crate) trait ColdStore {
    fn put(&self, sha256: &str, bytes: &[u8]) -> Result<String>;
    fn get(&self, locator: &str) -> Result<Option<Vec<u8>>>;
    fn contains(&self, locator: &str) -> bool;
    fn delete(&self, locator: &str) -> Result<()>;
}

/// A real Manifold client, as little of it as the channel needs.
///
/// This slice ships no implementation that touches a network. A fake in
/// the tests stands behind it so the export, status, and prune paths
/// prove they address objects by the configured bucket and key and read
/// them back, while the public doors pass no client at all and refuse
/// cold objects by name. Whoever lands the real client brings its
/// credentials and its reservation phase with it; nothing here guesses
/// either, and a put mustn't overwrite an object that's already there,
/// because the read-back is what judges a corrupt one.
pub(crate) trait ManifoldClient {
    fn put(&self, bucket: &str, key: &str, bytes: &[u8]) -> Result<()>;
    fn get(&self, bucket: &str, key: &str) -> Result<Option<Vec<u8>>>;
    fn contains(&self, bucket: &str, key: &str) -> bool;
    fn delete(&self, bucket: &str, key: &str) -> Result<()>;
}

/// Which cold backend a caller injected, for tests only. The tag
/// matters: a fake local store mustn't answer for Manifold objects, and
/// a fake Manifold client mustn't make local bytes sound uploaded.
/// Production constructs neither variant yet, which is the point: the
/// public doors carry no client, so only tests inject one.
#[derive(Clone, Copy)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum InjectedCold<'a> {
    Local(&'a dyn ColdStore),
    Manifold(&'a dyn ManifoldClient),
}

/// The cold backends one call can actually reach. `manifold` stays
/// absent in production until a real client exists, which is the whole
/// reason a configured bucket refuses instead of pretending.
struct ColdAccess<'a> {
    local: Option<LocalColdStore>,
    injected_local: Option<&'a dyn ColdStore>,
    manifold: Option<&'a dyn ManifoldClient>,
}

impl<'a> ColdAccess<'a> {
    fn new(
        store: &AssignmentStore,
        config: &OutputsConfig,
        injected: Option<InjectedCold<'a>>,
    ) -> Self {
        let (injected_local, manifold) = match injected {
            Some(InjectedCold::Local(cold)) => (Some(cold), None),
            Some(InjectedCold::Manifold(client)) => (None, Some(client)),
            None => (None, None),
        };
        Self {
            local: config
                .cold_root
                .as_ref()
                .map(|root| LocalColdStore::new(store.resolve_root(root))),
            injected_local,
            manifold,
        }
    }
    fn local(&self) -> Option<&dyn ColdStore> {
        self.injected_local
            .or_else(|| self.local.as_ref().map(|cold| cold as &dyn ColdStore))
    }
    /// Why this call can't touch a destination at all, if it can't. The
    /// name rides in the receipt or the prune report, so an unreachable
    /// bucket never reads as missing bytes.
    fn unavailable(&self, destination: &OutputDestination) -> Option<(String, String)> {
        match destination {
            OutputDestination::Manifold(locator) if self.manifold.is_none() => {
                let home = manifold_parts(locator)
                    .map(|(bucket, key)| format!("bucket {bucket} under {key}"))
                    .unwrap_or_else(|| locator.clone());
                Some((
                    "manifold-client-unavailable".into(),
                    format!(
                        "Manifold {home} is configured, but this mb has no real Manifold client, so the channel won't land or judge cold bytes locally under a Manifold name, and nothing here proves them present or gone"
                    ),
                ))
            }
            OutputDestination::Cold(_) | OutputDestination::LocalOnly(_)
                if self.local().is_none() =>
            {
                Some((
                    "local-cold-not-configured".into(),
                    format!(
                        "{} names local cold bytes and this store configures no local cold root, so the channel can't read or delete what it can't find",
                        destination.label()
                    ),
                ))
            }
            _ => None,
        }
    }
}

/// What a receipt says about cold storage for this store and this call.
fn cold_storage_note(config: &OutputsConfig, client: bool) -> String {
    match &config.manifold {
        None => "no Manifold bucket is configured, so large evidence and rescue bundles stay local only under the configured quotas; nothing was uploaded".into(),
        Some(manifold) if client => format!(
            "cold objects go to Manifold bucket {} under prefix {}, by hash, and each one reads back before it counts as exported",
            manifold.bucket, manifold.prefix
        ),
        Some(manifold) => format!(
            "Manifold bucket {} under prefix {} is configured, but this mb has no real Manifold client, so cold objects refuse as manifold-client-unavailable rather than staying local under a Manifold name",
            manifold.bucket, manifold.prefix
        ),
    }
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

/// The bucket and key of a Manifold locator this code could have minted:
/// one bucket segment, a plain prefix, and the object's hash last.
/// Anything else out of a hand-edited journal doesn't reach a client.
fn manifold_parts(locator: &str) -> Option<(&str, &str)> {
    let (bucket, key) = locator.split_once('/')?;
    let (prefix, hash) = key.rsplit_once('/')?;
    let config = ManifoldConfig {
        bucket: bucket.to_owned(),
        prefix: prefix.to_owned(),
        extra: Map::new(),
    };
    (config.validate().is_ok() && cold_locator_ok(hash)).then_some((bucket, key))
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
/// disagree about what counts as held. An unreachable backend produces
/// nothing here; callers ask [`ColdAccess::unavailable`] first when the
/// difference between absent and unreachable matters, which is always
/// when they name a refusal.
fn destination_bytes(
    tree: &Path,
    cold: &ColdAccess<'_>,
    destination: &OutputDestination,
) -> Option<Vec<u8>> {
    match destination {
        OutputDestination::Tree(locator) if tree_locator_ok(locator) => {
            fs::read(tree.join(locator)).ok()
        }
        OutputDestination::Tree(_) => None,
        OutputDestination::Cold(locator) | OutputDestination::LocalOnly(locator) => {
            cold.local()?.get(locator).ok().flatten()
        }
        OutputDestination::Manifold(locator) => {
            let (bucket, key) = manifold_parts(locator)?;
            cold.manifold?.get(bucket, key).ok().flatten()
        }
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
/// become the way around that. Small tracked text refuses here too,
/// since `ai_docs` is its home and a declaration is exactly where the
/// channel would quietly become that home instead.
pub(crate) fn validate_declared(
    outputs: &[DeclaredOutput],
    build: Option<&BuildOutput>,
) -> Result<()> {
    let mut names = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for output in outputs {
        if output.kind == OutputKind::SmallText {
            return Err(conflict(
                "small-text-belongs-in-ai-docs",
                format!(
                    "output {} is small tracked text, and that belongs in ai_docs committed where a reader looks for it; the output tree holds coordination a coordinator finds by asking the record, so declare a handoff, brief, packet, or claim file as coordination-text and commit the rest",
                    output.output_id
                ),
            ));
        }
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

/// Whether a resolved root is a subdirectory of some harness's
/// `ignored/experiments/`. The pair has to appear as whole components
/// with something beneath it, so `ignored/experiments` itself and a
/// directory that merely contains the words both refuse: sweeps already
/// write there, and exported bytes need a directory of their own before
/// the per-assignment subdirectories start.
fn under_experiments(root: &Path) -> bool {
    let parts: Vec<&std::ffi::OsStr> = root.components().map(|part| part.as_os_str()).collect();
    parts
        .windows(3)
        .any(|window| window[0] == "ignored" && window[1] == "experiments" && !window[2].is_empty())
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
        let cold = |config: &OutputsConfig| {
            config
                .cold_root
                .as_ref()
                .map(|root| resolved_path(&self.resolve_root(root)))
        };
        resolved_path(&self.resolve_root(&a.root)) == resolved_path(&self.resolve_root(&b.root))
            && cold(a) == cold(b)
            && a.manifold.as_ref().map(|m| (&m.bucket, &m.prefix))
                == b.manifold.as_ref().map(|m| (&m.bucket, &m.prefix))
            && a.lane_quota_bytes == b.lane_quota_bytes
            && a.aggregate_quota_bytes == b.aggregate_quota_bytes
            && a.salvage_quota_bytes == b.salvage_quota_bytes
            && a.small_text_max_bytes == b.small_text_max_bytes
    }

    /// The tree and any local cold root live under the project harness's
    /// `ignored/experiments/`, each in a subdirectory of its own, and
    /// they may not overlap the store, the scratch, or each other in
    /// either direction and however they're spelled. Judging the
    /// resolved path is what catches a link that spells the home right
    /// and lands the bytes elsewhere. What this can't prove is that the
    /// harness a coordinator named is this project's; minibeads doesn't
    /// know where a harness ends, so the config is the coordinators'
    /// statement and this check holds its shape. A root inside the
    /// journal would let a prune delete history, whatever it spelled.
    pub(super) fn expect_outputs_safe(
        &self,
        outputs: &OutputsConfig,
        scratch_root: Option<&Path>,
    ) -> Result<()> {
        let mut roots = vec![("outputs tree", self.resolve_root(&outputs.root))];
        if let Some(cold) = &outputs.cold_root {
            roots.push(("cold root", self.resolve_root(cold)));
        }
        for (what, root) in &roots {
            if !under_experiments(&resolved_path(root)) {
                return Err(conflict(
                    "outputs-root-outside-experiments",
                    format!(
                        "{what} {} isn't a subdirectory of a project harness's ignored/experiments/, which is where exported bytes live so they stay untracked, budgeted, and findable per project; name one there, for example ignored/experiments/outputs, and commit small tracked text in ai_docs instead",
                        root.display()
                    ),
                ));
            }
        }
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
                "this store has no output tree, cold home, or quotas, so nothing can export yet; a coordinator names them with `mb assignment init --outputs-root ../ignored/experiments/outputs --outputs-lane-quota-bytes N --outputs-aggregate-quota-bytes N --outputs-salvage-quota-bytes N`, plus either the project Manifold bucket and prefix or a local --cold-root, because how much a harness may hold isn't a default this code invents",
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
/// from the caller's operation and the output's identity alone, so one
/// attempt can't admit an output twice and a prune's retry answers for
/// the whole prune.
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

/// One declared output the collector couldn't turn into bytes, carrying
/// the one fact a clean rescue proof turns on.
///
/// The refusal's name is what a caller matches on, and this type is
/// what the door itself decides on, so nobody has to keep a list of
/// spellings in step with the collector. Whoever adds a new way to fail
/// has to say here whether nothing stood at the path, and only
/// `Missing` says that. A symlink, a directory, a bundle nobody can
/// read, a path that escapes the slot or can't even be looked at, and a
/// declaration refused before the slot was read are all `Blocking`,
/// because none of them is the absence a proof claims.
enum Uncollected {
    Missing(OutputRefusal),
    Blocking(OutputRefusal),
}

impl Uncollected {
    fn blocking(output: &DeclaredOutput, name: &str, detail: String) -> Self {
        Self::Blocking(refusal(output, name, detail))
    }
    fn refusal(self) -> OutputRefusal {
        match self {
            Self::Missing(problem) | Self::Blocking(problem) => problem,
        }
    }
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
) -> std::result::Result<Prepared, Uncollected> {
    if declared.kind == OutputKind::SmallText {
        // Dispatch refuses this kind now, and a journal written before
        // the decision gets the same answer at the door rather than a
        // quiet copy into the tree.
        return Err(Uncollected::blocking(
            declared,
            "small-text-belongs-in-ai-docs",
            format!(
                "{} is small tracked text, and that belongs in ai_docs committed where a reader looks for it; this channel holds coordination, large evidence, and rescues, so the slot stays until the text is committed and the declaration settled",
                declared.path
            ),
        ));
    }
    let candidate = slot.join(&declared.path);
    // Only a plain not-found is an absence. Any other metadata error
    // means the channel couldn't look, and calling that missing would
    // hand a clean proof exactly the rescue it mustn't settle.
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Uncollected::Missing(refusal(
                declared,
                "output-missing",
                format!(
                    "{} doesn't exist under the slot root, so {} can't export it; the slot stays until the lane produces it or a coordinator settles the declaration",
                    declared.path, declared.output_id
                ),
            )))
        }
        Err(error) => {
            return Err(Uncollected::blocking(
                declared,
                "output-unreadable",
                format!(
                    "{} couldn't be looked at ({error}), so the channel can't say whether anything stands there; the slot stays until the reaper can read it",
                    declared.path
                ),
            ))
        }
    };
    if meta.file_type().is_symlink() {
        return Err(Uncollected::blocking(
            declared,
            "output-symlink",
            format!(
                "{} is a symlink, and declared outputs are plain files inside the slot",
                declared.path
            ),
        ));
    }
    if !meta.is_file() {
        return Err(Uncollected::blocking(
            declared,
            "output-not-a-file",
            format!(
                "{} isn't a plain file, so there's one object to export or none; declare the files themselves",
                declared.path
            ),
        ));
    }
    let canonical = candidate.canonicalize().map_err(|error| {
        Uncollected::blocking(
            declared,
            "output-unreadable",
            format!("{} couldn't be resolved ({error})", declared.path),
        )
    })?;
    if !canonical.starts_with(slot) {
        return Err(Uncollected::blocking(
            declared,
            "output-escapes-slot",
            format!(
                "{} resolves outside the slot root, and the channel collects only what the slot itself holds",
                declared.path
            ),
        ));
    }
    if declared.kind.is_text() && meta.len() > config.small_text_max_bytes {
        return Err(Uncollected::blocking(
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
        Uncollected::blocking(
            declared,
            "output-unreadable",
            format!("{} couldn't be read ({error})", declared.path),
        )
    })?;
    if declared.kind.is_text() && bytes.len() as u64 > config.small_text_max_bytes {
        return Err(Uncollected::blocking(
            declared,
            "output-too-large",
            format!(
                "{} grew past the {} byte small-text boundary while it was being read",
                declared.path, config.small_text_max_bytes
            ),
        ));
    }
    if declared.kind.is_text() && std::str::from_utf8(&bytes).is_err() {
        return Err(Uncollected::blocking(
            declared,
            "output-not-text",
            format!(
                "{} was declared {} and isn't UTF-8 text, so it doesn't belong in the output tree; declare binary as large-evidence",
                declared.path, declared.kind
            ),
        ));
    }
    // Any bytes used to count as a present rescue, so the empty file a
    // failed `git bundle create` leaves behind answered exported. The
    // header is as much as this channel can judge without running git:
    // truncation after a valid one stays unprovable here, which is why
    // the hook has the reaper run `git bundle verify` before the call.
    if declared.kind == OutputKind::RescueBundle
        && !bytes.starts_with(b"# v2 git bundle\n")
        && !bytes.starts_with(b"# v3 git bundle\n")
    {
        return Err(Uncollected::blocking(
            declared,
            "rescue-bundle-malformed",
            format!(
                "{} is {} bytes and doesn't start with a v2 or v3 git bundle header, so it isn't a rescue however it got there; the slot stays until the reaper remakes the bundle, checks it with `git bundle verify`, and exports under a fresh operation",
                declared.path,
                bytes.len()
            ),
        ));
    }
    let sha256 = sha256_hex(&bytes);
    let destination = match declared.kind {
        OutputKind::LargeEvidence | OutputKind::RescueBundle => match &config.manifold {
            Some(manifold) => OutputDestination::Manifold(manifold.locator(&sha256)),
            // No bucket, no upload, and the variant says so. The quotas
            // judged below are the same ones a Manifold object would
            // have faced, since local only isn't a way around a bound.
            None => OutputDestination::LocalOnly(sha256.clone()),
        },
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

/// One lane's bound as the journal has it: the configured quota, or the
/// largest raise a coordinator recorded for that owner record on any
/// assignment. The largest rather than the latest is what lets two
/// machines raise one lane without the fold picking a winner by clock,
/// and it's also why this slice has no lowering verb to argue with.
fn lane_bound(
    loaded: &super::store::Loaded,
    config: &OutputsConfig,
    owner: &OwnerRecordRef,
) -> u64 {
    loaded
        .folded
        .assignments
        .values()
        .flat_map(|view| view.output_lane_bound_raises.iter())
        .filter(|raise| &raise.owner == owner)
        .map(|raise| raise.bound_bytes)
        .max()
        .unwrap_or(0)
        .max(config.lane_quota_bytes)
}

impl AssignmentStore {
    /// Raise one lane's output bound, as a declared coordinator and with
    /// a reason.
    ///
    /// The holder never takes this door, since a lane that could raise
    /// its own bound would have none. The raise lands in this
    /// assignment's history as `output-lane-bound-raised`, naming the
    /// owner record, the bound that stood, the bound that stands now,
    /// and why, while the bound itself follows the owner across
    /// assignments the way its bytes already do. It only goes up: a
    /// value at or under the bound in force refuses as
    /// `outputs-lane-bound-not-a-raise`, and the aggregate and salvage
    /// quotas don't move at all, so a lane with more room can still meet
    /// the harness's own ceiling. Finished work may take a raise,
    /// because salvage after a finish is exactly when a coordinator may
    /// need the room.
    pub fn raise_outputs_lane_bound(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        owner: OwnerRecordRef,
        bound_bytes: u64,
        reason: &str,
    ) -> Result<AssignmentView> {
        if reason.trim().is_empty() {
            return Err(invalid(
                "raising a lane's output bound needs a reason: the lane reads it beside the quota refusal that sent it here, and a later reader reads it to learn why the harness spent the room",
            ));
        }
        let _lock = self.lock()?;
        let fingerprint = fp(
            "raise-outputs-lane-bound",
            m,
            id,
            json!({
                "owner": owner.as_str(),
                "bound_bytes": bound_bytes,
                "reason": reason,
            }),
        );
        self.simple(m, id, fingerprint, Authority::Coordinator, |loaded, _view| {
            let config = self.outputs_config(loaded)?;
            let current = lane_bound(loaded, &config, &owner);
            if bound_bytes <= current {
                return Err(conflict(
                    "outputs-lane-bound-not-a-raise",
                    format!(
                        "owner {owner} already holds a {current} byte lane bound, so {bound_bytes} bytes doesn't raise it; this door only goes up, and a bound that should shrink needs its own decision rather than a raise spelled backwards"
                    ),
                ));
            }
            Ok(Some(EventKind::OutputLaneBoundRaised {
                owner,
                previous_bound_bytes: current,
                bound_bytes,
                reason: reason.to_owned(),
                extra: Default::default(),
            }))
        })
    }

    /// Export every output this assignment declared, and nothing else.
    ///
    /// The holder may export its own work and a coordinator may export
    /// around a claim, which is the growing-record door: salvage after a
    /// finish has no holder left. Quotas are judged over the whole export
    /// before a byte moves, so an over-quota export refuses by name and
    /// keeps the slot rather than landing half of itself and then
    /// noticing. Upload failures are the partial case instead, and each
    /// item that reads back is recorded before the next one starts.
    ///
    /// The operation id covers one attempt and then it's spent. That
    /// isn't the retry rule the rest of this store follows, and the
    /// difference is the filesystem: a refusal keeps the slot so the
    /// lane can run on, a destination can vanish or expire, and a proof
    /// ages, so answering a second call from the first call's journal
    /// reports the old reading as the present one. A reused id therefore
    /// refuses as `export-operation-spent` without exporting anything,
    /// whatever the first attempt answered and even if it never returned,
    /// because the channel can't tell a crash from a partial it didn't
    /// journal an outcome for. The next attempt takes a fresh id and
    /// re-reads every source, every destination it might deduplicate,
    /// and its own bundle or proof; content addressing stops a double
    /// landing, and bytes already held under an expiry shorter than the
    /// request refuse as `output-expiry-shorter-than-requested` rather
    /// than answering under a window nobody granted. The channel frames
    /// each operation in the journal before it collects a byte, refused
    /// attempts included, so a later status reading can name what an
    /// attempt that never returned left behind. The answer is exported,
    /// refused, or partial. A slot root that isn't there refuses by name
    /// on this live call, and a vanished node simply never answers, which
    /// is the case [`AssignmentStore::export_status`] reconciles. A
    /// required rescue is present as the bundle the reaper made and
    /// verified, or proven empty by its record of a clean lane inside
    /// this attempt's deadline. The proof fills an absence and nothing
    /// else, so anything standing where the bundle was declared — a
    /// malformed file, a symlink, a directory, a bundle nobody can
    /// read — blocks it and refuses the export whole under its own
    /// name, while a bundle that's simply not there and not proven
    /// empty is `rescue-missing`.
    ///
    /// The store lock covers the copies, because a quota judged outside it
    /// couldn't race another export any less than a claim could. A real
    /// cold backend will want a reservation phase so a slow upload doesn't
    /// hold every claim; the local directory in this slice doesn't need
    /// one, and the interface doesn't pretend otherwise. This public
    /// door carries no Manifold client, because none exists yet, so a
    /// store that configured a bucket gets `manifold-client-unavailable`
    /// for its cold objects while its coordination text still lands.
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

    /// Record the empty rescue this attempt settled its rescue with. The
    /// proof answers for this operation's status reading and for nothing
    /// later, because the next attempt has to read the lane again.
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
        cold: Option<InjectedCold<'_>>,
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
        let cold = ColdAccess::new(self, &config, cold);
        let cold_storage = cold_storage_note(&config, cold.manifold.is_some());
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
                cold_storage: cold_storage.clone(),
            }
        };
        // The frame first, before a byte is collected and before any
        // refusal this attempt may give. A crash mid-export or a node
        // that vanishes under the call returns nothing, so this event is
        // what lets a later status reading name the assignment and the
        // rescue requirement beside whatever objects actually landed.
        // Its fingerprint carries the slot root and the declarations
        // without storing either, which keeps one operation id meaning
        // one request even when the attempt landed nothing. The empty
        // rescue stays out of it, because a later reading takes the proof
        // from its own event and the proof isn't part of what the id was
        // spent on.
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
        // stored frame so an old id reads as spent on this request rather
        // than as some other request entirely.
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
                // The id covered one attempt, and that attempt is over
                // however it ended. Carrying on from its journal is how
                // this door used to print exported over destinations
                // that had vanished, over a bundle a lane produced after
                // its proof was accepted, and over a handoff it had
                // since rewritten, because none of those readings got
                // taken again. Refusing the id is simpler than teaching
                // a resume to distrust everything it resumed from, and a
                // fresh attempt already re-reads it all by construction.
                return Ok(receipt(
                    Vec::new(),
                    vec![OutputRefusal {
                        output_id: None,
                        name: "export-operation-spent".into(),
                        detail: format!(
                            "export {} already framed an attempt for {id}, and an export id covers one attempt only, since the slot, its destinations, and a lane a refusal kept alive can all change between calls; nothing was collected here, so ask export-status what that attempt holds, or export under a fresh operation, which re-reads every source and destination and needs its own bundle or proof",
                            m.op_id
                        ),
                    }],
                    None,
                ));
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
        // Nothing stands for this attempt yet, so the proof it carried is
        // the only one that can settle its rescue, judged inside its own
        // deadline. An earlier attempt's proof answers for that
        // operation's status reading alone.
        let mut empty_rescue: Option<EmptyRescue> = None;
        let (mut candidate, proof_problem) = match request.empty_rescue.clone() {
            Some(proof) => {
                match proof.problem_for_attempt(&request.commit, request.deadline, m.at) {
                    None => (Some(proof), None),
                    Some(problem) => (None, Some(problem)),
                }
            }
            None => (None, None),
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
        // Each output's event binds the whole request, the slot root
        // included, so a derived id can't stand for another attempt.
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
        // Every declaration, read from the slot below. Bytes an earlier
        // attempt landed only count once their destination produces the
        // hash the source has now, and a bundle standing in the slot is
        // always looked at, whatever an earlier proof said.
        let mut pending: Vec<DeclaredOutput> = view.facts.outputs.clone();
        let slot = match request.slot_root.canonicalize() {
            Ok(slot) => slot,
            // A root the channel can't even look at isn't a root that
            // isn't there, and only the second may leave its rescue to
            // a clean proof. Permissions on a parent directory are the
            // plain way to get here, with a bundle standing inside.
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                let refused: Vec<OutputRefusal> = pending
                    .iter()
                    .map(|declared| {
                        refusal(
                            declared,
                            "slot-root-unreadable",
                            format!(
                                "the slot root {} couldn't be looked at on this live call ({error}), so {} can't be collected from it and nobody can say what stands inside; the slot stays until the reaper can read it",
                                request.slot_root.display(),
                                declared.output_id
                            ),
                        )
                    })
                    .collect();
                return Ok(receipt(exported, refused, empty_rescue));
            }
            Err(_) => {
                // The proof still settles the rescue, because the
                // reaper captured it after quiesce and a clean lane has
                // no bundle wherever its slot went. Everything else
                // refuses by name on this live call. That's all this
                // door can honestly say: it can't tell a wrong path from
                // a slot somebody already deleted, and a vanished node
                // wouldn't have returned this answer at all.
                if pending
                    .iter()
                    .any(|declared| declared.kind == OutputKind::RescueBundle)
                {
                    if let Some(proof) = candidate.take() {
                        empty_rescue =
                            Some(self.accept_empty_rescue(&mut loaded, &mut view, m, id, proof)?);
                        pending.retain(|declared| declared.kind != OutputKind::RescueBundle);
                    }
                }
                let refused: Vec<OutputRefusal> = pending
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
                return Ok(receipt(exported, refused, empty_rescue));
            }
        };
        let tree = self.resolve_root(&config.root);
        let mut prepared = Vec::new();
        let mut refused: Vec<OutputRefusal> = Vec::new();
        let mut deduped: Vec<(DeclaredOutput, ExportedOutput)> = Vec::new();
        let mut rescue_problems: Vec<Uncollected> = Vec::new();
        // Whether the collector turned any declared bundle into bytes,
        // whatever happens to it below. A bundle deduplicated, one
        // waiting to land, and one refused because its record expires
        // too soon are all standing in the slot, and only the first two
        // appear in a list the rescue decision could count.
        let mut bundle_collected = false;
        for declared in &pending {
            match prepare(id, &slot, declared, &config) {
                Ok(item) => {
                    bundle_collected |= item.declared.kind == OutputKind::RescueBundle;
                    // The same bytes already exported for this assignment
                    // under another operation are already true while the
                    // destination still produces their hash and the record
                    // grants at least the expiry this request asks for.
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
                        // Extending an expiry isn't a verb this slice has,
                        // and quietly answering under the old one is how
                        // exported came to mean already expired. This
                        // comes before the read-back, because a missing
                        // destination would otherwise land again and the
                        // receipt would name the new expiry while the fold
                        // kept the first record and its date.
                        Some(recorded) if recorded.output.expires_at < request.expires_at => {
                            refused.push(refusal(
                                &item.declared,
                                "output-expiry-shorter-than-requested",
                                format!(
                                    "these exact bytes of {} are already exported until {} and this request asks to keep them until {}, and the channel doesn't extend an expiry; the slot stays, so ask for a window the record already grants, or keep the slot until a prune proves the expired bytes gone and then export under a fresh operation",
                                    item.declared.output_id,
                                    recorded.output.expires_at,
                                    request.expires_at
                                ),
                            ));
                        }
                        // A journal record whose destination doesn't
                        // read back, a bucket this mb has no client for
                        // included, goes through landing again instead
                        // of answering exported from memory. Landing
                        // rewrites what's missing locally and refuses
                        // an unreachable bucket by name.
                        Some(recorded)
                            if destination_bytes(&tree, &cold, &item.destination)
                                .is_some_and(|bytes| sha256_hex(&bytes) == item.sha256) =>
                        {
                            deduped.push((item.declared.clone(), recorded.output.clone()));
                            exported.push(recorded.output.clone());
                        }
                        _ => prepared.push(item),
                    }
                }
                Err(problem)
                    if request.rescue == RescueRequirement::Required
                        && declared.kind == OutputKind::RescueBundle =>
                {
                    rescue_problems.push(problem);
                }
                Err(problem) => refused.push(problem.refusal()),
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
            // Present or proven empty. A bundle that arrived wins over
            // the record, and so does anything else standing where one
            // was declared, because a malformed file, a symlink, a
            // directory, or a bundle nobody can read beside a clean
            // proof is two readings that contradict each other rather
            // than an absence the proof can fill. The collector says
            // which of its problems is a plain absence, so this doesn't
            // depend on a refusal's spelling. The proof only settles a
            // lane with no bundle standing anywhere.
            let bundle_standing = bundle_collected
                || rescue_problems
                    .iter()
                    .any(|problem| matches!(problem, Uncollected::Blocking(_)));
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
                    refused.extend(rescue_problems.into_iter().map(|problem| match problem {
                        // Anything standing keeps its own name: the
                        // reaper has a file to remake, a link to replace,
                        // or permissions to fix, and calling any of that
                        // missing would send it looking for a bundle
                        // that's standing right there.
                        Uncollected::Blocking(problem) => OutputRefusal {
                            detail: format!(
                                "{}, so this export is refused whole rather than landing evidence over work nobody rescued",
                                problem.detail
                            ),
                            ..problem
                        },
                        Uncollected::Missing(problem) => OutputRefusal {
                            name: "rescue-missing".into(),
                            detail: format!(
                                "the required rescue is neither a collectable bundle nor proven empty ({}: {}){proof_note}, so this export is refused whole rather than landing evidence over work nobody rescued",
                                problem.name, problem.detail
                            ),
                            ..problem
                        },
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
        // The lane's bound is the configured quota or the largest raise
        // a coordinator recorded for it, whichever stands higher. The
        // aggregate below doesn't move with a raise.
        let bound = lane_bound(&loaded, &config, &request.owner);
        let mut landing = Vec::new();
        if lane_after > bound || aggregate_after > config.aggregate_quota_bytes {
            let (name, detail) = if lane_after > bound {
                (
                    "outputs-lane-quota",
                    format!(
                        "owner {} would hold {lane_after} bytes, over its {bound} byte lane bound (configured {}, aggregate {aggregate_after} of {}); expired bytes count until a prune proves them gone, so shrink the evidence, let older items expire and prune them, or ask a coordinator to raise the lane's bound in history",
                        request.owner, config.lane_quota_bytes, config.aggregate_quota_bytes
                    ),
                )
            } else {
                (
                    "outputs-aggregate-quota",
                    format!(
                        "every lane together would hold {aggregate_after} bytes, over the {} byte aggregate quota (this lane {lane_after} of {bound}); expired bytes count until a prune proves them gone, and raising a lane doesn't raise the harness, so the slot stays until a prune frees room",
                        config.aggregate_quota_bytes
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
        for item in prepared {
            match self.land(&tree, &cold, &item) {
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
        cold: &ColdAccess<'_>,
        item: &Prepared,
    ) -> std::result::Result<(), OutputRefusal> {
        // An unreachable backend refuses before anything moves, by its
        // own name. Coordination text in the same export still lands,
        // because a bucket this mb can't reach shouldn't lose a handoff.
        if let Some((name, detail)) = cold.unavailable(&item.destination) {
            return Err(refusal(&item.declared, &name, detail));
        }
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
            OutputDestination::Cold(locator) | OutputDestination::LocalOnly(locator) => {
                cold.local()
                    .expect("unavailable local cold refused above")
                    .put(locator, &item.bytes)
                    .map_err(|error| {
                        refusal(
                            &item.declared,
                            "cold-store-refused",
                            format!(
                                "the local cold root didn't take {} ({error}), so the slot keeps its copy and a fresh operation can attempt it again",
                                item.declared.path
                            ),
                        )
                    })?;
                destination_bytes(tree, cold, &item.destination)
            }
            OutputDestination::Manifold(locator) => {
                let (bucket, key) = manifold_parts(locator)
                    .expect("the door minted this locator from a validated config");
                cold.manifold
                    .expect("an unavailable Manifold client refused above")
                    .put(bucket, key, &item.bytes)
                    .map_err(|error| {
                        refusal(
                            &item.declared,
                            "cold-store-refused",
                            format!(
                                "Manifold bucket {bucket} didn't take {} under {key} ({error}), so the slot keeps its copy and a fresh operation can attempt it again",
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
    /// isn't the coordinator's row. The reading authorizes no teardown
    /// whatever it says, since it can't see the slot or the clock; a
    /// coordinator that wants to delete a slot runs a fresh export and
    /// reads that receipt.
    pub fn export_status(&self, operation_id: &OpId) -> Result<ExportStatusReport> {
        self.export_status_with(operation_id, None)
    }

    pub(crate) fn export_status_with(
        &self,
        operation_id: &OpId,
        cold: Option<InjectedCold<'_>>,
    ) -> Result<ExportStatusReport> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        // A reading a coordinator reconciles from can't come from a
        // journal this mb couldn't read whole, since the unreadable file
        // could be the frame, an object, or the proof itself.
        Self::expect_readable_journal(&loaded)?;
        let config = self.outputs_config(&loaded)?;
        let cold = ColdAccess::new(self, &config, cold);
        let framed = loaded.folded.assignments.values().find_map(|view| {
            view.export_operations
                .iter()
                .find(|recorded| recorded.operation.operation_id == *operation_id)
                .map(|recorded| (view.clone(), recorded.clone()))
        });
        self.export_reading(&loaded, &config, &cold, operation_id, framed)
    }

    /// Every export operation this channel framed for one assignment,
    /// in journal order, each with its status reading.
    ///
    /// This is the exact answer a coordinator reconciles from, instead
    /// of probing operation ids forward and stopping after some number
    /// of empty ones, which can only ever give a floor. One locked
    /// journal snapshot serves the whole list, and each destination
    /// reads back the way a single-operation reading reads it, so the
    /// entries can't disagree with [`Self::export_status`] or with each
    /// other about what the journal held. Refused and partial attempts
    /// stand here beside exported ones, because their frames landed
    /// before any byte did; a spent id appears once, since reusing it
    /// framed nothing new.
    ///
    /// `op_prefix` keeps only the operation ids that start with it,
    /// literally. Ids are opaque here, so a caller that names them
    /// `export:<incarnation>:<n>` includes the last separator in the
    /// prefix, and a longer incarnation that starts with the same text
    /// stays out. An empty prefix refuses rather than quietly meaning
    /// everything. So does an assignment this store doesn't hold: the
    /// empty list belongs to work that exists and framed nothing.
    /// Recording the result belongs to the caller, as it does for one
    /// reading. Attempts in the list can disagree and the latest
    /// doesn't govern on its own, so no entry here authorizes teardown;
    /// a fresh export receipt is the only thing that does.
    pub fn export_operations(
        &self,
        id: &AssignmentId,
        op_prefix: Option<&str>,
    ) -> Result<ExportOperationsReport> {
        self.export_operations_with(id, op_prefix, None)
    }

    pub(crate) fn export_operations_with(
        &self,
        id: &AssignmentId,
        op_prefix: Option<&str>,
        cold: Option<InjectedCold<'_>>,
    ) -> Result<ExportOperationsReport> {
        if let Some(prefix) = op_prefix {
            if prefix.is_empty() || prefix.len() > 512 || prefix.chars().any(char::is_control) {
                return Err(invalid(format!(
                    "invalid operation id prefix {prefix:?}; expected a non-empty start of an operation id without control characters, separator included, for example export:<incarnation>:, because an empty prefix would quietly list every incarnation"
                )));
            }
        }
        let _lock = self.lock()?;
        let loaded = self.load()?;
        // The same fence a single reading takes, for a sharper reason:
        // an unreadable file could be a frame, and a list that's short
        // by one operation is the floor this verb exists to replace.
        Self::expect_readable_journal(&loaded)?;
        let config = self.outputs_config(&loaded)?;
        let cold = ColdAccess::new(self, &config, cold);
        let view = Self::view_of(&loaded, id)?;
        let mut operations = Vec::new();
        for recorded in &view.export_operations {
            if op_prefix
                .is_some_and(|prefix| !recorded.operation.operation_id.as_str().starts_with(prefix))
            {
                continue;
            }
            // The frame comes from this assignment's own view rather
            // than from a search by id, so a listing can't borrow a
            // request another assignment framed.
            operations.push(self.export_reading(
                &loaded,
                &config,
                &cold,
                &recorded.operation.operation_id,
                Some((view.clone(), recorded.clone())),
            )?);
        }
        Ok(ExportOperationsReport {
            assignment_id: id.clone(),
            op_prefix: op_prefix.map(str::to_owned),
            operations,
        })
    }

    /// One operation's reading against a journal snapshot the caller
    /// already holds under the lock, with its frame when the caller
    /// found one. A single reading and a whole listing share this, so
    /// what counts as held can't drift between them.
    fn export_reading(
        &self,
        loaded: &super::store::Loaded,
        config: &OutputsConfig,
        cold: &ColdAccess<'_>,
        operation_id: &OpId,
        framed: Option<(AssignmentView, RecordedExportOperation)>,
    ) -> Result<ExportStatusReport> {
        let cold_storage = cold_storage_note(config, cold.manifold.is_some());
        let report = |assignment_id: Option<AssignmentId>,
                      recorded_at: Option<Timestamp>,
                      expires_at: Option<Timestamp>,
                      exported: Vec<ExportedOutput>,
                      remaining: Vec<OutputRefusal>,
                      empty_rescue: Option<EmptyRescue>| {
            let status = ExportStatus::of(&exported, &remaining, empty_rescue.is_some());
            ExportStatusReport {
                operation_id: operation_id.clone(),
                assignment_id,
                status,
                recorded_at,
                expires_at,
                exported,
                remaining,
                empty_rescue,
                cold_storage: cold_storage.clone(),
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
        let (view, rescue, empty_rescue, recorded_at, requested_expiry) = match framed {
            Some((view, recorded)) => (
                view,
                recorded.operation.rescue,
                recorded.empty_rescue,
                Some(recorded.recorded_at),
                Some(recorded.operation.expires_at),
            ),
            None => {
                // An export from before the channel framed operations
                // still has its landed objects, and the declarations say
                // the rest. Nothing at all is the reading for an
                // operation that never arrived here.
                let Some((assignment_id, _)) = landed.first() else {
                    return Ok(report(
                        None,
                        None,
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
                    Self::view_of(loaded, assignment_id)?,
                    RescueRequirement::NotRequired,
                    None,
                    None,
                    None,
                )
            }
        };
        let tree = self.resolve_root(&config.root);
        let mut exported = Vec::new();
        let mut remaining = Vec::new();
        if view.facts.outputs.is_empty() {
            remaining.push(OutputRefusal {
                output_id: None,
                name: "no-declared-outputs".into(),
                detail: format!(
                    "{} declared no outputs at dispatch, so this operation held nothing to begin with and an empty list doesn't read as exported",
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
            // The present record when there is one: bytes a prune proved
            // gone and a fresh attempt landed again carry both records,
            // and the old one shouldn't answer for the new attempt.
            let same = |recorded: &&RecordedOutput| {
                recorded.output.output_id == output.output_id
                    && recorded.output.destination == output.destination
                    && recorded.output.sha256 == output.sha256
            };
            let recorded = view
                .exported_outputs
                .iter()
                .find(|recorded| recorded.is_present() && same(recorded))
                .or_else(|| view.exported_outputs.iter().find(same));
            match recorded {
                Some(recorded) if !recorded.is_present() => remaining.push(refusal(
                    declared,
                    "output-pruned",
                    format!(
                        "{} landed under this operation and a prune has since proved it gone, so the channel doesn't hold it now",
                        declared.output_id
                    ),
                )),
                // A frame says how long its attempt asked to keep the
                // bytes. An event a binary from before the door checked
                // this linked to an older, shorter record doesn't count
                // as held for the window nobody granted.
                Some(recorded)
                    if requested_expiry
                        .is_some_and(|asked| recorded.output.expires_at < asked) =>
                {
                    remaining.push(refusal(
                        declared,
                        "output-expiry-shorter-than-requested",
                        format!(
                            "{} is exported until {} and this operation asked to keep it until {}, so the channel doesn't hold it for the window that attempt needed",
                            declared.output_id,
                            recorded.output.expires_at,
                            requested_expiry.expect("the guard found it")
                        ),
                    ))
                }
                // Unreachable isn't absent. A bucket this mb has no
                // client for can't produce the hash, and calling that
                // not-held would send a coordinator looking for bytes
                // that may be exactly where the journal says.
                Some(_) if cold.unavailable(&output.destination).is_some() => {
                    let (name, detail) = cold
                        .unavailable(&output.destination)
                        .expect("the guard found it");
                    remaining.push(refusal(declared, &name, detail))
                }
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
            recorded_at,
            requested_expiry,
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
        cold: Option<InjectedCold<'_>>,
    ) -> Result<OutputPruneReport> {
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let config = self.outputs_config(&loaded)?;
        let cold = ColdAccess::new(self, &config, cold);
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
                output.destination.is_cold()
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
        let tree = self.resolve_root(&config.root);
        let mut gone: BTreeMap<OutputDestination, std::result::Result<(), (String, String)>> =
            BTreeMap::new();
        for output in eligible {
            let outcome = gone
                .entry(output.destination.clone())
                .or_insert_with(|| delete_object(&tree, &cold, &output.destination))
                .clone();
            if let Err((name, detail)) = outcome {
                kept.push(KeptOutput {
                    assignment_id: output.assignment_id.clone(),
                    output_id: output.output_id.clone(),
                    name,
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
/// An unreachable backend keeps the item under its own name, because a
/// prune that couldn't ask Manifold anything hasn't proved a byte gone
/// and the quota has to keep counting it.
fn delete_object(
    tree: &Path,
    cold: &ColdAccess<'_>,
    destination: &OutputDestination,
) -> std::result::Result<(), (String, String)> {
    let still = |detail: String| ("output-still-present".to_owned(), detail);
    if let Some(unavailable) = cold.unavailable(destination) {
        return Err(unavailable);
    }
    match destination {
        OutputDestination::Tree(locator) => {
            if !tree_locator_ok(locator) {
                return Err(still(format!(
                    "tree locator {locator:?} isn't assignment/output/hash, so a prune won't join it onto the output root"
                )));
            }
            let path = tree.join(locator);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(still(format!(
                        "{} couldn't be deleted ({error}), so its bytes keep counting",
                        destination.label()
                    )))
                }
            }
            if path.exists() {
                return Err(still(format!(
                    "{} is still present after its delete, so its bytes keep counting",
                    destination.label()
                )));
            }
            Ok(())
        }
        OutputDestination::Cold(locator) | OutputDestination::LocalOnly(locator) => {
            let local = cold.local().expect("unavailable local cold kept above");
            local.delete(locator).map_err(|error| {
                still(format!(
                    "{} couldn't be deleted ({error}), so its bytes keep counting",
                    destination.label()
                ))
            })?;
            if local.contains(locator) {
                return Err(still(format!(
                    "{} is still present after its delete, so its bytes keep counting",
                    destination.label()
                )));
            }
            Ok(())
        }
        OutputDestination::Manifold(locator) => {
            let Some((bucket, key)) = manifold_parts(locator) else {
                return Err(still(format!(
                    "Manifold locator {locator:?} isn't bucket/prefix/hash, so a prune won't hand it to a client"
                )));
            };
            let client = cold
                .manifold
                .expect("an unavailable Manifold client kept above");
            client.delete(bucket, key).map_err(|error| {
                still(format!(
                    "{} couldn't be deleted ({error}), so its bytes keep counting",
                    destination.label()
                ))
            })?;
            if client.contains(bucket, key) {
                return Err(still(format!(
                    "{} is still present after its delete, so its bytes keep counting",
                    destination.label()
                )));
            }
            Ok(())
        }
    }
}
