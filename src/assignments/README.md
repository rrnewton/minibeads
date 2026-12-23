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
