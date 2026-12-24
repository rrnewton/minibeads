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
//! Three sections run under it, each with a fresh budget of
//! [`WalkLimits::SECTION`]:
//!
//! - a recycle's plan, which reads every allocation and build tree the
//!   assignment declares;
//! - the recheck inside executing a recycle, which reads the ones the plan
//!   chose to remove, a subset, so it can only spend less than the plan did
//!   and reproduces the plan's digests exactly; and
//! - the finish door's measurement of the declared build trees.
//!
//! Removal needs no budget of its own: only a tree a walk covered within
//! its budget is ever removed, so deleting it costs no more entries than
//! the walk visited.
//!
//! What a spent budget means is the same everywhere: the tree isn't
//! covered, and unsure data is kept by name. An entry is counted for every
//! physical visit, so a build tree, which is listed twice to catch growth
//! during its own measurement, spends twice its size.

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

/// A section's remaining budget. Spending is sticky: once a walk has been
/// refused, every later walk in the section is refused too, so a section
/// that ran out can't be topped up by the trees that happen to come after.
#[derive(Debug)]
pub(super) struct WalkBudget {
    limits: WalkLimits,
    entries_left: u64,
    content_left: u64,
    spent_out: bool,
}

/// Why a walk was refused more work, in words a plan can print.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WalkRefusal {
    Entries { limit: u64 },
    Content { limit: u64 },
}

impl fmt::Display for WalkRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entries { limit } => write!(
                f,
                "the section's entry budget ({limit} entries, shared by every allocation and build tree it reads) ran out, so the walk stops here rather than running without bound under the store lock"
            ),
            Self::Content { limit } => write!(
                f,
                "its contents would take the section past its content budget ({limit} bytes, shared by every allocation it reads), so the walk stops here rather than hashing without bound under the store lock"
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
            spent_out: false,
        }
    }

    /// Count `count` entries visited. Refused when fewer than that remain,
    /// and nothing is taken from a refused request.
    pub(super) fn visit(&mut self, count: u64) -> Result<(), WalkRefusal> {
        if self.spent_out || count > self.entries_left {
            self.spent_out = true;
            return Err(WalkRefusal::Entries {
                limit: self.limits.entries,
            });
        }
        self.entries_left -= count;
        Ok(())
    }

    /// Count `bytes` of file content about to be hashed, checked before any
    /// read starts.
    pub(super) fn hash(&mut self, bytes: u64) -> Result<(), WalkRefusal> {
        if self.spent_out || bytes > self.content_left {
            self.spent_out = true;
            return Err(WalkRefusal::Content {
                limit: self.limits.content_bytes,
            });
        }
        self.content_left -= bytes;
        Ok(())
    }

    /// Whether any request has been refused, which is what tells a caller
    /// that two passes over one tree disagree because the section ran out
    /// and not because the tree moved.
    pub(super) fn spent_out(&self) -> bool {
        self.spent_out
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
    fn a_refused_request_takes_nothing_and_the_refusal_sticks() {
        let mut budget = WalkBudget::new(SMALL);
        assert!(budget.visit(6).is_ok());
        assert!(!budget.spent_out());
        assert_eq!(budget.visit(5), Err(WalkRefusal::Entries { limit: 10 }));
        assert!(budget.spent_out());
        // Four entries were left, but a section that ran out stays out, so
        // a small tree that follows a big one isn't walked.
        assert!(budget.visit(1).is_err());
        assert!(budget.hash(1).is_err());
    }

    #[test]
    fn entries_and_content_are_separate_allowances() {
        let mut budget = WalkBudget::new(SMALL);
        assert!(budget.visit(10).is_ok());
        assert!(budget.hash(100).is_ok());
        assert!(budget.visit(1).is_err());
        let mut budget = WalkBudget::new(SMALL);
        assert_eq!(budget.hash(101), Err(WalkRefusal::Content { limit: 100 }));
    }

    #[test]
    fn the_refusal_names_what_was_exhausted() {
        let entries = WalkRefusal::Entries { limit: 7 }.to_string();
        assert!(entries.contains("entry budget (7 entries"), "{entries}");
        let content = WalkRefusal::Content { limit: 9 }.to_string();
        assert!(content.contains("content budget (9 bytes"), "{content}");
    }
}
