//! The budget one locked section spends on walking trees outside the store.
//!
//! Waiters behind the store lock wait for the holder, reads included, so
//! the sections that walk scratch allocations and build trees have to end
//! in a time that doesn't depend on how many trees an assignment declared.
//! A budget per tree didn't do that: each allocation got its own two
//! gigabytes and its own million entries, and nothing capped how many an
//! assignment carried. One [`WalkBudget`] is made per section and passed
//! through every walk the section makes, so the bound is on the section.
//!
//! Four sections run under it, each with a fresh budget of
//! [`WalkLimits::SECTION`]:
//!
//! - a recycle's plan, which reads every allocation and build tree the
//!   assignment declares;
//! - the recheck inside executing a recycle, which reads the ones the plan
//!   chose to remove, a subset, so it can only spend less than the plan did
//!   and reproduces the plan's digests exactly;
//! - the check-writable door's measurement of the declared build trees; and
//! - the finish door's re-measurement of the same trees. The two doors
//!   share `measure_build_output`, so they spend the same way, and each
//!   costs less than a recycle's two walks, so the lock wait's pricing
//!   (`crate::lock`) stands.
//!
//! Removal needs no budget of its own: only a tree a walk covered within
//! its budget is ever removed, so deleting it costs no more entries than
//! the walk visited.
//!
//! What a spent budget means is the same everywhere: the tree isn't
//! covered, and unsure data is kept by name. An entry is counted for every
//! physical visit, so a build tree, which is listed twice to catch growth
//! during its own measurement, spends twice its size.
//!
//! The budget charges work done, and a tree that is refused must not cost
//! the trees behind it their turn, except for the work it really did:
//!
//! - A refusal takes nothing and doesn't stick. A request that doesn't fit
//!   what is left is turned away and the section carries on, so a smaller
//!   tree behind it is still covered. The bound holds anyway, because what
//!   is spent never passes the limits, whether or not requests were refused.
//! - A tree's content is charged once, before any of it is read, from the
//!   sizes the walk already classified. A tree whose contents don't fit is
//!   refused having read nothing and charged no content, however its bytes
//!   are spread across files. Its entries were listed first, though, so
//!   they were charged: a content refusal costs the section what listing
//!   the tree cost, and the trees after it share what is left. A 2,100 MiB
//!   first allocation used to put every allocation after it out of the
//!   section, recycle after recycle.
//! - Naming a tree's extents stops as soon as the running total passes the
//!   whole content limit, because the tree is refused whatever the rest of
//!   it holds, so a tree already over the limit doesn't enumerate the
//!   fragments of its remaining files, and a file that is itself over what
//!   is left stops being named inside the file, at the first extent past it.
//!   What the naming still costs is syscalls, not budget. Within a file every
//!   extent but the last is a whole number of filesystem blocks (`SEEK_DATA`
//!   and `SEEK_HOLE` answer block by block, and the last one stops at the end
//!   of the file), and the entry budget bounds how many files a tree has, so
//!   one tree's naming is bounded before it is refused; the budget doesn't
//!   charge for it.
//! - A tree that is skipped costs nothing. The recycle plan doesn't walk an
//!   allocation or a build tree it is keeping whatever its contents say (the
//!   assignment isn't finished, it is pinned, its marker is missing, another
//!   dispatch still holds it), because the walk can't change that answer and
//!   would spend the neighbours' section on it. A build tree kept at the
//!   coordinator's request is still walked: recording its cost is the point
//!   of keeping it.
//!
//! One case stays as it was, on purpose: a tree that stays has done its
//! listing by the time it is refused, and that work is charged, whether the
//! refusal is for its entries or for its contents. An entry-heavy tree uses
//! the section's entries up, and a content-oversized tree with many entries
//! uses the share its listing took. Either keeps the trees behind it that
//! need a walk and don't fit what it left, recycle after recycle, while it
//! stays, and until a person clears it nothing the section does can change
//! that. Capping what a tree may spend while others wait would stop it, and
//! would also stop two honest trees that are each over half the section from
//! ever recycling, where today they go one per recycle. What content alone
//! never does is starve a neighbour's content: a refused tree's content is
//! never charged.
//!
//! What the refusal can say about an entry-heavy tree is only what the
//! section learned, in four states ([`EntryFit`]):
//!
//! - **Oversized**: the tree began with the whole section and ran it out, or
//!   a build tree's first listing showed that its two listings need more
//!   than a whole section. No section covers it.
//! - **Fits**: a build tree's first listing finished, so its size is known,
//!   and a section of its own holds both listings; the trees before it spent
//!   the room.
//! - **Unknown**: the tree began after earlier trees had spent part of the
//!   section and the walk stopped before it learned the tree's size.
//!   Continuing the listing to find out would spend what the budget exists
//!   to refuse, so the plan says what it knows: the budget ran out here, it
//!   can't tell whether the tree fits alone, and the tree isn't covered
//!   while the trees ahead of it keep spending the section. When one of
//!   those is an oversized tree that stays, the unknown never resolves.
//! - **Changed**: a build tree's first listing finished with room left for a
//!   second of the same size, and the second ran out anyway, so the tree grew
//!   between the two passes. The earlier trees spent nothing it needed; it
//!   isn't covered while it keeps changing, and once it holds still a later
//!   plan decides it on its settled size, which can be bigger than a section
//!   holds twice.
//!
//! Content is different, because the tree's total is known before it is
//! charged: it is either bigger than the whole content budget or it fits a
//! section of its own ([`ContentFit`]), never unknown.
//!
//! The words depend on the section ([`SectionKind`]). A recycle keeps what
//! it can't cover and names a later recycle; the check-writable and finish
//! doors measure declared build trees, and for them an unmeasured tree
//! means the door can't pass until the tree shrinks or isn't declared. No
//! recycle comes into it.

