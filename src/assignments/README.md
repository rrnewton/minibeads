# Typed assignments

This subsystem tracks operational dispatches — who claimed what, what blocks
it, and what came back — beside the human issue tracker rather than inside
it. Nothing here exists until somebody runs `mb assignment init`, and
ordinary `mb` commands don't create, read, or mention assignment state.
Deleting `assignments/` rolls the prototype back for us; that isn't a
supported downgrade path, and no code here promises one.

The layers are a contract. Core minibeads doesn't name assignments anywhere,
an assignment may point at a human issue through `task_ref` and never the
reverse, and disk declarations ride along as optional per-assignment facts.
That ordering matters for adoption: init works on a store that already has
human issues, and a team adds assignments on one dispatch and a writable set
on a later one, without rebuilding its store or migrating anything. Running
`mb assignment init` again is part of that path, because a store that opted
in without a scratch root has to be able to gain one before its allocations
become recyclable. A re-init merges the config the store lacks and names what
it added, refuses config that contradicts what's stored, and writes nothing
when it repeats what's already there.

## Where the code lives

- `mod.rs` holds the strong types, the states, the transition table as data,
  the dispatch facts, and the event envelope. The door and the fold consult
  the same table, and events record its hash.
- `fold.rs` replays admitted events into views. It orders by sequence and
  nothing else, so shuffled arrival, duplicated delivery, and skewed clocks
  fold identically. Anything it can't apply becomes a named conflict while
  the last legal state stays readable; timestamps never settle a conflict.
- `build.rs` walks declared build trees in allocated bytes and holds the
  marker that says this store prepared one, which is what separates a tree
  recycling may remove from a shared cache it only bounds.
- `store.rs` is the door. Claims, dependency edges, sequence assignment, and
  outbox admission all run under the store's existing coarse `Lock`, which is
  what makes them safe within one partition on one machine.
- `redact.rs` is the one verb that rewrites history, and only events a
  coordinator names and asserts haven't been published yet.
- `outputs.rs` is the exported-output channel: declared outputs, quotas,
  the cold-store interface, read-back, citations, and the expiry prune.
- `observations.rs` holds the sampled evidence the journal can't derive —
  capacity samples, coordinator attention, partition handoffs, and coverage
  attestations — plus the D50 counters that compare it against the plan's
  thresholds.
- `tests.rs` covers the thirteen laws plus the guards, with injected clocks
  throughout. No test has a wall-clock budget.

## Claims, finishing, and disk

A claim is final inside the partition the moment its atomic write lands.
Another machine sees it only after a git push, and another coordinator acts
on it only after a pull and a fold, so this is a single-partition serializer
rather than a distributed one. Expiry makes a claim contestable through
takeover at an expected generation; it never frees the assignment on its
own. Offline claims are refused outright, while other offline intents queue
in the outbox and revalidate on reconnect.

Finishing goes through a typed door, `mb assignment report --kind finished`.
Prose like `DONE:` verifies nothing, so the command generates that line from
the typed record instead. A refused claim stays in history with the missing
fact named and exits 75, and guards the prototype can't check honestly are
recorded as unverified pointers with holders.

Writable sets are enforced by checking paths and refusing the finish door,
not by sandboxing processes. Declared build trees are measured by walking
them in that same check, so the bound covers the bytes that matter rather
than only the listed files. Recycling removes only allocations this
prototype created under its own scratch root and build directories it
prepared and marked, after rechecking the plan, and unknown, shared, or
pinned data is kept and reported.

Storage lives under `.minibeads/assignments/`: `config.json`, append-only
events in `records/<id>/events/`, the mutable claim in `claims/`, and queued
intent in `outbox/`. Human issue files are never written by this code, and a
test proves they stay byte-identical across a full lifecycle.

A scratch root may be relative, and for a store a team commits it should be.
`--scratch-root assignments/scratch` stays exactly that way in the config and
resolves against the beads directory whenever an allocation is prepared,
planned, or recycled, so it names `.minibeads/assignments/scratch` from every
working directory and in every checkout rather than baking in one machine's
home directory. An absolute root still means itself, and re-init treats both
spellings the same way: a root the store lacks merges in, the same directory
named absolutely, relatively, or through a link writes nothing, and a
different one refuses as `scratch-root-conflict` with the config untouched.
Nothing migrates the stored spelling itself, so moving a config from an
absolute home path to the portable spelling still takes a hand edit.

The root may not name anything the store itself owns, in either direction and
however it's spelled. A relative root makes the dangerous names short —
`assignments/records` put an allocation beside the journal, and recycling it
deleted the record whole — so init, allocation preparation, and the recycle
plan all resolve links and refuse overlap with the records, claims, outbox,
config, human issues, comments, and the checkout's `.git`, whether the stored
root arrived through the door or through a hand-edited config. Markers and plan digests
only ever see the resolved path, so recycling is no weaker under a relative
root. Allocating under the beads directory does put local work inside a
checkout, though, so a repository store wants a `.gitignore` entry for the
scratch directory itself while the journal around it stays tracked.

## Who may take which door

Actors are self-asserted environment variables, so this is protocol rather
than security. The protocol still checks somebody, though, because a door
that checks nobody lets a stray lane delete working scratch.

Holder work — evidence about your own progress, deliverables, checks,
reports, intermediate states, renewals — needs the active holder and the
claim generation the claim handed out. Omitting `--claim-generation` refuses
by name instead of stamping the current generation for the caller, since the
same session can lose a claim and win a later one and only the generation
tells its old intent apart. On `claim` itself the flag is optional and names
the generation the claim is about to hand out, the number every later verb
carries, so a lane that was told it will hold generation 1 can pass that 1
to its first claim. It refuses as stale only when a claim now would hand out
some other generation, which means the assignment moved since the caller read
it. Dependency edits, closing, reopening, abandoning,
releasing work outright, amending a writable set, and recycling belong to a
lane the config declares with `--coordinator-lane`; standing isn't
coordinating, and creating an assignment doesn't make its creator the
coordinator. Growing records take
either side, because a coordinator legitimately links a brief before a claim
and records a landed head after the finish. A parent edge needs the
coordinator or the parent's holder, and a terminal parent accepts no new
children.

Two consequences are worth knowing before they surprise anyone. A store that
declares no coordinator can't close anything until a re-init adds one, and
the refusal says so. And an assignment dispatched with an invalid writable
prefix before prefixes were validated can't pass a new check until a
coordinator takes that prefix out by name (the next section); the rest of the
dispatch facts still have no editing verb, and abandoning and redispatching
is the route for those.

Recycling needs an accepted finish that collected the declared outputs.
Evidence whose kind says "harvest" is a note about collection rather than the
fact of it. The plan digest covers the directory, its store-bound marker, and
its contents, execution rechecks each directory just before removing it, and
markers written before they named their store are honored only for allocations
the journal already records — create won't adopt one. Reading contents happens
under the store lock, so the plan's work is bounded on purpose: the walk never
follows a link, classifies every entry before it reads any of them, hashes a
file's allocated extents rather than its apparent size, and keeps an allocation
by name once the entry or content budget runs out. A real allocation taught us
that one, when a 1 TiB sparse file among honest work made a plan read zeros for
over six minutes before it reached the FIFO that would have kept the tree
anyway.

