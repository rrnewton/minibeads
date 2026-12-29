# Changelog

All notable changes to minibeads are recorded here. minibeads is a markdown-based
drop-in replacement for the [beads](https://github.com/steveyegge/beads) (`bd`)
issue tracker; the binary is named `mb`.

## [Unreleased]

## [0.33.0] - 2026-12-29

### Added

- **Exported outputs: `mb assignment export`, `export-status`,
  `export-operations`, `cite-output`, `prune-outputs`, and
  `raise-outputs-lane-bound`.** A
  dispatch declares its outputs by name, kind, and slot-relative path, and
  the export door collects only those. Coordination text goes to the project
  harness's output tree in a subdirectory of `ignored/experiments/`, under a
  subdirectory for its assignment, while small tracked text refuses by name
  because it belongs in `ai_docs`. Cold storage is Manifold under a project
  bucket and prefix the store has to name, with no default for either;
  without a bucket, large evidence and rescue bundles stay local only under
  quota and the receipt says so. No real Manifold client ships here, so a
  configured bucket refuses its cold objects as
  `manifold-client-unavailable` rather than landing them locally, and the
  client interface carries a fake in tests. Every object that lands reads
  back before it counts as exported, its receipt carries the assignment,
  hash, size, destination, and expiry, and provenance rides in typed
  history. Lane, aggregate, and salvage quotas refuse by name before a byte
  moves, expired bytes count until a prune proves them gone, and only a
  declared coordinator raises a lane's bound, in history and without moving
  the aggregate. The receipt answers exported, refused, or partial. There's
  no lost answer, since a call on a vanished node returns nothing:
  `export-status --op OP` says what the channel holds afterwards, all of it,
  some, or nothing, which is what a coordinator records once a reservation
  is reported gone. `export-operations ID [--op-prefix PREFIX]` lists every
  operation the channel framed for an assignment with that same reading each,
  in journal order and from one locked snapshot, so reconciliation doesn't
  probe ids forward and report a floor; a listing that ran exits 0 whatever
  the attempts did, and an assignment the store doesn't hold is an error
  rather than an empty list. Those readings carry no `teardown_allowed`
  and authorize no teardown, in JSON or in text: each one says what the
  channel holds for its own attempt, with the time its frame was recorded
  and the expiry it asked for, so attempts can disagree once a lane runs
  on, expired bytes nobody has pruned still read as held, and the latest
  attempt doesn't automatically govern. An export id covers one attempt,
  unlike the rest of the store, because the slot and its destinations can
  change between calls: a reused id refuses as
  `export-operation-spent`, and the next attempt takes a fresh one and
  re-reads everything. Bytes already held
  under an earlier expiry refuse as `output-expiry-shorter-than-requested`
  rather than answering exported under a window nobody granted. A required
  rescue is present as a v2 or v3 git bundle the reaper made and verified,
  charged to salvage quota, with a file that isn't one refused as
  `rescue-bundle-malformed`, or it's proven empty by a record that names a
  remote branch, zero unpushed refs and stash entries, and a clean tree
  inside that attempt's deadline. The proof fills an absence only, so
  anything uncollectable standing where the bundle was declared — a
  malformed file, a symlink, a directory, a bundle nobody can read —
  blocks it and refuses the export whole under its own name. Only a fresh
  export receipt authorizes teardown, and only exported allows it to
  delete a slot; a coordinator that wants to delete one runs a fresh
  export rather than reading an old attempt. No teardown calls this yet.
  An older `mb` reads the new event kinds as unreadable and fences mutations
  on that store.

### Fixed

- A closed pipe ends the stream quietly and the command finishes, instead of panicking. Doctor's outbox count, conflicts' holder and `--claim-generation` say what they mean.

## [0.32.0] - 2026-12-24

### Changed

- A merged dependency cycle holds its members instead of quarantining one
  edge. Two machines that each admit one edge now keep both: none is ready,
  the claim door names the cycle and who wrote each edge, and doctor reports
  it until a coordinator removes an edge. An older mb keeps one edge, so
  rebuild every lane before relying on the hold.

## [0.31.0] - 2026-12-24

### Added

- **`mb assignment amend` changes a live writable set by name.** A coordinator
  can widen or narrow its prefixes for a recorded reason, and earlier checks
  stop counting either way. An older `mb` reads the new event kind as
  unreadable and fences mutations on that store, so rebuild every lane before
  amending a shared store.

## [0.30.0] - 2026-12-24

### Added

- **`mb assignment`: typed operational assignments, opt-in per store.**
  Nothing exists until `mb assignment init --partition NAME` runs, and
  ordinary issue commands never read or mention assignment state. An
  assignment may point at a human issue through its `task_ref`; issues never
  point back. Deleting `assignments/` rolls a store back, though that is not a
  supported downgrade path. The verbs are `init`, `create`, `backfill`,
  `backfill-decision`, `list`, `show`, `ready`, `claim`, `renew`, `release`,
  `takeover`, `resolve-merge`, `dep`, `evidence`, `deliverable`,
  `deliverable-head`, `link-message`, `state`, `report`, `close`, `reopen`,
  `abandon`, `outbox`, `check-writable`, `recycle-plan`, `recycle`, `prune`
  (which only reports in this release), `redact`, `observe`, `counters`,
  `doctor`, and `conflicts`. Every mutation carries an operation id (a retry
  reuses it and gets the original result) and an actor identity, which
  `MB_ASSIGNMENT_REGISTRY`, `MB_ASSIGNMENT_LANE`, and
  `MB_ASSIGNMENT_GENERATION_DIGEST` supply once per session; `--json` covers
  scripts. A second `init` adds the scratch root, coordinator lane, and
  standing lanes a store lacks, names each addition, and refuses a different
  partition or scratch root before anything is written.
- **Claims, authority, and the typed finish door.** `claim` hands out the next
  claim generation, and every later holder verb carries it as
  `--claim-generation`, so a superseded session is refused as stale instead of
  moving the assignment. `claim` itself may pass the generation it is about to
  hand out (1 for a first claim) or omit it. Holder work needs the active
  holder. Dependency edits, closing, reopening, abandoning, releasing work
  outright, and recycling belong to a lane the store's config declares as
  coordinator. Actors are self-asserted, so this is protocol, not security.
  `report` (finished, blocked, or waiting) prints the `DONE:`/`BLOCKED:` line
  generated from the record; a refused finish stays in the journal with the
  missing fact named and exits 75.
- **A git merge freezes competing claims instead of picking one.** Two
  machines claiming or taking over one assignment from a common base leave it
  at its pre-merge state with a `merge-claim-conflict` naming the contenders
  and their operations. Every later event is quarantined in the journal rather
  than discarded, and independent work and new dispatch keep going.
  `mb assignment resolve-merge --winner-op OP` records a coordinator's choice
  as an ordinary journal event, replays the chosen claim and the work that
  followed it, and fences every earlier token at a fresh generation. Growing
  records such as evidence fold from either side without a person, and
  concurrent dependency edges that close a cycle quarantine one as
  `cyclic-dependency`. An event this binary cannot read (conflict markers, or
  a kind or variant from a newer binary) fences every mutation while reads
  stay available.
- **Optional disk declarations.** A dispatch may declare a writable set,
  scratch allocations, and build-output directories (`--build-dir`, with one
  shared `--build-byte-bound`). `check-writable` measures the declared paths
  and trees itself, in allocated bytes with the apparent size beside them,
  counts a hardlink once, never follows a symlink, and exits 65 when a path is
  outside the set or a tree is over its bound (the human refusal goes to
  stderr and the `--json` verdict stays on stdout). The finish door refuses
  without a check at the current claim generation. `recycle-plan` shows what a
  recycle would remove, keep, and why; `recycle` removes only scratch
  allocations and build trees this store prepared, after rechecking the plan,
  and keeps and reports anything unknown, unsure, shared, or pinned. A
  relative scratch root resolves against the beads directory, so it travels
  with a committed store. Every locked section that walks trees spends one
  shared budget (a million entry visits and 2 GiB of hashed content), and a
  tree that does not fit is kept by name rather than stalling the store.
- **`mb assignment observe` and `counters`.** `observe` appends typed capacity
  samples, coordinator attention, partition handoffs, and coverage
  attestations to their own collection under `assignments/observations/`.
  `counters` reads the assignment plan's five D50 thresholds, each reported as
  crossed, not crossed, or insufficient data, with its window and denominator.
  `doctor` and `conflicts` report store health and every named conflict;
  `doctor`, `outbox flush`, and `recycle` exit 3 when live trouble needs a
  person.
- **Portable references and unknown fields.** Assignment admission, the
  offline outbox, and observations refuse an absolute local path in evidence,
  deliverable heads, handoff and validation pointers, non-code output, and an
  observation's source, including a path inside a command and `file://` URLs.
  Records written before the rule still read unchanged. `mb assignment redact`
  is a coordinator verb and a dry run by default; it rewrites such paths in
  events named with `--event` and asserted unpublished, and records who
  changed what in the envelope as `mb_redactions`. Fields this binary does not
  know are kept at every depth and covered by the event hash, so editing one
  without resealing quarantines the event as `altered-event-hash`.
- **`mb assignment` refuses a distant `--at`.** A verb that records or judges
  `--at` holds it within five minutes of this machine's clock, because a
  lease verb judges expiry against it and the counters bucket by it; the
  refusal is `at-outside-clock-bound`. `MB_ASSIGNMENT_INJECTED_CLOCK=1` lifts
  the bound for fixtures and drills that model time on purpose. A reader's
  `--at` (counters, doctor, conflicts) records nothing and stays unbounded.

### Changed

- **The store lock waits two minutes and exits 69 when that elapses.** It used
  to give up after about five seconds with a generic failure and exit 1.
  Waiters now poll at least every 50 ms for two minutes of elapsed time, then
  exit 69 ("store busy": nothing was written, so a retry is safe), and
  `MB_LOCK_WAIT_MS` replaces the wait for one process. An empty or unreadable
  lock file stops wedging the store after a 30-second grace for an older
  binary's PID write.
- Atomic store writes also sync the parent directory on Unix, so a crash
  cannot lose the rename of a write that was already reported final.
- JSON input is parsed with `serde_json`'s `float_roundtrip`, so a long
  decimal parses to the nearest `f64` and prints back as written instead of a
  nearby value.
- `mb` runs its command line on a thread with a 16 MiB stack, so the larger
  command set cannot overflow the default stack when clap builds its parser in
  a debug build.

### Fixed

- **A stale lock could be reclaimed by two processes at once, so both held the
  store.** The lock read a dead PID and deleted the file unconditionally, and
  releasing removed whatever sat at the lock path; twelve rounds of 24
  claimants over a dead holder's lock handed one assignment to two lanes. A
  lock is now created by linking a fully written `pid token` file into place.
  On Unix the process judging an existing lock holds an exclusive `flock` on
  that inode and rechecks that the path still names it, and releasing removes
  only the file this process created. A holder is recognized as dead by its
  recorded start time and boot, so a recycled PID, a zombie, and a lock from
  before a reboot no longer count as held. A lock that recorded a PID namespace
  this process cannot read counts as held. Old and new binaries still exclude
  each other for a live holder, but an older `mb` in another PID namespace can
  still take a live holder's lock, and Windows keeps a narrowed race rather
  than a closed one because the `flock` is Unix only.

## [0.29.0] - 2026-10-03

### Added

- **`mb merge-driver`: three-way git merges of issue and comment files.**
  `mb merge-driver install` registers the driver (`git config merge.mb.*`) and
  routes `.minibeads/`/`.beads/` issue and comment files to it via
  `.gitattributes`; `run` implements git's `%O %A %B %L %P` protocol and `show`
  prints the setup. Every issue field merges against the merge base: scalars
  take the changed side, labels merge as a set, dependencies per target,
  timestamps by rule (earliest created, latest updated, derived closed), and
  all four prose sections through the paragraph/word merger. Comments merge as
  a three-way set keyed by stable comment ID: additions from both sides are
  kept exactly once, a deletion propagates unless the other side edited that
  comment (then the edit is kept and reported), and both-sides edits merge the
  body as prose. Conflicts are standard diff3 hunks with fixed
  `ours`/`base`/`theirs` labels confined to the conflicting field, paragraph,
  or comment; taking one side of every hunk reproduces that side's values
  exactly (a conflicting status carries its own `closed_at`). Markers grow
  past any marker-like content line, non-UTF-8 input becomes one byte hunk,
  and each conflict is also printed as one
  `mb merge-driver: CONFLICT <path>: <subject>: <reason>` line.
  Non-canonical input is never re-serialized (byte-exact one-sided take, else a
  textual merge).
- **Full ancestor-based GitHub issue field merging.** Versioned per-issue
  checkpoints under `.minibeads/sync_ancestors/github/` retain the last common
  title, body, and open/closed state. Independent field and prose edits merge;
  competing edits, structured Markdown overlap, ambiguous alignment, and work
  limits remain explicit conflicts.
- **`mb github sync --label LABEL`** is repeatable and requires every supplied
  local label. Labels intersect explicit issue IDs and `--since`; an empty
  selection performs no GitHub calls and never expands to all issues.

### Changed

- `mb` refuses to read an issue file containing a complete git conflict hunk
  outside a code fence, so an unresolved merge is reported instead of being
  parsed as prose. Section text that merely quotes a conflict outside fenced
  code is written with its opening `<<<<<<<` line escaped as `\<<<<<<<` and
  read back unchanged, so such text can still be created or imported from
  GitHub; fenced code is written as it is.
- Divergent GitHub/local issue fields without a provable common ancestor no
  longer pick a winner during ordinary sync. Matching replicas establish a
  baseline, legacy equal hashes can prove one-sided changes, and
  `--pull-only --force` explicitly chooses GitHub when requested.
- GitHub field writes refresh the remote snapshot before mutation, verify
  convergence afterward, and retry racing local/remote changes. Per-issue leases
  prevent duplicate concurrent comment export; ancestor and comment ancestry
  commit together before moving to the next issue. Local ID migrations update
  ancestor ownership transactionally, and future sync-state schemas fail closed.
- GitHub dry runs open storage read-only and do not bootstrap ignore/config
  files. `--since` help now states that it cannot discover remote-only changes.

### Fixed

- Dependencies are written in sorted order. They were serialized from a hash
  map, so issues with two or more dependencies were rewritten in random order,
  producing spurious diffs and merge conflicts (Markdown and JSONL export).
- The prose merger could emit an inserted word or paragraph twice, or drop
  text, when the same words or paragraphs repeat: each side is aligned to the
  ancestor independently, and repeated text could anchor differently on each
  side. A merge is now accepted only when it comes out the same under the
  earliest and the latest alignment of both sides, only when each side lies on
  a shortest token edit path from the ancestor to the result (so no side's edit
  lands on a copy of its text elsewhere), and a word-level merge only when
  every word occurs between its counts on the two sides; otherwise it is
  reported as a competing edit. When one side already contains the other's
  whole change (a replayed or cherry-picked edit, or one side building on the
  other), the merge is that side as it stands, decided without any alignment.
  A heuristic for replayed edge deletions that could silently drop a paragraph
  was removed.
- The prose merger now aligns a final paragraph that one side extends (by
  appending after it) with its unchanged copy, instead of reporting a
  conflict that paragraph-level diff3 would merge. A matched paragraph covers
  only the blank lines both sides share, so a changed separator is an edit of
  those bytes alone.
- The merge driver takes the changed side of a non-UTF-8 file that only one
  side changed, and grows the markers of a non-UTF-8 hunk past marker-like
  lines.

## [0.28.0] - 2026-09-02

### Fixed

- Section parsing no longer truncates descriptions containing indented `# `
  lines (for example shell comments in code blocks). Header detection is
  anchored to column 0, matching the writer's escape rule. (Entry backfilled in
  0.29.0; the release commit did not update this file.)

