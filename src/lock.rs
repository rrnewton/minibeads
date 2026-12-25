use anyhow::{Context, Result};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a waiter gives a live holder before it reports that something
/// is wrong. The wait is measured in elapsed time, so the time a poll spends
/// inside its own attempt counts too.
///
/// It is sized from the longest section a caller runs under the lock, and
/// that section's walking is budgeted rather than guessed at. The assignment
/// store walks scratch allocations and build trees under the lock (a
/// recycle's plan, the recheck inside executing one, and the check-writable
/// and finish doors' measurements), and each of those spends one shared
/// budget of a million entries and 2 GiB of hashed content however many
/// trees an assignment declares (`assignments::walk`). A recycle makes two
/// such walks and then removes only what they covered. A few fixed costs sit
/// outside any budget (an absent tree, the writable paths a caller lists,
/// loading the journal), and this sizing doesn't price them. At the rates in the assignment README (about 20
/// microseconds an entry, 100 MiB/s of hashing on a cold disk) that is about
/// 100 seconds at the bound, and 120 is that with a margin. A section that
/// finishes inside its budget on a faster disk takes far less, and dead
/// holders never wait at all: a stale lock is reclaimed on the first attempt
/// that finds it.
///
/// So a timeout is not proof that the holder is hung. A recycle of work at the
/// bound on a disk slower than those rates can outlast the wait while doing
/// exactly what it should. The failure is safe to retry (nothing was written,
/// and the CLI exits 69 for it), which is the answer a caller gets while that
/// work finishes; the budget keeps it from being the answer for minutes.
///
/// `MB_LOCK_WAIT_MS` replaces it for one process, which is how tests and
/// operators ask for a shorter or longer wait.
const DEFAULT_WAIT: Duration = Duration::from_secs(120);

/// The default wait, for the assignment store's test that prices its
/// bounded sections against it.
#[cfg(test)]
pub(crate) fn default_wait() -> Duration {
    DEFAULT_WAIT
}
const WAIT_ENV: &str = "MB_LOCK_WAIT_MS";
const INITIAL_BACKOFF_MS: u64 = 5;
/// Poll at least this often. Exponential sleeps that grow to seconds miss
/// releases on a hot machine, so short-lived holders behind a crowd of
/// contenders turned into lock timeouts even when the lock sat free.
const MAX_BACKOFF_MS: u64 = 50;
/// How long an empty or unreadable lock gets the benefit of the doubt. This
/// code links a fully written file into place, so it never creates one, but
/// an older mb writes its PID a moment after its O_EXCL create. Past the
/// grace the writer died in that window, and the file stops wedging the
/// store. An older mb paused between its create and its write for longer
/// than this loses the file to a newcomer and then writes its PID into an
/// unlinked inode, so the grace is generous: a pause of seconds is possible
/// on a loaded host, while the window it covers only matters when an older
/// binary crashed exactly there.
const INVALID_GRACE: Duration = Duration::from_secs(30);
/// The name a holder's staged file keeps for as long as it holds the lock.
/// The `.mb-write-` prefix is what the store's `.gitignore` already hides.
const HOLDER_PREFIX: &str = ".mb-write-lock-holder-";

/// The lock is busy or being reclaimed, as opposed to broken. Waiters retry
/// contention until their budget runs out and report anything else at once,
/// because a permission error doesn't clear by waiting two minutes.
#[derive(Debug)]
struct Contended(String);

impl fmt::Display for Contended {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Contended {}

/// The wait elapsed with a live holder still there. Nothing was written, so
/// the same operation is safe to retry, and the CLI gives this its own exit
/// code (69, "store busy") so a caller can tell it from a failure that
/// retrying won't change.
#[derive(Debug)]
pub struct LockTimeout(pub String);

impl fmt::Display for LockTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LockTimeout {}

/// The exit status for a lock wait that elapsed (`EX_UNAVAILABLE`). It is
/// not 75, which `report --kind finished` already uses for a refused finish
/// that prints its projection.
pub const BUSY_EXIT_CODE: i32 = 69;

fn contended(reason: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(Contended(reason.into()))
}

/// Whether a failure that isn't contention might clear on a retry. I/O
/// errors do unless they name something waiting won't change.
fn is_transient(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    let Some(io) = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<std::io::Error>())
    else {
        return false;
    };
    if matches!(
        io.kind(),
        ErrorKind::PermissionDenied
            | ErrorKind::NotFound
            | ErrorKind::InvalidInput
            | ErrorKind::Unsupported
    ) {
        return false;
    }
    #[cfg(unix)]
    if matches!(
        io.raw_os_error(),
        Some(
            libc::EROFS
                | libc::ENOSPC
                | libc::ENOTDIR
                | libc::EISDIR
                | libc::EDQUOT
                | libc::ELOOP
                | libc::ENAMETOOLONG
        )
    ) {
        return false;
    }
    true
}

fn wait_budget() -> Duration {
    wait_budget_from(std::env::var(WAIT_ENV).ok().as_deref())
}

/// The wait for an override of `MB_LOCK_WAIT_MS` (milliseconds), or the
/// default when there is none or it isn't a number.
fn wait_budget_from(override_ms: Option<&str>) -> Duration {
    override_ms
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_WAIT)
}

pub struct Lock {
    lock_path: PathBuf,
    /// Exact bytes this holder wrote. They are the bare PID line an older
    /// mb parses, so they don't tell two holders in one process apart; the
    /// inode does, and Drop checks both.
    content: String,
    /// The staged file this holder keeps as a second name for the lock's
    /// inode. Its name carries the holder's identity (see `HolderIdentity`).
    holder_path: PathBuf,
    /// The staged file, kept open: it is the lock's inode, and Drop takes the
    /// same `flock` examiners take before it releases, so a release and a
    /// reclaim of one lock can never overlap.
    #[cfg(unix)]
    file: File,
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
}

impl Lock {
    /// Acquire a coarse-grained lock on the beads directory
    pub fn acquire(beads_dir: &Path) -> Result<Self> {
        Self::acquire_with_recovery(beads_dir, true)
    }

    pub(crate) fn acquire_without_recovery(beads_dir: &Path) -> Result<Self> {
        Self::acquire_with_recovery(beads_dir, false)
    }