use std::fmt;

/// What one section may spend: entries visited across every walk it makes,
/// and bytes of file content hashed across every allocation it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WalkLimits {
    pub(super) entries: u64,
    pub(super) content_bytes: u64,
}

impl WalkLimits {
    /// The budget of one locked section. The wait a contender gives a live
    /// holder (`crate::lock`) is sized from these two numbers and not from
    /// a guess about how big a recycle usually is; the test beside
    /// `assignment_sections_fit_inside_the_lock_wait` prices them.
    pub(super) const SECTION: Self = Self {
        entries: 1_000_000,
        content_bytes: 2 * 1024 * 1024 * 1024,
    };
}

/// Which kind of section a budget belongs to, which decides what its
/// refusals tell a reader to do about a tree they name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SectionKind {
    /// A recycle's plan, or the recheck inside executing one: a tree the
    /// walk can't cover is kept, and a later recycle may cover it.
    Recycle,
    /// The check-writable door's measurement of the declared build trees, or
    /// the finish door's re-measurement of them: a tree that can't be
    /// measured fails the door, and no recycle is involved.
    Measure,
}

/// What a section knows about whether a refused tree's listing fits a
/// section of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EntryFit {
    /// No section covers it: it began with the whole section and ran out, or
    /// its listings, all passes counted, need more than a whole section.
    Oversized,
    /// The tree began after earlier trees had spent part of the section and
    /// the walk stopped before learning its size, so it may or may not fit
    /// alone. Nothing here says it does.
    Unknown,
    /// The tree's size is known from a finished listing and a section of its
    /// own holds all its passes, which need `needed` entries. The recycle
    /// words leave the number out, because they land in a plan's hashed
    /// reasons and a count there would move the hash whenever a tree that is
    /// kept anyway gained a file.
    Fits { needed: u64 },
    /// A first listing finished with room left for every later pass at the
    /// same size, and a later pass ran out anyway: the tree grew while it was
    /// being listed, and the trees before it spent nothing it needed.
    Changed,
}

/// Whether a tree whose contents were refused fits a section of its own.
/// The total is known before it is charged, so there is no unknown state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContentFit {
    /// Bigger than the whole content budget: no recycle will cover it.
    Oversized,
    /// It fits a section by itself and not what the earlier trees left.
    Fits,
}

