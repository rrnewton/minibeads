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
//! the trees behind it their turn:
//!
//! - A refusal takes nothing and doesn't stick. A request that doesn't fit
//!   what is left is turned away and the section carries on, so a smaller
//!   tree behind it is still covered. The bound holds anyway, because what
//!   is spent never passes the limits, whether or not requests were refused.
//! - A tree's content is charged once, before any of it is read, from the
//!   sizes the walk already classified. A tree whose contents don't fit is
//!   refused having read nothing and spent nothing, however its bytes are
//!   spread across files. A 2,100 MiB first allocation used to put every
//!   allocation after it out of the section, recycle after recycle.
//! - A tree that is skipped costs nothing. The recycle plan doesn't walk an
//!   allocation it is keeping whatever its contents say (the assignment
//!   isn't finished, it is pinned, its marker is missing), because the walk
//!   can't change that answer and would spend the neighbours' section on it.
//!
//! One case stays as it was, on purpose: an entry-heavy tree has done its
//! listing by the time it is refused, so that work is charged, and a tree
//! that is bigger than the whole entry budget uses the section up and keeps
//! the trees behind it, recycle after recycle, until a person clears it.
//! It is named as bigger than the whole budget, so the cause is read off
//! the plan. Capping what a tree may spend while others wait would stop
//! that, and would also stop two honest trees that are each over half the
//! section from ever recycling, where today they go one per recycle.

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

/// A section's remaining budget. What is bounded is what gets spent: a
/// refused request takes nothing and leaves the budget as it was.
#[derive(Debug)]
pub(super) struct WalkBudget {
    limits: WalkLimits,
    entries_left: u64,
    content_left: u64,
    /// What the section had left when the tree being walked began, which
    /// is what tells a refusal whether the tree is bigger than any section.
    tree_start_entries: u64,
    refusals: u64,
}

/// Why a walk was refused more work, in words a plan can print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WalkRefusal {
    /// The section has fewer entries left than the walk asked for. When the
    /// tree began with the whole section and still ran out, it is bigger
    /// than any section and no recycle will cover it.
    Entries { limit: u64, fits_alone: bool },
    /// The tree's contents don't fit what the section has left. When they
    /// wouldn't fit a fresh section either, no recycle will ever cover it.
    Content { limit: u64, fits_alone: bool },
}

impl fmt::Display for WalkRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entries {
                limit,
                fits_alone: true,
            } => write!(
                f,
                "the section's entry budget ({limit} entries, shared by every allocation and build tree it reads) ran out while it was walked, after the trees before it spent theirs, so the walk stops here rather than running without bound under the store lock; a recycle after those have gone has the room"
            ),
            Self::Entries {
                limit,
                fits_alone: false,
            } => write!(
                f,
                "it is bigger than the whole entry budget ({limit} entries for a section, a build tree counted twice), so no recycle will cover it: it stays kept until a person clears it or it shrinks, and because listing it used up the section, the trees after it wait for that too"
            ),
            Self::Content {
                limit,
                fits_alone: true,
            } => write!(
                f,
                "its contents would take the section past its content budget ({limit} bytes, shared by every allocation it reads), so none of it is read and the trees after it are unaffected; a recycle after the others have gone has the room"
            ),
            Self::Content {
                limit,
                fits_alone: false,
            } => write!(
                f,
                "its contents are bigger than the whole content budget ({limit} bytes for a section), so no recycle will cover it: none of it is read, the trees after it are unaffected, and it stays kept until a person clears it or it shrinks"
            ),
        }
    }
}

impl WalkBudget {
    pub(super) fn new(limits: WalkLimits) -> Self {
        Self {
            limits,
            entries_left: limits.entries,
            content_left: limits.content_bytes,
            tree_start_entries: limits.entries,
            refusals: 0,
        }
    }

    /// Mark the start of one tree's walk, however many passes it makes. It
    /// takes nothing: it only remembers what the section had left, so a
    /// refusal can say whether the tree began with all of it.
    pub(super) fn begin_tree(&mut self) {
        self.tree_start_entries = self.entries_left;
    }

    /// Count `count` entries visited. Refused when fewer than that remain,
    /// and nothing is taken from a refused request.
    pub(super) fn visit(&mut self, count: u64) -> Result<(), WalkRefusal> {
        if count > self.entries_left {
            self.refusals += 1;
            return Err(WalkRefusal::Entries {
                limit: self.limits.entries,
                fits_alone: self.tree_start_entries < self.limits.entries,
            });
        }
        self.entries_left -= count;
        Ok(())
    }

