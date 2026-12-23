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
not by sandboxing processes. Recycling removes only allocations this
prototype created under its own scratch root, after rechecking the plan, and
unknown or pinned data is kept and reported.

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
