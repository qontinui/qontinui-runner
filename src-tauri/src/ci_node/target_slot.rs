//! One persistent cargo target per CONCURRENT dispatch of a repo.
//!
//! cargo judges a path crate fresh by comparing source mtimes with the time of
//! the last build in the target. It compares neither contents nor the checkout
//! path. Two dispatches of one repo that overlap on a single target therefore
//! hand each other binaries: the one that builds second finds artifacts newer
//! than its own checkout and tests the other dispatch's code. (Units that
//! depend on a path outside the workspace escape this, because cargo hashes that
//! path; the crate's build script does not.)
//!
//! So a dispatch owns its target exclusively, and owns it **from before its
//! checkout** until the dispatch returns. The order matters as much as the
//! exclusivity: a dispatch that checked out and then waited for the target
//! would find the previous holder's build newer than its files, and replay it.
//! Claimed first, every earlier build in the slot predates the checkout.
//!
//! Overlapping dispatches get separate slots rather than queueing, so the
//! node's admitted concurrency is kept. Slot 0 is `<root>/.ci-target/<repo>`;
//! slot n is `<repo>@<n>` beside it, created only when that many dispatches of
//! the repo really do overlap. The claim is an OS file lock on
//! `<slot>.lock`, so it also holds against another runner process on the same
//! root and is released by the kernel if this one dies. (Build processes that
//! outlive a crashed runner are not covered: they can still write to the slot.)

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};

/// The highest configurable build concurrency; bounds the search.
const MAX_SLOTS: u32 = super::settings_directive::MAX_CONCURRENT_BUILDS_MAX;

const TRASH_PREFIX: &str = ".trash-";

/// An exclusively held CI target dir. Dropping it releases the slot.
pub(crate) struct TargetSlot {
    dir: PathBuf,
    lock: File,
}