That budget belongs to the section, not to a tree. One recycle spends a single
budget of a million entries and 2 GiB of hashed content across every allocation
and build tree its assignment declares (`walk.rs`), in declared order, and an
assignment can't declare its way to any hold time it likes, because what the
section spends never passes those limits. A build tree is listed twice, to
catch growth during its own measurement, and spends twice its size. Four
sections run under that budget, each with a fresh one: the recycle plan, the
recheck inside executing a recycle (which reads only what the plan chose to
remove, so it can't run out on a tree the plan covered), and the declared build
trees' measurement at each of two doors, check-writable and the finish door,
which share one measuring function and each cost less than a recycle's two
walks. Removal has no budget of its own because only a tree a walk covered
within its budget is ever removed. The budget is a bound on the hold, not a
promise that every tree recycles.

What it charges is work done, so a tree that is turned away mustn't cost the
trees behind it their turn, except for the work it really did:

- A refused request takes nothing and doesn't stick. A tree the section can't
  take is kept by name and the section carries on, so a small tree after a big
  one is still covered.
- A tree's content is charged once, before any of it is read, after every entry
  is classified and every file's allocated extents are named. A tree whose
  contents don't fit, however they are spread across its files, is refused
  having read nothing and charged no content. Its entries were listed first,
  though, so they were charged: a content refusal costs the section what
  listing the tree cost, and the trees after it share what is left. This is
  what the cold delta review staged: one 2,100 MiB file in a first allocation
  and a line of text in a second used to keep both, recycle after recycle,
  though the refusal had read nothing. Now the second recycles, and the first
  stays, named as bigger than the whole content budget (so no recycle will
  cover it) or, when earlier trees spent the room, as one that fits a section
  of its own and is covered once the trees before it that were read have gone.
  Naming a tree's extents stops once the running total passes the whole
  content limit, since the tree is refused whatever the rest holds: at the
  first extent that passes it, inside a file as well as between files. The
  naming is still work the budget doesn't charge (a syscall or two an extent),
  so it is bounded for one tree (within a file every extent but the last is
  whole filesystem blocks, and the entry budget bounds how many files a tree
  has) and not for a section of many fragmented trees.
- A tree the plan keeps whatever its contents say (the assignment isn't
  finished, it's pinned, its marker is missing or isn't its own, another
  dispatch still holds it) isn't walked, allocation or build tree alike,
  because the walk can't change the answer and would spend the neighbours'
  section on it; the plan's measurement of such a tree says "not measured",
  and so does the measurement of a tree whose listing the budget turned away,
  since the zero in either is no measurement. A build tree kept at the
  coordinator's request (`--keep-build-output`) is still walked, when the
  assignment is finished and its outputs were collected, because recording
  its cost is what keeping it is for; on an unfinished one nothing is
  recorded, so nothing is walked.

One starvation stays, on purpose: a tree that stays and has many entries.
Listing a tree is work done by the time it is refused, so it is charged
whichever way it is refused. An entry-heavy tree uses the section's entries up.
A content-oversized tree is refused for its bytes, which are never charged, but
its listing finished first and spent entries from the section, every plan, for
as long as it stays. Either keeps the trees behind it that need a walk and
don't fit what it left, recycle after recycle, until a person clears it. A cap
on what a tree may spend while others wait would stop that, and was tried on
paper and refused: two build trees that each fit alone but are each over half
the section would never recycle, where today they recycle one per recycle. So
a tree behind one of them that needs more than it left doesn't progress however
many times a recycle runs, small ones included, while it stays: the staging is
a content-oversized allocation that lists 50 entries of a 60-entry section,
which keeps a 21-entry neighbour that recycles alone. What content alone never
does is starve a neighbour's content: a refused tree's bytes are never charged,
so repeated recycles progress on content until only trees no section can cover
are left. Whether a person should clear a tree that stays before its neighbours
can go is for the exit review to weigh, and a test pins each side.

What the refusal says about such a tree is only what the section learned, in
four states, and it never claims more:

- **Oversized**: the tree began with the whole section and ran it out, or a
  build tree's first listing showed that its two listings need more than a
  whole section. No recycle will cover it.
- **Fits**: a build tree's first listing finished, so its size is known and a
  section of its own holds both listings; the trees before it spent the room.
  A recycle covers it once they have gone or shrunk. A recycle's words give no
  count here, because a plan's reasons are hashed and a count would move the
  hash whenever a tree that is kept anyway gained a file, refusing a recycle
  over a neighbour that was never going to be removed; a tree that stays
  refused can grow without moving the plan hash, until it changes state.
- **Changed**: a build tree's first listing finished with room left for a
  second of the same size, and the second ran out anyway, so the tree grew
  while it was being listed. The trees before it spent nothing it needed, and
  the words say so, and that it isn't covered while it keeps changing. Once
  it holds still a later plan decides it on its settled size, which can be
  bigger than a section holds twice, and then it stays kept like any
  oversized tree.
- **Unknown**: the tree began after earlier trees had spent part of the section
  and the walk stopped before learning its size. The plan says the budget ran
  out there, that it can't tell whether the tree fits alone, and that it isn't
  covered while the trees before it keep spending the section. Listing on to
  find out would spend what the budget exists to refuse. An earlier tree that
  stays for good (an oversized one, a FIFO, an unreadable file) means the
  unknown never resolves; and a small tree can sit behind one for as long as
  that tree is there.

The check-writable and finish doors measure declared build trees under the
same budget, and their refusals use their own words: an unmeasured tree fails
the door until it shrinks or the dispatch stops declaring it, and any
declared tree after it that needs a walk wasn't measured either. The tree the
door refused is recorded as "not measured", not as zero bytes. No recycle
comes into it.

Assignment commands never run core transaction recovery. A pending core
journal refuses reads and mutations alike by name, which is what keeps
`--readonly` honest and human issues untouched; a core command recovers it.
Flush, recycle, and doctor exit 3 when live trouble needs a person, while
historical refused claims stay in doctor's list without failing it.

Two words in that output are easy to misread. Doctor's last count is the
outbox, the offline intents waiting for `outbox flush`; "queued" is an
assignment state, and `counters` has those. And in `conflicts`, `holder` is
the lane to ask. For a refused claim, takeover, or replayed offline intent it
is the claim's real holder as the fold has it, and absent for unheld work.
The lane that made the refused attempt is `attempted_by`, because a stale
claim's caller isn't the holder and used to be printed as one. The fold works
the holder out itself rather than trusting the event's own `holder` field, so
refusals recorded before the fix read correctly too.

## Amending a writable set

A lane whose version bump had to update `Cargo.lock` found it outside its set,
and nothing could say so: the set lives in the `created` event, no later event
changed it, and the only route was abandoning work that was live.
`mb assignment amend ID --op OP --reason TEXT` with `--add-prefix` and
`--remove-prefix` (each repeatable) is that route. It is a coordinator verb,
because a lane that could widen its own bound would have none, and the reason is
required because two people read it: the holder, in the finish refusal that
tells it to check again, and whoever later asks why the bound moved.

It widens and it narrows. A widen-only verb is a one-way ratchet: a mistaken
widening (a prefix typed one directory too high) could then be undone only by
abandoning a lane that has live work. Narrowing strands nothing the lane has
recorded. It changes what the finish door will accept, which is what the
coordinator means by it, and the check it retires has to be run again. Only the
source prefixes move. The byte bound, the build trees, and the allocations are
other bounds with other consequences (a bound below the bytes already spent, a
tree that was prepared and marked), and none of them blocked anybody. It works
on live work only, because an accepted finish or a close isn't re-judged by a
later amendment and reopening is how work comes back under a bound, and on a
set that exists, because bounding a lane that has worked without one changes
what its finish needs in mid-flight, which is a redispatch and not an amendment.

What goes in has to be a plain relative path, and the result needs at least one
prefix and can't put a prefix inside a declared build tree, all of which the
door checks on the set the amendment would produce. What comes out is matched
against the set as it stands, ignoring one trailing slash, and a prefix the set
doesn't hold refuses by name. The likely cause is a typo, and a silent no-op
would leave the coordinator believing a path was shut. When a broader prefix
still covers the path, the refusal says so, since narrowing `ext/minibeads` to
`ext/minibeads/src` means removing the first and adding the second. Matching
only the stored spelling is also what lets a prefix recorded before prefixes
were validated come out. Adding a prefix the set already holds is already true
and writes nothing, and the event records what changed, not what was asked.

A check doesn't carry over an amendment, in either direction. Every
`check-writable` verdict records a digest of the set it judged (`judged_set`,
independent of prefix order and trailing slashes), and the finish door counts a
verdict as current only when that digest is the set now in force. Widening
therefore can't be answered by a check that refused the new path, and narrowing
can't be waved through by one that passed it. The refusal names the amendment
and its reason instead of saying no check was recorded, since the holder did
check and watched the set move. One check covers both disk guards, so a lane
with build trees measures them once more. The retired verdict stays in the
view, because counters and doctor read the build bytes it recorded. A verdict
that names no set predates amendments and stays current until one lands, then
can't be proven and retires with the rest. Deciding by digest rather than by
journal order is what keeps the rule true across a merge: a check written on a
machine that hadn't seen the amendment can sequence after it and still names
the set it judged.

The claim isn't touched. The holder keeps its generation and its lease, because
the bound moved and the lane didn't, and a generation bump would have broken
every holder verb in flight for a scope change.

The event is a delta, `writable-set-amended` with `added`, `removed`, and the
reason, and the view carries `facts.writable_set` as amended beside a
`writable_amendments` list for provenance (skipped while empty, so an assignment
nobody amended keeps its exact shape; the human line shows
`writable-set-amended=N`). Deltas are why two machines amending from one base
don't contradict each other. Each door refuses to remove a prefix its own view
lacks, so the two can't disagree about one spelling, and what they add and
remove composes whichever way the merge arrives: the tests merge both
directions and compare. Two machines making the same change are one amendment in
the view, with both events kept in the journal. An amendment written under a
claim that lost a merge is a coordinator verb from a lineage that didn't stand,
so it is quarantined like the others and a coordinator who still means it issues
it again over the settled history. The fold refuses what the door would
refuse (ended work, no set, a set that wouldn't stand, a blank reason) with a
named conflict and leaves the set as it was. One merge outcome isn't composable
and is deterministic instead: two machines each removing a different prefix from
a two-prefix set would together leave it empty, so the later in the fold's order
(sequence, then event id) is named `amendment-invalid` and the set keeps what
the first left. As with merge
resolutions, the fold can't check that the actor is a declared coordinator,
because it doesn't see the config; the door does, and actors are self-asserted.

It is a kind of its own on purpose, where build output nested its facts in
records that already existed. A nested field would let an older binary preserve
the amendment without enforcing it, and for an event that moves authority that is
the wrong gap: it would go on refusing the path a widening freed, so the lane the
coordinator just unblocked stays blocked, and it would accept the path a
narrowing shut. An older binary reads the kind as unreadable instead, and an
event it can't read fences every mutation by name (see the unknown-fields
section), while reads, doctor, and recycle plans stay available. The floor for a
store holding an amendment is a binary that knows the kind. There is no
downgrade path, and `a_binary_that_cant_read_the_amendment_fences_instead_of_judging_by_the_old_set`
pins the fence.

Limits worth stating plainly. The verb isn't queueable offline, since what it
means depends on the set it lands on, and `outbox queue` refuses it as not a
queueable intent. Sets aren't compared across assignments, at amendment as at
dispatch, so two live lanes can be amended into overlapping prefixes. A finish
one machine accepted before another machine's amendment folds stays accepted:
the fold rechecks the request facts it can see and not the guards. What the
amendment then does depends on event-id order, and both outcomes are
deterministic across merge direction. When it folds after the finish, it lands
as `amendment-not-live` and doctor stays at exit 3, since no verb clears a
journal-derived conflict. When it folds first, it applies silently to the
finished lane with doctor quiet, so the set in force isn't the set the accepted
check judged, and a coordinator who narrowed the bound isn't told that a finish
landed over it. Making both outcomes report themselves is open work. And no drill covers
it yet; the merge cases above are unit tests over copied stores, not the
recovery drills.

## Redacting references nobody has published yet

The doors refuse an absolute local path in a typed reference, but records
written before that rule still carry one machine's directory layout, in
evidence, deliverable heads, finish pointers, and the finish guards that
copied those pointers three lines further down. A store a team commits can't
take them, hand-editing quarantines a broken hash, and superseding evidence
doesn't remove the original bytes. `mb assignment redact` is the route out,
and it's narrow on purpose, because rewriting history is exactly the thing
the rest of this subsystem won't do.

Nothing about it is blanket. Naming no events gives a dry-run inventory of
every admitted event whose typed references carry an absolute path, and that
list says nothing about which of them are unpublished, since one store
routinely holds committed records beside untracked ones. Applying needs a
declared coordinator lane, each event named with `--event`, and
`--assert-unpublished`. The assertion is the proof, and that's a decision
rather than a gap: `mb` doesn't run git in this layer — the finish door
records `pushed_head` as an unverified pointer held by git — and a local
index couldn't answer the question anyway. A tracked, committed file can
still be unpublished, while an untracked one can already sit in another
clone or an archive, so a tracked check would be wrong in both directions
while looking like a proof.

A path inside the store's own tree becomes relative to the beads directory,
and one elsewhere in the directory holding the store takes the single `..`
that structure really has. Anything further out becomes
`redacted-local-path/<name>`, because `../../..` would only encode where one
machine keeps its directories, while the last segment still says whether the
evidence was a handoff or a log. Commands keep everything around the token.
Prose doesn't change at all, and neither do writable-set checks, the scratch
root in config, observations, or queued outbox intents, so a repository
hygiene checker remains the backstop for what those carry.

Identity doesn't move. Event ids come from operation ids, so both stay, along
with the sequence, epoch, generation, actor, clock, causal predecessors, and
unknown fields at every depth. The fingerprint and the hash are recomputed.
Recovering the fingerprint takes some care, because the envelope records the
generation the assignment stood at rather than the one the caller expected,
so the verb reproduces the stored fingerprint over the untouched payload
before it'll fingerprint a rewritten one. An event it can't reproduce — a
refused finish from a superseded session, say — refuses by name instead of
getting an intent invented for it. Provenance rides in the envelope as
`mb_redactions`, naming who changed which kinds of field under which
operation and never a path, so an older binary captures it as an unknown
field with its hash covering it rather than quarantining a kind it doesn't
know.

Every event in one call gets planned before the first file lands. Its hash
has to hold, it has to be the only copy and sit where its identity says, and
the batch has to fold the way it folded before apart from the references,
which is what catches a redacted head collapsing into a head the deliverable
already has. A refusal therefore writes nothing. The writes themselves are
atomic one file at a time rather than atomic as a batch, so an interrupted
run leaves some events cleaned, and running the same command again finishes
the rest.

## Build output inside the bound

A writable set that lists plain files doesn't bound the bytes that matter.
This worktree's debug build tree runs to about two gigabytes while every
declared source output together is a rounding error beside it, and listing
the tree wasn't an option, because a directory in the path list fails by
name. So a dispatch can now declare build-output directories as typed facts
of their own, distinct from source prefixes: `--build-dir` names one tree,
relative to the worktree root, and `--build-byte-bound` bounds them
together. The declaration is optional per assignment, and an assignment
without it is complete.

The bound is shared across the declared trees rather than split per
directory, because the host cares about the sum. A lane that needs a bigger
debug tree by shrinking its release tree hasn't cost the disk anything, and
the check still measures every directory separately, so the tree that
ballooned gets named in the refusal. Declaring trees requires the bound,
since naming a build tree without bounding it would record the bytes that
matter and then let them grow without limit.

The worktree root is the beads directory's parent. A repository store sits
at the top of its checkout, so this needs no configuration and travels with
the checkout, where an absolute root in the config wouldn't. The price is
plain: a store that doesn't live in its worktree bounds trees under its own
parent and no further, and a check whose `--root` names somewhere else
records the mismatch instead of judging source in one tree and build bytes
in another.

### What gets measured

`check-writable` walks every declared tree itself, in the same check that
judges the listed source outputs, and there's still no flag for handing it a
number. The bound judges allocated bytes — `st_blocks * 512` over the
directory and everything in it — because that's what the disk spent. The
apparent size of regular files rides beside it in the record, so a sparse
file claiming eight megabytes over a handful of blocks is visible rather
than quietly cheap. Hardlinks deduplicate by device and inode across every
declared directory, in declared order, since cargo link-copies its final
binaries out of `deps/` and charging those blocks twice would punish an
ordinary build.

Symlinks aren't followed, and they can't become the escape hatch. A link
that resolves inside its own tree counts as the link itself, because its
target already counts at its real name, and a broken link hides nothing. A
link resolving outside the declared directory fails the check by name,
for a file and for a whole parked tree alike, because bytes stored
elsewhere shouldn't pass a bound by pointing at them. A declared tree
that's itself a link, or sits behind one, refuses at dispatch, since the
coordinator can declare the real place instead, and the walk rejudges exact
containment if a link appears later.

A missing tree counts zero allocated bytes with a note that says the
absence was recorded. It isn't a silent pass: the note rides in the journal,
in the human check output, and in the finish guard's detail, so a finish
over a deleted target says so. The walk runs twice and the passes must agree,
because one pass lists every directory before it stats anything, and a file
added mid-walk or grown after its stat passed a bound it had already broken.
Two passes aren't an atomic snapshot: a tree that changes after the second
one, or swaps a file for one with the same size, blocks, and timestamp, still
reads as settled, and nothing here freezes a tree nobody locked. A directory
the walk can't list fails the check rather than recording a partial number,
and over the bound the refusal is `build-output-over-bound` with the measured
total, each directory's bytes, and the bound, at exit 65.

Allocated bytes alone leave holes worth naming. A sparse file passes at the
blocks it spent, with its apparent claim beside them; a deleted file another
process still holds open measures as nothing; and one inode declared by two
assignments charges both in full, since hardlinks deduplicate inside one
check rather than across assignments.

The finish door requires a current-generation disk check whenever build
trees are declared, and the `build_output` guard exists only then, so an
older assignment finishes with exactly the guard list it always had. The
door rejudges the recorded measurement against the dispatch and then walks
the trees again, because a bound a lane can satisfy by checking before it
builds isn't a bound. The recorded check proves the holder checked; the
fresh walk proves the trees the finish leaves behind are still inside the
bound, and its numbers are the ones the guard quotes. Violations ride as
typed source and build lists rather than one list split by spelling, since a
writable prefix called `build-output/` once hid its own failures from both
guards. Walking under the store lock is still why the walk reads metadata
only, so even a large target costs listings rather than its contents.

### Recycling, keeping, and the tree the store never owned

Dispatch prepares a missing or empty build directory, marks it with this
store's binding, and records the preparation in the `created` event.
Recycling wants the record and the marker together, because the marker's
binding hashes values that sit in the committed config, and a marker planted
into a shared cache after dispatch was enough to make it deletable while the
decision lived nowhere. Trees prepared before the journal recorded the
decision are kept for the same reason, and reopening records what it prepared
afresh without laundering a planted marker. A tree that already holds bytes when the dispatch names it —
the two-gigabyte target that motivated this — is bound and nothing more.
Planting a marker in it would fabricate an ownership the store never had,
and a shared cache mustn't become deletable because a dispatch mentioned
it. That distinction is the safety bar, and it means the prototype doesn't
delete a real cargo target it didn't prepare; it plans that tree as a keep,
with the reason named, and a coordinator who wants it gone removes it as a
person.

Removal clears the same bar an allocation does: finished or closed with an
accepted finish that collected the outputs, ephemeral, this store's own
marker, exactly its own place under the worktree root, and a plan digest
that execution rechecks just before removing anything. Two dispatches can
declare one target, though, so there's one more bar allocations never
needed: nobody else may still hold a claim on the tree, whether they're
live, pinned, unharvested, or keeping it on purpose. The digest covers
every entry's identity, size, blocks, and timestamp, plus the marker's own
bytes. It deliberately doesn't hash contents the way an allocation's does,
because build output is regenerable and reading two gigabytes twice under
the store lock would hold every claim on the store for the duration. A
same-size swap that also restores the timestamp stays inside the same-user
caveat the rest of recycling already carries, and a FIFO or anything else a
plan can't cover keeps the tree.

A coordinator can also keep build output on purpose with
`recycle --keep-build-output`, which records the measured cost in the
journal. Keeping clears a lower bar than deleting, since recording what a
pre-existing shared tree costs is the whole point of keeping it, but the
work still has to be finished and harvested and the measurement still has
to be honest. Kept bytes stay in counters and doctor until a later recycle
evicts them, and they aren't offered to another assignment, because there's
no warm pool here. The plan hash covers the intention too, so a plan read
for keeping a tree can't authorize deleting it. An absent tree, owned or
not, evicts as accounting at zero bytes, and a directory that reappears
where a recycled one stood is new data the assignment doesn't own.
Reopening re-prepares a missing or empty tree, so the new epoch doesn't
inherit last epoch's eviction or kept cost.

Counters and doctor show recorded build bytes per assignment, from the
journal alone. Rescanning would be fresher and worse, because both run
under the store lock and neither should hold every claim while it lists
somebody's target. So a tree nobody has measured shows `unmeasured` rather
than zero, a kept tree keeps charging its recorded cost, and an evicted one
stops.

### What an older binary does with a new record

Build output adds no event kind and no schema version, because a new kind
would make an older binary quarantine the event as unreadable. Instead the
new fields nest inside records that already existed: `build_output` in the
dispatch facts, in the `writable-set-checked` payload, and the removed and
kept lists in the `recycled` payload. An older binary captures all of them
as unknown nested fields, its hash covers them, and its journal keeps them
byte for byte. Old records fold unchanged in the other direction too, since
every new field defaults and skips while empty — an old assignment's facts,
view, plan, counters, and finish guards keep their exact shape, and a plan
hash read before build output existed still matches.

Preservation isn't enforcement, though, and the gap is worth stating exactly.
An older binary doesn't know what the fields mean, so its `check-writable`
measures source only and can record a passing check over a target that has
since ballooned; this binary's finish door refuses that check, because it
carries no build-output measurement. A build-only assignment is worse:
the older binary sees no writable set at all, marks the disk guard
not-applicable, and can finish it over any number of bytes. Its recycle
removes allocations and leaves every build tree standing. One case does
stay shut on its own — a new over-bound check records `passed: false` with
the violation named, so an older finish door that sees a writable set
refuses it — but that's luck, not a downgrade path. Don't run an older
binary against a store whose assignments declare build output.

## Unknown fields and the hash

An unknown field from a known schema version survives wherever it sits, and
an event's hash covers it. Every stored struct and every event or outbox
payload captures the fields this binary doesn't know — dispatch facts, the
writable set inside them, actors, claims, evidence, deliverables and their
heads, finish requests and guards, config retention and lanes — because
capturing only the envelope left the hash running after the drop, which meant
a tampered nested field still verified. Editing one now quarantines the event
as `altered-event-hash`. A config rewrite and an outbox flush carry them too,
so they don't vanish with the intent file, and forbidden reuse keys don't
become legal by sitting deeper.

One level can't carry them, and it says so. Serde's `kind`/`payload` wrapper
has nowhere to put a field beside those two keys, so the readers refuse one
there by name — `unknown-field`, with the field named — rather than applying a
record and pretending they kept everything. Canonical hashing sorts object
keys itself at every depth for a related reason: Cargo can't pin serde_json's
preserve_order feature off, since unification would let a future dependency
enable it, and the sorted bytes are the ones that were already hashed, so no
existing hash moved. String enums like a state name still refuse an unknown
variant as an unreadable event, and an allocation marker with an extra field
reads as somebody else's marker, which recycling keeps. Long decimals needed
serde_json's `float_roundtrip`, which `Cargo.toml` now pins on: without it
`123456789.123456789` in an unknown field sealed, wrote, and then failed its
own hash on the next read. Integers past u64 still land in f64, so 2^64 and
2^64+1 remain one number to this format.

An event this binary can't read at all fences every mutation, whatever level
the unknown thing sits at. A newer binary's kind, state, retention, or
wrapper field may be carrying a claim or a resolution, and git conflict
markers certainly may be, so mutations refuse by name while reads, doctor,
and recycle plans stay available and queued intent keeps its payload. That's
also what keeps the sequence the unreadable event spent from being reused.
An altered hash is different — this mb can read and quarantine that event by
name — and it doesn't wedge honest work.

## The store lock, and what it can't tell

One coarse lock, `minibeads.lock`, serializes every command on a store, reads
included, and the human tracker takes the same lock. Its file is the bare
process-ID line the first versions of `mb` wrote, so an older binary still
reads a newer one's lock: it sees a live holder as live and reclaims a dead
holder's lock, where any extra text in the file would read as invalid to it
and wedge the store for good after a crash. The holder's identity — process
start time, boot, and PID namespace — rides in the name of a second hard link
to the lock's inode (`.mb-write-lock-holder-...`, already hidden by the
store's `.gitignore`), so it can't go stale and there is no window between the
lock appearing and its identity being written.

Liveness is judged with that identity. A PID handed to an unrelated process
after the holder died, a zombie, a lock from before a reboot, and a leftover
lock naming the examining process's own PID (a crashed run whose number the
next run was given) all read as stale and are reclaimed at once. Files an
older `mb` wrote have no identity and are judged by PID alone, which is the old
behavior. Empty, non-UTF-8, and garbage lock files get a 30 second grace for an
older binary that creates the file and writes its PID a moment later, and are
reclaimed after it, including one dated in the future by a stepped clock.

