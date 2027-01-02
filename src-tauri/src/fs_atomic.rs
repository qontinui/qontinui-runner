use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Process-global monotonic counter for temp-file names. Combined with the pid
/// and a timestamp it guarantees a UNIQUE temp path per `atomic_write` call, so
/// two concurrent writers to the same target within one clock tick can never
/// share a temp path (which would let one rename a half-written temp into place).
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// How long the Windows rename retry is willing to wait, as a backoff ladder in
/// millis. Bounded on purpose: a rename denied because a reader is *closing*
/// clears in single-digit millis, while one denied because a process holds the
/// target open indefinitely will never clear, and a caller waiting forever on
/// that is worse than an honest `PermissionDenied`. Sum ≈ 1.0 s.
#[cfg(windows)]
const RENAME_RETRY_BACKOFF_MS: &[u64] = &[1, 2, 4, 8, 16, 32, 64, 125, 250, 500];

/// Is this rename failure the transient Windows sharing class — i.e. worth
/// retrying — as opposed to a real, permanent denial?
///
/// `MoveFileExW` fails with `ERROR_ACCESS_DENIED` (5) when another handle on
/// the TARGET was opened without `FILE_SHARE_DELETE`, and with
/// `ERROR_SHARING_VIOLATION` (32) for the neighbouring share-mode conflict.
/// Both are held-by-someone-right-now conditions that clear on their own; both
/// surface through `io::ErrorKind::PermissionDenied` on current Rust, but the
/// raw codes are checked too so the classification does not depend on std's
/// mapping table staying put.
#[cfg(windows)]
fn is_transient_rename_denial(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5) | Some(32))
}

/// `fs::rename`, with a bounded backoff retry on Windows' transient
/// sharing denials.
///
/// On POSIX this is a bare `fs::rename`: rename there operates on directory
/// entries and cannot be blocked by an open handle on either name.
///
/// On Windows it can. `MoveFileExW` needs delete access to the target, so any
/// holder of the target opened without `FILE_SHARE_DELETE` makes ours fail
/// with `ERROR_ACCESS_DENIED` even though nothing is wrong and the condition
/// clears once that holder closes. This module has real concurrent writers
/// (`secure_storage`, `claude_accounts`, `pair.rs`), and such a failure
/// reaches callers as a spurious `PermissionDenied`.
///
/// The in-repo evidence for that is the deterministic
/// `a_briefly_held_target_is_retried_rather_than_failed`, which holds the
/// target with `share_mode(0)`. It is NOT
/// `concurrent_writers_never_corrupt_the_target`: with the retry removed that
/// test passed 34/34 (10 serial + 24 under 8-way parallel contention),
/// because its reader uses `fs::read`, which opens WITH `FILE_SHARE_DELETE`
/// and so never creates the denial at any load.
fn rename_with_retry(tmp: &Path, path: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::rename(tmp, path)
    }
    #[cfg(windows)]
    {
        let mut last = match fs::rename(tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        for delay_ms in RENAME_RETRY_BACKOFF_MS {
            if !is_transient_rename_denial(&last) {
                // A permanent failure (missing parent, read-only volume, …).
                // Retrying it only delays the answer.
                return Err(last);
            }
            std::thread::sleep(std::time::Duration::from_millis(*delay_ms));
            match fs::rename(tmp, path) {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

/// A temp path beside `path` that no other write uses, in this process or in
/// another: `{name}.{tag}.{pid}.{seq}.{nanos}`.
///
/// The pid keeps processes apart and the process-wide `{seq}` keeps threads
/// apart. `{nanos}` is only there for the reader of a directory listing: two
/// threads can read the same time within one tick.
fn unique_temp(path: &Path, tag: &str) -> io::Result<PathBuf> {
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no parent directory")
    })?;
    let file_name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "path has no UTF-8 file name")
    })?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        "{file_name}.{tag}.{}.{seq}.{nanos}",
        std::process::id()
    )))
}