## [0.27.0] - 2026-07-30

### Fixed

- **`mb github sync --pull-only` no longer silently discards local edits.**
  Previously, once a sync baseline existed, editing an issue's title/
  description/status locally (with GitHub unchanged) was silently overwritten
  on the next `--pull-only` sync -- no merge, no conflict, no warning. It now
  refuses that overwrite, prints the discarded title/description to stderr,
  and reports it as a conflict in the sync report (the sync-state baseline is
  left untouched so the same divergence is reported again until resolved).
  `--force` is the explicit escape hatch when GitHub should win. The default
  bidirectional `mb github sync` (no `--pull-only`) already detected and
  reported this kind of conflict; only the one-directional pull-only mode had
  the gap.
- **Opening/initializing a store with no `config.yaml` no longer guesses a
  potentially bogus issue prefix from the containing directory's name when
  real issues already exist.** It now infers the prefix from the dominant
  prefix among existing issue files first (ground truth), falling back to the
  directory-name guess only when there is nothing to infer from. Previously a
  checkout living under a path like `/tmp/...` (or any misleadingly-named
  directory) could silently bootstrap `issue-prefix: tmp` and lock every
  future `mb create` into that wrong prefix, ignoring real issues (e.g.
  `ds-*`) sitting right there in `issues/`.

