//! Storage and the door: every mutation that claims, edges, sequences, or
//! admits an offline intent runs under the store's existing coarse lock.
//!
//! The journal is the history and the claim file is the current claim
//! authority. A crash between the event append and the claim write leaves a
//! readable store whose doctor names the lagging projection, and the next
//! mutation repairs the projection from the journal before it admits
//! anything, so a lagging claim file can't hand out a second claim.

use super::fold::would_cycle;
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
}

impl Mutation {
    pub fn new(op_id: OpId, actor: Actor, at: Timestamp) -> Self {
        Self {
            op_id,
            actor,
            at,
            expected_claim_generation: None,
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
    pub outbox: usize,
    pub conflicts: Vec<Conflict>,
    pub notes: Vec<String>,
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
    pub outbox_queued: usize,
    /// What history can't tell us yet, named instead of estimated.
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
}

#[derive(Clone, Debug, Serialize)]
pub struct RecyclePlan {
    pub assignment_id: AssignmentId,
    pub state: State,
    pub safe: bool,
    pub plan_hash: String,
    pub entries: Vec<RecycleEntry>,
    pub note: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecycleReport {
    pub removed: Vec<AllocationId>,
    pub kept: Vec<String>,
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
    },
    Message(LinkedMessage),
    State {
        to: State,
        #[serde(default)]
        reason: String,
    },
    DependencyAdded {
        blocker: AssignmentId,
    },
    DependencyRemoved {
        blocker: AssignmentId,
    },
    ReportFinished(FinishRequest),
    ReportBlocked(BlockedClaim),
    ReportWaiting(WaitingClaim),
    /// Present so the refusal can name it. Queue and flush both refuse it.
    Claim {
        #[serde(default = "default_lease_seconds")]
        lease_seconds: u64,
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
}

pub struct AssignmentStore {
    beads_dir: PathBuf,
}

impl AssignmentStore {
    pub fn new(beads_dir: impl Into<PathBuf>) -> Self {
        Self {
            beads_dir: beads_dir.into(),
        }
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
    fn event_path(&self, id: &AssignmentId, event: &EventId) -> PathBuf {
        self.root()
            .join("records")
            .join(id.as_str())
            .join("events")
            .join(format!("{event}.json"))
    }
    fn claim_path(&self, id: &AssignmentId) -> PathBuf {
        self.root().join("claims").join(format!("{id}.json"))
    }
    fn outbox_path(&self, op: &OpId) -> PathBuf {
        self.root()
            .join("outbox")
            .join(format!("{}.json", sha256_hex(op.as_str().as_bytes())))
    }

    fn lock(&self) -> Result<Lock> {
        if !self.is_initialized() {
            return Err(AssignmentError::NotInitialized(self.beads_dir.clone()));
        }
        Ok(Lock::acquire(&self.beads_dir)?)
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
    pub fn init(&self, request: InitRequest) -> Result<InitOutcome> {
        if !self.beads_dir.is_dir() {
            return Err(invalid(format!(
                "no minibeads store at {}; run `mb init` first, because assignments ride on a store instead of creating one",
                self.beads_dir.display()
            )));
        }
        let _lock = Lock::acquire(&self.beads_dir)?;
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
                    added.push(format!("scratch root {}", root.display()));
                    config.scratch_root = Some(root);
                }
                // Path equality normalizes separators, so a trailing slash
                // is the same root rather than a contradiction.
                Some(existing) if *existing == root => {}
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
            if config.lane_exemptions.contains(&exemption) {
                continue;
            }
            added.push(exemption.label());
            config.lane_exemptions.push(exemption);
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
        let value: Value = serde_json::from_str(&text)?;
        refuse_forbidden_keys(&value)?;
        Ok(serde_json::from_value(value)?)
    }
}

pub(super) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    atomic_write(path, text.as_bytes())?;
    Ok(())
}

fn json_files(dir: &Path) -> Vec<PathBuf> {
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
        let mut folded = fold_events(events.clone());
        conflicts.extend(folded.conflicts);
        folded.conflicts = conflicts;
        Ok(Loaded {
            config,
            folded,
            raw_events: events,
            claim_files,
            newer,
        })
    }

    /// Load for a mutation: refuse a newer schema by name, then repair any
    /// claim projection a crash left behind the journal.
    fn load_mutable(&self) -> Result<Loaded> {
        let mut loaded = self.load()?;
        if let Some((schema, location, understood)) = &loaded.newer {
            return Err(AssignmentError::NewerSchema {
                schema: schema.clone(),
                location: location.clone(),
                understood,
            });
        }
        for view in loaded.folded.assignments.values() {
            if let Some(claim) = &view.claim {
                if loaded.claim_files.get(&view.assignment_id) != Some(claim) {
                    write_json(&self.claim_path(&view.assignment_id), claim)?;
                    loaded
                        .claim_files
                        .insert(view.assignment_id.clone(), claim.clone());
                }
            }
        }
        Ok(loaded)
    }
}

fn fp(action: &str, m: &Mutation, id: &AssignmentId, payload: Value) -> String {
    fingerprint(&json!({
        "action": action,
        "assignment_id": id.as_str(),
        "actor": [m.actor.registry.as_str(), m.actor.lane.as_str(), m.actor.agent_generation_digest.as_str()],
        "expected_claim_generation": m.expected_claim_generation.map(|g| g.get()),
        "payload": payload,
    }))
}

fn value<T: Serialize>(item: &T) -> Value {
    serde_json::to_value(item).unwrap_or(Value::Null)
}

impl AssignmentStore {
    fn view_of(loaded: &Loaded, id: &AssignmentId) -> Result<AssignmentView> {
        loaded.folded.get(id).cloned().ok_or_else(|| {
            invalid(format!(
                "no assignment {id} in this store; `mb assignment list` shows what exists"
            ))
        })
    }

    /// The event this operation already admitted, if any. A different payload
    /// under the same operation is a spent-op conflict, and a recorded refusal
    /// replays as the same refusal.
    fn prior(loaded: &Loaded, m: &Mutation, fingerprint: &str) -> Result<Option<Event>> {
        let Some(event) = loaded.raw_events.iter().find(|e| e.op_id == m.op_id) else {
            return Ok(None);
        };
        if event.op_fingerprint != fingerprint {
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        if let EventKind::ConflictRecorded { name, detail, .. } = &event.event {
            return Err(conflict(name, detail.clone()));
        }
        Ok(Some(event.clone()))
    }

    #[allow(clippy::too_many_arguments)]
    fn admit(
        &self,
        loaded: &Loaded,
        m: &Mutation,
        fingerprint: String,
        id: &AssignmentId,
        epoch: Epoch,
        generation: ClaimGeneration,
        kind: EventKind,
    ) -> Result<Event> {
        let sequence = loaded
            .raw_events
            .iter()
            .filter_map(|e| e.sequence.map(|s| s.get()))
            .max()
            .unwrap_or(0)
            + 1;
        let mut event = Event {
            schema: EVENT_SCHEMA.into(),
            event_id: EventId::from_op(&m.op_id),
            op_id: m.op_id.clone(),
            op_fingerprint: fingerprint,
            assignment_id: id.clone(),
            epoch,
            claim_generation: generation,
            sequence: Some(Sequence(sequence)),
            actor: m.actor.clone(),
            recorded_at: m.at,
            transition_table_hash: transition_table_hash(),
            event: kind,
            hash: String::new(),
            extra: Map::new(),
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

    fn expect_holder(view: &AssignmentView, m: &Mutation) -> Result<()> {
        Self::expect_generation(view, m)?;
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

    fn prepare_allocations(
        &self,
        config: &Config,
        id: &AssignmentId,
        facts: &DispatchFacts,
    ) -> Result<()> {
        let Some(root) = &config.scratch_root else {
            return Ok(());
        };
        for allocation in &facts.allocations {
            let dir = root.join(allocation.as_str());
            if dir.exists() {
                if marker_matches(&dir, id, allocation) {
                    continue;
                }
                return Err(conflict(
                    "unknown-allocation",
                    format!(
                        "{} already exists without this prototype's marker for {id}/{allocation}, so unsure data is kept and the dispatch won't claim it",
                        dir.display()
                    ),
                ));
            }
            fs::create_dir_all(&dir)?;
            write_json(
                &dir.join(".mb-assignment-allocation.json"),
                &json!({
                    "schema": "mb-assignment-allocation/1",
                    "assignment_id": id.as_str(),
                    "allocation_id": allocation.as_str(),
                }),
            )?;
        }
        Ok(())
    }

    pub fn create(
        &self,
        m: &Mutation,
        id: Option<AssignmentId>,
        facts: DispatchFacts,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.create_inner(m, id, facts)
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
    ) -> Result<AssignmentView> {
        let loaded = self.load_mutable()?;
        let id = match id {
            Some(id) => id,
            None => AssignmentId::parse(&format!(
                "asg-{}",
                &sha256_hex(m.op_id.as_str().as_bytes())[..16]
            ))?,
        };
        let fingerprint = fp("create", m, &id, value(&facts));
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            return Self::view_of(&loaded, &prior.assignment_id);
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
        }
        let task_present = facts
            .task_ref
            .as_ref()
            .is_some_and(|task| self.observe_task(task) != TaskObservation::Missing);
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
            },
        )?;
        self.after(&id)
    }
}

pub(super) fn marker_matches(dir: &Path, id: &AssignmentId, allocation: &AllocationId) -> bool {
    fs::read_to_string(dir.join(".mb-assignment-allocation.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|marker| {
            marker.get("schema").and_then(Value::as_str) == Some("mb-assignment-allocation/1")
                && marker.get("assignment_id").and_then(Value::as_str) == Some(id.as_str())
                && marker.get("allocation_id").and_then(Value::as_str) == Some(allocation.as_str())
        })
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
                    && view
                        .active_claim()
                        .and_then(|c| c.holder.as_ref())
                        .is_some_and(|holder| holder.same_lane(&m.actor))
            })
            .map(|view| view.assignment_id.clone())
    }

