//! Real repositories for the tests: a remote that answers like GitHub, a clone of
//! it in a workspace, and worktrees beside the clone.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use session_lifecycle::closing::{Ms, SECOND};
use tempfile::TempDir;

use super::checkout::{at, readable, Checkout};
use crate::process_helpers::{no_window, output_with_timeout};

/// When the commits of the tests are made.
pub(super) const THEN: Ms = 1_700_000_000 * SECOND;

pub(super) fn soon() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

pub(super) struct World {
    _folder: TempDir,
    path: PathBuf,
}

impl World {
    /// The remote has a branch `main` with one commit.
    pub fn new() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let path = readable(&std::fs::canonicalize(folder.path()).unwrap());
        let world = World {
            _folder: folder,
            path,
        };
        world.bare("remote.git");
        world.clone_to("ws/app");
        commit(&world.app(), "read.me", "one", THEN);
        git(&world.app(), &["push", "-q", "origin", "main"]);
        git(&world.app(), &["remote", "set-head", "origin", "main"]);
        world
    }

    pub fn path(&self, name: &str) -> PathBuf {
        readable(&self.path.join(name))
    }

    pub fn workspace(&self) -> PathBuf {
        self.path("ws")
    }

    /// The main checkout.
    pub fn app(&self) -> PathBuf {
        self.path("ws/app")
    }

    /// An empty repository that hands out every commit it has, like GitHub.
    pub fn bare(&self, name: &str) -> String {
        let path = self.path(name).display().to_string();
        git(&self.path, &["init", "-q", "--bare", "-b", "main", &path]);
        for what in ["allowAnySHA1InWant", "allowFilter"] {
            let key = format!("uploadpack.{what}");
            git(&self.path(name), &["config", &key, "true"]);
        }
        path
    }

    pub fn clone_to(&self, name: &str) -> PathBuf {
        let (from, to) = (self.path("remote.git"), self.path(name));
        let [from, to] = [from, to].map(|path| path.display().to_string());
        git(
            &self.path,
            &["clone", "-q", "-c", "core.autocrlf=false", &from, &to],
        );
        self.path(name)
    }

    /// A worktree on a new branch `name`, at the `main` of the remote.
    pub fn worktree(&self, name: &str) -> Checkout {
        let path = self.path(&format!("ws/agent-worktrees/{name}/app"));
        let to = path.display().to_string();
        let args = [
            "worktree",
            "add",
            "-q",
            "--no-track",
            "-b",
            name,
            &to,
            "origin/main",
        ];
        git(&self.app(), &args);
        at(&path).unwrap().unwrap()
    }

    /// Somebody else changes `main` at the remote, with what `change` does in a
    /// clone of theirs.
    pub fn at_the_remote(&self, change: impl FnOnce(&Path)) {
        let theirs = self.clone_to("theirs");
        change(&theirs);
        git(&theirs, &["push", "-q", "origin", "main"]);
        std::fs::remove_dir_all(&theirs).unwrap();
    }

    /// The branch goes at the remote, and nobody here hears of it but by
    /// deleting what is known of it.
    pub fn remote_deletes_only_there(&self, branch: &str) {
        git(&self.path("remote.git"), &["branch", "-q", "-D", branch]);
        let here = self.app().join(".git/refs/remotes/origin").join(branch);
        std::fs::remove_file(here).unwrap();
    }

    /// The branch goes at the remote, with its commits when `forget`, and here.
    pub fn remote_deletes(&self, branch: &str, forget: bool) {
        let remote = self.path("remote.git");
        git(&remote, &["branch", "-q", "-D", branch]);
        if forget {
            git(&remote, &["gc", "-q", "--prune=now"]);
        }
        git(&self.app(), &["fetch", "-q", "--prune"]);
    }
}

/// Make `link` lead to the folder `target`, which need not be there.
pub(super) fn link(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(target, link).is_err() {
        // Only an administrator may make those, but everybody may make a junction.
        let mut cmd = no_window("cmd");
        cmd.args(["/c", "mklink", "/J"]);
        cmd.args([link, target].map(|path| path.display().to_string().replace('/', "\\")));
        let made = output_with_timeout(cmd, Duration::from_secs(60)).unwrap();
        assert!(made.status.success(), "{made:?}");
    }
}

/// A folder on a disk that is away.
pub(super) fn out_of_reach(world: &World) -> PathBuf {
    unused_drive().unwrap_or_else(|| {
        let folder = world.path("away");
        if folder.symlink_metadata().is_err() {
            link(&world.path("disk/trees"), &folder);
        }
        folder
    })
}

/// Only Windows has more than one root.
fn unused_drive() -> Option<PathBuf> {
    let drives = ('E'..='Z').filter(|_| cfg!(windows));
    let mut roots = drives.map(|letter| PathBuf::from(format!("{letter}:/")));
    roots.find(|root| root.symlink_metadata().is_err())
}

pub(super) fn git(folder: &Path, args: &[&str]) -> String {
    let mut git = no_window("git");
    git.current_dir(folder).args(args);
    done(git)
}

/// Write a file, with the folders it is in.
pub(super) fn write(file: &Path, text: &str) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

/// A commit of one file, made at `at`. No other test makes the same one: what is
/// known about a commit is kept for all of them.
pub(super) fn commit(tree: &Path, file: &str, text: &str, at: Ms) -> String {
    write(&tree.join(file), text);
    git(tree, &["add", "--", file]);
    let date = format!("@{} +0000", at / SECOND);
    let mut git_commit = no_window("git");
    git_commit
        .current_dir(tree)
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date)
        .args(["commit", "-q", "-m"])
        .arg(tree);
    done(git_commit);
    git(tree, &["rev-parse", "HEAD"])
}

/// Run it as somebody who has no settings of their own.
fn done(mut git: Command) -> String {
    git.env("GIT_CONFIG_GLOBAL", "/dev/null");
    git.env("GIT_CONFIG_NOSYSTEM", "1");
    for (n, (key, value)) in [
        ("user.name", "A Test"),
        ("user.email", "test@example.org"),
        ("gc.auto", "0"),
    ]
    .iter()
    .enumerate()
    {
        git.env(format!("GIT_CONFIG_KEY_{n}"), key);
        git.env(format!("GIT_CONFIG_VALUE_{n}"), value);
        git.env("GIT_CONFIG_COUNT", (n + 1).to_string());
    }
    let output = output_with_timeout(git, Duration::from_secs(120)).unwrap();
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{said}");
    String::from_utf8(output.stdout).unwrap().trim().to_string()
}