impl TargetSlot {
    /// The `CARGO_TARGET_DIR` of this slot.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TargetSlot {
    /// Unlock explicitly: closing the file is not enough while a child process
    /// between fork and exec still has a copy of it, and Windows may delay an
    /// unlock-on-close. A released slot would then read as held.
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

fn targets_root(root: &Path) -> PathBuf {
    root.join(".ci-target")
}

/// `Ok(None)` when another holder has the lock.
fn try_lock(targets: &Path, name: &str) -> std::io::Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(targets.join(format!("{name}.lock")))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

/// Claim the lowest free target slot of `repo_name`. Never waits.
///
/// Call it BEFORE the dispatch's checkout (see the module docs).
pub(crate) fn claim(root: &Path, repo_name: &str) -> Result<TargetSlot, String> {
    let targets = targets_root(root);
    std::fs::create_dir_all(&targets).map_err(|e| format!("create {}: {e}", targets.display()))?;
    for n in 0..MAX_SLOTS {
        let name = if n == 0 {
            repo_name.to_string()
        } else {
            format!("{repo_name}@{n}")
        };
        match try_lock(&targets, &name) {
            Ok(Some(lock)) => {
                return Ok(TargetSlot {
                    dir: targets.join(name),
                    lock,
                })
            }
            Ok(None) => {}
            Err(e) => return Err(format!("lock CI target slot {name}: {e}")),
        }
    }
    Err(format!(
        "all {MAX_SLOTS} CI target slots of {repo_name} are held"
    ))
}

/// Free the disk the extra (`@<n>`) slots hold, for every repo, leaving held
/// slots and every slot 0 alone. Called when the disk floor refuses a build:
/// nothing else ever removes these.
///
/// Each idle slot is renamed aside while its lock is held, so no claim can see
/// a half-deleted target. Blocks until the deletion is done.
pub(crate) fn reclaim_idle_extra_slots(root: &Path) {
    let targets = targets_root(root);
    let mut trash = Vec::new();
    for entry in std::fs::read_dir(&targets).into_iter().flatten().flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // Left by a process that died mid-delete, or still being deleted by
        // another dispatch's reclaim: removing it twice is harmless.
        if name.starts_with(TRASH_PREFIX) {
            trash.push(path);
            continue;
        }
        // Only the `<repo>@<n>` names `claim` creates.
        if name
            .rsplit_once('@')
            .is_none_or(|(_, n)| n.parse::<u32>().is_err())
        {
            continue;
        }
        if let Ok(Some(lock)) = try_lock(&targets, &name) {
            let aside = targets.join(format!("{TRASH_PREFIX}{name}-{}", uuid::Uuid::new_v4()));
            match std::fs::rename(&path, &aside) {
                Ok(()) => trash.push(aside),
                Err(e) => tracing::warn!("ci_node: could not retire {}: {e}", path.display()),
            }
            // Explicit for the reason on `TargetSlot`'s `Drop`.
            let _ = lock.unlock();
        }
    }
    for dir in trash {
        tracing::info!("ci_node: removing idle extra CI target {}", dir.display());
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            tracing::warn!("ci_node: could not remove {}: {e}", dir.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_claims_get_separate_slots_and_a_released_slot_is_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let first = claim(tmp.path(), "qontinui-coord").unwrap();
        let second = claim(tmp.path(), "qontinui-coord").unwrap();
        let other = claim(tmp.path(), "qontinui-runner").unwrap();
        let targets = tmp.path().join(".ci-target");
        assert_eq!(first.dir(), targets.join("qontinui-coord"));
        assert_eq!(second.dir(), targets.join("qontinui-coord@1"));
        assert_eq!(other.dir(), targets.join("qontinui-runner"));

        drop(first);
        let third = claim(tmp.path(), "qontinui-coord").unwrap();
        assert_eq!(third.dir(), targets.join("qontinui-coord"));
    }

    #[test]
    fn reclaim_removes_only_idle_extra_slots() {
        let tmp = tempfile::tempdir().unwrap();
        let zero = claim(tmp.path(), "r").unwrap();
        let held = claim(tmp.path(), "r").unwrap();
        let idle = claim(tmp.path(), "r").unwrap();
        for slot in [&zero, &held, &idle] {
            std::fs::create_dir_all(slot.dir().join("debug")).unwrap();
        }
        let (zero_dir, idle_dir) = (zero.dir().to_path_buf(), idle.dir().to_path_buf());
        drop(zero);
        drop(idle);
        let by_hand = tmp.path().join(".ci-target/keep@me");
        std::fs::create_dir_all(&by_hand).unwrap();

        reclaim_idle_extra_slots(tmp.path());

        assert!(zero_dir.exists(), "slot 0 is the warm cache");
        assert!(held.dir().exists(), "a held slot is in use");
        assert!(!idle_dir.exists());
        assert!(by_hand.exists(), "not a slot name");
    }

    /// Two dispatches overlap: A checks out, B checks out, B builds, A builds.
    /// Returns what A's build then runs.
    fn what_a_runs_after_b(target_a: &Path, target_b: &Path, tmp: &Path) -> String {
        let checkout = |who: &str| {
            let dir = tmp.join(who);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                "[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
                 [workspace]\n",
            )
            .unwrap();
            std::fs::write(
                dir.join("src/main.rs"),
                format!("fn main() {{ print!(\"{who}\"); }}\n"),
            )
            .unwrap();
            dir
        };
        let run = |dir: &Path, target: &Path| {
            let out = std::process::Command::new(env!("CARGO"))
                .args(["run", "--quiet", "--offline"])
                .current_dir(dir)
                .env("CARGO_TARGET_DIR", target)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        let a = checkout("a");
        let b = checkout("b");
        // Past one-second mtime granularity.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(run(&b, target_b), "b");
        run(&a, target_a)
    }

    #[test]
    fn overlapping_dispatches_each_run_their_own_code() {
        // Control: on one shared target, A runs B's binary. Without this the
        // assertion below could not fail.
        let shared = tempfile::tempdir().unwrap();
        let target = shared.path().join("target");
        assert_eq!(
            what_a_runs_after_b(&target, &target, shared.path()),
            "b",
            "cargo no longer replays a newer build of another checkout; \
             re-check whether the slots are still needed"
        );

        let tmp = tempfile::tempdir().unwrap();
        let slot_a = claim(tmp.path(), "probe").unwrap();
        let slot_b = claim(tmp.path(), "probe").unwrap();
        assert_eq!(
            what_a_runs_after_b(slot_a.dir(), slot_b.dir(), tmp.path()),
            "a"
        );
    }

    /// The claim must come before the checkout: claimed after it, a slot's
    /// previous build can be newer than this dispatch's files.
    #[test]
    fn run_dispatch_claims_the_target_before_it_checks_out() {
        let source = include_str!("executor.rs");
        let claim = source.find("target_slot::claim(").expect("claim call");
        let checkout = source
            .find("super::checkout::prepare_worktree(")
            .expect("checkout call");
        assert!(claim < checkout);
        // The build runs in the claimed slot, not in a path of its own.
        assert!(source.contains("let ci_target_dir = target_slot.dir()"));
    }
}