    fn acquire_with_recovery(beads_dir: &Path, recover: bool) -> Result<Self> {
        Self::acquire_within(beads_dir, recover, wait_budget())
    }

    fn acquire_within(beads_dir: &Path, recover: bool, budget: Duration) -> Result<Self> {
        let lock_path = beads_dir.join("minibeads.lock");
        let pid = std::process::id();

        let started = Instant::now();
        let mut backoff = INITIAL_BACKOFF_MS;

        loop {
            match try_acquire_lock(&lock_path, pid) {
                Ok(lock) => {
                    if recover {
                        crate::transaction::recover(beads_dir)?;
                    } else {
                        anyhow::ensure!(
                            !beads_dir.join(crate::transaction::JOURNAL).exists(),
                            "Pending transaction requires recovery; rerun without --readonly"
                        );
                    }
                    return Ok(lock);
                }
                Err(e) => {
                    let contended = e.downcast_ref::<Contended>().is_some();
                    // The old waiter retried every error for its whole
                    // budget, which hid I/O races between examiners and
                    // releasing holders. A permanent failure (no such
                    // directory, a permission or read-only error) reports at
                    // once; everything else is retried like contention.
                    if !contended && !is_transient(&e) {
                        return Err(e).context("Failed to acquire lock");
                    }
                    let elapsed = started.elapsed();
                    if elapsed >= budget {
                        if !contended {
                            return Err(e).context(format!(
                                "Failed to acquire lock after {}ms",
                                elapsed.as_millis()
                            ));
                        }
                        return Err(anyhow::Error::new(LockTimeout(format!(
                            "Failed to acquire lock after {}ms: {e}; a live holder has had the whole wait, so it is hung or doing unusually long work, and nothing was written, so the same operation is safe to retry ({WAIT_ENV} sets the wait in milliseconds)",
                            elapsed.as_millis()
                        ))));
                    }
                    thread::sleep(Duration::from_millis(backoff).min(budget - elapsed));
                    backoff = (backoff * 2).min(MAX_BACKOFF_MS);
                }
            }
        }
    }

    /// Release the lock
    #[allow(dead_code)]
    pub fn release(self) -> Result<()> {
        // Lock is released in Drop, but we provide explicit method too
        drop(self);
        Ok(())
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Hold the same flock an examiner takes while we release. An
        // examiner judges and removes a lock under that flock, and the
        // judgment "nobody here holds this inode" is only safe if a live
        // holder can't finish releasing in the middle of it and let a
        // successor link a new file that the examiner's removal then hits.
        // A bounded try, not a wait: an examiner stopped while holding the
        // flock mustn't hold a finished critical section hostage, and past
        // the bound the release proceeds as it always did.
        #[cfg(unix)]
        let _flock = FlockGuard::try_for(&self.file, Duration::from_secs(2));
        // Remove only the lock we created. If the file was reclaimed or
        // replaced while we worked, deleting whatever sits there now would
        // unlock somebody else's critical section. Our own second name goes
        // either way, and last: while it exists nobody else can be handed
        // our inode, so the inode check above can't be fooled by reuse.
        if fs::read_to_string(&self.lock_path).is_ok_and(|content| content == self.content)
            && identity_matches(&self.lock_path, self)
        {
            let _ = fs::remove_file(&self.lock_path);
        }
        let _ = fs::remove_file(&self.holder_path);
        #[cfg(unix)]
        if let Some(inode) = self.identity {
            note_released(inode);
        }
    }
}

/// An exclusive `flock` that is released when the guard drops, or never
/// taken when the bound runs out.
#[cfg(unix)]
struct FlockGuard<'a>(Option<&'a File>);