    /// Count `bytes` of file content about to be hashed, checked before any
    /// read starts. A refusal costs nothing: no bytes were read, so none are
    /// charged, and later requests that do fit are still granted.
    pub(super) fn hash(&mut self, bytes: u64) -> Result<(), WalkRefusal> {
        if bytes > self.content_left {
            self.refusals += 1;
            return Err(WalkRefusal::Content {
                limit: self.limits.content_bytes,
                fits_alone: bytes <= self.limits.content_bytes,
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

    #[test]
    fn a_refused_request_takes_nothing_and_doesnt_stick() {
        let mut budget = WalkBudget::new(SMALL);
        assert!(budget.visit(6).is_ok());
        assert_eq!(budget.refusals(), 0);
        assert_eq!(
            budget.visit(5),
            Err(WalkRefusal::Entries {
                limit: 10,
                fits_alone: false
            })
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
        let mut budget = WalkBudget::new(SMALL);
        assert!(budget.visit(10).is_ok());
        assert!(budget.hash(100).is_ok());
        assert!(budget.visit(1).is_err());
        assert!(budget.hash(1).is_err());
        let mut budget = WalkBudget::new(SMALL);
        assert_eq!(
            budget.hash(101),
            Err(WalkRefusal::Content {
                limit: 100,
                fits_alone: false
            })
        );
        // Content refused doesn't touch the entries.
        assert!(budget.visit(10).is_ok());
    }

    #[test]
    fn refusing_content_costs_nothing_and_leaves_the_rest_of_the_section() {
        let mut budget = WalkBudget::new(SMALL);
        // A first tree too big for the whole section, then a second that
        // fits: the staging that starved the second one.
        assert_eq!(
            budget.hash(210),
            Err(WalkRefusal::Content {
                limit: 100,
                fits_alone: false
            })
        );
        assert!(budget.hash(100).is_ok(), "the refusal spent nothing");
        // A tree that fits the section but not what earlier trees left says
        // so, because a recycle after they've gone will cover it.
        let mut budget = WalkBudget::new(SMALL);
        assert!(budget.hash(60).is_ok());
        assert_eq!(
            budget.hash(60),
            Err(WalkRefusal::Content {
                limit: 100,
                fits_alone: true
            })
        );
        assert!(budget.hash(40).is_ok(), "and what was left is still there");
        assert!(budget.hash(1).is_err());
    }

    #[test]
    fn an_entry_refusal_says_whether_the_tree_began_with_the_whole_section() {
        let mut budget = WalkBudget::new(SMALL);
        // A tree that begins with the whole section and runs it out is
        // bigger than any section.
        budget.begin_tree();
        assert!(budget.visit(10).is_ok());
        assert_eq!(
            budget.visit(1),
            Err(WalkRefusal::Entries {
                limit: 10,
                fits_alone: false
            })
        );
        // One that begins after others spent theirs may fit a fresh one.
        let mut budget = WalkBudget::new(SMALL);
        budget.begin_tree();
        assert!(budget.visit(6).is_ok());
        budget.begin_tree();
        assert!(budget.visit(4).is_ok());
        assert_eq!(
            budget.visit(1),
            Err(WalkRefusal::Entries {
                limit: 10,
                fits_alone: true
            })
        );
    }

    #[test]
    fn spending_never_passes_the_limits_however_requests_are_refused() {
        // The bound is on what is spent, so a refused request can't push a
        // section past it and a run of refusals can't use it up.
        let mut budget = WalkBudget::new(SMALL);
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
    fn the_refusal_names_what_was_exhausted() {
        let entries = WalkRefusal::Entries {
            limit: 7,
            fits_alone: true,
        }
        .to_string();
        assert!(entries.contains("entry budget (7 entries"), "{entries}");
        assert!(entries.contains("after the trees before it"), "{entries}");
        let oversize_entries = WalkRefusal::Entries {
            limit: 7,
            fits_alone: false,
        }
        .to_string();
        assert!(
            oversize_entries.contains("entry budget (7 entries"),
            "{oversize_entries}"
        );
        assert!(
            oversize_entries.contains("no recycle will cover it"),
            "{oversize_entries}"
        );
        let content = WalkRefusal::Content {
            limit: 9,
            fits_alone: true,
        }
        .to_string();
        assert!(content.contains("content budget (9 bytes"), "{content}");
        assert!(
            content.contains("trees after it are unaffected"),
            "{content}"
        );
        let oversize = WalkRefusal::Content {
            limit: 9,
            fits_alone: false,
        }
        .to_string();
        assert!(oversize.contains("content budget (9 bytes"), "{oversize}");
        assert!(oversize.contains("no recycle will cover it"), "{oversize}");
    }
}
