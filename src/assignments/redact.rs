//! Redaction: the one verb that rewrites history, and only before anyone
//! has published it.
//!
//! The doors refuse an absolute local path in a typed reference now, but
//! records written before that rule still carry one machine's directory
//! layout, and a store a team commits can't take them. Hand-editing isn't
//! the way out, because the fold quarantines a broken hash, and superseding
//! evidence doesn't remove the original bytes. This verb rewrites the
//! references in events a coordinator names one by one, recomputes each
//! event's operation fingerprint and hash, and leaves its identity — event
//! id, operation id, sequence, epoch, generation, actor, clock, causal
//! predecessors, unknown fields — exactly where it was.
//!
//! "Unpublished" is a coordinator's assertion about named events, and the
//! code below is careful about why it isn't something `mb` checks for
//! itself. Shelling out to git would look like a proof and wouldn't be one:
//! a file can be tracked and committed on one machine without ever leaving
//! it, while an untracked file here can already sit in another clone, on
//! another branch, or in an archive somebody published. The index of one
//! checkout answers neither direction. This layer doesn't run git at all,
//! either — the finish door records `pushed_head` as an unverified pointer
//! held by git rather than checking a remote — and plenty of stores don't
//! live in a repository in the first place. So the dry run lists what
//! carries an absolute reference without claiming any of it is unpublished,
//! and applying needs the coordinator to name each event and assert that
//! those events haven't been published. A blanket assertion over the whole
//! store wouldn't do, because one store routinely holds both: the first
//! real case had eight untracked files beside older committed records that
//! still spelled a handoff with a tilde.

use super::fold::event_rejection;
use super::store::{
    absolute_path, action_fingerprint, backfill_decision_fingerprint, creation_fingerprint,
    lexical_path, resolved_path, write_json, Loaded,
};
use super::*;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};