#[cfg(unix)]
impl<'a> FlockGuard<'a> {
    fn try_for(file: &'a File, bound: Duration) -> Self {
        use std::os::unix::io::AsRawFd;
        let started = Instant::now();
        loop {
            // SAFETY: the descriptor is open for as long as `file` is borrowed.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Self(Some(file));
            }
            if started.elapsed() >= bound {
                return Self(None);
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(unix)]
impl Drop for FlockGuard<'_> {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        if let Some(file) = self.0 {
            // SAFETY: as above; unlocking a descriptor we locked.
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}

#[cfg(unix)]
fn identity_matches(path: &Path, lock: &Lock) -> bool {
    lock.identity
        .is_none_or(|identity| file_identity(path) == Some(identity))
}

#[cfg(not(unix))]
fn identity_matches(_path: &Path, _lock: &Lock) -> bool {
    true
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

fn fresh_token(pid: u32) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{pid:x}-{:x}-{nanos:x}",
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Who held a lock, in terms that survive PID reuse and reboots. A PID alone
/// can't tell a holder that died from an unrelated process that was later
/// handed the same number, so the lock also records when the holder's
/// process started and which boot it started in.
///
/// The record rides in the name of a second hard link to the lock's inode
/// rather than in the lock file, for two reasons. The lock file stays the
/// bare `pid` line an older mb parses, so an older binary can still read a
/// newer one's lock: it sees a live holder as live and reclaims a dead
/// holder's lock, where an extra token in the file would read as invalid to
/// it and wedge the store for good after a crash. And a name on the same
/// inode can't go stale: the inode can't be reused while the name exists, so
/// finding the name whose inode matches the lock names exactly the process
/// that linked it, with no window between the lock appearing and an
/// identity file being written.
///
/// A holder that has no identity (another platform, an older mb) is judged
/// by its PID alone, which is the old behavior.
#[derive(Clone, Debug, PartialEq, Eq)]
struct HolderIdentity {
    pid: u32,
    /// Kernel start time in clock ticks since boot, as `/proc` reports it.
    start: String,
    boot: String,
    /// The holder's PID namespace, or "0" when this platform can't say. A
    /// PID means something only inside the namespace that issued it.
    pidns: String,
}

impl HolderIdentity {
    fn current(pid: u32) -> Option<Self> {
        Some(Self {
            pid,
            start: process_stat(pid)?.start,
            boot: boot_id()?,
            pidns: current_pidns().unwrap_or_else(|| "0".to_owned()),
        })
    }

    fn file_name(&self, token: &str) -> String {
        format!(
            "{HOLDER_PREFIX}{}-{}-{}-{}-{token}",
            self.pid, self.start, self.boot, self.pidns
        )
    }

    fn parse(file_name: &str) -> Option<Self> {
        let rest = file_name.strip_prefix(HOLDER_PREFIX)?;
        let mut parts = rest.splitn(5, '-');
        let identity = Self {
            pid: parts.next()?.parse().ok()?,
            start: parts.next()?.to_owned(),
            boot: parts.next()?.to_owned(),
            pidns: parts.next()?.to_owned(),
        };
        parts.next()?;
        (!identity.start.is_empty() && !identity.boot.is_empty() && !identity.pidns.is_empty())
            .then_some(identity)
    }
}

struct ProcessStat {
    start: String,
    zombie: bool,
}

#[cfg(target_os = "linux")]
fn boot_id() -> Option<String> {
    let raw = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id: String = raw.trim().chars().filter(|c| *c != '-').collect();
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

#[cfg(not(target_os = "linux"))]
fn boot_id() -> Option<String> {
    None
}

/// The inode number of this process's PID namespace, from the link target
/// `pid:[4026531836]`.
#[cfg(target_os = "linux")]
fn current_pidns() -> Option<String> {
    let target = fs::read_link("/proc/self/ns/pid").ok()?;
    let digits: String = target
        .to_str()?
        .chars()
        .filter(|c| c.is_ascii_digit())
        .collect();
    (!digits.is_empty()).then_some(digits)
}

#[cfg(not(target_os = "linux"))]
fn current_pidns() -> Option<String> {
    None
}

/// The locks this process holds right now, by inode. A lock file naming our
/// own PID is ours only if one of these says so; otherwise an earlier
/// process had this number (a crashed run whose PID the next run was
/// handed, or the same process image after `exec`), and the file is stale.
#[cfg(unix)]
static HELD_HERE: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn held_here(inode: (u64, u64)) -> bool {
    HELD_HERE
        .lock()
        .map(|held| held.contains(&inode))
        .unwrap_or(true)
}

#[cfg(unix)]
fn note_held(inode: (u64, u64)) {
    if let Ok(mut held) = HELD_HERE.lock() {
        held.push(inode);
    }
}

#[cfg(unix)]
fn note_released(inode: (u64, u64)) {
    if let Ok(mut held) = HELD_HERE.lock() {
        if let Some(index) = held.iter().position(|seen| *seen == inode) {
            held.swap_remove(index);
        }
    }
}

/// `/proc/<pid>/stat`: the state letter and the start time. The command name
/// can hold spaces and parentheses, so fields count from the last `)`.
#[cfg(target_os = "linux")]
fn process_stat(pid: u32) -> Option<ProcessStat> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = text[text.rfind(')')? + 1..].split_whitespace().collect();
    // Field 3 is the state, field 22 the start time; both sit after `comm`.
    Some(ProcessStat {
        zombie: matches!(*fields.first()?, "Z" | "X" | "x"),
        start: (*fields.get(19)?).to_owned(),
    })
}

#[cfg(not(target_os = "linux"))]
fn process_stat(_pid: u32) -> Option<ProcessStat> {
    None
}

/// Whether a PID recorded in `recorded` means the same process to an
/// examiner whose own namespace is `ours`. A holder that couldn't name its
/// namespace recorded "0" and is judged by PID, which is all it can offer.
/// Otherwise the numbers agree only when the examiner can read its own
/// namespace and it matches. An examiner that can't (a `/proc` masked or
/// replaced by a sandbox) doesn't know whether the number means anything
/// where it stands, so the answer is no, and the holder reads as held: the
/// same direction an unreadable `/proc/<pid>/stat` already takes below.
fn same_pid_namespace(recorded: &str, ours: Option<&str>) -> bool {
    recorded == "0" || ours == Some(recorded)
}

/// Whether the process a lock names is still the one that took it. Signal 0
/// says only that some process owns the number, so this also refuses a
/// zombie, which has exited and can't be inside a critical section, and,
/// when the lock recorded an identity, a process that started later than the
/// holder did or in another boot.
///
/// A PID is meaningful only inside the PID namespace that issued it. When
/// the lock recorded a namespace other than ours, `kill` would answer for an
/// unrelated number or none at all, and answering "dead" would hand the lock
/// to a second claimant while the holder works, which is how a contender in
/// a container or `unshare --pid` took a live holder's lock. So a holder in
/// another namespace is judged held unless its boot is over. The cost is
/// that a holder that crashes in another namespace keeps the lock until the
/// wait elapses and a person removes the file. The same goes for an examiner
/// that can't read its own namespace: it can't tell whether the number
/// names anything here, so it fails closed instead of falling through to
/// `kill`. Identity protects a lock only from contenders new enough to read
/// it. Locks written without an identity (an older mb) can't say which
/// namespace they came from, and an older mb examining a lock in another
/// namespace judges by the bare PID line it was written to parse, so either
/// can still misjudge the other; that stays a limit of the lock.
///
/// `inode` is the lock file's, when known. A lock naming this process's own
/// PID is live only if this process holds exactly that inode.
fn holder_alive(pid: u32, identity: Option<&HolderIdentity>, inode: Option<(u64, u64)>) -> bool {
    holder_alive_seen_from(pid, identity, inode, current_pidns().as_deref())
}

/// `holder_alive` for an examiner whose own PID namespace is `ours`, so a
/// test can stand in for one that can't read it.
fn holder_alive_seen_from(
    pid: u32,
    identity: Option<&HolderIdentity>,
    inode: Option<(u64, u64)>,
    ours: Option<&str>,
) -> bool {
    if let Some(recorded) = identity {
        if boot_id().is_some_and(|boot| boot != recorded.boot) {
            return false;
        }
        if !same_pid_namespace(&recorded.pidns, ours) {
            return true;
        }
    }
    if pid == std::process::id() {
        #[cfg(unix)]
        return inode.is_some_and(held_here);
        #[cfg(not(unix))]
        {
            let _ = inode;
            return true;
        }
    }
    if !is_process_alive(pid) {
        return false;
    }
    match process_stat(pid) {
        Some(stat) => !stat.zombie && identity.is_none_or(|recorded| recorded.start == stat.start),
        // /proc can be absent or hidden, and a process can exit between the
        // two checks. Unknown reads as alive; the next poll looks again.
        None => true,
    }
}

/// Link a fully written lock file into place. `hard_link` fails when the
/// destination exists, which gives the same one-winner rule as O_EXCL
/// without the window where the lock exists but has no PID in it yet.
/// The staged file keeps its name afterwards, carrying the holder identity.
fn create_lock(lock_path: &Path, pid: u32) -> Result<Option<Lock>> {
    // A waiter polls every few milliseconds. Staging a file and fsyncing it
    // each time is wasted work, and on a hot machine a crowd of waiters
    // behind a long holder made the disk the thing they waited on, so a
    // lock that is visibly there skips straight to examining it. The link
    // below is still the only thing that decides who wins.
    if fs::symlink_metadata(lock_path).is_ok() {
        return Ok(None);
    }
    let token = fresh_token(pid);
    let content = format!("{pid}\n");
    let parent = lock_path.parent().unwrap_or_else(|| Path::new("."));
    let holder_path = parent.join(match HolderIdentity::current(pid) {
        Some(identity) => identity.file_name(&token),
        None => format!("{HOLDER_PREFIX}{pid}-0-0-0-{token}"),
    });
    let staged = (|| -> Result<File> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&holder_path)
            .context("Failed to stage lock file")?;
        file.write_all(content.as_bytes())
            .context("Failed to write lock file")?;
        file.sync_all().context("Failed to sync lock file")?;
        Ok(file)
    })();
    #[cfg_attr(not(unix), allow(unused_variables))]
    let file = match staged {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_file(&holder_path);
            return Err(error);
        }
    };
    // Register the inode before the link makes the lock visible, so no
    // examiner in this process can see a lock naming our PID that we don't
    // yet admit to holding.
    #[cfg(unix)]
    let inode = file_identity(&holder_path);
    #[cfg(unix)]
    if let Some(inode) = inode {
        note_held(inode);
    }
    match fs::hard_link(&holder_path, lock_path) {
        Ok(()) => Ok(Some(Lock {
            lock_path: lock_path.to_path_buf(),
            content,
            #[cfg(unix)]
            file,
            #[cfg(unix)]
            identity: inode,
            holder_path,
        })),
        Err(error) => {
            #[cfg(unix)]
            if let Some(inode) = inode {
                note_released(inode);
            }
            let _ = fs::remove_file(&holder_path);
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                Ok(None)
            } else {
                Err(error).context("Failed to create lock file")
            }
        }
    }
}