/// A section's remaining budget. What is bounded is what gets spent: a
/// refused request takes nothing and leaves the budget as it was.
#[derive(Debug)]
pub(super) struct WalkBudget {
    limits: WalkLimits,
    kind: SectionKind,
    entries_left: u64,
    content_left: u64,
    /// What the section had left when the tree being walked began, which
    /// is what tells a refusal whether the tree began with all of it.
    tree_start_entries: u64,
    /// What a finished first listing showed about the tree being walked.
    tree_listing: Option<TreeListing>,
    refusals: u64,
}

/// What a tree's finished first listing showed, kept so a later pass that is
/// refused can say why.
#[derive(Clone, Copy, Debug)]
struct TreeListing {
    /// Entries one listing of the tree took.
    per_pass: u64,
    /// Listings the walk makes in all, the first included.
    passes: u64,
    /// What the section had left once the first listing finished.
    room_after_first: u64,
}

impl TreeListing {
    /// What every pass needs together.
    fn needed(self) -> u64 {
        self.per_pass.saturating_mul(self.passes)
    }

    /// What the passes after the first need if the tree hasn't changed.
    fn later_passes(self) -> u64 {
        self.per_pass.saturating_mul(self.passes.saturating_sub(1))
    }
}

/// Why a walk was refused more work, in words a plan can print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WalkRefusal {
    /// The section has fewer entries left than the walk asked for.
    Entries {
        limit: u64,
        fit: EntryFit,
        kind: SectionKind,
    },
    /// The tree's contents don't fit what the section has left. Only a
    /// recycle hashes content.
    Content { limit: u64, fit: ContentFit },
}

impl fmt::Display for WalkRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entries {
                limit,
                fit: EntryFit::Oversized,
                kind: SectionKind::Recycle,
            } => write!(
                f,
                "it is bigger than the whole entry budget ({limit} entries for a section, a build tree counted twice), so no recycle will cover it: it stays kept until a person clears it or it shrinks, and because listing it used up the section, the trees after it that need a walk are kept until then too"
            ),
            Self::Entries {
                limit,
                fit: EntryFit::Unknown,
                kind: SectionKind::Recycle,
            } => write!(
                f,
                "the section's entry budget ({limit} entries, shared by every allocation and build tree it reads) ran out while it was being listed, after the trees before it had spent part of it; the walk stopped there rather than running without bound under the store lock, so this section can't tell whether the tree would fit a section of its own, and it won't be covered while the trees before it keep spending the section: a recycle covers it only once they have gone or shrunk, and only if it fits alone, and the trees after it that need a walk wait the same way"
            ),
            // No count here: these words are part of a plan's hashed reasons,
            // and a number would move the hash each time a tree that is kept
            // anyway gained a file, refusing a recycle over a neighbour that
            // was never going to be removed.
            Self::Entries {
                limit,
                fit: EntryFit::Fits { .. },
                kind: SectionKind::Recycle,
            } => write!(
                f,
                "listing it twice takes more entries than the trees before it left this section, though a section of its own ({limit} entries) holds both listings, so a recycle covers it once they have gone or shrunk; the trees after it that need a walk wait the same way"
            ),
            Self::Entries {
                fit: EntryFit::Changed,
                kind: SectionKind::Recycle,
                ..
            } => write!(
                f,
                "it changed while it was being listed (the first listing finished with room left for a second of the same size, and the second ran out), so no plan covers it while it keeps changing and the trees before it spent nothing it needed; once it holds still a later plan decides it on its settled size, which may be bigger than the whole entry budget and then stays kept, and the trees after it that need a walk wait for that plan too"
            ),
            Self::Entries {
                limit,
                fit: EntryFit::Oversized,
                kind: SectionKind::Measure,
            } => write!(
                f,
                "it is bigger than the whole entry budget ({limit} entries for a section, a build tree counted twice), so it can't be measured and the door can't pass until the tree shrinks or the dispatch stops declaring it; listing it used up the section, so any declared tree after it that needs a walk wasn't measured either"
            ),
            Self::Entries {
                limit,
                fit: EntryFit::Unknown,
                kind: SectionKind::Measure,
            } => write!(
                f,
                "the section's entry budget ({limit} entries, shared by every declared build tree) ran out while it was being listed, after the trees before it had spent part of it, so this measurement can't tell whether the tree would fit a section of its own; the door can't pass while a declared tree goes unmeasured, until the trees before it shrink or the dispatch stops declaring some of them, and any declared tree after it that needs a walk wasn't measured either"
            ),
            Self::Entries {
                limit,
                fit: EntryFit::Fits { needed },
                kind: SectionKind::Measure,
            } => write!(
                f,
                "listing it twice needs {needed} entries, which a section of its own has ({limit} entries), but the trees before it had spent the room this measurement had left, so the door can't pass until they shrink or the dispatch stops declaring some of them; any declared tree after it that needs a walk wasn't measured either"
            ),
            Self::Entries {
                fit: EntryFit::Changed,
                kind: SectionKind::Measure,
                ..
            } => write!(
                f,
                "it changed while it was being measured (the first listing finished with room left for a second of the same size, and the second ran out), so rerun the check on a settled tree rather than trusting either pass; the door can't pass until it settles, and any declared tree after it that needs a walk wasn't measured either"
            ),
            Self::Content {
                limit,
                fit: ContentFit::Oversized,
            } => write!(
                f,
                "its contents are bigger than the whole content budget ({limit} bytes for a section), so no recycle will cover it: none of it is read and none of it is charged to the content budget, but listing it spent entries from the section's entry budget, which the trees after it share; it stays kept until a person clears it or it shrinks"
            ),
            Self::Content {
                limit,
                fit: ContentFit::Fits,
            } => write!(
                f,
                "its contents would take the section past its content budget ({limit} bytes, shared by every allocation it reads), so none of it is read and none of it is charged to the content budget, but listing it spent entries from the section's entry budget, which the trees after it share; it fits a section of its own, so a recycle covers it once the trees before it that were read have gone"
            ),
        }
    }
}