### Added

- **`mb github sync --since <cutoff>`**: restrict a sync to issues whose
  local record changed at/after the cutoff (an RFC3339 timestamp or a
  relative duration like `24h`, `2d`, `90m`), composable with explicit issue
  IDs. Lets a large linked set (hundreds of issues) sync incrementally
  instead of walking everything every time.
- **`mb github --token <TOKEN> <subcommand>`**: use a specific GitHub token
  for this invocation's `gh` calls only (sets `GH_TOKEN` for the spawned `gh`
  process). Applies to every `mb github` subcommand. Does not run
  `gh auth switch` and does not touch `gh`'s stored/global auth state, so it's
  safe to use for one-off bot-attributed calls without racing other
  concurrent `gh` users on the same machine.

## [0.26.0] - 2026-07-30

### Added

- **Sharded issue storage layout** (`issue-storage-layout: sharded` in
  `config-minibeads.yaml`), an opt-in alternative to the default flat
  `.minibeads/issues/*.md` layout that avoids putting many thousands of
  files in one directory. Numeric IDs shard by tens/ones digit
  (`issues/n/<tens>/<ones>/prefix-123.md`); hash IDs shard by their first
  two hex characters. New repos stay on the flat layout unless
  `--mb-issue-layout sharded` is passed to `init`; existing repos are
  unaffected until migrated.