enum Existing {
    /// A live holder, or another contender mid-reclaim. Retry later.
    Held(String),
    /// The stale file is gone (ours to remove, or already gone). Retry now.
    Cleared,
}

/// Parse `pid [token]`: the bare PID line this code and older binaries
/// write, and the `pid token` shape an earlier build of this code wrote. A
/// PID that doesn't fit a positive `pid_t` is no PID at all: 4294967295
/// wraps to -1 in `kill`, which reads as a live holder.
fn lock_pid(content: &str) -> Option<u32> {
    content
        .split_whitespace()
        .next()?
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32)
}

fn invalid_is_stale(path: &Path) -> bool {
    let Ok(modified) = fs::metadata(path).and_then(|meta| meta.modified()) else {
        return false;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age >= INVALID_GRACE,
        // A modification time in the future (a stepped clock, a file copied
        // from a host that ran ahead) used to read as "never stale", so such
        // a file wedged the store until somebody deleted it. A file an older
        // mb is creating right now is stamped near now, so one dated further
        // ahead than the grace can't be that, and a nearer one is stale once
        // the clock catches up and the grace has passed.
        Err(ahead) => ahead.duration() >= INVALID_GRACE,
    }
}

/// Every holder name in the directory, with the identity it encodes.
fn holder_files(dir: &Path) -> Vec<(PathBuf, Option<HolderIdentity>)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            name.starts_with(HOLDER_PREFIX)
                .then(|| (entry.path(), HolderIdentity::parse(name)))
        })
        .collect()
}

/// The identity recorded for the lock whose inode is `inode`, and the names
/// bound to it. Holder names for other inodes belong to other locks.
#[cfg(unix)]
fn holders_of(dir: &Path, inode: (u64, u64)) -> Vec<(PathBuf, Option<HolderIdentity>)> {
    holder_files(dir)
        .into_iter()
        .filter(|(path, _)| file_identity(path) == Some(inode))
        .collect()
}