impl WalkBudget {
    pub(super) fn new(limits: WalkLimits, kind: SectionKind) -> Self {
        Self {
            limits,
            kind,
            entries_left: limits.entries,
            content_left: limits.content_bytes,
            tree_start_entries: limits.entries,
            tree_listing: None,
            refusals: 0,
        }
    }

    /// Mark the start of one tree's walk, however many passes it makes. It
    /// takes nothing: it only remembers what the section had left, so a
    /// refusal can say whether the tree began with all of it.
    pub(super) fn begin_tree(&mut self) {
        self.tree_start_entries = self.entries_left;
        self.tree_listing = None;
    }

    /// A finished first listing of the tree being walked has shown its size,
    /// so a later pass that is refused can say whether the whole tree,
    /// `passes` listings of it, fits a section of its own, and whether the
    /// room the first listing left was enough for the passes still to come.
    /// It takes nothing.
    pub(super) fn tree_listed(&mut self, passes: u64) {
        self.tree_listing = Some(TreeListing {
            per_pass: self.tree_start_entries - self.entries_left,
            passes,
            room_after_first: self.entries_left,
        });
    }

    /// Count `count` entries visited. Refused when fewer than that remain,
    /// and nothing is taken from a refused request.
    pub(super) fn visit(&mut self, count: u64) -> Result<(), WalkRefusal> {
        if count > self.entries_left {
            self.refusals += 1;
            let fit = match self.tree_listing {
                // The first listing left room for every pass still to come
                // at its own size, so a pass that ran out found more entries
                // than the first did: the tree changed, and nobody before it
                // spent what it needed.
                Some(listing)
                    if listing.later_passes() > 0
                        && listing.room_after_first >= listing.later_passes() =>
                {
                    EntryFit::Changed
                }
                Some(listing) if listing.needed() <= self.limits.entries => EntryFit::Fits {
                    needed: listing.needed(),
                },
                Some(_) => EntryFit::Oversized,
                None if self.tree_start_entries >= self.limits.entries => EntryFit::Oversized,
                None => EntryFit::Unknown,
            };
            return Err(WalkRefusal::Entries {
                limit: self.limits.entries,
                fit,
                kind: self.kind,
            });
        }
        self.entries_left -= count;
        Ok(())
    }