The wait is measured in elapsed time, including the time its own attempts
take, and the default is two minutes. It is sized from the walk budget above:
a recycle makes two budgeted walks and then removes only what they covered, so
at the bound it holds the lock for about

- 2 walks and a removal, at most 3 million entry operations at about 20
  microseconds each: 60 seconds, and
- 2 walks of up to 2 GiB of hashed content at 100 MiB/s, a cold disk: 41 seconds,

which is about 100 seconds, and 120 is that with a margin. Those rates are
rounded up from a measurement (2026-12-23_#255(b2bd698), debug build, load 37 of
316 threads): an allocation of 30,000 entries plus a build tree of 30,000
entries took 0.84 seconds to plan read-only and 2.81 seconds to recycle, about
9 microseconds an entry visit and 18 an entry removed. The test
`assignment_sections_fit_inside_the_lock_wait` holds the arithmetic to the
constants, so raising a budget without raising the wait fails it.

A timeout is therefore not proof of a hung holder. A recycle at the bound on a
disk slower than those rates can outlast the wait while doing exactly what it
should, and a person reading exit 69 should look at who holds the lock before
removing it (the error names the holder). What the budget buys is that the
answer doesn't depend on how many trees the work declared;
exit 69 is the expected answer to a read that arrives behind a large recycle,
and it is safe to retry. `MB_LOCK_WAIT_MS` replaces the default for one process.
The read-only recycle plan takes only its snapshot under the lock and walks
outside it. A wait that elapses exits 69, a status of its own, because nothing
was written and the same operation id is safe to retry; every other failure
keeps exit 1. A hard error, such as a permission problem, reports at once
instead of waiting out the budget.

