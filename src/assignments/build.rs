//! Measuring build trees, and the marker that says this store prepared one.
//!
//! The store walks a declared build directory itself, because a build
//! tree is exactly what a listed path set can't cover. The bound judges
//! allocated bytes — `st_blocks * 512` over the directory and everything
//! in it — since that's what the disk spent, and the apparent size of
//! regular files rides beside it so a sparse file's claim stays visible.
//! Hardlinks deduplicate by device and inode across every declared
//! directory, because cargo link-copies its final binaries out of
//! `deps/` and charging those blocks twice would punish an ordinary
//! build. Symlinks aren't followed: a link that resolves inside its own
//! tree counts as the link itself, since its target already counts at
//! its real name, while a link resolving outside is a named problem,
//! because bytes parked elsewhere shouldn't pass a bound by pointing at
//! them.

use super::walk::{SectionKind, WalkBudget, WalkLimits};
use super::*;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) const BUILD_MARKER: &str = ".mb-assignment-build-output.json";

/// One directory as the filesystem left it: the measurement a check
/// records, the problems that keep it from passing, and the metadata
/// digest a recycle plan covers. The digest deliberately doesn't hash
/// file contents the way an allocation's does. Build output is
/// regenerable, a plan runs under the store lock, and reading a
/// two-gigabyte target twice to prove nobody touched a file the
/// coordinator is about to delete would hold every claim on the store
/// for the duration. Identity, size, blocks, and modification time for
/// every entry, plus the marker's own bytes, catch the changes that
/// matter here; a same-size swap that also restores the timestamp is
/// inside the same-user caveat the rest of recycling already carries.
pub(super) struct BuildWalk {
    pub measurement: BuildDirectoryMeasurement,
    pub problems: Vec<String>,
    pub digest: Option<String>,
    /// Why no plan can cover this tree, when it can't. A FIFO measures
    /// fine by `lstat` and still keeps recycling from claiming it
    /// understood everything it would remove.
    pub uncoverable: Vec<String>,
}

impl BuildWalk {
    /// A present tree nobody measured. Its zero allocated bytes would pass
    /// for a measurement, so the note says what happened instead, in one
    /// spelling whether the plan chose not to walk the tree or the budget
    /// turned its listing away.
    fn not_measured(declared: &str, problems: Vec<String>, why: &str) -> Self {
        let mut skipped = measurement(declared, true);
        skipped.notes.push(format!("not measured: {why}"));
        Self {
            measurement: skipped,
            problems,
            digest: None,
            uncoverable: Vec::new(),
        }
    }

    /// A present tree the plan chose not to walk, because it keeps the tree
    /// whatever it holds and a walk could only spend the section the trees
    /// after it share. The measurement says so instead of passing for zero.
    pub(super) fn unwalked(declared: &str) -> Self {
        Self::not_measured(
            declared,
            Vec::new(),
            "the plan keeps it whatever it holds, so walking it could only spend the section the trees after it share",
        )
    }
}

fn allocated(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks().saturating_mul(512)
    }
    #[cfg(not(unix))]
    {
        // No portable block count exists, so the apparent size is the
        // honest fallback rather than a guessed block size.
        meta.len()
    }
}

fn identity(meta: &fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

fn stamp(meta: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!("{}.{}", meta.mtime(), meta.mtime_nsec())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        String::new()
    }
}

fn measurement(path: &str, present: bool) -> BuildDirectoryMeasurement {
    BuildDirectoryMeasurement {
        path: path.to_owned(),
        present,
        allocated_bytes: 0,
        apparent_bytes: 0,
        notes: Vec::new(),
        extra: Default::default(),
    }
}

/// Walk one declared directory under a canonical worktree root. `seen`
/// carries hardlinked inodes across directories, in declared order, so
/// a file linked into two trees counts in the first and the total stays
/// the disk's actual spend. `budget` is the section's, shared with every
/// other walk it makes, and a walk it refuses stops with a named problem
/// instead of running on under the store lock.
pub(super) fn walk_build_directory(
    root: &Path,
    declared: &str,
    seen: &mut BTreeSet<(u64, u64)>,
    budget: &mut WalkBudget,
) -> BuildWalk {
    walk_build_directory_between(root, declared, seen, budget, &mut || {})
}

