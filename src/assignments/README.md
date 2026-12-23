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
spellings the same way: a root the store lacks merges in, the same root
spelled another way writes nothing, and a different one refuses as
`scratch-root-conflict` with the config untouched. Markers and plan digests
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
tells its old intent apart. Dependency edits, closing, reopening, abandoning,
releasing work outright, and recycling belong to a lane the config declares
with `--coordinator-lane`; standing isn't coordinating, and creating an
assignment doesn't make its creator the coordinator. Growing records take
either side, because a coordinator legitimately links a brief before a claim
and records a landed head after the finish. A parent edge needs the
coordinator or the parent's holder, and a terminal parent accepts no new
children.

Two consequences are worth knowing before they surprise anyone. A store that
declares no coordinator can't close anything until a re-init adds one, and
the refusal says so. And an assignment dispatched with an invalid writable
prefix before prefixes were validated can't pass a new check, because there's
no verb to edit dispatch facts; abandoning and redispatching is the route.

Recycling needs an accepted finish that collected the declared outputs.
Evidence whose kind says "harvest" is a note about collection rather than the
fact of it. The plan digest covers the directory, its store-bound marker, and
its contents, execution rechecks each directory just before removing it, and
markers written before they named their store are honored only for allocations
the journal already records — create won't adopt one. Reading contents happens
under the store lock, so a very large scratch tree will hold claims up while
it's hashed.

Assignment commands never run core transaction recovery. A pending core
journal refuses reads and mutations alike by name, which is what keeps
`--readonly` honest and human issues untouched; a core command recovers it.
Flush, recycle, and doctor exit 3 when live trouble needs a person, while
historical refused claims stay in doctor's list without failing it.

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
over a deleted target says so. A tree that changes while it's being walked,
or a directory the walk can't list, fails the check rather than recording a
partial number. Over the bound, the refusal is `build-output-over-bound`
with the measured total, each directory's bytes, and the bound, and the
check exits 65 like any other refusal.

The finish door requires a current-generation disk check whenever build
trees are declared, and the `build_output` guard exists only then, so an
older assignment finishes with exactly the guard list it always had. The
door doesn't rewalk the tree. It rejudges the recorded measurement against
the dispatch — same directories, same bound, a total that's the sum of its
parts, inside the bound — the same way it reruns the lexical half of the
source check. That makes the check a snapshot the current holder recorded,
with the same honest limit source files already had: a tree that grows after
the check isn't seen until somebody checks again. Walking under the store
lock is also why the walk reads metadata only, so even a large target costs
a listing rather than a read of its contents.

### Recycling, keeping, and the tree the store never owned

Dispatch prepares a missing or empty build directory and marks it with this
store's binding, and that marker is the only thing that makes a tree
recyclable. A tree that already holds bytes when the dispatch names it —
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
reads as somebody else's marker, which recycling keeps.

## When two machines wrote from one base

The store lock serializes one machine. It can't serialize a git merge, and two
machines that both wrote from one base arrive with duplicate sequences in
their journal. Event files merge cleanly because each operation names its own
file, while a claim file both machines wrote conflicts in git; keeping either
side of that file is safe, because the journal is the authority and the next
mutation rebuilds the projection.

The fold treats concurrent events by what they actually contend over.
Independent assignments touch disjoint views, and growing records only add by
id, so those fold without a person in epoch, claim-generation, and event-id
order — work written under an earlier generation wasn't predicated on a claim
it never saw, and it shouldn't go stale for sharing a sequence with one. What
doesn't fold cleanly still isn't silent: concurrent dependency edges that
close a cycle quarantine one edge as `cyclic-dependency`, divergent evidence
under one id names `duplicate-evidence`, and an event that can't apply names
its stale or illegal conflict. A `duplicate-sequence` line on its own is
history rather than live trouble, so doctor doesn't fail a store forever for
having merged.

Competing claims are the case a person has to settle, and the fold won't pick
a winner by event id. Two different agents claiming or taking over one
assignment at one sequence leave it at its pre-merge state with a
`merge-claim-conflict` naming the contenders and their operations, and every
event from the competing claims onward stays quarantined in the journal rather
than half-applied. No holder or coordinator mutation moves that assignment
while the conflict stands, queued intent stays queued, and independent work
and new dispatch keep going. A coordinator then runs `mb assignment
resolve-merge ID --winner-op OP --op OP`, which records the choice as an
ordinary journal event. The fold replays the chosen claim and the work that
followed it, keeps growing records from either side because evidence isn't
authority, and fences every token from before the merge at a fresh generation,
so the loser's generation is stale and the winner learns the new one from the
claim. An assignment the winner already finished or released stays that way,
since choosing a lineage isn't resurrecting a claim. A later resolution from
another machine is named as a duplicate instead of moving the assignment
again.

Two limits are worth stating plainly. The fold can't check that a resolution's
actor is a declared coordinator, because the fold doesn't see the config; the
door checks it, as it does for the other coordinator verbs, and a hand-written
resolution still has to name a real group, pick a contender, list exactly the
losers, and fence past the contested generation. And concurrent transitions
that don't establish a claim — one machine abandoning work another machine
progressed, say — fold in the deterministic order above with the loser named
as a stale or illegal conflict for a coordinator to read, rather than freezing
the assignment. Claims are the authority question, so claims are what freeze.