    /// The whole content limit of a section. A tree that has named more than
    /// this is refused whatever the rest of it holds.
    pub(super) fn content_limit(&self) -> u64 {
        self.limits.content_bytes
    }

    /// Count `bytes` of file content about to be hashed, checked before any
    /// read starts. A refusal costs nothing: no bytes were read, so none are
    /// charged, and later requests that do fit are still granted.
    pub(super) fn hash(&mut self, bytes: u64) -> Result<(), WalkRefusal> {
        if bytes > self.content_left {
            self.refusals += 1;
            return Err(WalkRefusal::Content {
                limit: self.limits.content_bytes,
                fit: if bytes <= self.limits.content_bytes {
                    ContentFit::Fits
                } else {
                    ContentFit::Oversized
                },
            });
        }
        self.content_left -= bytes;
        Ok(())
    }

    /// How many requests have been refused so far. A caller that walks one
    /// tree twice compares this before and after each pass, which is what
    /// tells it two passes disagree because the section turned a pass away
    /// and not because the tree moved.
    pub(super) fn refusals(&self) -> u64 {
        self.refusals
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: WalkLimits = WalkLimits {
        entries: 10,
        content_bytes: 100,
    };

    fn recycle() -> WalkBudget {
        WalkBudget::new(SMALL, SectionKind::Recycle)
    }

    fn entries(fit: EntryFit, kind: SectionKind) -> WalkRefusal {
        WalkRefusal::Entries {
            limit: 10,
            fit,
            kind,
        }
    }

    #[test]
    fn a_refused_request_takes_nothing_and_doesnt_stick() {
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(6).is_ok());
        assert_eq!(budget.refusals(), 0);
        budget.begin_tree();
        assert_eq!(
            budget.visit(5),
            Err(entries(EntryFit::Unknown, SectionKind::Recycle))
        );
        assert_eq!(budget.refusals(), 1);
        // Four entries were left and the refusal took none of them, so a
        // small tree that follows a big one is still walked.
        assert!(budget.visit(4).is_ok());
        assert!(budget.visit(1).is_err());
        assert_eq!(budget.refusals(), 2);
    }

    #[test]
    fn entries_and_content_are_separate_allowances() {
        let mut budget = recycle();
        assert!(budget.visit(10).is_ok());
        assert!(budget.hash(100).is_ok());
        assert!(budget.visit(1).is_err());
        assert!(budget.hash(1).is_err());
        let mut budget = recycle();
        assert_eq!(
            budget.hash(101),
            Err(WalkRefusal::Content {
                limit: 100,
                fit: ContentFit::Oversized
            })
        );
        // Content refused doesn't touch the entries.
        assert!(budget.visit(10).is_ok());
    }

    #[test]
    fn refusing_content_costs_nothing_and_leaves_the_rest_of_the_section() {
        let mut budget = recycle();
        // A first tree too big for the whole section, then a second that
        // fits: the staging that starved the second one.
        assert_eq!(
            budget.hash(210),
            Err(WalkRefusal::Content {
                limit: 100,
                fit: ContentFit::Oversized
            })
        );
        assert!(budget.hash(100).is_ok(), "the refusal spent nothing");
        // A tree that fits the section but not what earlier trees left says
        // so, because a recycle after they've gone will cover it.
        let mut budget = recycle();
        assert!(budget.hash(60).is_ok());
        assert_eq!(
            budget.hash(60),
            Err(WalkRefusal::Content {
                limit: 100,
                fit: ContentFit::Fits
            })
        );
        assert!(budget.hash(40).is_ok(), "and what was left is still there");
        assert!(budget.hash(1).is_err());
    }