Limits, stated plainly:

- **PID namespaces.** A PID means something only in the namespace that issued
  it. A lock written by a build with identity records its namespace, and a
  contender in a different one judges that holder as held rather than guessing
  from a number that may name nothing there, so the cold reviewer's reproduction
  (a contender under `unshare -p` taking a live holder's lock) now exits 69. A
  contender that can't read its own namespace at all (a sandbox that masks
  `/proc`) can't tell whether the number means anything where it stands, so it
  judges a holder whose lock recorded a namespace as held too: unknown fails
  closed. The price is that a holder that crashes in another namespace, or one
  that an examiner can't place, keeps the lock until a person removes the file.
  Identity protects a lock only from contenders new enough to read it: an older
  `mb` in another namespace takes the bare PID line it was written to parse,
  `kill`s that number where it stands, and can reclaim a live new holder's lock,
  and no lock format can teach it otherwise. A lock without identity, from an
  older `mb`, can likewise be misjudged by a contender in a different
  namespace. Nothing here claims more than that.
- **The lock covers one filesystem view.** It needs hard links and `flock`; a
  filesystem without them is outside what was tested. Git operations during a
  mutation aren't excluded by it.
- **Drop** checks the lock's content and inode and then removes by path, so a
  replacement between the check and the removal still loses its lock.