    fn new_claim(view: &AssignmentView, m: &Mutation, lease_seconds: u64) -> Claim {
        Claim {
            schema: CLAIM_SCHEMA.into(),
            assignment_id: view.assignment_id.clone(),
            holder: Some(m.actor.clone()),
            generation: view.claim_generation().next(),
            claimed_at: Some(m.at),
            until: Some(m.at.add_seconds(lease_seconds as i64)),
            op_id: m.op_id.clone(),
            extra: Map::new(),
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
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp("claim", m, id, json!({ "lease_seconds": lease_seconds }));
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            return Self::view_of(&loaded, &prior.assignment_id);
        }
        let view = Self::view_of(&loaded, id)?;
        let refuse = |store: &Self, name: &str, detail: String, holder: Option<String>| {
            store.record_refusal(&loaded, m, fingerprint.clone(), &view, name, detail, holder)
        };
        if let Some(expected) = m.expected_claim_generation {
            if expected != view.claim_generation() {
                return Err(refuse(
                    self,
                    "stale-claim",
                    format!(
                        "the caller expected claim generation {expected} and {id} is at {}",
                        view.claim_generation()
                    ),
                    Some(m.actor.label()),
                )?);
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
            return Err(refuse(self, "claim-refused", format!("{id} waits on {}, and readiness needs every blocker closed rather than merely finished", unclosed.join(", ")), Some(m.actor.label()))?);
        }
        if let Some(busy) = Self::lane_busy(&loaded, m, id) {
            return Err(refuse(self, "claim-refused", format!("lane {}/{} already holds live assignment {busy}, and one active assignment per lane is the default unless config declares a coordinator or standing exemption", m.actor.registry, m.actor.lane), Some(m.actor.label()))?);
        }
        let claim = Self::new_claim(&view, m, lease_seconds);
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
        let new_claim = Self::new_claim(&view, m, lease_seconds);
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
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp("renew", m, id, json!({ "lease_seconds": lease_seconds }));
        if Self::prior(&loaded, m, &fingerprint)?.is_some() {
            return Self::view_of(&loaded, id);
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_holder(&view, m)?;
        self.admit(
            &loaded,
            m,
            fingerprint,
            id,
            view.epoch,
            view.claim_generation(),
            EventKind::ClaimRenewed {
                until: m.at.add_seconds(lease_seconds as i64),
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
            },
        )?;
        self.after(id)
    }
}

impl AssignmentStore {
    /// One growing or coordinator operation: check the operation, let `plan`
    /// decide whether anything changes, and append only a real change. That
    /// last part is why re-encoding unchanged facts writes nothing.
    fn simple(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        fingerprint: String,
        plan: impl FnOnce(&Loaded, &AssignmentView) -> Result<Option<EventKind>>,
    ) -> Result<AssignmentView> {
        let loaded = self.load_mutable()?;
        if Self::prior(&loaded, m, &fingerprint)?.is_some() {
            return Self::view_of(&loaded, id);
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_generation(&view, m)?;
        match plan(&loaded, &view)? {
            None => Ok(view),
            Some(kind) => {
                let epoch = if matches!(kind, EventKind::Reopened { .. }) {
                    view.epoch.next()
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
        self.dep_add_inner(m, id, blocker)
    }
    fn dep_add_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        blocker: &AssignmentId,
    ) -> Result<AssignmentView> {
        let fingerprint = fp("dep-add", m, id, json!({ "blocker": blocker.as_str() }));
        self.simple(m, id, fingerprint, |loaded, view| {
            if view.dependencies.contains(blocker) {
                return Ok(None);
            }
            if !loaded.folded.assignments.contains_key(blocker) {
                return Err(conflict("missing-dependency", format!("{blocker} isn't in this store, so {id} can't depend on it yet")));
            }
            if would_cycle(&loaded.folded, id, blocker) {
                return Err(conflict("cyclic-dependency", format!("{id} depending on {blocker} would close a cycle; edges are admitted under the same lock as claims so this check can't race another edge")));
            }
            Ok(Some(EventKind::DependencyAdded { blocker: blocker.clone() }))
        })
    }

    pub fn dep_remove(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        blocker: &AssignmentId,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        self.dep_remove_inner(m, id, blocker)
    }
    fn dep_remove_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        blocker: &AssignmentId,
    ) -> Result<AssignmentView> {
        let fingerprint = fp("dep-remove", m, id, json!({ "blocker": blocker.as_str() }));
        self.simple(m, id, fingerprint, |_, view| {
            Ok(view
                .dependencies
                .contains(blocker)
                .then(|| EventKind::DependencyRemoved {
                    blocker: blocker.clone(),
                }))
        })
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
        let fingerprint = fp("evidence", m, id, value(&evidence));
        self.simple(m, id, fingerprint, |_, view| {
            match view.evidence.iter().find(|e| e.evidence_id == evidence.evidence_id) {
                Some(existing) if *existing == evidence => Ok(None),
                Some(_) => Err(conflict("duplicate-evidence", format!("evidence {} on {id} already exists with different content; add a correction that supersedes it", evidence.evidence_id))),
                None => Ok(Some(EventKind::EvidenceAdded { evidence })),
            }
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
        let fingerprint = fp("deliverable", m, id, value(&deliverable));
        self.simple(m, id, fingerprint, |_, view| {
            match view.deliverable(&deliverable.deliverable_id) {
                Some(existing)
                    if (!deliverable.kind.is_empty() && deliverable.kind != existing.kind)
                        || (!deliverable.description.is_empty() && deliverable.description != existing.description) =>
                {
                    Err(conflict("duplicate-deliverable", format!("deliverable {} on {id} already exists; heads append to its stable id instead of redefining it", deliverable.deliverable_id)))
                }
                Some(existing) if deliverable.heads.iter().all(|h| existing.heads.contains(h)) => Ok(None),
                _ => Ok(Some(EventKind::DeliverableAdded { deliverable })),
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
        self.add_head_inner(m, id, deliverable_id, head)
    }
    fn add_head_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        deliverable_id: &DeliverableId,
        head: DeliverableHead,
    ) -> Result<AssignmentView> {
        let fingerprint = fp(
            "deliverable-head",
            m,
            id,
            json!({ "deliverable_id": deliverable_id.as_str(), "head": value(&head) }),
        );
        self.simple(m, id, fingerprint, |_, view| match view.deliverable(deliverable_id) {
            None => Err(conflict("missing-deliverable", format!("{id} has no deliverable {deliverable_id}; add the deliverable before its heads"))),
            Some(existing) if existing.heads.contains(&head) => Ok(None),
            Some(_) => Ok(Some(EventKind::DeliverableHeadAdded { deliverable_id: deliverable_id.clone(), head })),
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
        let fingerprint = fp("link-message", m, id, value(&message));
        self.simple(m, id, fingerprint, |_, view| {
            Ok((!view.messages.contains(&message)).then_some(EventKind::MessageLinked { message }))
        })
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
        self.set_state_inner(m, id, to, reason)
    }
    fn set_state_inner(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        to: State,
        reason: &str,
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
        let fingerprint = fp(
            "state",
            m,
            id,
            json!({ "to": to.as_str(), "reason": reason }),
        );
        self.simple(m, id, fingerprint, |_, view| {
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
                }));
            }
            Self::expect_holder(view, m)?;
            Ok(Some(EventKind::StateChanged {
                from: view.state,
                to,
                reason: reason.to_owned(),
            }))
        })
    }

    fn terminal_verb(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        action: &str,
        reason: &str,
        kind: impl FnOnce(&AssignmentView) -> Result<Option<EventKind>>,
    ) -> Result<AssignmentView> {
        let _lock = self.lock()?;
        let fingerprint = fp(action, m, id, json!({ "reason": reason }));
        self.simple(m, id, fingerprint, |_, view| kind(view))
    }

    /// Close finished, released, or abandoned work. Only closing unblocks the
    /// assignments that were waiting on it.
    pub fn close(&self, m: &Mutation, id: &AssignmentId, reason: &str) -> Result<AssignmentView> {
        self.terminal_verb(m, id, "close", reason, |view| {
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
            Ok(Some(EventKind::Closed {
                reason: reason.to_owned(),
            }))
        })
    }

    /// Reopen over the same evidence and deliverables, in a new epoch.
    pub fn reopen(&self, m: &Mutation, id: &AssignmentId, reason: &str) -> Result<AssignmentView> {
        self.terminal_verb(m, id, "reopen", reason, |view| {
            if view.state.is_live() {
                return Err(conflict(
                    "illegal-transition",
                    format!(
                        "{id} is {} and already live, so there's nothing to reopen",
                        view.state
                    ),
                ));
            }
            Ok(Some(EventKind::Reopened {
                reason: reason.to_owned(),
            }))
        })
    }

    pub fn abandon(&self, m: &Mutation, id: &AssignmentId, reason: &str) -> Result<AssignmentView> {
        self.terminal_verb(m, id, "abandon", reason, |view| {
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
            }))
        })
    }

    /// Check a path list against the declared writable set and record the
    /// verdict. Out-of-set paths are named refusals in the record, and the
    /// finish door won't open over a failed or missing check.
    pub fn check_writable(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        paths: Vec<String>,
        byte_total: Option<u64>,
    ) -> Result<WritableCheck> {
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp(
            "check-writable",
            m,
            id,
            json!({ "paths": paths, "byte_total": byte_total }),
        );
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            let view = Self::view_of(&loaded, &prior.assignment_id)?;
            if let Some(check) = view.writable_check {
                return Ok(check);
            }
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_generation(&view, m)?;
        let Some(set) = &view.facts.writable_set else {
            return Err(invalid(format!(
                "{id} has no writable-set declaration, which is a complete assignment without the disk layer; declare one at dispatch to check paths against it"
            )));
        };
        let violations = set.violations(&paths, byte_total);
        let check = WritableCheck {
            paths: paths.clone(),
            violations: violations.clone(),
            byte_total,
            passed: violations.is_empty(),
            recorded_at: m.at,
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
            },
        )?;
        self.after(id)?;
        Ok(check)
    }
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
            refusals.join("; ")
        );
    }
    let mut line = format!("DONE: {id}");
    if !request.summary.is_empty() {
        line.push_str(&format!(" {}", request.summary));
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
        let fingerprint = fp("report-finished", m, id, value(&request));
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

        let holder_ok = Self::expect_holder(&view, m);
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

        let live_children: Vec<String> = loaded
            .folded
            .assignments
            .values()
            .filter(|child| child.facts.parent.as_ref() == Some(id) && child.state.is_live())
            .map(|child| format!("{} ({})", child.assignment_id, child.state))
            .collect();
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

        match (&view.facts.writable_set, &view.writable_check) {
            (None, _) => guards.push(guard(
                "writable_set",
                GuardStatus::NotApplicable,
                None,
                "no disk declaration on this assignment",
            )),
            (Some(_), None) => {
                guards.push(guard(
                    "writable_set",
                    GuardStatus::Failed,
                    Some(&m.actor.label()),
                    "no check recorded",
                ));
                refusals.push("writable-set: no `check-writable` verdict is recorded, so the door can't tell whether the outputs stayed inside the declared set".into());
            }
            (Some(_), Some(check)) if check.passed => guards.push(guard(
                "writable_set",
                GuardStatus::Passed,
                None,
                format!(
                    "{} inside the declared set",
                    path_count_label(check.paths.len())
                ),
            )),
            (Some(_), Some(check)) => {
                guards.push(guard(
                    "writable_set",
                    GuardStatus::Failed,
                    Some(&m.actor.label()),
                    check.violations.join("; "),
                ));
                refusals.push(format!("writable-set: {}", check.violations.join("; ")));
            }
        }

        if request.deliverables.is_empty()
            && request.non_code_output.as_deref().is_none_or(str::is_empty)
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
        if request.validation_refs.is_empty() {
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
            claim.need,
            claim.actor_needed,
            claim.reachability,
            if claim.summary.is_empty() {
                String::new()
            } else {
                format!(" {}", claim.summary)
            }
        );
        self.holder_report(
            m,
            id,
            "report-blocked",
            value(&claim),
            State::BlockedActor,
            EventKind::BlockedClaimed { claim },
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
                format!(" {}", claim.summary)
            }
        );
        self.holder_report(
            m,
            id,
            "report-waiting",
            value(&claim),
            State::WaitingEvent,
            EventKind::WaitingClaimed { claim },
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
        action: &str,
        payload: Value,
        to: State,
        kind: EventKind,
        label: &str,
        projection: String,
    ) -> Result<ReportOutcome> {
        let loaded = self.load_mutable()?;
        let fingerprint = fp(action, m, id, payload);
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

impl AssignmentStore {
    /// Queue an intent without the serializer. This deliberately doesn't take
    /// the store lock or assign a sequence, and it refuses a claim outright
    /// rather than making one tentative.
    pub fn outbox_queue(&self, intent: OfflineIntent) -> Result<OfflineIntent> {
        if !self.is_initialized() {
            return Err(AssignmentError::NotInitialized(self.beads_dir.clone()));
        }
        refuse_forbidden_keys(&value(&intent))?;
        if matches!(intent.action, OfflineAction::Claim { .. }) {
            return Err(conflict(
                "offline-claim-refused",
                format!(
                    "a claim on {} needs the serializer, so an offline claim is refused rather than tentative; queue the work and claim on reconnect",
                    intent.assignment_id
                ),
            ));
        }
        fs::create_dir_all(self.root().join("outbox"))?;
        let path = self.outbox_path(&intent.op_id);
        if path.exists() {
            let existing: OfflineIntent = serde_json::from_str(&fs::read_to_string(&path)?)?;
            if existing == intent {
                return Ok(existing);
            }
            return Err(AssignmentError::SpentOp {
                op_id: intent.op_id.clone(),
            });
        }
        // create_new, so two offline writers can't both think they queued it.
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        file.write_all(serde_json::to_string_pretty(&intent)?.as_bytes())?;
        file.write_all(b"\n")?;
        Ok(intent)
    }

    pub fn outbox_list(&self) -> Result<Vec<OfflineIntent>> {
        if !self.is_initialized() {
            return Err(AssignmentError::NotInitialized(self.beads_dir.clone()));
        }
        let mut intents = Vec::new();
        for path in json_files(&self.root().join("outbox")) {
            if let Ok(intent) = fs::read_to_string(&path)
                .map_err(AssignmentError::from)
                .and_then(|text| {
                    serde_json::from_str::<OfflineIntent>(&text).map_err(AssignmentError::from)
                })
            {
                intents.push(intent);
            }
        }
        intents.sort_by(|a, b| a.op_id.cmp(&b.op_id));
        Ok(intents)
    }

    /// Revalidate queued intents under the lock. An intent leaves the outbox
    /// only after the journal read-back acknowledges it, either as an admitted
    /// event or as a recorded conflict, and unsure entries stay queued.
    pub fn outbox_flush(&self) -> Result<FlushReport> {
        let _lock = self.lock()?;
        self.load_mutable()?;
        let mut report = FlushReport::default();
        for path in json_files(&self.root().join("outbox")) {
            let intent: OfflineIntent = match fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
            {
                Ok(intent) => intent,
                Err(error) => {
                    report.kept.push(format!(
                        "{} isn't a readable intent ({error})",
                        path.display()
                    ));
                    continue;
                }
            };
            let loaded = self.load_mutable()?;
            if !loaded
                .folded
                .assignments
                .contains_key(&intent.assignment_id)
            {
                report.kept.push(format!(
                    "{} waits for {}, which isn't in this store yet",
                    intent.op_id, intent.assignment_id
                ));
                continue;
            }
            if loaded.raw_events.iter().any(|e| e.op_id == intent.op_id) {
                // Already acknowledged by an earlier flush that died before
                // removing the file. Mail whose id is linked isn't resent and
                // an event that's in the journal isn't readmitted.
                fs::remove_file(&path)?;
                report
                    .admitted
                    .push(format!("{} was already in the journal", intent.op_id));
                continue;
            }
            if matches!(intent.action, OfflineAction::Claim { .. }) {
                report.kept.push(format!(
                    "{} is an offline claim, which flush won't admit",
                    intent.op_id
                ));
                continue;
            }
            let m = Mutation {
                op_id: intent.op_id.clone(),
                actor: intent.actor.clone(),
                at: intent.recorded_at,
                expected_claim_generation: intent.expected_claim_generation,
            };
            let id = intent.assignment_id.clone();
            let outcome = match intent.action.clone() {
                OfflineAction::Evidence(e) => self.add_evidence_inner(&m, &id, e).map(|_| ()),
                OfflineAction::Deliverable(d) => self.add_deliverable_inner(&m, &id, d).map(|_| ()),
                OfflineAction::DeliverableHead {
                    deliverable_id,
                    head,
                } => self
                    .add_head_inner(&m, &id, &deliverable_id, head)
                    .map(|_| ()),
                OfflineAction::Message(message) => {
                    self.link_message_inner(&m, &id, message).map(|_| ())
                }
                OfflineAction::State { to, reason } => {
                    self.set_state_inner(&m, &id, to, &reason).map(|_| ())
                }
                OfflineAction::DependencyAdded { blocker } => {
                    self.dep_add_inner(&m, &id, &blocker).map(|_| ())
                }
                OfflineAction::DependencyRemoved { blocker } => {
                    self.dep_remove_inner(&m, &id, &blocker).map(|_| ())
                }
                OfflineAction::ReportFinished(request) => {
                    self.report_finished_inner(&m, &id, request).map(|_| ())
                }
                OfflineAction::ReportBlocked(claim) => {
                    self.report_blocked_inner(&m, &id, claim).map(|_| ())
                }
                OfflineAction::ReportWaiting(claim) => {
                    self.report_waiting_inner(&m, &id, claim).map(|_| ())
                }
                OfflineAction::Claim { .. } => unreachable!("checked above"),
            };
            match outcome {
                Ok(()) => {
                    // Read back before acknowledging. A no-op (unchanged facts)
                    // writes no event, and the view itself is the acknowledgement.
                    let after = self.load()?;
                    if after.folded.assignments.contains_key(&id) {
                        fs::remove_file(&path)?;
                        report
                            .admitted
                            .push(format!("{} admitted for {id}", intent.op_id));
                    } else {
                        report
                            .kept
                            .push(format!("{} couldn't be read back", intent.op_id));
                    }
                }
                Err(error) => {
                    let loaded = self.load_mutable()?;
                    let view = Self::view_of(&loaded, &id)?;
                    let detail = format!(
                        "queued intent {} didn't revalidate on reconnect: {error}",
                        intent.op_id
                    );
                    let fingerprint = fp("offline-conflict", &m, &id, value(&intent.action));
                    self.admit(
                        &loaded,
                        &m,
                        fingerprint,
                        &id,
                        view.epoch,
                        view.claim_generation(),
                        EventKind::ConflictRecorded {
                            name: "offline-conflict".into(),
                            detail: detail.clone(),
                            holder: Some(m.actor.label()),
                        },
                    )?;
                    if self
                        .load()?
                        .raw_events
                        .iter()
                        .any(|e| e.op_id == intent.op_id)
                    {
                        fs::remove_file(&path)?;
                    }
                    report.conflicts.push(detail);
                }
            }
        }
        Ok(report)
    }
}

impl AssignmentStore {
    fn plan(&self, loaded: &Loaded, view: &AssignmentView) -> RecyclePlan {
        let mut entries = Vec::new();
        for allocation in &view.facts.allocations {
            let path = loaded
                .config
                .scratch_root
                .as_ref()
                .map(|root| root.join(allocation.as_str()));
            let mut problems = Vec::new();
            if view.facts.retention == Retention::Pinned {
                problems.push(
                    "pinned: quarantined with its holder alarmed, never salvaged or deleted".into(),
                );
            }
            if !view.state.is_terminal() {
                problems.push(format!(
                    "{} is {}, not terminal",
                    view.assignment_id, view.state
                ));
            }
            if !view.harvested() {
                problems
                    .push("no harvest evidence: nobody collected the declared outputs yet".into());
            }
            if view.recycled_allocations.contains(allocation) {
                problems.push("already recycled".into());
            }
            match &path {
                None => problems.push("no scratch root is configured, so the prototype didn't create this allocation and won't remove it".into()),
                Some(path) if !path.is_dir() => problems.push(format!("{} doesn't exist", path.display())),
                Some(path) => {
                    if !marker_matches(path, &view.assignment_id, allocation) {
                        problems.push(format!("{} has no marker for {}/{allocation}, and unknown or unsure data is kept", path.display(), view.assignment_id));
                    }
                    let root = loaded.config.scratch_root.as_ref().expect("path implies a root");
                    let inside = path.canonicalize().ok().zip(root.canonicalize().ok())
                        .is_some_and(|(path, root)| path.starts_with(root));
                    if !inside {
                        problems.push(format!("{} resolves outside the prototype's own scratch root", path.display()));
                    }
                }
            }
            let (action, reasons) = if problems.is_empty() {
                ("remove".to_owned(), vec![
                    format!("own allocation {allocation} created by this prototype under its scratch root"),
                    format!("{} is {}", view.assignment_id, view.state),
                    "harvest evidence is recorded".into(),
                    "delete and recreate later; there's no warm pool".into(),
                ])
            } else {
                ("keep".to_owned(), problems)
            };
            entries.push(RecycleEntry {
                allocation_id: allocation.clone(),
                path,
                action,
                reasons,
            });
        }
        let safe = !entries.is_empty() && entries.iter().all(|e| e.action == "remove");
        let plan_hash = fingerprint(&json!({
            "assignment_id": view.assignment_id.as_str(),
            "epoch": view.epoch.get(),
            "claim_generation": view.claim_generation().get(),
            "entries": value(&entries),
        }));
        RecyclePlan {
            assignment_id: view.assignment_id.clone(),
            state: view.state,
            safe,
            plan_hash,
            entries,
            note: "slice 1 recycles only allocations this prototype itself created under its own scratch root, and execution rechecks this plan".into(),
        }
    }

    pub fn recycle_plan(&self, id: &AssignmentId) -> Result<RecyclePlan> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        Ok(self.plan(&loaded, &Self::view_of(&loaded, id)?))
    }

    pub fn recycle(
        &self,
        m: &Mutation,
        id: &AssignmentId,
        expected_plan_hash: Option<&str>,
    ) -> Result<RecycleReport> {
        let _lock = self.lock()?;
        let loaded = self.load_mutable()?;
        let fingerprint = fp("recycle", m, id, json!({ "plan_hash": expected_plan_hash }));
        if let Some(prior) = Self::prior(&loaded, m, &fingerprint)? {
            if let EventKind::Recycled { removed, kept } = &prior.event {
                return Ok(RecycleReport {
                    removed: removed.clone(),
                    kept: kept.clone(),
                    assignment: Self::view_of(&loaded, id)?,
                });
            }
        }
        let view = Self::view_of(&loaded, id)?;
        Self::expect_generation(&view, m)?;
        let plan = self.plan(&loaded, &view);
        if let Some(expected) = expected_plan_hash {
            if expected != plan.plan_hash {
                return Err(conflict(
                    "recycle-plan-changed",
                    format!("the plan rechecked at execution differs from {expected}, because the assignment or its allocations moved; read a fresh plan before removing anything"),
                ));
            }
        }
        let mut removed = Vec::new();
        let mut kept = Vec::new();
        for entry in &plan.entries {
            if entry.action == "remove" {
                let path = entry.path.as_ref().expect("a removable entry has a path");
                fs::remove_dir_all(path)?;
                removed.push(entry.allocation_id.clone());
            } else {
                kept.push(format!(
                    "{}: {}",
                    entry.allocation_id,
                    entry.reasons.join("; ")
                ));
            }
        }
        if removed.is_empty() {
            return Ok(RecycleReport {
                removed,
                kept,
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
            },
        )?;
        Ok(RecycleReport {
            removed,
            kept,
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
                v.state == State::Closed && v.closed_at.is_some_and(|at| at < closed_before)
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
    fn observations(&self, loaded: &Loaded, at: Timestamp) -> Vec<Conflict> {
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
        conflicts
    }

    pub fn conflicts(&self, at: Timestamp) -> Result<Vec<Conflict>> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        let mut conflicts = loaded.folded.conflicts.clone();
        conflicts.extend(self.observations(&loaded, at));
        Ok(conflicts)
    }

    pub fn doctor(&self, at: Timestamp) -> Result<DoctorReport> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        let mut conflicts = loaded.folded.conflicts.clone();
        conflicts.extend(self.observations(&loaded, at));
        let outbox = json_files(&self.root().join("outbox")).len();
        let mut notes = vec![
            "claims are final inside this partition once the atomic write lands; another machine sees them after a git push".into(),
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
        Ok(DoctorReport {
            partition: loaded.config.partition.clone(),
            assignments: loaded.folded.assignments.len(),
            events: loaded.raw_events.len(),
            outbox,
            conflicts,
            notes,
        })
    }

    /// What history can tell us, plus the counters it can't. Ready-to-claim
    /// durations come from recorded clocks, so they carry whatever skew those
    /// clocks had; the fold itself never uses them.
    pub fn counters(&self) -> Result<Counters> {
        let _lock = self.lock()?;
        let loaded = self.load()?;
        let mut states: BTreeMap<String, usize> = BTreeMap::new();
        for view in loaded.folded.assignments.values() {
            *states.entry(view.state.as_str().to_owned()).or_default() += 1;
        }
        let count = |names: &[&str]| {
            loaded
                .raw_events
                .iter()
                .filter(|e| {
                    matches!(&e.event,
                EventKind::ConflictRecorded { name, .. } if names.contains(&name.as_str()))
                })
                .count() as u64
        };
        let mut ready_to_claim = Vec::new();
        for view in loaded.folded.assignments.values() {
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
        Ok(Counters {
            partition: loaded.config.partition.clone(),
            states,
            ready_to_claim,
            partition_handoffs: 0,
            duplicate_claim_refusals: count(&["duplicate-claim"]),
            stale_claim_refusals: count(&["stale-claim"]),
            other_claim_refusals: count(&["claim-refused"]),
            finish_refusals: loaded.raw_events.iter()
                .filter(|e| matches!(&e.event, EventKind::FinishClaimed { accepted: false, .. })).count() as u64,
            offline_conflicts: count(&["offline-conflict"]),
            outbox_queued: json_files(&self.root().join("outbox")).len(),
            unavailable: vec![
                "ready-beside-idle-capacity: needs capacity observations slice 1 doesn't have".into(),
                "coordinator-attention: needs observations slice 1 doesn't have; the dogfood log records it by hand with receipts".into(),
                "partition-handoffs: one configured partition per store, so there are none to count yet".into(),
            ],
        })
    }
}