    #[test]
    fn an_entry_refusal_says_only_what_the_section_learned() {
        // A tree that begins with the whole section and runs it out is
        // bigger than any section.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(10).is_ok());
        assert_eq!(
            budget.visit(1),
            Err(entries(EntryFit::Oversized, SectionKind::Recycle))
        );
        // One that begins after others spent theirs and runs out before it
        // learns its size can't say: nothing has shown it fits alone, and
        // nothing has shown it doesn't.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(6).is_ok());
        budget.begin_tree();
        assert!(budget.visit(4).is_ok());
        assert_eq!(
            budget.visit(1),
            Err(entries(EntryFit::Unknown, SectionKind::Recycle))
        );
        // A tree that began with nothing left is just as unknown.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(10).is_ok());
        budget.begin_tree();
        assert_eq!(
            budget.visit(1),
            Err(entries(EntryFit::Unknown, SectionKind::Recycle))
        );
    }

    #[test]
    fn a_finished_listing_lets_a_later_pass_say_whether_the_tree_fits() {
        // Four entries listed once need eight over two passes, which a
        // section of ten holds. Four were spent before the tree began, so
        // the second pass is refused, and the section knows it was the room
        // that ran out and not the tree.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(4).is_ok());
        budget.begin_tree();
        assert!(budget.visit(4).is_ok());
        budget.tree_listed(2);
        assert_eq!(
            budget.visit(4),
            Err(entries(EntryFit::Fits { needed: 8 }, SectionKind::Recycle))
        );
        // Six listed once need twelve over two passes: more than any
        // section, though the first listing fit.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(2).is_ok());
        budget.begin_tree();
        assert!(budget.visit(6).is_ok());
        budget.tree_listed(2);
        assert_eq!(
            budget.visit(6),
            Err(entries(EntryFit::Oversized, SectionKind::Recycle))
        );
        // The next tree starts knowing nothing again.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(4).is_ok());
        budget.tree_listed(2);
        budget.begin_tree();
        assert_eq!(
            budget.visit(7),
            Err(entries(EntryFit::Unknown, SectionKind::Recycle))
        );
    }

    #[test]
    fn a_pass_that_runs_out_with_room_for_the_first_listing_means_the_tree_changed() {
        // Four entries listed once, with six left: a second listing of four
        // fits. A second pass that finds more than that and runs out saw a
        // tree that grew, and nobody before it spent what it needed.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(4).is_ok());
        budget.tree_listed(2);
        for _ in 0..6 {
            assert!(budget.visit(1).is_ok());
        }
        assert_eq!(
            budget.visit(1),
            Err(entries(EntryFit::Changed, SectionKind::Recycle))
        );
        // The same tree after earlier trees took four of the ten: two are
        // left, which is less than the four a second listing needs, so it is
        // the room that ran out and the tree is only known to fit.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(4).is_ok());
        budget.begin_tree();
        assert!(budget.visit(4).is_ok());
        budget.tree_listed(2);
        assert!(budget.visit(2).is_ok());
        assert_eq!(
            budget.visit(1),
            Err(entries(EntryFit::Fits { needed: 8 }, SectionKind::Recycle))
        );
        // Exactly enough room is enough: the tree needed all of it and no
        // more, so one entry past it is growth.
        let mut budget = recycle();
        budget.begin_tree();
        assert!(budget.visit(5).is_ok());
        budget.tree_listed(2);
        assert!(budget.visit(5).is_ok());
        assert_eq!(
            budget.visit(1),
            Err(entries(EntryFit::Changed, SectionKind::Recycle))
        );
    }

    #[test]
    fn spending_never_passes_the_limits_however_requests_are_refused() {
        // The bound is on what is spent, so a refused request can't push a
        // section past it and a run of refusals can't use it up.
        let mut budget = recycle();
        let (mut entries, mut content) = (0u64, 0u64);
        for round in 0..40u64 {
            let want = 1 + round * 3 % 7;
            if budget.visit(want).is_ok() {
                entries += want;
            }
            let bytes = 5 + round * 11 % 60;
            if budget.hash(bytes).is_ok() {
                content += bytes;
            }
        }
        assert!(entries <= SMALL.entries, "{entries}");
        assert!(content <= SMALL.content_bytes, "{content}");
        assert!(budget.refusals() > 0);
    }