- **A lock timeout can mean honest long work.** The walks that hold the lock
  longest are budgeted, so what they spend is bounded, but the bound is priced
  at stated rates and a slower disk can exceed it. Fixed costs sit outside any
  budget and the pricing doesn't include them: probing a tree that is absent
  (2,000 absent allocations recycled in 0.07 seconds in the cold review's
  measurement), the writable paths a caller lists, and loading the journal. Exit
  69 says the store was busy and nothing was written, not that the holder is
  hung. Nothing removes a live holder's lock, on purpose.
- **A recycle killed inside its removal can leave an allocation only a person
  can clear.** If the deletion takes the marker before the kill lands, the retry
  finds a tree it can't prove it owns and keeps it by name, exiting 3 with
  nothing recorded; a partial delete that keeps the marker recycles cleanly. It
  is safe (unsure data is kept and named). The drill stages the crash after the
  directory is gone, not the one inside `remove_dir_all`.

Refused claims are journaled, but a lane refused for the same reason by the
same claim is one fact however often it asks, so a retry loop waiting out
someone's lease no longer grows the journal and the lock hold time with it. A
renewal extends and never shortens a lease: a heartbeat asking for less than
the lease already running returns the claim as it stands and writes nothing,
and giving a lease up early is `release`. Zero-second leases are refused.
Every verb that writes a caller's `--at` down holds it within five minutes of
the machine clock, and refuses with `at-outside-clock-bound` before it touches
the store, so the operation id isn't spent. For `claim`, `renew`, and `takeover`
that's because lease expiry is judged against it and one stray date used to take
a live lease or hand out a born-expired one. For the rest (release, report,
close, dependencies, deliverables, evidence, create, backfill, redact, init, and
the observation verbs) it's because the journal records it as when the thing
happened and the counters bucket by it, so one stray date moved a record into
the wrong window. The check is one function with the clock passed in
(`bounded_at` in `main.rs`), tested against a fixed instant. Time modelled on
purpose (fixtures, drills, replays) sets `MB_ASSIGNMENT_INJECTED_CLOCK=1`, which
lifts it everywhere at once. Readers (`counters`, `doctor`, `conflicts`) record
nothing, so their `--at` is unbounded ("as of last Tuesday" is a fair question),
and `observe --occurred-at` is still how an earlier moment is recorded. A queued
intent keeps the `--at` it was queued with; the bound is checked when it's
queued, not when it's flushed. Operation ids are one
namespace across the journal, the observations, and the outbox: queueing under
an id the journal spent is refused, and a direct mutation under an id the outbox
holds is refused.