- **`mb mb-migrate --to=sharded` / `--to=flat`** moves existing issue files
  between the two layouts in place (`--dry-run` to preview, reversible in
  either direction). Every issue lookup checks the configured layout first
  and then falls back to checking both the flat and sharded paths, so a
  partially migrated store (or one migrated mid-write) still resolves
  every issue correctly.

## [0.25.0] - 2026-07-20

### Added

- **`mb ready --sort random`** shuffles the ready set. The shuffle runs after
  all filters and before `--limit`, so `mb ready -p 1 -n 1 -s random` picks one
  random priority-1 task uniformly from the whole matching set.

### Changed

- **`--priority`/`-p` is now repeatable** on both `mb ready` and `mb list`, in
  addition to the existing comma-separated form. `-p 0 -p 1`, `-p 0,1`, and
  `-p 0 -p 1,2` all work. Combined with `--sort random`, `mb ready -p 0 -p 1 -n 1
  -s random` selects one random task among priorities 0 and 1.

## [0.24.0] - 2026-07-16

### Added

- **`mb ready` gains the filter options from `mb list`.** In addition to the
  existing `--assignee`, `--priority`, and `--limit`, `mb ready` now accepts
  `--type`, `--label`/`-l` (repeatable, must match ALL), `--github`, `--id`
  (comma-separated exact IDs), `--title` (case-insensitive substring),
  `--parent`, and `--group-priority`. `--priority`/`-p` now takes a
  comma-separated list (e.g. `1,2,3`) to match `mb list`. Filtering happens
  before the result `--limit` is applied, and the underlying in-memory filter
  and priority-grouping logic is now shared between `list` and `ready`.