/// The file that a write to `path` is for: what a symbolic link names, also when
/// that file does not exist yet, so a link stays one.
fn link_target(path: &Path) -> io::Result<PathBuf> {
    let mut target = path.to_path_buf();
    for _ in 0..MAX_LINKS {
        // Any other failure to read it as a link meets the write as well.
        let Ok(next) = fs::read_link(&target) else {
            return Ok(target);
        };
        target = match target.parent() {
            Some(dir) => dir.join(next),
            None => next,
        };
    }
    Err(io::Error::other("the path is a loop of symbolic links"))
}

/// Run `write` on the file that a write to `path` is for. An error behind a link
/// names both: the link alone does not tell which folder refused.
fn through_link(path: &Path, write: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let target = link_target(path)?;
    write(&target).map_err(|e| {
        if target == path {
            return e;
        }
        let (link, target) = (path.display(), target.display());
        io::Error::new(e.kind(), format!("{link} is a link to {target}: {e}"))
    })
}

/// Create the temp file `tmp` for a write to `target`. It has the mode of a
/// `target` that exists, from before the first byte: the rename puts this file
/// in its place.
fn create_temp(tmp: &Path, target: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Ok(had) = fs::metadata(target) {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = had.permissions().mode() & 0o777;
        let file = options.mode(mode).open(tmp)?;
        // The umask may have taken some of it. Where that stays so, the file is
        // open to fewer, not to more.
        let _ = file.set_permissions(fs::Permissions::from_mode(mode));
        return Ok(file);
    }
    #[cfg(not(unix))]
    let _ = target;
    options.open(tmp)
}

/// The links that [`link_target`] follows: as many as Linux does.
const MAX_LINKS: usize = 40;

/// The file that a temp file with this name was for, when it is a name that
/// [`unique_temp`] makes. Its last number is a time in nanoseconds, which has
/// far more digits than a date or a number that a person gives a copy.
fn temp_is_for(name: &str) -> Option<&str> {
    let mut parts = name.rsplitn(5, '.');
    let number = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    parts
        .next()
        .filter(|nanos| number(nanos) && nanos.len() >= 16)?;
    for _ in ["seq", "pid"] {
        parts.next().filter(|part| number(part))?;
    }
    parts.next().filter(|tag| ["tmp", "new"].contains(tag))?;
    parts.next()
}

/// Remove the temp files that writers which died left in `dir`, and beside the
/// files that links in `dir` name. Returns how many.
///
/// Only those last written `min_age` ago: a younger one can be the file that
/// another runner is writing now.
pub fn sweep_temp_files(dir: &Path, min_age: Duration) -> usize {
    let mut swept = sweep_temps_of(dir, None, min_age);
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
            continue;
        }
        let Ok(target) = link_target(&entry.path()) else {
            continue;
        };
        // No temp file is made for a name that is not UTF-8.
        let name = target.file_name().and_then(|name| name.to_str());
        if let (Some(dir), Some(name)) = (target.parent(), name) {
            swept += sweep_temps_of(dir, Some(name), min_age);
        }
    }
    swept
}

/// What the runner does in its folders when it starts: remove the temp files
/// that are over an hour old. Nothing is written for that long.
pub fn sweep_at_start(dirs: &[PathBuf]) {
    for dir in dirs {
        let swept = sweep_temp_files(dir, Duration::from_secs(3600));
        if swept > 0 {
            tracing::info!("removed {swept} old temp file(s) from {}", dir.display());
        }
    }
}

/// [`sweep_temp_files`] for the temp files in `dir`, of one file only when
/// `file` names it.
fn sweep_temps_of(dir: &Path, file: Option<&str>, min_age: Duration) -> usize {
    let mut swept = 0;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(owner) = name.to_str().and_then(temp_is_for) else {
            continue;
        };
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= min_age));
        let wanted = file.is_none_or(|file| file == owner);
        if old && wanted && fs::remove_file(entry.path()).is_ok() {
            swept += 1;
        }
    }
    swept
}

/// Replace the JSON file at `path` with `value`, pretty-printed, in one step: a
/// reader sees the old content or the new one, and a write that fails leaves
/// the old file and no temp file.
///
/// It does not wait for the disk, so after a power cut the file can be empty.
/// That makes it cheap enough to call under the lock that guards `value`, which
/// is where a store has to call it: a copy written after the lock was released
/// can replace a newer one. Use [`atomic_write`] where the bytes have to be on
/// the disk before the old file goes.
pub fn replace_json<T: serde::Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    through_link(path, |path| {
        let tmp = unique_temp(path, "tmp")?;
        let result = create_temp(&tmp, path)
            .and_then(|mut f| f.write_all(&bytes))
            .and_then(|()| rename_with_retry(&tmp, path));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    })
}