## When two machines wrote from one base

The store lock serializes one machine. It can't serialize a git merge, and two
machines that both wrote from one base arrive with duplicate sequences in
their journal. Event files don't always merge cleanly, because op ids are
human-chosen: two machines both using `op-claim-a` write one filename with
different contents, and git leaves conflict markers in it. The fence above is
the answer — mutations refuse until a person resolves the file, since claiming
beside the markers would print "final" over a claim nobody here has seen. The
config is the other file two machines plausibly both edit, and markers there
name the route out instead of surfacing as a bare serde error. A claim file
both machines wrote is easier, because the journal is the authority and the
next mutation rebuilds or removes the projection either way.

Sequence can't say what contends with what, because sequence is store-global.
One unrelated dispatch offsets every later sequence on that machine, so the
first version of this fold, which grouped competing claims by sequence, only
froze the narrow case its tests constructed and handed authority to whichever
machine had done less other work in the common one. Contention is a causal
fact instead, and the journal records it at two levels. Claim generation names
the group: a claim always takes the generation after the one its writer saw,
so two different agents holding generation N both wrote from a state at N-1
that neither had seen the other move, whenever their claims were sequenced.
Each event's `causal_predecessors` name the heads of its assignment's journal
when the serializer admitted it, which is what the writer had actually seen
and therefore which lineage the event rides. An older binary captures that
field as an unknown envelope field, and its hash covers it.

Competing claims are the case a person has to settle, and the fold won't pick
a winner by event id, sequence, or clock. The assignment stays at its
pre-merge state with a `merge-claim-conflict` naming the contenders and their
operations, and every event from the competing claims onward stays quarantined
in the journal rather than half-applied. No holder or coordinator mutation
moves that assignment while the conflict stands, no edge or child attaches
over the quarantined history from the other direction either, queued intent
stays queued, and independent work and new dispatch keep going.

A coordinator then runs `mb assignment resolve-merge ID --winner-op OP --op
OP`, which records the choice as an ordinary journal event naming the winner
and losers by event id. The fold replays one lineage: the winner's ancestors,
the work written under the winner, and the standing resolution with everything
written after seeing it. The loser's coordinator verbs, dependency edits,
writable check, and recycle stay in the journal as `merge-quarantined-event`
rather than crossing into the winner's view, so an assignment the winner
already finished stays finished even when the other machine abandoned it.
Growing records are the exception, because evidence isn't authority and
deleting work a lane actually did wouldn't make the record truer. They replay
after the settled history, which gives the winner priority under a shared id
and keeps a superseded generation from making honest evidence stale. The
resolution fences every token from before the merge at a fresh generation, and
later groups only contend over what survived an earlier resolution, since the
loser's takeover doesn't compete with the winner's.

Resolutions can compete too, and they get the same answer one level up. Among
the valid resolutions nobody later saw, agreement on one winner settles the
group at the highest fence any of them handed out. Disagreement keeps the
assignment frozen as `competing-merge-resolutions`, because picking between
coordinators by op hash, or by who did less unrelated work first, is the coin
flip the freeze exists to remove. Running `resolve-merge` again over the
merged store ends it, since that resolution saw them both, and work written
under either contested resolution stays quarantined beside the loser's while
every side's evidence stays evidence. Invalid resolutions are named even
while the freeze stands, because a coordinator whose resolution didn't count
needs to know why.

Disjoint assignments aren't independent in every way that matters. One lane
claiming `a` here and `b` there folds cleanly per assignment, so doctor looks
across views and names `lane-double-occupancy` and
`claimed-with-unclosed-dependency` as live trouble where a healthy store was
the worst part of the old behavior. A contender for a frozen assignment can't
claim other work in the meantime either, since the resolution may hand it the
frozen one. Concurrent dependency edges that close a cycle hold every member
of it as `cyclic-dependency` (below), while duplicate sequences, quarantined
merge events, and duplicate resolutions are history in doctor's list rather
than live trouble forever.

### Cycles hold readiness; they don't freeze assignments

Two machines can each admit one edge of a cycle, because the door checks for
a cycle under a lock that can't see the other machine's edge. The old fold
kept whichever edge sorted first by event id and quarantined the other, so
event-id order decided which coordinator's intent won, and the assignment
behind the quarantined edge was claimable with half the cycle's meaning
missing. Now both edges stand. Every member of a cycle waits on another open
member, so none is ready and the claim door refuses each by naming the cycle,
the edges, and who wrote each one. Doctor reports one `cyclic-dependency` per
cycle as live trouble, with the writers as its holders, and the conflict is
read from the final dependency sets, so it ends by itself when no cycle
remains. A cycle with a closed member isn't one: a closed blocker holds
nothing back.

A coordinator ends it with the ordinary `mb assignment dep remove ID BLOCKER
--op OP`. Doctor reports one conflict per strongly connected group rather than
per cycle, so a removal ends the cycle that edge sits on, and a group holding
two cycles stays conflicted until no cycle remains. There's no separate
verb because the verb that already existed does the whole job, and because a
new event kind would fence every older `mb` on a shared store.

This is deliberately not the claim freeze. A claim group is one assignment's
lineage, resolved by one winner on that assignment, validated by that
assignment's causal chain, and it fences a claim generation and quarantines
the assignment's later events. A cycle spans assignments, and nothing records
what one writer saw of another assignment, so the fold can't tell which edges
were concurrent or prove a resolution saw them all. Quarantining the later
events would also hide work a lane did that never touched the edge, and
fencing a generation would stale a holder's token over an edge it didn't
write. What the two share is the part that matters: no winner by sort order,
a named conflict, nothing moving on half the intent, and a coordinator's
typed decision to proceed.

Three limits are worth stating plainly:

- **Two coordinators who each break the same cycle from the same merged
  store can remove different edges and leave none.** Nothing in a dependency
  event says which cycle it meant to settle, so the fold can't call the
  second removal a competing one the way it does for competing claim
  resolutions. The hold fails open there: both assignments become ready and
  doctor says nothing. Settle a cycle on one machine and merge before
  another coordinator looks. A test pins this so a later change that closes
  it has to say so.
- **A hand-written cycle now holds two assignments instead of unblocking
  one.** A cycle in the journal that no merge explains can't be told from one
  that a merge brought, so it's treated the same way: fail closed, loudly,
  with a door that ends it. An assignment waiting on itself can come from
  neither, so that edge is still quarantined as a bad write.
- **A mixed fleet disagrees until it's rebuilt.** An `mb` from before this
  change folds the same events but keeps one edge of a cycle, so it reads the
  quarantined side as ready and will claim it. The hold adds no event kind, so
  no older binary is fenced, unlike the amend verb: the hold is a property of
  the binaries that write the store, not of the store itself. Rebuild every
  lane before relying on it.

A journal written before predecessors existed still freezes by generation.
What it can't do is attribute every event to a lineage, so the fold uses what
the old format can prove — work sequenced before every contender predates the
divergence, and a holder verb carries its holder, because the other machine's
door wouldn't have admitted the winner's verbs under the loser's claim — and
quarantines the rest by name for a coordinator to reissue instead of guessing.
The first new event over an old journal lists its old events as heads once,
which is a one-time cost per assignment.