## [0.23.0] - 2026-07-11

### Changed

- **`mb ready` no longer caps results at 10 by default.** The `-n`/`--limit`
  flag now defaults to unlimited and only truncates the result set when
  explicitly passed. The previous default of 10 repeatedly confused agents
  who expected to see the full ready set. (minibeads-specific.)

## [0.22.0] - 2026-07-06

### Added

- **`mb update --append TEXT`** - append text to the end of a field (default
  `description`; use `--field` to choose title/design/notes/acceptance). A blank
  line is inserted before the new text when the field is non-empty, so it lands
  as its own paragraph. Simpler than a search/replace when you only want to add
  to the end without reproducing the field's trailing lines. Mutually exclusive
  with `--search`/`--replace`, the wholesale field setters, and `--claim`.
  (minibeads-specific.)

- **Comment deletion now propagates through GitHub sync.** Deleting a synced
  comment on one side is mirrored to the other instead of being resurrected by
  the append-only import/export logic. `mb github sync` records a `synced_comments`
  ancestry (a local-id ↔ GitHub-comment-id pairing) in `github-sync-state.json`;
  a later sync uses it to tell a genuine deletion apart from a never-synced
  comment. A comment deleted locally (e.g. via `mb comments delete`) is deleted
  on GitHub; a comment deleted on GitHub is deleted locally. `mb github sync
  --dry-run` previews the deletions, and the per-issue/summary output reports
  them. Pull-only sync (`--pull-only`) never deletes on GitHub, only locally.
  (minibeads-specific.)