/// Holder names whose process is gone and whose lock was reclaimed without
/// them, which is what an older mb leaves behind when it reclaims a newer
/// one's stale lock. They pin an inode and nothing else, so sweeping them
/// is housekeeping; it only runs when a reclaim already found a stale lock.
#[cfg(unix)]
fn sweep_orphan_holders(dir: &Path, lock_path: &Path) {
    let current = file_identity(lock_path);
    for (path, identity) in holder_files(dir) {
        let bound_to_a_lock = current.is_some() && file_identity(&path) == current;
        let dead = identity.as_ref().is_some_and(|recorded| {
            recorded.pid != std::process::id() && !holder_alive(recorded.pid, Some(recorded), None)
        });
        if !bound_to_a_lock && dead {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Remove the lock file we judged stale, if the path still names the inode
/// we judged. Anything else (already gone, replaced by a successor) is
/// somebody else's to deal with, and deleting it would unlock a critical
/// section that isn't ours to end.
#[cfg(unix)]
fn remove_judged(lock_path: &Path, judged: (u64, u64)) -> Result<()> {
    if file_identity(lock_path) != Some(judged) {
        return Ok(());
    }
    match fs::remove_file(lock_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).context("Failed to remove stale lock"),
    }
}

/// Decide whether the lock file in front of us is stale, and remove it only
/// when nothing can have replaced it since we looked.
///
/// The first version read a dead PID and deleted unconditionally, and twelve
/// rounds of 24 claimants over a dead lock handed one assignment to two of
/// them: the second contender had already replaced the lock when the first
/// one's delete landed on the live file. On Unix the examiner now holds an
/// exclusive `flock` on the very inode it's judging and rechecks that the
/// path still names that inode. Other examiners can't flock it, creators
/// can't create over it, and a dead holder can't drop it, so the file we
/// remove is the file we judged. An older mb doesn't take that flock, which
/// is why the PID file itself stays the protocol: old and new binaries still
/// exclude each other in the ordinary live-holder case, and only an old
/// binary racing a stale reclaim keeps its old race.
fn examine_existing(lock_path: &Path) -> Result<Existing> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::io::AsRawFd;
        let file = match File::open(lock_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Existing::Cleared)
            }
            Err(error) => return Err(error).context("Failed to open lock file"),
        };
        // SAFETY: the descriptor is open for the whole examination, and the
        // kernel releases the flock when `file` drops or the process dies.
        let flocked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if flocked != 0 {
            // Waiters examining a live lock collide on this flock, so
            // "reclaiming" was the last thing most timeouts said even with
            // no stale lock anywhere. Say what the file says instead.
            let named = fs::read(lock_path)
                .ok()
                .and_then(|bytes| lock_pid(&String::from_utf8_lossy(&bytes)));
            return Ok(Existing::Held(match named {
                Some(pid) => {
                    format!("Lock held by process {pid} (another waiter was examining it)")
                }
                None => "another process is examining the lock".into(),
            }));
        }
        let opened = file
            .metadata()
            .map(|meta| (meta.dev(), meta.ino()))
            .context("Failed to stat lock file")?;
        if file_identity(lock_path) != Some(opened) {
            // The path names a different inode now, so the file we flocked
            // is already out of the way and the new one gets a fresh look.
            return Ok(Existing::Cleared);
        }
        let dir = lock_path.parent().unwrap_or_else(|| Path::new("."));
        // Bytes, not text: a lock holding anything that isn't UTF-8 used to
        // fail the read, which returned before the invalid-content branch
        // and its grace could ever apply. Read through the descriptor we
        // hold, which names the inode we flocked: the path may already
        // belong to a successor.
        let content = {
            use std::io::Read;
            let mut bytes = Vec::new();
            (&file)
                .read_to_end(&mut bytes)
                .context("Failed to read lock file")?;
            String::from_utf8_lossy(&bytes).into_owned()
        };
        match lock_pid(&content) {
            Some(existing_pid) => {
                let holders = holders_of(dir, opened);
                let recorded = holders
                    .iter()
                    .filter_map(|(_, identity)| identity.as_ref())
                    .find(|identity| identity.pid == existing_pid);
                if holder_alive(existing_pid, recorded, Some(opened)) {
                    return Ok(Existing::Held(format!(
                        "Lock held by process {existing_pid}"
                    )));
                }
                remove_judged(lock_path, opened)?;
                for (path, _) in holders {
                    let _ = fs::remove_file(path);
                }
                sweep_orphan_holders(dir, lock_path);
                Ok(Existing::Cleared)
            }
            None if invalid_is_stale(lock_path) => {
                remove_judged(lock_path, opened)?;
                for (path, _) in holders_of(dir, opened) {
                    let _ = fs::remove_file(path);
                }
                Ok(Existing::Cleared)
            }
            None => Ok(Existing::Held(
                "Lock file is being initialized or is invalid".into(),
            )),
        }
    }
    #[cfg(not(unix))]
    {
        // No flock to judge under, so verify the exact bytes again right
        // before deleting. That narrows the race to the gap between the
        // second read and the delete rather than closing it.
        let content = match fs::read_to_string(lock_path) {
            Ok(content) => content,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Existing::Cleared)
            }
            Err(error) => return Err(error).context("Failed to read lock file"),
        };
        let stale = match lock_pid(&content) {
            Some(existing_pid) if holder_alive(existing_pid, None, None) => {
                return Ok(Existing::Held(format!(
                    "Lock held by process {existing_pid}"
                )))
            }
            Some(_) => true,
            None => invalid_is_stale(lock_path),
        };
        if !stale {
            return Ok(Existing::Held(
                "Lock file is being initialized or is invalid".into(),
            ));
        }
        if fs::read_to_string(lock_path).is_ok_and(|again| again == content) {
            fs::remove_file(lock_path).context("Failed to remove stale lock")?;
        }
        Ok(Existing::Cleared)
    }
}

fn try_acquire_lock(lock_path: &Path, pid: u32) -> Result<Lock> {
    // A cleared stale file deserves an immediate create attempt; losing that
    // attempt to another contender is ordinary contention, not an error
    // worth sleeping over blindly.
    for _ in 0..4 {
        if let Some(lock) = create_lock(lock_path, pid)? {
            return Ok(lock);
        }
        match examine_existing(lock_path)? {
            Existing::Held(reason) => return Err(contended(reason)),
            Existing::Cleared => continue,
        }
    }
    Err(contended("Lock kept changing while acquiring it"))
}

#[cfg(unix)]
fn is_process_alive(pid: u32) -> bool {
    use std::io;

    // Try to send signal 0 (does not kill, just checks if process exists)
    let result = unsafe { libc::kill(pid as i32, 0) };

    if result == 0 {
        true
    } else {
        let error = io::Error::last_os_error();
        // ESRCH means process doesn't exist
        error.raw_os_error() != Some(libc::ESRCH)
    }
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::OpenProcess;
    use winapi::um::winnt::PROCESS_QUERY_LIMITED_INFORMATION;

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            false
        } else {
            CloseHandle(handle);
            true
        }
    }
}