Two limits are worth stating plainly. The fold can't check that a resolution's
actor is a declared coordinator, because the fold doesn't see the config; the
door checks the lane, as it does for the other coordinator verbs, but actors
are self-asserted and re-init checks nobody, so this is protocol rather than a
boundary. A hand-written resolution still has to name a real group, pick a
contender, list exactly the losers, fence past the contested generation, and
have seen every contender when its predecessors are recorded. And concurrent
transitions that don't establish a claim — one machine abandoning work another
machine progressed under a claim both had seen, say — fold in deterministic
sequence, epoch, generation, and event-id order with whatever can't apply
named as a conflict for a coordinator to read, rather than freezing the
assignment. Claims are the authority question, so claims are what freeze, and so is
creation: two creations of one assignment that disagree on any dispatch fact
(the writable set, the allocations, the dependencies, the build trees it
prepared) freeze it as `merge-creation-conflict`, because a claim acts under
the creation's facts and whichever creation sorted first used to supply them to
a holder who had never seen them. The coordinator resolves it with the same
`resolve-merge --winner-op`, naming the creation; the losing creation stays in
the journal unapplied, the winner's lineage replays, and every earlier token is
fenced. The view shows the first creation's facts while the freeze stands
because something has to be shown, and nothing is ready or mutable until a
coordinator picks. Two creations that agree on every fact stay a harmless
`duplicate-created`.

Don't run an older binary against a merged store. It captures the causal
field, the prepared-directory record, and the typed violation halves as
unknown fields, but it enforces none of them, and a binary from before
`merge-conflict-resolved` existed reads a resolution as unreadable without
the fence this one applies. There's no supported downgrade path here; the
floor is a binary that knows all three.

## Observations and the D50 counters

The journal can't say whether ready work sat beside idle workers elsewhere,
or what coordinating a partition cost a person. Those are sampled facts about
a team, so `mb assignment observe` appends them to their own collection under
`assignments/observations/`, one sealed record per operation, rather than
pretending they're events that move an assignment. Operation ids are one
namespace across the journal, the outbox, and this collection: a retry gets
the original record back, and a different payload under a spent id refuses. Corrections supersede by pointer, the way evidence does: the mistake stays readable in the log and counters read the correction, which the first dogfood earned within minutes when a sample was taken from a list that had already gone stale.

A capacity sample is the one kind the store helps write, and the split is the
point. Under the store lock it snapshots this partition's ready work itself —
when each one became ready, from the events that made it so — while the
caller supplies only the idle side, which may name another partition as
observed and never as owned. The sample instant is the recording clock — one
caller-supplied clock on the record, with no second field claiming a
different instant — and human holds are
facts of the sample, checked against the ready work it found. Attention
interventions carry whole minutes and a required reason, handoffs carry what
the crossing cost, and everything carries a source, because sampled evidence
without provenance can't be weighed. Entries aren't gated the way claim
doors are, since an observation moves no work, so each record carries what
the config declares the observer's lane to be and readers weigh the
provenance. Coverage is the exception: it asks readers to trust an absence,
so it needs a declared coordinator or standing lane, and a reconciler gets
declared rather than taken at its own word.

Coverage is what keeps the counters honest. An intervention log with no
entries doesn't prove nobody intervened, so a coordinator or reconciler
records the period its entries cover, and `mb assignment counters --at ...`
reads each of the plan's five D50 thresholds as crossed, not crossed, or
insufficient data, with the window and denominator in the counter itself.
There's no healthy zero: uncrossed always needs evidence spanning the
window — coverage for attention and handoffs, an elsewhere sample on every
one of the fourteen days for capacity, the journal itself for claim
refusals. Sparse evidence can still prove some crossings, since recorded
minutes only grow and a qualifying sample happened, while a median crossing,
a percentile, and a percentage wait for the completeness their denominator
claims. Two thresholds name evidence this prototype doesn't have. A ready-to-
claim p90 over an hour stays insufficient data until something records
whether the partition explains it, and duplicate active execution isn't
observable in a journal of claims, so the counter says so instead of
reporting a reassuring zero. A torn, altered, or newer observation file
doesn't wedge claims — evidence carries no authority over work — but doctor
names it and no observation-based threshold reads as uncrossed while it
stands.

## Exported outputs

Everything in a slot should die with the slot, except declared outputs that
leave through this channel first. A dispatch declares them with
`--output NAME=KIND:PATH`, and `mb assignment export` collects only those
from the slot root it's handed. Coordination text (handoffs, briefs, packets)
goes to the project harness's output tree, which the config has to place in a
subdirectory of `ignored/experiments/`, under `<assignment>/<output>/<hash>`,
so a coordinator finds the current packet by asking the record and a newer
version doesn't overwrite the one a review cited. Small tracked text isn't a
kind the channel accepts any more: it belongs in `ai_docs` committed where a
reader looks for it, and both the dispatch and the export door refuse
`small-text` by name so the tree doesn't quietly become its home.

Cold storage is Manifold, and the store names exactly one home for it. A
Manifold config needs the project bucket and a prefix under it, with no
default for either, and objects land under their hash beneath the prefix.
Without a bucket, large evidence and rescue bundles stay in a configured
local cold root under `ignored/experiments/`, under the same quotas, and
every receipt says local only and that nothing was uploaded. This slice ships
the Manifold client interface and a fake behind it in tests, but no real
client and no credentials, so a configured bucket refuses its cold objects as
`manifold-client-unavailable` while coordination still lands. That's better
than landing bytes locally under a Manifold name, and status and prune use
the same name when they can't ask the bucket anything. Each exported object
carries its assignment, hash, size, destination, commit, and expiry in the
receipt and the journal alike.

The store has to have said what its lane, aggregate, and salvage quotas are,
because those numbers belong to the coordinators, and a re-init can add the
config to a store that lacks it without moving anything later. Only a
declared coordinator raises a lane's bound, with
`mb assignment raise-outputs-lane-bound` and a reason. The raise lands in an
assignment's history as `output-lane-bound-raised`, the bound follows the
owner record across assignments, and it doesn't move the aggregate, so a lane
with more room can still meet the harness's own ceiling. There's no lowering
verb: a bound that could shrink under exported bytes needs its own decision.

The receipt is the hook a teardown or remote adapter reads, and it has three
shapes. Exported is the only one that allows deleting the slot, while refused
and partial keep it, and this fresh receipt is the only answer that carries
`teardown_allowed` at all, because only that call read the slot as it stands.
Lost isn't a fourth shape, because a synchronous call on
a vanished node returns nothing at all; a slot root that isn't there refuses
by name as `slot-root-missing` on the live call, and that refusal says nothing
about the node. A root the channel can't even look at is
`slot-root-unreadable` instead, since permissions on a parent directory can
hide a bundle that's standing inside, and no clean proof settles that.
Quotas are judged over the whole export before a byte moves,
expired bytes included, while upload failures are the partial case, with each
item that reads back recorded before the next starts.

An export id covers one attempt, and then it's spent. That's a deliberate break
from the retry rule the rest of the store follows, because the filesystem can
change under an export in ways a claim can't: a refusal keeps the slot so the
lane can run on and produce a bundle or rewrite its handoff, a destination can
vanish, and a proof ages. Answering a second call from the first call's journal
printed `exported` in exactly those cases. A reused id therefore refuses as
`export-operation-spent` and collects nothing, whatever the first attempt
answered and even if it never returned, since no outcome event lets the channel
tell a crash from a partial. The adapter gives the next attempt a fresh id,
which re-reads every source and every destination it might deduplicate and
needs its own bundle or proof. Content addressing keeps that from landing the
same bytes twice, and it's also what makes the simpler rule cheap.