### Fixed

- A GitHub-imported comment that was deleted locally is no longer re-imported on
  the next `mb github sync` (previously it silently reappeared because nothing
  recorded the deletion).

## [0.21.6] - 2026-07-03

### Added

- **`mb comments delete ISSUE_ID COMMENT_ID...`** - delete one or more local
  comments from an issue by comment ID (as shown by `mb comments list`). A
  missing or unknown comment ID is an error and the comment store is left
  untouched, so a typo never silently succeeds. Completes the comment CRUD
  surface alongside `add`/`list`. (minibeads-specific — upstream `bd` has no
  comment deletion.)

## [0.21.5] - 2026-07-02

### Changed

- `mb init` now creates `.minibeads/` for new projects. Existing `.beads/`
  directories remain supported as a legacy fallback when no `.minibeads/`
  directory is found.

## [0.21.4] - 2026-07-01

### Added

- Expanded upstream `bd` compatibility with additional accepted global/init
  flags, `children`, `label`, `config`, dependency listing, and no-op
  compatibility `migrate` commands.
- `mb show --json` now includes structured comment data.
- GitHub sync now supports pull-only behavior for pulling GitHub
  title/body/status/comments into minibeads without writing to GitHub.

### Fixed

- GitHub pull-only and no-op sync paths are now idempotent.

## [0.21.3] - 2026-06-27

### Added

- Added `mb github import`, which imports matching unlinked GitHub Issues as new
  linked minibeads issues while leaving already linked issues to normal sync.

### Fixed

- `make validate` now builds the debug CLI before running routine tests and
  excludes long randomized stress tests, which are available via
  `make stress-test`.

## [0.21.2] - 2026-06-27

### Added

- `mb show` now uses TTY-aware color and external markdown highlighting via
  `batcat`/`bat` when available, while keeping piped output plain.
- `mb github stress-test --adversarial` now mutates a batch of temporary
  GitHub-linked issues before syncing, including deliberate both-side conflicts.

### Fixed

- `mb show` now displays notes and comments alongside description/design/
  acceptance content in one markdown-formatted issue view.
- GitHub sync now removes any previously imported `MB_DO_NOT_SYNC` marker
  comments from local minibeads comments and keeps them out of sync state.
- GitHub sync now leaves conflicted field ancestry untouched instead of
  recording divergent local/remote hashes as if they were synced.

## [0.21.1]

### Fixed

- `mb version` now reports the crate version instead of a stale hard-coded
  value.

## [0.21.0]

### Added

- Linked GitHub issues now receive a GitHub-side marker comment containing
  `MB_DO_NOT_SYNC`, pointing back to the synced local minibeads issue. The marker
  is excluded from comment sync.
- Added `mb github stress-test -R owner/repo` for seeded randomized
  real-GitHub sync testing against a disposable repository, with `--steps` and
  `--seed` controls for aggressive reproducible runs. Use `--verbose` to print
  each live mutation and verification step.
- `mb github sync --verbose` now prints each underlying `gh` CLI call and its
  elapsed time to stderr.

### Fixed

- GitHub sync now routes issue operations through an async per-run `GithubStore`
  cache, avoiding redundant `gh issue view` calls while keeping sync execution
  sequential.
- GitHub sync now repairs inherited divergent sync-state entries by pushing the
  local issue fields to GitHub to establish a single common base. This fixes
  cases where a closed local issue was linked to an open GitHub issue but future
  syncs did nothing because both divergent hashes had been recorded as synced.

## [0.20.1]

### Fixed

- `mb github link` and `mb github publish` now use the same default per-issue
  output as `mb github sync`, instead of printing only the summary line.

## [0.20.0]

### Added

- **GitHub Issues sync via `gh`** (`mb github link`, `mb github publish`,
  `mb github sync`). A subset of minibeads issues can now be linked to GitHub
  Issues by storing the GitHub issue URL in `external_ref`; unlinked issues are
  ignored by GitHub sync.
- **Bidirectional field sync** for linked GitHub issues. Sync covers title,
  description/body, and open/closed state, with `.beads/github-sync-state.json`
  tracking the last synced local and remote hashes so local-only changes,
  GitHub-only changes, and both-sides conflicts can be distinguished.
