use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_WAIT_MS: u64 = 5000;
const INITIAL_BACKOFF_MS: u64 = 5;
/// Poll at least this often. Exponential sleeps that grow to seconds miss
/// releases on a hot machine, so short-lived holders behind a crowd of
/// contenders turned into lock timeouts even when the lock sat free.
const MAX_BACKOFF_MS: u64 = 50;
/// How long an empty or unreadable lock gets the benefit of the doubt. This
/// code links a fully written file into place, so it never creates one, but
/// an older mb writes its PID a moment after its O_EXCL create. Past the
/// grace the writer died in that window, and the file stops wedging the store.
const INVALID_GRACE: Duration = Duration::from_secs(2);

pub struct Lock {
    lock_path: PathBuf,
    /// Exact bytes this holder wrote (`pid token`). Drop only removes a file
    /// that still carries them, so it can't delete a successor's lock.
    content: String,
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
        let lock_path = beads_dir.join("minibeads.lock");
        let pid = std::process::id();

        let mut backoff = INITIAL_BACKOFF_MS;
        let mut total_wait = 0;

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
                    if total_wait >= MAX_WAIT_MS {
                        anyhow::bail!("Failed to acquire lock after {}ms: {}", MAX_WAIT_MS, e);
                    }
                    thread::sleep(Duration::from_millis(backoff));
                    total_wait += backoff;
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
        // Remove only the lock we created. If the file was reclaimed or
        // replaced while we worked, deleting whatever sits there now would
        // unlock somebody else's critical section.
        if fs::read_to_string(&self.lock_path).is_ok_and(|content| content == self.content)
            && identity_matches(&self.lock_path, self)
        {
            let _ = fs::remove_file(&self.lock_path);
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

/// Link a fully written lock file into place. `hard_link` fails when the
/// destination exists, which gives the same one-winner rule as O_EXCL
/// without the window where the lock exists but has no PID in it yet.
fn create_lock(lock_path: &Path, pid: u32) -> Result<Option<Lock>> {
    let content = format!("{pid} {}\n", fresh_token(pid));
    let parent = lock_path.parent().unwrap_or_else(|| Path::new("."));
    let temp = parent.join(format!(".mb-write-lock-{}-{}", pid, fresh_token(pid)));
    let staged = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .context("Failed to stage lock file")?;
        file.write_all(content.as_bytes())
            .context("Failed to write lock file")?;
        file.sync_all().context("Failed to sync lock file")
    })();
    if let Err(error) = staged {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    let linked = fs::hard_link(&temp, lock_path);
    let _ = fs::remove_file(&temp);
    match linked {
        Ok(()) => Ok(Some(Lock {
            lock_path: lock_path.to_path_buf(),
            content,
            #[cfg(unix)]
            identity: file_identity(lock_path),
        })),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
        Err(error) => Err(error).context("Failed to create lock file"),
    }
}

enum Existing {
    /// A live holder, or another contender mid-reclaim. Retry later.
    Held(String),
    /// The stale file is gone (ours to remove, or already gone). Retry now.
    Cleared,
}

/// Parse `pid [token]`, the shape this code writes and the bare PID older
/// binaries wrote. A PID that doesn't fit a positive `pid_t` is no PID at
/// all: 4294967295 wraps to -1 in `kill`, which reads as a live holder.
fn lock_pid(content: &str) -> Option<u32> {
    content
        .split_whitespace()
        .next()?
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0 && *pid <= i32::MAX as u32)
}

fn invalid_is_stale(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= INVALID_GRACE)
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
            return Ok(Existing::Held(
                "another process is reclaiming the lock".into(),
            ));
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
        let content = fs::read_to_string(lock_path).context("Failed to read lock file")?;
        match lock_pid(&content) {
            Some(existing_pid) if is_process_alive(existing_pid) => Ok(Existing::Held(format!(
                "Lock held by process {existing_pid}"
            ))),
            Some(_) => {
                fs::remove_file(lock_path).context("Failed to remove stale lock")?;
                Ok(Existing::Cleared)
            }
            None if invalid_is_stale(lock_path) => {
                fs::remove_file(lock_path).context("Failed to remove invalid lock")?;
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
            Some(existing_pid) if is_process_alive(existing_pid) => {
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
            Existing::Held(reason) => anyhow::bail!("{reason}"),
            Existing::Cleared => continue,
        }
    }
    anyhow::bail!("Lock kept changing while acquiring it")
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
}