`mb assignment export-status --op OP` is the reconciliation a coordinator
asks for once the platform reports a reservation gone. The channel frames
each operation in the journal before it collects a byte, refused attempts
included, so the reading can name the assignment beside all of what it holds,
some of it, or nothing. An object counts as held only while the journal still
carries it, its destination still produces the recorded hash, and the record
grants the expiry that attempt asked for. A framed attempt also reports when
the channel recorded its frame and when it asked to keep its bytes until, both
taken from that frame, since the reading itself takes no clock. An operation
the channel never saw reads as refused with nothing held rather than as an
error, and it has no dates to report. Recording the
result belongs to the coordinator, since its row isn't this store's to write.

A coordinator that doesn't already know every id asks
`mb assignment export-operations ID [--op-prefix PREFIX]` instead of probing
`export-status` forward, because probing that stops after a few empty ids can
only ever report a floor. The listing is the exact set of operations the
channel framed for that assignment, from one locked journal snapshot and in
journal order rather than in id or clock order, and each entry is that
operation's status reading whole. Refused and partial attempts stand there
beside exported ones. A spent id appears once, with what its one attempt
holds, since reusing it framed nothing new; a call that never arrived isn't
invented, and landed objects from before the channel framed operations
aren't turned into frames either, although a status reading of a known id
can still answer for them. The prefix matches literally, so ids spelled
`export:<incarnation>:<n>` take `export:<incarnation>:` with its last
separator, and a longer incarnation starting with the same text stays out.
Work that exists and framed nothing lists empty, while an assignment the
store doesn't hold is an error, and an unreadable journal refuses the whole
listing rather than shortening it. A listing that ran exits 0 whatever the
attempts did, since an old refusal shouldn't make every later query fail;
`export-status` keeps exiting 3 for one partial or refused operation, where
the status is the answer. Both readings run under `--readonly`, and neither
records anything.

Only a fresh export receipt authorizes teardown. A reading carries no
`teardown_allowed`, in JSON or in text, and the field is absent rather than
false, since a false on an attempt whose bytes all landed would invite a
coordinator to reconcile it as a loss. What a reading says is what the channel
holds for that attempt, and it can see neither the slot nor the clock. Attempts
can therefore disagree: a lane that runs on can rewrite its handoff and delete
its evidence while the earlier attempt's destinations still hash correctly, so
an exported entry can stand beside a later partial one. Expired bytes nobody
has pruned still read as held until a prune proves them gone, which the
frame's expiry lets a caller see. The latest attempt doesn't automatically
govern either, because the journal can't say whether the slot changed again
after it, and an exit code that reports what's held isn't permission to delete
anything. A coordinator that wants to tear a slot down has to run a fresh
export under a fresh operation and read that receipt.

With `--rescue-required`, which teardown always passes, the rescue has to be
present or proven empty. The reaper makes a present bundle on its own side,
after quiesce, with `git bundle` and `git stash create`, and it runs
`git bundle verify` before the export call. This channel doesn't run git, so it
can't prove a bundle isn't truncated after a valid header; what it does judge is
the header itself, refusing any file that isn't a v2 or v3 git bundle as
`rescue-bundle-malformed`, because the empty file a failed create leaves behind
mustn't count as a present rescue. The read-back verifies the bytes by hash,
and the salvage quota charges them rather than the evidence bounds.

A clean lane has no bundle to make, so the reaper sends an empty rescue instead.
That record names HEAD, a `<remote>/<branch>` upstream the lane isn't ahead of,
a clean porcelain status captured after quiesce, and typed `unpushed_refs` and
`stash_entries` counts, both of which have to be zero. A clean HEAD alone was
never enough, since `HEAD` as its own upstream compares the branch with itself
and another branch's commits or a stash die with the slot just as quietly. The
attempt also has to carry its deadline as T0 plus the quiesce and export
budgets, with the quiesce inside that teardown and the export itself inside the
window. Without a timeline there's no freshness bound at all, and the door
won't let a reading from three days ago settle today's export. The adapter still
owns the timer during a copy, since the door reads no clock of its own. A bundle
that actually arrives wins over the record. The proof fills an absence and
nothing else, so anything uncollectable standing where the bundle was declared
blocks it and refuses the export whole under its own name, whether that's a
malformed file, a symlink, a directory, a bundle nobody can read, or a path
the channel can't even look at, because a standing bundle beside a clean proof
is two readings that contradict each other. The collector itself says which of
its problems is a plain absence, so that judgement doesn't rest on a refusal's
spelling. `rescue-missing` is left for the case it names, a bundle that simply
isn't there and no proof that proves the checkout empty.

Provenance rides in the journal as one `output-exported` event per object,
naming the assignment, commit, hash, destination, expiry, and the owner
record the lane's quota rides on, beside an `output-export-started` frame
per operation and an `output-export-rescue-proven-empty` record when a clean
lane settles its rescue that way. The same bytes a later attempt re-exports get
an event of their own while they're still present, although the fold keeps one
provenance record, because a status reading has to know which operation holds
the object. It won't answer under an expiry nobody granted, though: a record
that expires before the request asks to keep the bytes refuses as
`output-expiry-shorter-than-requested` and keeps the slot, even when the
destination has vanished, since landing the bytes again would leave the receipt
naming a date the fold never kept. Keeping the slot until a prune proves the
expired bytes gone is how a longer window becomes reachable, and the fresh
attempt after it lands the slot's copy under its own date. That owner stays an opaque name until the
admission ledger agrees its shape, and this code doesn't invent the ledger:
it counts quotas from the journal and carries the reference. New event kinds
rather than nested fields are deliberate, for the amendment's reason, since an
older binary that merely preserved an export would count no quota and honor no
citation. `cite-output` points a live record at an item it read, and
`prune-outputs` deletes only expired bytes that no live record cites and that
the delete leaves provably absent. Expiry alone frees nothing, a cold object
two lanes share stays whole while any record for it stands, and slot sources
are never touched.

Limits worth stating plainly. No teardown calls this yet, and the receipt
names undeclared bytes as staying behind without inventorying them with sizes,
since walking a slot under the store lock needs the walk budget recycling has.
Outputs are declared at dispatch only, so evidence nobody foresaw needs a
redispatch until there's an amendment verb for declarations. One expiry covers
one export, and there's no verb that extends one in place; the channel refuses
the shorter record by name instead of pretending otherwise. The fold also can't
repeat the proof's freshness check, because an attempt's deadline never reaches
the journal, although it does repeat every fact the record itself carries, so a
proof written before the unpushed-ref and stash counts existed settles nothing
now. Truncation after a valid bundle header stays the reaper's `git bundle
verify` to catch. Files are read into memory whole, a status reading
re-reads what it calls held the same way and a listing does that once per
operation under one lock, and the store lock covers the copies,
which the real Manifold client should replace with a reservation
phase when somebody lands it with its credentials. Until then a configured
bucket can't export, verify, or prune a cold object at all, and it says so.
The local cold root won't overwrite a corrupt object, so a read-back keeps
failing by name until a person clears it. Minibeads also can't prove the
harness a coordinator named is this project's, since it doesn't know where a
harness ends; the config is the coordinators' statement and the check holds
its shape. The fold can't check a raise's actor against the config either,
which is the limit amendments already carry, although it does refuse a
raise that goes backwards or gives no reason. Doctor and the counters don't
read exports yet, and nothing here has run against a real slot, a real
store, or a network.