- **GitHub comment sync** for linked issues. Local `mb comments add` comments
  are exported to GitHub, and GitHub issue comments are imported back into
  minibeads comments.
- **File-backed comments** (`mb comments add`, `mb comments list`) stored under
  `.beads/comments/`. Comments are timestamped discussion entries, separate from
  the issue's mutable `notes` field.
- **Linkage visibility** with `mb github list`, `mb list --github`, and
  `External ref:` in `mb show`.
- **More useful GitHub sync output**. `mb github sync` now prints one line per
  linked issue by default, supports `--quiet` for the previous one-line summary,
  and supports `--verbose` for per-issue details.

### Fixed

- GitHub comment parsing now tolerates `gh issue view --json comments` output
  where comments include `createdAt` but omit `updatedAt`.
- GitHub comment sync avoids duplicate comment export/import on retry after a
  partial sync failure.

### Verified

- Real manual QA was run against `rrnewton/minibeads` GitHub issue #9:
  link, local-to-GitHub title/body/comment sync, GitHub-to-local title/body/
  comment sync, `mb github list`, `mb show` external refs, and close sync.
  The QA record is stored as closed minibeads issue `minibeads-31`.

## [0.19.0]

### Added

- **Targeted search/replace edits** (`mb update --search TEXT --replace TEXT`).
  A safer alternative to overwriting a whole field with `--description`: find an
  exact substring and swap it for the replacement, mirroring the "aider"
  search/replace pattern that LLM agents handle far more reliably than wholesale
  rewrites or line-numbered diffs. This discourages agents from hand-editing the
  `.beads/*.md` files directly (which bypasses locking and corrupts state).

  ```
  mb update myapp-1 --search "old sentence" --replace "new sentence"
  mb update myapp-1 --field design --search "foo" --replace "bar"
  mb update myapp-1 --search "TODO" --replace "DONE" --replace-all
  ```

  By default the search text must match **exactly once**; a missing match, or an
  ambiguous one (multiple matches without `--replace-all`), is an error and the
  issue file is left untouched. `--field` selects which text field is edited
  (`title`, `description`, `design`, `notes`, `acceptance`; default
  `description`). `--search` is mutually exclusive with the wholesale field
  setters and with `--claim`. `mb quickstart` now steers agents toward this
  method. (minibeads-specific — upstream `bd` has no equivalent, so this is an
  additive extension.)

## [0.18.0]

### Added

- **Issue claiming for cross-machine coordination** (`mb claim`, `mb update --claim`).
  An agent working through the backlog can claim an issue before starting work:

  ```
  mb claim myapp-1            # claim for yourself (default window: 48h)
  mb claim myapp-1 --for 4h   # custom window (e.g. 4h, 2d, 90m)
  mb claim myapp-1 --team backend   # identity becomes 'host/team'
  mb claim myapp-1 --release  # return the issue to the backlog
  mb update myapp-1 --claim   # equivalent long form
  ```

  A claim records `assignee` (defaults to the machine hostname, optionally
  `host/team`), flips `status` to `in_progress`, and stamps `claimed_at` /
  `claimed_until` into the issue's markdown frontmatter.

  Claiming is a compare-and-swap: it fails if another worker holds an *active*
  claim. The lock is enforced across machines by committing and pushing the
  change — a losing `git push` is rejected, so the loser pulls, sees the issue is
  taken, and moves on.

  Unlike upstream `bd`'s claim (which has no expiry), a claim past its
  `claimed_until` is **stale** and may be reclaimed by anyone — so a crashed or
  abandoned agent never pins an issue forever. The default lifetime is 48 hours.
  `--release` clears the claim and reopens the issue (`--force` releases a claim
  held by another worker). `mb show` displays the claim window and whether it is
  active or stale.

  Compatible with upstream on the shared fields (`assignee` + `status`); the
  minibeads-only `claimed_at`/`claimed_until` fields are additive and are ignored
  by tools that don't understand them.

## [0.17.0]

### Added

- `mb list` clusters numeric issue IDs first (in numeric order, so the most
  recent appear last), then hash-based IDs.

### Fixed

- `make validate` / `Storage::open` now tolerate an upstream-style `config.yaml`
  where `issue-prefix` is commented out, inferring the prefix from issue
  filenames.

### Changed

- crates.io publish metadata and a packaging `exclude` list were added.