/// The walk, with a seam between its two passes so a test can grow the
/// tree at exactly the moment a single pass would miss it.
///
/// One pass lists every directory and stats afterwards, so a file added
/// mid-walk, or grown after its stat, passed a bound it had already
/// broken. Two passes that must agree close that: the second listing sees
/// the new entry and the second stat sees the new size. What they can't
/// do is make the measurement atomic — a tree that changes after the
/// second pass, or swaps a file for one with the same size, blocks, and
/// timestamp, still reads as settled — and the README says so plainly
/// instead of promising a settled tree nobody froze.
pub(super) fn walk_build_directory_between(
    root: &Path,
    declared: &str,
    seen: &mut BTreeSet<(u64, u64)>,
    budget: &mut WalkBudget,
    between: &mut dyn FnMut(),
) -> BuildWalk {
    if let Some(problem) = lexical_path_problem("build directory", declared, false) {
        // Facts an older binary captured, or a resealed event, can name a
        // tree the door would never have accepted. Joining an absolute
        // path would measure outside the worktree as if it belonged here.
        return BuildWalk {
            measurement: measurement(declared, true),
            problems: vec![format!("build-output: {problem}")],
            digest: None,
            uncoverable: Vec::new(),
        };
    }
    budget.begin_tree();
    let initial = seen.clone();
    let mut first_seen = initial.clone();
    let refused_before = budget.refusals();
    let first = walk_build_directory_once(root, declared, &mut first_seen, budget);
    // Both passes spend the budget, since both do the work. A pass the
    // budget turned away says so as itself: comparing one that finished
    // with one that was cut off would report a tree that moved when it
    // didn't. The count is taken against this walk's start, because a
    // refusal an earlier tree met says nothing about this one.
    if budget.refusals() != refused_before {
        return first;
    }
    // The first listing finished, so the section knows what this tree
    // costs per pass, and a second pass it turns away can say whether the
    // tree fits a section of its own or never could.
    budget.tree_listed(2);
    between();
    let mut second_seen = initial;
    let mut second = walk_build_directory_once(root, declared, &mut second_seen, budget);
    if budget.refusals() != refused_before {
        return second;
    }
    *seen = second_seen;
    if first.measurement != second.measurement
        || first.problems != second.problems
        || first.uncoverable != second.uncoverable
        || first.digest != second.digest
    {
        second.problems.push(format!(
            "build-output: {declared} changed while it was being measured, so rerun the check on a settled tree rather than trusting either pass"
        ));
        second.digest = None;
    }
    second
}