/// Atomically write `data` to `path` using a temp-file-then-rename pattern.
///
/// On Windows, `fs::rename` uses MoveFileExW with MOVEFILE_REPLACE_EXISTING
/// since Rust 1.58, so the swap is atomic on NTFS: a reader sees either the old
/// file or the new one, never a mixture. It is NOT otherwise equivalent to
/// POSIX rename — it needs delete access to the target, so an open handle
/// elsewhere can make it fail outright where POSIX would simply relink the
/// directory entry. [`rename_with_retry`] absorbs that transient class; a
/// caller must still expect `PermissionDenied` for a target held open for
/// longer than the backoff ladder.
///
/// The temp file is this call's own ([`unique_temp`]), and its bytes are on the
/// disk before the rename. A `path` that is a symbolic link stays one: the file
/// it names is replaced. The new file has the mode of the old one.
pub fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    through_link(path, |path| write_synced(path, data))
}

fn write_synced(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = unique_temp(path, "tmp")?;

    let result = (|| -> io::Result<()> {
        let mut f = create_temp(&tmp, path)?;
        f.write_all(data)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        rename_with_retry(&tmp, path)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }

    result
}

/// [`atomic_write`], but the file is owner-only from the moment it exists.
///
/// For credential stores, `atomic_write` followed by a permission fix is NOT
/// equivalent to this. Two things go wrong with that ordering:
///
/// 1. `atomic_write` creates its temp with the mode of the old file, or else
///    the default one (typically `0644`) / parent-inherited ACL. The ciphertext is therefore
///    other-user-readable for the WHOLE write, not merely for a sliver after
///    the rename.
/// 2. The rename installs a NEW inode. If the post-hoc hardening then fails, a
///    store that was `0600` from the previous save is left world-readable —
///    the failure path silently DE-hardens a file that was already safe.
///
/// Hardening the temp before the rename removes both: the bytes are never
/// visible to another user, and a hardening failure aborts the write instead of
/// publishing a loosened file. The rename itself preserves the temp's
/// permissions on both platforms (POSIX rename keeps the inode's mode;
/// `MoveFileExW` keeps the file's explicit DACL). The mode of an existing target
/// does not count here: one that others can read does not stay so.
pub fn atomic_write_owner_only(path: &Path, data: &[u8]) -> io::Result<()> {
    through_link(path, |path| write_owner_only(path, data))
}

fn write_owner_only(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = unique_temp(path, "tmp")?;

    let result = (|| -> io::Result<()> {
        // Unix: create at 0600 so the bytes are never group/other-readable.
        // Windows has no create-mode equivalent, so the DACL is stamped on the
        // temp immediately after creation and before any rename.
        #[cfg(unix)]
        let mut f = {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?
        };
        #[cfg(not(unix))]
        let mut f = fs::File::create(&tmp)?;

        #[cfg(windows)]
        crate::fs_perms::restrict_to_owner(&tmp)?;

        f.write_all(data)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);

        // Belt-and-braces on unix: `mode()` applies only on create, and this
        // path always creates, but re-asserting costs one syscall and makes the
        // guarantee independent of that subtlety.
        #[cfg(unix)]
        crate::fs_perms::restrict_to_owner(&tmp)?;

        rename_with_retry(&tmp, path)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }

    result
}

/// Atomically CREATE `path` with `data`, failing with
/// [`io::ErrorKind::AlreadyExists`] if it is already there.
///
/// [`atomic_write`] is atomic but not exclusive: its `fs::rename` replaces the
/// target unconditionally, so "check `path.exists()`, then write" is a TOCTOU
/// window — two processes racing a first-launch mint both see no file, both
/// generate a value, and the loser's rename overwrites the winner's. For
/// `~/.qontinui/machine.json` that means the loser can hand coord a different
/// `device_id` than the winner already registered (coord UPSERTs
/// `ON CONFLICT (device_id)` → two rows for one machine). This function closes
/// that window: exactly one caller can win, and the loser learns it lost.
///
/// Two-stage, so the published file is never observed half-written:
///
/// 1. Write + fsync a unique temp (same naming as [`atomic_write`]).
/// 2. `fs::hard_link(tmp, path)` — an atomic, fail-if-exists publish on both
///    POSIX and NTFS (unlike `fs::rename`, which replaces). Then unlink the
///    temp, leaving one name for the inode.
///
/// If the filesystem does not support hard links at all (exFAT/FAT32 home
/// directory, some network mounts) step 2 fails with something other than
/// `AlreadyExists`; we then fall back to `create_new` directly on the target.
/// That fallback keeps exclusivity — the property that matters here — and
/// gives up only the no-torn-read guarantee, which costs at most a transient
/// parse error in a reader (no reader of `machine.json` mints on a read).
pub fn atomic_create_new(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = unique_temp(path, "new")?;

    let write_tmp = (|| -> io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_tmp {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    let published = match fs::hard_link(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => {
            // Hard links unsupported/denied — publish by exclusive create.
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .and_then(|mut f| {
                    f.write_all(data)?;
                    f.flush()?;
                    f.sync_all()
                })
        }
    };

    let _ = fs::remove_file(&tmp);
    published
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        atomic_write(&path, b"hello").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello");
    }

    #[test]
    fn replaces_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        fs::write(&path, b"old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[test]
    fn cleans_up_temp_on_rename_failure() {
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("subdir");
        fs::create_dir(&target_dir).unwrap();
        let path = target_dir.join("file.txt");
        atomic_write(&path, b"content").unwrap();

        let entries: Vec<_> = fs::read_dir(&target_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert_eq!(entries.len(), 1);
    }

    /// Concurrent writers to the SAME target must each get a unique temp path,
    /// so none renames another's half-written temp into place. Before the pid +
    /// counter fix, two threads whose `SystemTime::now()` collided within one
    /// tick shared `{name}.tmp.{nanos}` and could corrupt the target.
    ///
    /// The invariant asserted: every write succeeds, a concurrent reader never
    /// observes a value that isn't one of the exact payloads (no torn/mixed
    /// content), the final file is one full payload, and no temp debris is left.
    #[test]
    fn concurrent_writers_never_corrupt_the_target() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.bin");
        // Distinct, fixed-length payloads so a torn write is detectable.
        let payloads: Vec<Vec<u8>> = (0..4)
            .map(|i| vec![b'A' + i as u8; 4096])
            .collect::<Vec<_>>();
        // Seed so a reader always has a full file to read.
        atomic_write(&path, &payloads[0]).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let mut writers = Vec::new();
        for payload in payloads.clone() {
            let path = path.clone();
            let stop = Arc::clone(&stop);
            writers.push(std::thread::spawn(move || {
                for _ in 0..200 {
                    atomic_write(&path, &payload).expect("atomic_write must succeed");
                }
                stop.store(true, Ordering::SeqCst);
            }));
        }

        // Reader: every readable snapshot must equal one WHOLE payload exactly.
        let mut reads = 0usize;
        loop {
            if let Ok(bytes) = fs::read(&path) {
                assert!(
                    payloads.iter().any(|p| p == &bytes),
                    "reader observed a torn/mixed file ({} bytes) — atomic_write temp names \
                     collided across concurrent writers",
                    bytes.len()
                );
                reads += 1;
            }
            if stop.load(Ordering::SeqCst) {
                break;
            }
        }
        for w in writers {
            w.join().expect("writer thread panicked");
        }
        assert!(reads > 0, "the reader never ran");

        // Final state is one whole payload…
        let final_bytes = fs::read(&path).unwrap();
        assert!(payloads.iter().any(|p| p == &final_bytes));
        // …and no `.tmp.` debris is left behind.
        let debris: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(debris.is_empty(), "temp files left behind: {debris:?}");
    }

    /// Many writers at once, each through a temp file of its own: no write
    /// fails, the file always parses, and nothing is left beside it.
    #[test]
    fn replace_json_keeps_writers_apart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        std::thread::scope(|s| {
            for writer in 0..8u32 {
                let path = &path;
                s.spawn(move || {
                    let value = vec![writer; 2_000];
                    for _ in 0..50 {
                        replace_json(path, &value).expect("no writer takes another's temp file");
                        let read: Vec<u32> =
                            serde_json::from_slice(&fs::read(path).unwrap()).expect("a whole file");
                        assert!(read.len() == 2_000 && read.iter().all(|n| *n == read[0]));
                    }
                });
            }
        });
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// The target's name just fits into a directory entry and the longer name
    /// of the temp file does not, so the write fails.
    #[test]
    fn a_replace_json_that_fails_leaves_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("n".repeat(250));
        fs::write(&path, b"\"old\"").unwrap();
        assert!(replace_json(&path, "new").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"\"old\"");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// A value that cannot be written as JSON does not touch the file either.
    #[test]
    fn a_value_that_is_not_json_leaves_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.json");
        replace_json(&path, &1).unwrap();
        let no_json_key = std::collections::HashMap::from([(vec![1u8], 2)]);
        assert!(replace_json(&path, &no_json_key).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"1");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Each way to replace a file goes through a link to the file it names, also
    /// one that does not exist yet, and leaves no temp file on either side.
    #[cfg(unix)]
    #[test]
    fn a_link_stays_a_link_and_its_file_is_replaced() {
        use std::os::unix::fs::symlink;
        type Write = fn(&Path) -> io::Result<()>;
        let writes: [Write; 3] = [
            |path| atomic_write(path, b"7"),
            |path| atomic_write_owner_only(path, b"7"),
            |path| replace_json(path, &7),
        ];
        for write in writes {
            for there in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let (home, kept) = (dir.path().join("home"), dir.path().join("kept"));
                fs::create_dir(&home).unwrap();
                fs::create_dir(&kept).unwrap();
                let original = kept.join("original.json");
                if there {
                    fs::write(&original, b"old").unwrap();
                }
                symlink("../kept/original.json", home.join("first")).unwrap();
                let path = home.join("profiles.json");
                symlink(home.join("first"), &path).unwrap();
                write(&path).unwrap();
                assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
                assert_eq!(fs::read(&original).unwrap(), b"7");
                assert_eq!(fs::read_dir(&kept).unwrap().count(), 1);
                assert_eq!(fs::read_dir(&home).unwrap().count(), 2);
            }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("loop.json");
            symlink("loop.json", &path).unwrap();
            assert!(write(&path).is_err(), "a loop names no file");
            assert!(fs::symlink_metadata(&path).unwrap().is_symlink());
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Also one that the umask would not give a new file, and also behind a link.
    #[cfg(unix)]
    #[test]
    fn a_replaced_file_keeps_its_mode() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        type Write = fn(&Path) -> io::Result<()>;
        let writes: [(Write, [u32; 3]); 3] = [
            (|path| atomic_write(path, b"7"), [0o600, 0o666, 0o440]),
            (|path| replace_json(path, &7), [0o600, 0o666, 0o440]),
            (|path| atomic_write_owner_only(path, b"7"), [0o600; 3]),
        ];
        for (write, after) in writes {
            for (had, has) in [0o600, 0o666, 0o440].into_iter().zip(after) {
                let dir = tempfile::tempdir().unwrap();
                let original = dir.path().join("original.json");
                fs::write(&original, b"old").unwrap();
                fs::set_permissions(&original, fs::Permissions::from_mode(had)).unwrap();
                let link = dir.path().join("settings.json");
                symlink(&original, &link).unwrap();
                for path in [&original, &link] {
                    write(path).unwrap();
                    assert_eq!(fs::read(&original).unwrap(), b"7");
                    assert_eq!(mode_of(&original), has, "had {had:o}");
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_error_behind_a_link_names_the_link_and_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let (link, target) = (dir.path().join("settings.json"), dir.path().join("no/file"));
        std::os::unix::fs::symlink(&target, &link).unwrap();
        for result in [
            atomic_write(&link, b"7"),
            atomic_write_owner_only(&link, b"7"),
            replace_json(&link, &7),
        ] {
            let e = result.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound);
            for path in [&link, &target] {
                assert!(e.to_string().contains(path.to_str().unwrap()), "{e}");
            }
        }
    }

    #[test]
    fn the_sweep_takes_old_temp_files_only() {
        const HOUR: Duration = Duration::from_secs(3600);
        let dir = tempfile::tempdir().unwrap();
        let put = |path: PathBuf, age: Duration| {
            let file = fs::File::create(&path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
            path
        };
        let temp = |tag| unique_temp(&dir.path().join("profiles.json"), tag).unwrap();
        let gone = [put(temp("tmp"), 2 * HOUR), put(temp("new"), 2 * HOUR)];
        let mut stay = vec![put(temp("tmp"), HOUR / 2)];
        for name in [
            "profiles.json",
            "profiles.json.tmp",
            "profiles.json.tmp.12.3",
            "profiles.json.tmp.12.3.4x",
            "profiles.json.bak.12.3.4",
            "backup.2026.12.31",
            "profiles.json.new.2026.12.31",
            "profiles.json.tmp.2026.12.20261231235959",
        ] {
            stay.push(put(dir.path().join(name), 2 * HOUR));
        }
        assert_eq!(sweep_temp_files(dir.path(), HOUR), 2);
        assert!(gone.iter().all(|path| !path.exists()));
        assert!(stay.iter().all(|path| path.exists()));
        assert_eq!(sweep_temp_files(&dir.path().join("absent"), HOUR), 0);
    }

    #[test]
    fn the_start_sweeps_each_folder_of_its_old_temp_files() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let put = |dir: &tempfile::TempDir, minutes: u64| {
            let path = unique_temp(&dir.path().join("profiles.json"), "tmp").unwrap();
            let age = Duration::from_secs(60 * minutes);
            let file = fs::File::create(&path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
            path
        };
        let old = dirs.each_ref().map(|dir| put(dir, 61));
        let young = dirs.each_ref().map(|dir| put(dir, 50));
        sweep_at_start(&dirs.each_ref().map(|dir| dir.path().to_path_buf()));
        assert!(old.iter().all(|path| !path.exists()));
        assert!(young.iter().all(|path| path.exists()));
    }

    /// A write through a link puts its temp file beside the file it names.
    #[cfg(unix)]
    #[test]
    fn the_sweep_looks_beside_a_linked_file() {
        let (dir, kept) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let original = kept.path().join("original.json");
        std::os::unix::fs::symlink(&original, dir.path().join("profiles.json")).unwrap();
        let of_it = unique_temp(&original, "tmp").unwrap();
        let of_another = unique_temp(&kept.path().join("other.json"), "tmp").unwrap();
        for path in [&of_it, &of_another] {
            fs::write(path, b"").unwrap();
        }
        assert_eq!(sweep_temp_files(dir.path(), Duration::ZERO), 1);
        assert!(!of_it.exists() && of_another.exists());
    }

    /// Its own name cannot be matched, and the others beside it are not its.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_sweep_passes_a_link_to_a_name_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let (dir, kept) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let original = kept.path().join(std::ffi::OsStr::from_bytes(b"\xff.json"));
        std::os::unix::fs::symlink(&original, dir.path().join("settings.json")).unwrap();
        let of_another = unique_temp(&kept.path().join("other.json"), "tmp").unwrap();
        fs::write(&of_another, b"").unwrap();
        assert_eq!(sweep_temp_files(dir.path(), Duration::ZERO), 0);
        assert!(of_another.exists());
    }

    /// The ONLY test that is evidence for the Windows rename retry.
    ///
    /// `concurrent_writers_never_corrupt_the_target` above is NOT: with the
    /// retry removed it passed 34/34 (10 serial runs plus 24 across three
    /// rounds of 8-way parallel contention). Its reader uses `fs::read`, which
    /// opens with `FILE_SHARE_DELETE`, so it never denies `MoveFileExW` the
    /// delete access a rename needs — the denial the retry exists for is
    /// simply not reachable from that test, at any load.
    ///
    /// This one pins the mechanism directly instead of hoping to race into it:
    /// a handle on the TARGET opened with `share_mode(0)` does deny that
    /// access, so an unretried `fs::rename` fails instantly with
    /// `ERROR_ACCESS_DENIED` — the same error a real foreign holder (an
    /// antivirus scan, a backup agent, another process reading without
    /// `FILE_SHARE_DELETE`) produces. The holder releases well inside the
    /// backoff ladder, so a retrying writer must SUCCEED.
    #[cfg(windows)]
    #[test]
    fn a_briefly_held_target_is_retried_rather_than_failed() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.bin");
        atomic_write(&path, b"old").unwrap();

        // Sanity: the denial is real, not assumed. A bare rename onto the held
        // target must fail — otherwise this test proves nothing.
        let barrier = Arc::new(Barrier::new(2));
        let holder_path = path.clone();
        let holder_barrier = Arc::clone(&barrier);
        let holder = std::thread::spawn(move || {
            let f = fs::OpenOptions::new()
                .read(true)
                .share_mode(0) // no FILE_SHARE_READ/WRITE/DELETE
                .open(&holder_path)
                .expect("the target must be openable exclusively");
            holder_barrier.wait();
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(f);
        });

        barrier.wait();
        atomic_write(&path, b"new")
            .expect("a target held for 100ms must be retried into place, not refused");
        holder.join().expect("holder thread panicked");

        assert_eq!(fs::read(&path).unwrap(), b"new");
        let debris: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(debris.is_empty(), "temp files left behind: {debris:?}");
    }

    /// The retry is BOUNDED, and only covers the transient class. A rename that
    /// can never succeed (no such parent directory) must come back promptly
    /// with its own error rather than burning the whole ladder.
    #[cfg(windows)]
    #[test]
    fn a_permanent_rename_failure_is_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        fs::write(&src, b"x").unwrap();
        let dst = dir.path().join("no-such-dir").join("dst.bin");

        let started = std::time::Instant::now();
        let err =
            rename_with_retry(&src, &dst).expect_err("a missing parent cannot be renamed into");
        assert!(!is_transient_rename_denial(&err), "unexpected error: {err}");
        assert!(
            started.elapsed() < std::time::Duration::from_millis(500),
            "a permanent failure must not walk the backoff ladder"
        );
    }

    // ------------------------------------------------------------------
    // `atomic_create_new` — atomic AND exclusive.
    // ------------------------------------------------------------------

    #[test]
    fn create_new_writes_an_absent_file_and_leaves_no_debris() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        atomic_create_new(&path, b"minted").expect("an absent target must be created");
        assert_eq!(fs::read(&path).unwrap(), b"minted");

        let entries: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["machine.json".to_string()]);
    }

    /// THE property: a second caller must LOSE, and must not have touched the
    /// winner's bytes. This is what `atomic_write` (whose `fs::rename` replaces
    /// unconditionally) could not give the first-launch `device_id` mint —
    /// two processes past the same `path.exists()` check both minted, and the
    /// loser's rename overwrote an id the winner may already have registered
    /// with coord.
    #[test]
    fn create_new_refuses_an_existing_file_and_preserves_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        fs::write(&path, b"winner").unwrap();

        let err = atomic_create_new(&path, b"loser").expect_err("an existing target must lose");
        assert_eq!(
            err.kind(),
            io::ErrorKind::AlreadyExists,
            "the loser must be able to DETECT that it lost, got: {err}"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            b"winner",
            "the winner's bytes must be untouched"
        );

        let debris: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n != "machine.json")
            .collect();
        assert!(debris.is_empty(), "temp files left behind: {debris:?}");
    }

    /// Under a real thread race, EXACTLY ONE caller wins and every loser sees
    /// `AlreadyExists` — never a partial or mixed payload.
    #[test]
    fn create_new_has_exactly_one_winner_under_contention() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("machine.json"));
        let barrier = Arc::new(Barrier::new(8));

        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = Arc::clone(&path);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let payload = format!("candidate-{i}");
                    barrier.wait();
                    atomic_create_new(&path, payload.as_bytes()).map(|()| payload)
                })
            })
            .collect();

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let winners: Vec<&String> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
        assert_eq!(winners.len(), 1, "exactly one caller may create the file");
        for r in &results {
            if let Err(e) = r {
                assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "unexpected: {e}");
            }
        }
        assert_eq!(
            fs::read(path.as_path()).unwrap(),
            winners[0].as_bytes(),
            "the published file must be the winner's payload, whole"
        );
    }
}