/// The envelope field redaction leaves behind. An older binary captures it
/// as an unknown field and its hash covers it, which is what unknown-field
/// capture is for, while a new event kind would quarantine in every older
/// binary that met one. The entries name who redacted what kind of field
/// under which operation; they never carry a path, an old hash, or anything
/// else drawn from what was removed.
const REDACTIONS: &str = "mb_redactions";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RedactionChange {
    /// Which field changed, for example `request.validation_refs[0]` or
    /// `guards[4].detail`.
    pub field: String,
    pub from: String,
    pub to: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RedactedEvent {
    pub assignment_id: AssignmentId,
    pub event_id: EventId,
    pub op_id: OpId,
    pub sequence: Sequence,
    pub kind: String,
    pub changes: Vec<RedactionChange>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RedactReport {
    pub dry_run: bool,
    /// Whether the caller asserted that the named events are unpublished.
    /// A dry run over the whole store asserts nothing and says so here.
    pub asserted_unpublished: bool,
    pub events: Vec<RedactedEvent>,
    /// Named events that needed nothing, which is what a rerun reports.
    pub unchanged: Vec<EventId>,
    /// Candidates an inventory found but this verb wouldn't rewrite, each
    /// with its reason. A named batch refuses on the same facts instead,
    /// because there the coordinator asked for those events specifically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    pub note: String,
}

/// The local path inside one absolute token, where the token has one this
/// machine can compare against the store. A tilde, a drive letter, and a
/// network share don't: expanding `~/` would mean reading whatever home
/// the redacting process happens to have, which isn't necessarily the home
/// that wrote the record.
fn local_path(token: &str) -> Option<&str> {
    if token.starts_with('/') {
        return Some(token);
    }
    let bytes = token.as_bytes();
    if bytes.len() < 5 || !bytes[..5].eq_ignore_ascii_case(b"file:") {
        return None;
    }
    let rest = &token[5..];
    // `file:///x`, `file:/x` and `file://localhost/x` are this machine.
    // `file://server/x` is somebody else's, so it redacts like a share.
    let rest = rest.strip_prefix("//localhost").unwrap_or(rest);
    if let Some(after) = rest.strip_prefix("//") {
        return after.starts_with('/').then_some(after);
    }
    rest.starts_with('/').then_some(rest)
}

/// What one token becomes when nothing portable names where it pointed.
/// The last segment usually says what the evidence was — a handoff, a log —
/// and that part travels fine, while the directories above it are exactly
/// the part that belonged to one machine.
fn redacted(token: &str) -> String {
    let name = token
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default();
    if name.is_empty() || matches!(name, "." | ".." | "~") || name.ends_with(':') {
        "redacted-local-path".into()
    } else {
        format!("redacted-local-path/{name}")
    }
}

/// One absolute token in portable form. A path inside the store's own tree
/// becomes relative to the beads directory, and one elsewhere in the
/// directory that holds the store takes the single `..` that structure
/// really has, because a committed store sits at the top of its checkout
/// and that spelling still names the file in every copy. Anything further
/// out redacts instead, since `../../..` would only encode where one
/// machine keeps its directories — the same reasoning that makes the door
/// refuse rather than relativize. Both spellings of the store count, the
/// lexical one and the one with links resolved, because a worker can
/// honestly have named either.
fn replacement(token: &str, bases: &[PathBuf]) -> String {
    if let Some(path) = local_path(token) {
        // The reference gets both spellings too, for the same reason the
        // store does: a worker can have reached the store through a link.
        let lexical = lexical_path(Path::new(path));
        let resolved = resolved_path(&lexical);
        let spellings = if resolved == lexical {
            vec![lexical]
        } else {
            vec![lexical, resolved]
        };
        for path in &spellings {
            for base in bases {
                if *path == *base {
                    return ".".into();
                }
                if let Ok(relative) = path.strip_prefix(base) {
                    let relative = relative.to_string_lossy().into_owned();
                    if !carries_absolute_path(&relative) {
                        return relative;
                    }
                }
            }
        }
        for path in &spellings {
            for base in bases {
                let Some(parent) = base.parent() else {
                    continue;
                };
                if path.as_path() == parent {
                    return "..".into();
                }
                if let Ok(relative) = path.strip_prefix(parent) {
                    let relative = format!("../{}", relative.to_string_lossy());
                    if !carries_absolute_path(&relative) {
                        return relative;
                    }
                }
            }
        }
    }
    redacted(token)
}

/// One reference with every absolute token replaced and everything around
/// the tokens kept, so `cargo test --log=/home/x/eval.log` stays a command
/// somebody can still read.
fn rewrite(value: &str, bases: &[PathBuf]) -> String {
    let spans = absolute_path_spans(value);
    if spans.is_empty() {
        return value.to_owned();
    }
    let mut out = String::new();
    let mut at = 0;
    for (start, end) in spans {
        out.push_str(&value[at..start]);
        out.push_str(&replacement(&value[start..end], bases));
        at = end;
    }
    out.push_str(&value[at..]);
    out
}

fn fix(field: String, value: &mut String, bases: &[PathBuf], changes: &mut Vec<RedactionChange>) {
    let rewritten = rewrite(value, bases);
    if rewritten != *value {
        changes.push(RedactionChange {
            field,
            from: value.clone(),
            to: rewritten.clone(),
        });
        *value = rewritten;
    }
}

/// The fields redaction rewrites: the typed references the doors judge,
/// plus a finish's guard details and refusals, because the finish door
/// copies the validation pointers into its guards and redacting the request
/// alone would leave the same path three lines further down. Prose isn't in
/// here. A summary that mentions `/proc` isn't a reference to anything, an
/// evidence note can say where a log used to be, and a writable-set check
/// records the path it refused because that's its whole job — a repository
/// hygiene checker stays the backstop for those, and the report says so
/// rather than letting a clean redaction read as a clean store.
fn redact_kind(kind: &mut EventKind, bases: &[PathBuf]) -> Vec<RedactionChange> {
    let mut changes = Vec::new();
    match kind {
        EventKind::Created { facts, .. } => {
            // Only a backfill puts a typed reference in a creation. The
            // door refuses an absolute one today, but this verb's whole job
            // is records written before a rule, and a clean inventory
            // shouldn't quietly exclude the newest pointers.
            if let Some(backfill) = &mut facts.backfill {
                for (index, reference) in backfill.evidence_refs.iter_mut().enumerate() {
                    fix(
                        format!("facts.backfill.evidence_refs[{index}]"),
                        reference,
                        bases,
                        &mut changes,
                    );
                }
            }
        }
        EventKind::EvidenceAdded {
            evidence,
            backfill_decision,
            ..
        } => {
            fix(
                "evidence.reference".into(),
                &mut evidence.reference,
                bases,
                &mut changes,
            );
            if let Some(decision) = backfill_decision {
                for (index, reference) in decision.evidence_refs.iter_mut().enumerate() {
                    fix(
                        format!("backfill_decision.evidence_refs[{index}]"),
                        reference,
                        bases,
                        &mut changes,
                    );
                }
            }
        }
        EventKind::DeliverableAdded { deliverable, .. } => {
            for (index, head) in deliverable.heads.iter_mut().enumerate() {
                fix(
                    format!("deliverable.heads[{index}].head"),
                    &mut head.head,
                    bases,
                    &mut changes,
                );
            }
        }
        EventKind::DeliverableHeadAdded { head, .. } => {
            fix("head.head".into(), &mut head.head, bases, &mut changes);
        }
        EventKind::FinishClaimed {
            request,
            guards,
            refusals,
            ..
        } => {
            fix(
                "request.handoff_ref".into(),
                &mut request.handoff_ref,
                bases,
                &mut changes,
            );
            for (index, reference) in request.validation_refs.iter_mut().enumerate() {
                fix(
                    format!("request.validation_refs[{index}]"),
                    reference,
                    bases,
                    &mut changes,
                );
            }
            if let Some(output) = &mut request.non_code_output {
                fix(
                    "request.non_code_output".into(),
                    output,
                    bases,
                    &mut changes,
                );
            }
            for (index, guard) in guards.iter_mut().enumerate() {
                fix(
                    format!("guards[{index}].detail"),
                    &mut guard.detail,
                    bases,
                    &mut changes,
                );
            }
            for (index, refusal) in refusals.iter_mut().enumerate() {
                fix(format!("refusals[{index}]"), refusal, bases, &mut changes);
            }
        }
        EventKind::WritableSetChecked {
            violations,
            source_violations,
            build_violations,
            ..
        } => {
            // A check's job is naming what it refused, but older code put
            // the caller's absolute root in that sentence. The path itself
            // stays; the root goes.
            for (name, list) in [
                ("violations", Some(violations)),
                ("source_violations", source_violations.as_mut()),
                ("build_violations", build_violations.as_mut()),
            ] {
                if let Some(list) = list {
                    for (index, value) in list.iter_mut().enumerate() {
                        fix(format!("{name}[{index}]"), value, bases, &mut changes);
                    }
                }
            }
        }
        _ => {}
    }
    changes
}

/// The fingerprint one event was admitted under, where this verb knows it.
/// The queueable kinds all came through the shared action fingerprint whether
/// the caller used the direct door or the outbox flushed them later. A
/// backfill and its decision aren't queueable — neither belongs in an offline
/// intent — so they carry their own shared fingerprints instead.
fn admitted_fingerprint(m: &Mutation, id: &AssignmentId, kind: &EventKind) -> Option<String> {
    let action = match kind {
        EventKind::Created { facts, .. } => {
            return facts
                .backfill
                .as_ref()
                .map(|_| creation_fingerprint(m, id, facts));
        }
        EventKind::EvidenceAdded {
            backfill_decision: Some(decision),
            ..
        } => return Some(backfill_decision_fingerprint(m, id, decision)),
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
        _ => return None,
    };
    Some(action_fingerprint(m, id, &action))
}

/// The mutation an event's fingerprint was taken over, apart from the one
/// fact the event doesn't store. Redaction provenance rides in the envelope
/// but never in here, because the fingerprint identifies what the original
/// caller asked for and a later coordinator cleaning up its spelling isn't
/// part of that intent.
fn original_mutation(event: &Event, expected: Option<ClaimGeneration>) -> Mutation {
    let mut mutation = Mutation::new(event.op_id.clone(), event.actor.clone(), event.recorded_at);
    mutation.expected_claim_generation = expected;
    mutation.event_extra = event.extra.clone();
    mutation.event_extra.remove(REDACTIONS);
    mutation
}

/// The claim generation the original caller expected, recovered by
/// reproducing the fingerprint the door took rather than guessed.
///
/// The envelope records the generation the assignment stood at, which
/// isn't quite the same fact. Holder work had to name that generation and
/// coordinator work could leave it out, so those two are the candidates,
/// and only a candidate that reproduces the stored fingerprint over the
/// untouched payload earns the right to fingerprint the rewritten one.
/// That check does double duty: an event whose fingerprint nothing here
/// reproduces — a refused finish from a superseded session that expected
/// some other generation, a hand-written record, a payload shape this
/// binary doesn't spell the way the admitting one did — refuses by name
/// instead of getting a plausible new fingerprint invented for it.
fn expected_generation(event: &Event) -> Result<Option<ClaimGeneration>> {
    if matches!(event.event, EventKind::WritableSetChecked { .. }) {
        // The caller asked about paths; violations are derived text, so
        // cleaning the root from them doesn't change the intent the
        // stored fingerprint identifies.
        return Ok(Some(event.claim_generation));
    }
    if admitted_fingerprint(
        &original_mutation(event, None),
        &event.assignment_id,
        &event.event,
    )
    .is_none()
    {
        return Err(conflict(
            "redaction-unreproducible",
            format!(
                "event {} is a {} event, which carries no typed reference this verb knows how its door fingerprinted, so it won't rewrite it",
                event.event_id,
                event.event.name()
            ),
        ));
    };
    for expected in [None, Some(event.claim_generation)] {
        let mutation = original_mutation(event, expected);
        if admitted_fingerprint(&mutation, &event.assignment_id, &event.event).as_deref()
            == Some(event.op_fingerprint.as_str())
        {
            return Ok(expected);
        }
    }
    Err(conflict(
        "redaction-unreproducible",
        format!(
            "event {} ({}, operation {}) doesn't reproduce its operation fingerprint under either claim generation its door could have been given, so redaction can't tell what intent the fingerprint identifies and won't invent a replacement; a refused finish from a superseded session looks like this, and so does a record no door admitted. Nothing was written",
            event.event_id,
            event.event.name(),
            event.op_id
        ),
    ))
}

/// A view with every field redaction may touch blanked, which is what has
/// to come out identical. Counts stay, so two heads collapsing into one
/// still shows up here.
fn masked(view: &AssignmentView) -> AssignmentView {
    let mut view = view.clone();
    for evidence in &mut view.evidence {
        evidence.reference.clear();
    }
    if let Some(backfill) = &mut view.facts.backfill {
        backfill.evidence_refs.iter_mut().for_each(String::clear);
    }
    if let Some(decision) = view
        .backfill_verification
        .as_mut()
        .and_then(|v| v.person_decision.as_mut())
    {
        decision.evidence_refs.iter_mut().for_each(String::clear);
    }
    for deliverable in &mut view.deliverables {
        for head in &mut deliverable.heads {
            head.head.clear();
        }
    }
    if let Some(finish) = &mut view.finish {
        finish.request.handoff_ref.clear();
        finish
            .request
            .validation_refs
            .iter_mut()
            .for_each(String::clear);
        if let Some(output) = &mut finish.request.non_code_output {
            output.clear();
        }
        for guard in &mut finish.guards {
            guard.detail.clear();
        }
    }
    if let Some(check) = &mut view.writable_check {
        check.violations.iter_mut().for_each(String::clear);
        if let Some(v) = &mut check.source_violations {
            v.iter_mut().for_each(String::clear);
        }
        if let Some(v) = &mut check.build_violations {
            v.iter_mut().for_each(String::clear);
        }
    }
    view
}

/// Whether rewriting these events would move the fold by anything besides
/// the references themselves. It can, in principle: a redacted head can
/// land on a head the deliverable already has, and a redacted evidence
/// record can stop disagreeing with a duplicate. Both change what history
/// says happened, which isn't redaction's to decide, so the whole batch
/// refuses before a file is written. Conflict details stay out of the
/// comparison because a refusal's text is one of the things being cleaned;
/// their names, categories, and the events they sit on don't get to move.
fn expect_fold_unchanged(loaded: &Loaded, planned: &[Event]) -> Result<()> {
    let before = fold_events(loaded.raw_events.clone());
    let mut raw = loaded.raw_events.clone();
    for event in planned {
        if let Some(slot) = raw.iter_mut().find(|e| e.event_id == event.event_id) {
            *slot = event.clone();
        }
    }
    let after = fold_events(raw);
    let views = |folded: &FoldedStore| folded.assignments.values().map(masked).collect::<Vec<_>>();
    let conflicts = |folded: &FoldedStore| {
        folded
            .conflicts
            .iter()
            .map(|c| {
                (
                    c.name.clone(),
                    c.category,
                    c.assignment_id.clone(),
                    c.event_id.clone(),
                    c.op_id.clone(),
                    c.holder.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    if views(&before) == views(&after) && conflicts(&before) == conflicts(&after) {
        return Ok(());
    }
    Err(conflict(
        "redaction-would-move-the-fold",
        "redacting these events together would change the folded store by more than the references — a rewritten head or evidence record would collapse into one the record already has, or a conflict would appear or disappear — so nothing was written. Redact the events in smaller named batches to find the one that collides, and settle that record by hand",
    ))
}

impl AssignmentStore {
    /// A declared coordinator lane, without an assignment to check a
    /// generation against. Redaction spans assignments and holds no claim,
    /// so there's no fence here; the named lane and the published-or-not
    /// assertion are the authority.
    fn expect_redactor(&self, loaded: &Loaded, m: &Mutation) -> Result<()> {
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
                    "{} isn't a declared coordinator, and this store declares none yet; re-init with --coordinator-lane REGISTRY/LANE to add one, because rewriting unpublished history needs a named lane to assert that nobody has published it",
                    m.actor.label()
                )
            } else {
                format!(
                    "{} isn't a declared coordinator, and the config declares {}; a worker records its own evidence and finish, while rewriting references in events nobody has published yet stays with the coordinator who can assert that",
                    m.actor.label(),
                    declared.join(", ")
                )
            },
        ))
    }

    /// Rewrite absolute local references in named, unpublished events.
    ///
    /// Naming no events is the inventory: the dry run lists every admitted
    /// event whose typed references carry an absolute path, without
    /// claiming any of them is unpublished, which is exactly the list a
    /// coordinator needs before choosing. Applying is narrower on purpose,
    /// and it takes both the event ids and the assertion. Every event in
    /// one call gets planned and checked before the first file lands — its
    /// hash has to hold, its fingerprint has to reproduce, it has to be the
    /// only copy and sit where its identity says, and the batch has to fold
    /// the way it folded before — so a refusal writes nothing at all. The
    /// writes themselves are atomic one file at a time rather than atomic
    /// as a batch, and a crash or a full disk partway through leaves some
    /// events redacted; running the same command again finishes the rest,
    /// because a redacted event needs nothing and says so.
    pub fn redact(
        &self,
        m: &Mutation,
        named: &[EventId],
        apply: bool,
        assert_unpublished: bool,
    ) -> Result<RedactReport> {
        if m.expected_claim_generation.is_some() {
            return Err(invalid(
                "redaction holds no claim and spans assignments, so --claim-generation has nothing to fence; drop it and let the coordinator lane carry the authority",
            ));
        }
        // The provenance this verb writes is drawn from the operation and
        // the actor, so neither gets to smuggle a path back into the
        // journal it just cleaned.
        check_portable_ref("operation id", m.op_id.as_str())?;
        check_portable_ref(
            "generation digest",
            m.actor.agent_generation_digest.as_str(),
        )?;
        if apply && named.is_empty() {
            return Err(invalid(
                "applying a redaction needs the events named with --event, one by one, because a store routinely holds published records beside unpublished ones and a blanket rewrite would take both; run it without --apply first to see every event that carries an absolute reference",
            ));
        }
        if apply && !assert_unpublished {
            return Err(invalid(
                "redaction rewrites history, so it needs --assert-unpublished: the coordinator asserting that the named events haven't left this machine in a push, a copy, or an archive. mb doesn't check that itself, because a tracked file can still be unpublished and an untracked one can already be out there, so no local index answers it honestly",
            ));
        }
        let _lock = self.lock()?;
        let loaded = self.load()?;
        Self::expect_readable_journal(&loaded)?;
        self.expect_redactor(&loaded, m)?;
        if loaded.raw_events.iter().any(|e| e.op_id == m.op_id)
            || loaded.observations.iter().any(|r| r.op_id == m.op_id)
            || self.outbox_path(&m.op_id).exists()
        {
            return Err(AssignmentError::SpentOp {
                op_id: m.op_id.clone(),
            });
        }
        let bases = {
            let mut bases = vec![absolute_path(self.beads_dir())];
            let resolved = resolved_path(self.beads_dir());
            if !bases.contains(&resolved) {
                bases.push(resolved);
            }
            bases
        };
        let Plan {
            planned,
            events,
            unchanged,
            problems,
        } = self.plan_redaction(&loaded, m, named, &bases)?;
        // An inventory isn't a proposed batch, so a collision between two
        // candidates nobody named together doesn't get to hide the list.
        if !named.is_empty() && !planned.is_empty() {
            expect_fold_unchanged(&loaded, &planned)?;
        }
        if apply {
            for event in &planned {
                write_json(
                    &self.event_path(&event.assignment_id, &event.event_id),
                    event,
                )?;
            }
        }
        Ok(RedactReport {
            dry_run: !apply,
            asserted_unpublished: assert_unpublished,
            events,
            unchanged,
            problems,
            note: "typed references and the finish guards that copy them are what changed here; prose, writable-set checks, the scratch root in config, observations, and queued outbox intents aren't events with typed references, so a repository hygiene checker is still the backstop for anything those carry".into(),
        })
    }
}

/// What redaction leaves in the envelope. The fields are the whole record:
/// who did it, when, under which operation, and which kinds of field
/// changed. An old path or an old hash would keep a trace of exactly what
/// the rewrite exists to remove.
fn add_provenance(event: &mut Event, m: &Mutation, changes: &[RedactionChange]) -> Result<()> {
    let entry = json!({
        "op_id": m.op_id.as_str(),
        "registry": m.actor.registry.as_str(),
        "lane": m.actor.lane.as_str(),
        "agent_generation_digest": m.actor.agent_generation_digest.as_str(),
        "at": m.at.to_string(),
        "unpublished": "asserted-by-coordinator",
        "fields": changes.iter().map(|c| c.field.as_str()).collect::<Vec<_>>(),
    });
    match event.extra.get_mut(REDACTIONS) {
        None => {
            event.extra.insert(REDACTIONS.into(), json!([entry]));
            Ok(())
        }
        Some(Value::Array(entries)) => {
            entries.push(entry);
            Ok(())
        }
        Some(_) => Err(conflict(
            "redaction-provenance-unreadable",
            format!(
                "event {} already carries a {REDACTIONS} field that isn't a list of redactions, so this verb won't overwrite provenance it can't read; nothing was written",
                event.event_id
            ),
        )),
    }
}

/// One call's worth of checked planning, none of it written yet.
struct Plan {
    planned: Vec<Event>,
    events: Vec<RedactedEvent>,
    unchanged: Vec<EventId>,
    problems: Vec<String>,
}

impl AssignmentStore {
    /// Every event one call would rewrite, fully checked, beside the report
    /// rows and the named events that needed nothing. Nothing here writes.
    fn plan_redaction(
        &self,
        loaded: &Loaded,
        m: &Mutation,
        named: &[EventId],
        bases: &[PathBuf],
    ) -> Result<Plan> {
        let mut selected: Vec<Event> = Vec::new();
        if named.is_empty() {
            // Admitted events only, in sequence order. A quarantined or
            // altered file isn't offered, because resealing one would
            // launder whatever made it unreadable.
            selected = loaded.folded.events.clone();
        } else {
            let mut seen: Vec<&EventId> = Vec::new();
            for id in named {
                if seen.contains(&id) {
                    continue;
                }
                seen.push(id);
                let Some(event) = loaded.raw_events.iter().find(|e| &e.event_id == id) else {
                    return Err(invalid(format!(
                        "no event {id} in this store; run `mb assignment redact` without --event to list the events whose typed references carry an absolute path"
                    )));
                };
                if let Some(rejection) = event_rejection(event) {
                    return Err(conflict(
                        &rejection.name,
                        format!(
                            "{}; redaction won't reseal an event the fold already refuses, because that would launder the alteration instead of cleaning a reference, so nothing was written",
                            rejection.detail
                        ),
                    ));
                }
                selected.push(event.clone());
            }
            selected.sort_by(|a, b| {
                a.sequence
                    .cmp(&b.sequence)
                    .then(a.event_id.cmp(&b.event_id))
            });
        }
        let mut planned = Vec::new();
        let mut rows = Vec::new();
        let mut unchanged = Vec::new();
        let mut problems = Vec::new();
        for event in selected {
            let mut kind = event.event.clone();
            let changes = redact_kind(&mut kind, bases);
            if changes.is_empty() {
                if !named.is_empty() {
                    unchanged.push(event.event_id.clone());
                }
                continue;
            }
            let attempt = (|| -> Result<(Event, RedactedEvent)> {
                let copies = loaded
                    .raw_events
                    .iter()
                    .filter(|e| e.event_id == event.event_id)
                    .count();
                if copies > 1 {
                    return Err(conflict(
                        "duplicate-event",
                        format!(
                            "event {} sits in this store {copies} times, so redaction can't tell which copy a reader would meet and won't rewrite one of them; settle the duplicate first, because nothing was written",
                            event.event_id
                        ),
                    ));
                }
                // The loader reads every record directory, so a misplaced file
                // folds under the assignment its envelope names. Writing the
                // canonical path beside it would leave the absolute bytes
                // exactly where they were, with a clean copy next door.
                let path = self.event_path(&event.assignment_id, &event.event_id);
                let stored = fs::read_to_string(&path)
                    .ok()
                    .and_then(|text| serde_json::from_str::<Event>(&text).ok());
                if stored.as_ref() != Some(&event) {
                    return Err(conflict(
                        "redaction-event-misplaced",
                        format!(
                            "event {} doesn't sit at {} holding the record the journal folded, so rewriting that path would leave the original bytes where they are; put the file where its identity says it belongs first. Nothing was written",
                            event.event_id,
                            path.strip_prefix(self.root())
                                .map(|p| format!("assignments/{}", p.display()))
                                .unwrap_or_else(|_| "its canonical path".into())
                        ),
                    ));
                }
                let expected = expected_generation(&event)?;
                let mut rewritten = event.clone();
                rewritten.event = kind;
                rewritten.event.check_refs()?;
                let mutation = original_mutation(&event, expected);
                if let Some(fingerprint) =
                    admitted_fingerprint(&mutation, &event.assignment_id, &rewritten.event)
                {
                    rewritten.op_fingerprint = fingerprint;
                }
                add_provenance(&mut rewritten, m, &changes)?;
                rewritten.seal()?;
                let row = RedactedEvent {
                    assignment_id: event.assignment_id.clone(),
                    event_id: event.event_id.clone(),
                    op_id: event.op_id.clone(),
                    sequence: event.sequence.expect("an admitted event has a sequence"),
                    kind: event.event.name().into(),
                    changes,
                };
                Ok((rewritten, row))
            })();
            match attempt {
                Ok((rewritten, row)) => {
                    planned.push(rewritten);
                    rows.push(row);
                }
                // One candidate this verb can't trust shouldn't hide every
                // other one from the inventory a coordinator is choosing
                // from. It stays named, with its reason.
                Err(error) if named.is_empty() => problems.push(error.to_string()),
                Err(error) => return Err(error),
            }
        }
        Ok(Plan {
            planned,
            events: rows,
            unchanged,
            problems,
        })
    }
}