fn walk_build_directory_once(
    root: &Path,
    declared: &str,
    seen: &mut BTreeSet<(u64, u64)>,
    budget: &mut WalkBudget,
) -> BuildWalk {
    let dir = root.join(declared);
    let root_meta = match fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut gone = measurement(declared, false);
            gone.notes.push(format!(
                "{declared} doesn't exist, so it counts 0 allocated bytes; the absence is recorded rather than passed over"
            ));
            return BuildWalk {
                measurement: gone,
                problems: Vec::new(),
                digest: None,
                uncoverable: Vec::new(),
            };
        }
        Err(error) => {
            return BuildWalk {
                measurement: measurement(declared, true),
                problems: vec![format!(
                    "build-output: {declared} couldn't be measured ({error})"
                )],
                digest: None,
                uncoverable: Vec::new(),
            };
        }
        Ok(meta) => meta,
    };
    if root_meta.file_type().is_symlink() {
        let mut linked = measurement(declared, true);
        linked.allocated_bytes = allocated(&root_meta);
        return BuildWalk {
            measurement: linked,
            problems: vec![format!(
                "build-output: {declared} is a symlink, so the tree behind it isn't the declared directory and wasn't measured or followed"
            )],
            digest: None,
            uncoverable: Vec::new(),
        };
    }
    if !root_meta.is_dir() {
        return BuildWalk {
            measurement: measurement(declared, true),
            problems: vec![format!(
                "build-output: {declared} isn't a directory, so it can't be the declared build tree"
            )],
            digest: None,
            uncoverable: Vec::new(),
        };
    }
    // Equality, not containment: an ancestor link can land the tree
    // somewhere else inside the worktree, and that somewhere else is
    // still not the directory the dispatch declared.
    if dir.canonicalize().ok().as_deref() != Some(dir.as_path()) {
        return BuildWalk {
            measurement: measurement(declared, true),
            problems: vec![format!(
                "build-output: {declared} doesn't resolve to exactly its own place under the worktree root {}, so a link on the way there moved it and it wasn't measured",
                root.display()
            )],
            digest: None,
            uncoverable: Vec::new(),
        };
    }

    let mut measured = measurement(declared, true);
    let mut problems = Vec::new();
    let mut uncoverable = Vec::new();
    let mut lines = vec![format!(
        "dir . {:?} {} {}",
        identity(&root_meta),
        allocated(&root_meta),
        stamp(&root_meta)
    )];
    measured.allocated_bytes = allocated(&root_meta);
    let (mut links, mut hardlinks, mut sparse) = (0u64, 0u64, 0u64);

    let mut stack = vec![dir.clone()];
    let mut found: Vec<PathBuf> = Vec::new();
    while let Some(current) = stack.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) => {
                problems.push(format!(
                    "build-output: {} couldn't be listed while measuring {declared} ({error}), so the measurement is incomplete",
                    current.display()
                ));
                continue;
            }
        };
        for entry in entries {
            if let Err(refusal) = budget.visit(1) {
                // The listing stopped, so the zero here isn't a measurement,
                // and it says so the way a tree the plan never walked does.
                return BuildWalk::not_measured(
                    declared,
                    vec![format!(
                        "build-output: {declared} couldn't be fully measured, so the measurement stops there: {refusal}"
                    )],
                    "the section's entry budget turned its listing away, so the zero allocated bytes recorded here isn't what the tree holds",
                );
            }
            match entry {
                Ok(entry) => {
                    let path = entry.path();
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        stack.push(path.clone());
                    }
                    found.push(path);
                }
                Err(error) => problems.push(format!(
                    "build-output: an entry of {} couldn't be read while measuring {declared} ({error}), so the measurement is incomplete",
                    current.display()
                )),
            }
        }
    }
    found.sort();
    for path in found {
        let relative = path
            .strip_prefix(&dir)
            .unwrap_or(&path)
            .display()
            .to_string();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) => {
                problems.push(format!(
                    "build-output: {declared}/{relative} changed while it was being measured ({error}), so rerun the check on a settled tree"
                ));
                continue;
            }
        };
        let blocks = allocated(&meta);
        if meta.file_type().is_symlink() {
            links += 1;
            measured.allocated_bytes = measured.allocated_bytes.saturating_add(blocks);
            let target = fs::read_link(&path)
                .map(|target| target.display().to_string())
                .unwrap_or_default();
            lines.push(format!(
                "symlink {relative} {:?} {blocks} {} -> {target}",
                identity(&meta),
                stamp(&meta)
            ));
            // A broken link points at nothing and hides nothing. A link
            // resolving outside its own tree is the escape hatch this
            // check exists to close, so it fails by name instead of
            // counting a few bytes of link for a tree parked elsewhere.
            if let Ok(resolved) = path.canonicalize() {
                if !resolved.starts_with(&dir) {
                    problems.push(format!(
                        "build-output: {declared}/{relative} is a symlink to {}, outside the declared build directory, so the bytes behind it would escape the bound",
                        resolved.display()
                    ));
                }
            }
        } else if meta.is_dir() {
            measured.allocated_bytes = measured.allocated_bytes.saturating_add(blocks);
            lines.push(format!(
                "dir {relative} {:?} {blocks} {}",
                identity(&meta),
                stamp(&meta)
            ));
        } else if meta.is_file() {
            // The marker's bytes join the digest, because the marker is
            // the ownership claim itself and its metadata alone wouldn't
            // show a rewritten binding.
            let marker = if relative == BUILD_MARKER {
                fs::read(&path)
                    .map(|bytes| sha256_hex(&bytes))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            lines.push(format!(
                "file {relative} {:?} {} {blocks} {} {marker}",
                identity(&meta),
                meta.len(),
                stamp(&meta)
            ));
            if let Some(inode) = identity(&meta) {
                if seen.contains(&inode) {
                    hardlinks += 1;
                    continue;
                }
                seen.insert(inode);
            }
            measured.allocated_bytes = measured.allocated_bytes.saturating_add(blocks);
            measured.apparent_bytes = measured.apparent_bytes.saturating_add(meta.len());
            if meta.len() > blocks.saturating_add(512) {
                sparse += 1;
            }
        } else {
            measured.allocated_bytes = measured.allocated_bytes.saturating_add(blocks);
            uncoverable.push(format!(
                "{declared}/{relative} isn't a file, directory, or symlink, so a recycle plan can't cover it"
            ));
            lines.push(format!(
                "special {relative} {:?} {blocks} {}",
                identity(&meta),
                stamp(&meta)
            ));
        }
    }
    let count = |n: u64, one: &str, many: &str| {
        if n == 1 {
            format!("1 {one}")
        } else {
            format!("{n} {many}")
        }
    };
    if links > 0 {
        measured.notes.push(format!(
            "{} counted as the link itself and not followed",
            count(links, "symlink", "symlinks")
        ));
    }
    if hardlinks > 0 {
        measured.notes.push(format!(
            "{} already counted at another name, so those blocks count once",
            count(hardlinks, "hardlinked file", "hardlinked files")
        ));
    }
    if sparse > 0 {
        measured.notes.push(format!(
            "{} sparse or compressed, with an apparent size ahead of the blocks spent",
            count(sparse, "file", "files")
        ));
    }
    let digest = problems
        .is_empty()
        .then(|| sha256_hex(lines.join("\n").as_bytes()));
    BuildWalk {
        measurement: measured,
        problems,
        digest,
        uncoverable,
    }
}