#[cfg(not(any(unix, windows)))]
fn is_process_alive(_pid: u32) -> bool {
    // Conservative: assume process is alive if we can't check
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lock_acquire_release() {
        let temp = tempfile::tempdir().unwrap();
        let temp_dir = temp.path();

        let lock = Lock::acquire(temp_dir).unwrap();
        assert!(temp_dir.join("minibeads.lock").exists());

        drop(lock);
        assert!(!temp_dir.join("minibeads.lock").exists());
    }

    #[test]
    fn concurrent_acquisition_has_one_winner() {
        let temp = tempfile::tempdir().unwrap();
        let temp_dir = temp.path();
        let lock_path = temp_dir.join("minibeads.lock");
        let contenders = 32;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(contenders));

        let handles = (0..contenders)
            .map(|_| {
                let barrier = std::sync::Arc::clone(&barrier);
                let lock_path = lock_path.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    try_acquire_lock(&lock_path, std::process::id()).ok()
                })
            })
            .collect::<Vec<_>>();

        let winners = handles
            .into_iter()
            .filter_map(|handle| handle.join().ok().flatten())
            .collect::<Vec<_>>();
        assert_eq!(winners.len(), 1, "lock acquisition must have one winner");
        assert_eq!(
            lock_pid(&fs::read_to_string(&lock_path).unwrap()),
            Some(std::process::id())
        );
        drop(winners);
        assert!(!lock_path.exists());
    }

    /// A dead holder's file, in the bare-PID shape an older mb wrote.
    fn dead_lock(lock_path: &Path) {
        let mut dead = std::process::Command::new("true").spawn().unwrap();
        dead.wait().unwrap();
        fs::write(lock_path, format!("{}\n", dead.id())).unwrap();
    }

    #[test]
    fn stale_reclaim_has_one_winner_across_threads() {
        // Threads share a PID, so this covers the flock-and-inode dance but
        // not distinct holders; the CLI test races real processes.
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        for _round in 0..8 {
            dead_lock(&lock_path);
            let contenders = 16;
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(contenders));
            let handles = (0..contenders)
                .map(|_| {
                    let barrier = std::sync::Arc::clone(&barrier);
                    let lock_path = lock_path.clone();
                    std::thread::spawn(move || {
                        barrier.wait();
                        try_acquire_lock(&lock_path, std::process::id()).ok()
                    })
                })
                .collect::<Vec<_>>();
            let winners = handles
                .into_iter()
                .filter_map(|handle| handle.join().ok().flatten())
                .collect::<Vec<_>>();
            assert_eq!(winners.len(), 1, "stale reclaim must have one winner");
            drop(winners);
            assert!(!lock_path.exists());
        }
    }

    #[test]
    fn drop_does_not_remove_a_successors_lock() {
        let temp = tempfile::tempdir().unwrap();
        let lock = Lock::acquire(temp.path()).unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        // Somebody reclaimed and replaced the file while we worked.
        fs::remove_file(&lock_path).unwrap();
        fs::write(&lock_path, format!("{} successor\n", std::process::id())).unwrap();
        drop(lock);
        assert!(lock_path.exists(), "Drop deleted a lock it didn't create");
    }

    #[test]
    fn empty_and_wrapping_locks_do_not_wedge_the_store() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        for content in ["", "4294967295\n", "not a pid\n"] {
            fs::write(&lock_path, content).unwrap();
            // Age it past the grace an older binary's PID write gets, rather
            // than sleeping through the grace in the test.
            let old = SystemTime::now() - INVALID_GRACE - Duration::from_secs(1);
            filetime::set_file_mtime(&lock_path, filetime::FileTime::from_system_time(old))
                .unwrap();
            let lock = try_acquire_lock(&lock_path, std::process::id())
                .unwrap_or_else(|e| panic!("{content:?} wedged the store: {e}"));
            drop(lock);
            assert!(!lock_path.exists());
        }
        // A fresh empty file might be an older mb between create and PID
        // write, so one attempt leaves it alone.
        fs::write(&lock_path, "").unwrap();
        assert!(try_acquire_lock(&lock_path, std::process::id()).is_err());
        assert!(lock_path.exists());
    }

    /// Acquire the way a waiter does: contention is retried. Other tests
    /// in the process fork children, and a child holds a copy of any open
    /// `flock` descriptor until it execs, so a one-shot examination can
    /// collide for a moment with nobody holding the lock at all.
    fn acquire_eventually(lock_path: &Path) -> Lock {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match try_acquire_lock(lock_path, std::process::id()) {
                Ok(lock) => return lock,
                Err(e) if e.downcast_ref::<Contended>().is_some() && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("{e:#}"),
            }
        }
    }

    fn holder_names(dir: &Path) -> Vec<PathBuf> {
        holder_files(dir)
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    }

    /// Plant a lock naming `pid` the way a holder links one: a staged file
    /// whose name carries the identity, hard-linked to `minibeads.lock`.
    #[cfg(target_os = "linux")]
    fn plant_lock(dir: &Path, pid: u32, start: &str, boot: &str) -> PathBuf {
        plant_lock_in(
            dir,
            pid,
            start,
            boot,
            &current_pidns().unwrap_or_else(|| "0".into()),
        )
    }

    #[cfg(target_os = "linux")]
    fn plant_lock_in(dir: &Path, pid: u32, start: &str, boot: &str, pidns: &str) -> PathBuf {
        let holder = dir.join(format!(
            "{HOLDER_PREFIX}{pid}-{start}-{boot}-{pidns}-planted"
        ));
        fs::write(&holder, format!("{pid}\n")).unwrap();
        fs::hard_link(&holder, dir.join("minibeads.lock")).unwrap();
        holder
    }

    fn is_contended<T>(result: &Result<T>) -> bool {
        result
            .as_ref()
            .err()
            .is_some_and(|e| e.downcast_ref::<Contended>().is_some())
    }

    #[test]
    fn the_lock_file_keeps_the_bare_pid_spelling_an_older_mb_parses() {
        let temp = tempfile::tempdir().unwrap();
        let lock = Lock::acquire(temp.path()).unwrap();
        let text = fs::read_to_string(temp.path().join("minibeads.lock")).unwrap();
        // The previous binary does exactly this, and anything else reads as
        // invalid to it: held while the holder lives, and wedged for good
        // once a crashed holder never rewrites it.
        assert_eq!(
            text.trim().parse::<u32>().ok(),
            Some(std::process::id()),
            "{text:?}"
        );
        #[cfg(target_os = "linux")]
        {
            let names = holder_files(temp.path());
            assert_eq!(names.len(), 1, "one name carries the identity");
            let identity = names[0].1.as_ref().expect("identity parses back");
            assert_eq!(identity.pid, std::process::id());
            assert_eq!(identity.boot, boot_id().unwrap());
        }
        drop(lock);
        assert!(holder_names(temp.path()).is_empty());
        assert!(!temp.path().join("minibeads.lock").exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_reused_pid_does_not_wedge_the_store() {
        let temp = tempfile::tempdir().unwrap();
        let mut sleeper = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let real_start = process_stat(sleeper.id()).unwrap().start;
        let boot = boot_id().unwrap();
        let lock_path = temp.path().join("minibeads.lock");

        // The same number with the start time recorded for the holder that
        // actually took the lock: that is the holder, and it stays held.
        plant_lock(temp.path(), sleeper.id(), &real_start, &boot);
        assert!(is_contended(&try_acquire_lock(
            &lock_path,
            std::process::id()
        )));
        fs::remove_file(&lock_path).unwrap();
        for path in holder_names(temp.path()) {
            fs::remove_file(path).unwrap();
        }

        // A holder that started earlier died, and this process was handed
        // its number. The lock reads dead, and a bare PID check can't say.
        let earlier: u64 = real_start.parse::<u64>().unwrap() - 1;
        plant_lock(temp.path(), sleeper.id(), &earlier.to_string(), &boot);
        let lock = acquire_eventually(&lock_path);
        drop(lock);
        assert!(
            holder_names(temp.path()).is_empty(),
            "the dead holder's name went too"
        );
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_from_another_boot_is_reclaimed() {
        let temp = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let start = process_stat(me).unwrap().start;
        plant_lock(temp.path(), me, &start, "0123456789abcdef0123456789abcdef");
        let lock = acquire_eventually(&temp.path().join("minibeads.lock"));
        drop(lock);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_holder_does_not_wedge_the_store() {
        let temp = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        // Exited but not reaped: signal 0 still succeeds on it.
        let deadline = Instant::now() + Duration::from_secs(30);
        while !process_stat(child.id()).is_some_and(|stat| stat.zombie) {
            assert!(Instant::now() < deadline, "the child never became a zombie");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            is_process_alive(child.id()),
            "kill(pid, 0) can't see the difference"
        );
        // No recorded identity at all: an older mb's bare PID file.
        fs::write(
            temp.path().join("minibeads.lock"),
            format!("{}\n", child.id()),
        )
        .unwrap();
        let lock = acquire_eventually(&temp.path().join("minibeads.lock"));
        drop(lock);
        child.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn orphaned_holder_names_are_swept_when_a_reclaim_finds_a_stale_lock() {
        let temp = tempfile::tempdir().unwrap();
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let boot = boot_id().unwrap();
        // What an older mb leaves behind: it reclaimed the lock by deleting
        // the file, and the name beside it kept pinning the old inode.
        let orphan = temp
            .path()
            .join(format!("{HOLDER_PREFIX}{}-1-{boot}-0-orphan", gone.id()));
        fs::write(&orphan, format!("{}\n", gone.id())).unwrap();
        dead_lock(&temp.path().join("minibeads.lock"));
        let lock = acquire_eventually(&temp.path().join("minibeads.lock"));
        assert!(
            !orphan.exists(),
            "a dead holder's orphaned name should be swept"
        );
        drop(lock);
    }

    #[test]
    fn waiters_do_not_stage_a_file_per_poll_while_the_lock_is_held() {
        let temp = tempfile::tempdir().unwrap();
        let lock = Lock::acquire(temp.path()).unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        for _ in 0..50 {
            assert!(is_contended(&try_acquire_lock(
                &lock_path,
                std::process::id()
            )));
        }
        assert_eq!(
            holder_names(temp.path()).len(),
            1,
            "only the holder's own name may exist"
        );
        drop(lock);
    }

    #[test]
    fn the_wait_is_elapsed_time_and_reports_the_holder() {
        let temp = tempfile::tempdir().unwrap();
        let _holder = Lock::acquire(temp.path()).unwrap();
        let budget = Duration::from_millis(400);
        let started = Instant::now();
        let error = Lock::acquire_within(temp.path(), false, budget)
            .err()
            .expect("a live holder keeps the lock for the whole wait")
            .to_string();
        let waited = started.elapsed();
        assert!(waited >= budget, "gave up early after {waited:?}");
        assert!(
            waited < budget + Duration::from_secs(5),
            "overshot: {waited:?}"
        );
        assert!(error.contains("Failed to acquire lock after"), "{error}");
        assert!(
            error.contains(&format!("held by process {}", std::process::id())),
            "{error}"
        );
        assert!(error.contains(WAIT_ENV), "{error}");
    }

    #[test]
    fn a_hard_failure_reports_at_once_instead_of_waiting_out_the_budget() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("no-such-directory");
        let started = Instant::now();
        let error = Lock::acquire_within(&missing, false, Duration::from_secs(60))
            .err()
            .expect("a missing directory can't be locked")
            .to_string();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "waited on a hard error"
        );
        assert!(error.contains("Failed to acquire lock"), "{error}");
    }

    fn age(path: &Path, by: Duration, future: bool) {
        let now = SystemTime::now();
        let stamp = if future { now + by } else { now - by };
        filetime::set_file_mtime(path, filetime::FileTime::from_system_time(stamp)).unwrap();
    }

    #[test]
    fn a_non_utf8_lock_is_judged_like_any_other_invalid_one() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        fs::write(&lock_path, [0xff, 0xfe, 0x00, 0x80]).unwrap();
        // Fresh: an invalid lock gets the grace, as contention. It used to
        // fail the read and report a hard error at once, before the grace
        // could ever apply.
        let fresh = try_acquire_lock(&lock_path, std::process::id());
        assert!(is_contended(&fresh), "{:?}", fresh.err());
        age(&lock_path, INVALID_GRACE + Duration::from_secs(1), false);
        let lock = acquire_eventually(&lock_path);
        drop(lock);
    }

    #[test]
    fn a_lock_dated_in_the_future_stops_wedging_once_it_is_clearly_not_fresh() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        for content in ["", "garbage\n"] {
            // Slightly ahead could still be a skewed just-created file.
            fs::write(&lock_path, content).unwrap();
            age(&lock_path, Duration::from_secs(5), true);
            assert!(is_contended(&try_acquire_lock(
                &lock_path,
                std::process::id()
            )));
            // A day ahead can't be a file anybody is creating now.
            age(&lock_path, Duration::from_secs(86_400), true);
            let lock = acquire_eventually(&lock_path);
            drop(lock);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_leftover_lock_naming_our_own_pid_is_stale_unless_we_hold_it() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        // A crashed run whose PID the next run was handed, or the same image
        // after exec: nothing in this process holds that inode.
        fs::write(&lock_path, format!("{}\n", std::process::id())).unwrap();
        let lock = acquire_eventually(&lock_path);
        // While the lock is genuinely held here, another thread still waits.
        assert!(is_contended(&try_acquire_lock(
            &lock_path,
            std::process::id()
        )));
        drop(lock);
        assert!(!lock_path.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_holder_in_another_pid_namespace_is_never_judged_by_its_pid() {
        let temp = tempfile::tempdir().unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        let boot = boot_id().unwrap();
        let mut sleeper = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        // The recorded namespace isn't ours, so the number may name nothing
        // here (a dead-looking holder that is really working) or somebody
        // else entirely. Held, in both directions, rather than a second
        // claimant.
        for pid in [sleeper.id(), gone.id()] {
            plant_lock_in(temp.path(), pid, "1", &boot, "4026539999");
            let result = try_acquire_lock(&lock_path, std::process::id());
            assert!(is_contended(&result), "pid {pid}: {:?}", result.err());
            fs::remove_file(&lock_path).unwrap();
            for path in holder_names(temp.path()) {
                fs::remove_file(path).unwrap();
            }
        }
        // But a lock from before a reboot is stale in any namespace.
        plant_lock_in(
            temp.path(),
            sleeper.id(),
            "1",
            "0123456789abcdef0123456789abcdef",
            "4026539999",
        );
        drop(acquire_eventually(&lock_path));
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn an_examiner_that_cannot_name_its_own_namespace_reads_a_recorded_holder_as_held() {
        let boot = boot_id().unwrap();
        let mut sleeper = std::process::Command::new("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        gone.wait().unwrap();
        let identity = |pid: u32, pidns: &str| HolderIdentity {
            pid,
            start: process_stat(pid)
                .map(|stat| stat.start)
                .unwrap_or_else(|| "1".into()),
            boot: boot.clone(),
            pidns: pidns.to_owned(),
        };
        let recorded = "4026539999";
        // With /proc masked the examiner has no namespace to compare, so
        // whether the number names anything where it stands is unknown. The
        // holder is held in both directions, as one in a known other
        // namespace is, instead of the number being judged with `kill`.
        for pid in [sleeper.id(), gone.id()] {
            assert!(
                holder_alive_seen_from(pid, Some(&identity(pid, recorded)), None, None),
                "pid {pid} was judged by its number from a blind examiner"
            );
            assert!(
                holder_alive_seen_from(pid, Some(&identity(pid, recorded)), None, Some("1")),
                "pid {pid} was judged by its number from another namespace"
            );
        }
        // A namespace that matches is the ordinary case and is judged by
        // the PID: the sleeper is alive, the reaped child is not.
        assert!(holder_alive_seen_from(
            sleeper.id(),
            Some(&identity(sleeper.id(), recorded)),
            None,
            Some(recorded)
        ));
        assert!(!holder_alive_seen_from(
            gone.id(),
            Some(&identity(gone.id(), recorded)),
            None,
            Some(recorded)
        ));
        // A holder that couldn't name its own namespace offers only its PID,
        // so it is judged by that, whatever the examiner can see.
        assert!(!holder_alive_seen_from(
            gone.id(),
            Some(&identity(gone.id(), "0")),
            None,
            None
        ));
        // And a boot that is over settles it before any namespace matters.
        let mut old_boot = identity(sleeper.id(), recorded);
        old_boot.boot = "0123456789abcdef0123456789abcdef".into();
        assert!(!holder_alive_seen_from(
            sleeper.id(),
            Some(&old_boot),
            None,
            None
        ));
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    #[test]
    fn the_default_wait_is_what_the_assignment_section_bounds_add_up_to() {
        // The assignment store bounds every long section it runs under the
        // lock with one shared walk budget, and its own test prices that
        // budget against this default (`crate::assignments`). All that
        // belongs here is that the default is the number it priced, and
        // that an override can replace it.
        assert_eq!(DEFAULT_WAIT, Duration::from_secs(120));
        assert!(INVALID_GRACE >= Duration::from_secs(10));
        assert_eq!(wait_budget_from(Some("250")), Duration::from_millis(250));
        assert_eq!(wait_budget_from(None), DEFAULT_WAIT);
        assert_eq!(wait_budget_from(Some("not a number")), DEFAULT_WAIT);
    }

    #[test]
    fn a_timeout_is_typed_so_the_cli_can_give_it_its_own_exit_code() {
        let temp = tempfile::tempdir().unwrap();
        let _holder = Lock::acquire(temp.path()).unwrap();
        let error = Lock::acquire_within(temp.path(), false, Duration::from_millis(50))
            .err()
            .unwrap();
        assert!(error.downcast_ref::<LockTimeout>().is_some(), "{error:#}");
        // A hard failure isn't busy, and retrying it wouldn't help.
        let hard = Lock::acquire_within(&temp.path().join("nope"), false, Duration::from_secs(5))
            .err()
            .unwrap();
        assert!(hard.downcast_ref::<LockTimeout>().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_waiter_that_collides_on_the_examination_still_names_the_holder() {
        use std::os::unix::io::AsRawFd;
        let temp = tempfile::tempdir().unwrap();
        let _holder = Lock::acquire(temp.path()).unwrap();
        let lock_path = temp.path().join("minibeads.lock");
        // Another waiter is mid-examination, holding the flock.
        let examiner = File::open(&lock_path).unwrap();
        assert_eq!(
            unsafe { libc::flock(examiner.as_raw_fd(), libc::LOCK_EX) },
            0
        );
        let error = try_acquire_lock(&lock_path, std::process::id())
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains(&format!("held by process {}", std::process::id())),
            "{error}"
        );
        assert!(!error.contains("reclaiming"), "{error}");
    }
}