    #[test]
    fn the_refusal_names_what_was_exhausted_and_what_is_known() {
        let words = |fit, kind| entries(fit, kind).to_string();
        let unknown = words(EntryFit::Unknown, SectionKind::Recycle);
        assert!(unknown.contains("entry budget (10 entries"), "{unknown}");
        assert!(
            unknown.contains("can't tell whether the tree would fit a section of its own"),
            "{unknown}"
        );
        // Unknown never promises the room: it names both conditions.
        assert!(
            !unknown.contains("has the room") && !unknown.contains("no recycle will cover it"),
            "{unknown}"
        );
        assert!(
            unknown.contains("only once they have gone or shrunk, and only if it fits alone"),
            "{unknown}"
        );
        let oversized = words(EntryFit::Oversized, SectionKind::Recycle);
        assert!(
            oversized.contains("no recycle will cover it"),
            "{oversized}"
        );
        let fits = words(EntryFit::Fits { needed: 8 }, SectionKind::Recycle);
        assert!(
            fits.contains("though a section of its own (10 entries) holds both listings"),
            "{fits}"
        );
        // A recycle's words land in a plan's hashed reasons, so they carry
        // no count: a tree that is kept anyway can gain a file without the
        // plan hash moving, whatever the number would have been.
        assert_eq!(
            fits,
            words(EntryFit::Fits { needed: 9 }, SectionKind::Recycle)
        );
        let changed = words(EntryFit::Changed, SectionKind::Recycle);
        assert!(
            changed.contains("it changed while it was being listed")
                && changed.contains("the trees before it spent nothing it needed")
                && !changed.contains("the trees before it had spent")
                && !changed.contains("no recycle will cover it")
                // It promises no coverage: a tree that grew past half a
                // section and then stopped settles as oversized, so the
                // words say a later plan decides it, not that one covers it.
                && changed.contains("decides it on its settled size")
                && !changed.contains("covers it once it holds still"),
            "{changed}"
        );
        let content = WalkRefusal::Content {
            limit: 9,
            fit: ContentFit::Fits,
        }
        .to_string();
        assert!(content.contains("content budget (9 bytes"), "{content}");
        // A content refusal read nothing, and still charged its listing.
        assert!(
            content.contains("none of it is charged to the content budget")
                && content.contains("listing it spent entries"),
            "{content}"
        );
        assert!(
            !content.contains("unaffected") && !content.contains("spent nothing"),
            "{content}"
        );
        let oversize = WalkRefusal::Content {
            limit: 9,
            fit: ContentFit::Oversized,
        }
        .to_string();
        assert!(oversize.contains("no recycle will cover it"), "{oversize}");
        assert!(oversize.contains("listing it spent entries"), "{oversize}");
    }

    #[test]
    fn the_measuring_doors_talk_about_the_door_and_never_about_a_recycle() {
        // A check or a finish measuring declared trees isn't a recycle, and
        // what a reader needs there is that the door can't pass until the
        // tree shrinks or stops being declared.
        for fit in [
            EntryFit::Oversized,
            EntryFit::Unknown,
            EntryFit::Fits { needed: 8 },
            EntryFit::Changed,
        ] {
            let text = entries(fit, SectionKind::Measure).to_string();
            assert!(text.contains("the door can't pass"), "{text}");
            assert!(!text.contains("recycle"), "{text}");
            // The last declared tree has nothing after it, and a tree after
            // an absent one was measured, so the words say "any ... that
            // needs a walk" and never claim the trees after it weren't.
            assert!(
                text.contains(
                    "any declared tree after it that needs a walk wasn't measured either"
                ),
                "{text}"
            );
            assert!(!text.contains("the declared trees after it"), "{text}");
        }
    }

    #[test]
    fn the_budget_names_the_whole_content_limit() {
        assert_eq!(recycle().content_limit(), 100);
    }
}