/// Every declared tree, measured in declared order, plus the problems
/// that keep the check from passing. The over-bound line comes from the
/// same function the finish door rejudges with, so a check and a finish
/// never disagree about the numbers.
pub(super) fn measure_build_output(
    root: &Path,
    build: &BuildOutput,
    limits: WalkLimits,
) -> (BuildOutputCheck, Vec<String>) {
    // One budget for every declared directory: the finish door holds the
    // store lock through this walk, and how many trees a dispatch declares
    // is the caller's choice, not a bound.
    let mut budget = WalkBudget::new(limits, SectionKind::Measure);
    let mut seen = BTreeSet::new();
    let mut directories = Vec::new();
    let mut problems = Vec::new();
    for directory in &build.directories {
        let walk = walk_build_directory(root, &directory.path, &mut seen, &mut budget);
        problems.extend(walk.problems);
        // Uncoverable entries measure honestly and only block recycling,
        // so they ride as a note here rather than failing a bound the
        // tree actually satisfied.
        let mut measured = walk.measurement;
        measured.notes.extend(walk.uncoverable);
        directories.push(measured);
    }
    let check = BuildOutputCheck {
        allocated_bytes: directories
            .iter()
            .fold(0u64, |total, d| total.saturating_add(d.allocated_bytes)),
        directories,
        byte_bound: build.byte_bound,
        extra: Default::default(),
    };
    if check.allocated_bytes > build.byte_bound {
        problems.push(build_over_bound(&check));
    }
    (check, problems)
}

/// The marker a prepared build directory carries. Unkeyed, like an
/// allocation's, because actors share a user and this isn't a security
/// boundary: what it stops is guessing ownership from the ids alone, and
/// two stores in one worktree owning each other's targets.
pub(super) fn build_marker_value(config: &Config, id: &AssignmentId, path: &str) -> Value {
    serde_json::json!({
        "schema": "mb-assignment-build-output/1",
        "assignment_id": id.as_str(),
        "directory": path,
        "partition": config.partition.as_str(),
        "binding": sha256_hex(format!(
            "mb-assignment-build-output/1\0{}\0{}\0{}\0{}",
            config.store_identity(), config.partition, id, path
        ).as_bytes()),
    })
}

pub(super) fn has_own_build_marker(
    dir: &Path,
    config: &Config,
    id: &AssignmentId,
    path: &str,
) -> bool {
    let marker = dir.join(BUILD_MARKER);
    if !fs::symlink_metadata(&marker).is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    fs::read_to_string(&marker)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|value| value == build_marker_value(config, id, path))
}
