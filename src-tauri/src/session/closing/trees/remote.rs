//! Does a remote have a commit?
//!
//! Asked from an empty repository that is made for the question. A repository
//! that has the commit itself says yes without asking. When it is told to fetch
//! this commit alone it does ask, but then cuts off its own history there.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use super::git::{command, run};

const LIMIT: Duration = Duration::from_secs(30);

/// Does the repository at `url` have `commit`? `Err` when it did not say so.
/// `folder`: what a relative `url` starts from.
pub(super) fn has(url: &str, commit: &str, folder: &Path, until: Instant) -> Result<bool, String> {
    let until = until.min(Instant::now() + LIMIT);
    let empty = tempfile::Builder::new()
        .prefix("closing-")
        .tempdir()
        .map_err(|e| format!("no folder to ask from: {e}"))?;

    let mut init = command();
    init.env("GIT_DEFAULT_HASH", hash_of(commit))
        .args(["init", "--quiet", "--bare", "--template="])
        .arg(empty.path());
    let made = run(init, until).map_err(|why| format!("git init {why}"))?;
    if !made.ok {
        return Err(format!("git init failed: {}", made.why()));
    }

    let mut question = fetch_into(empty.path(), url, commit);
    question.current_dir(folder);
    let answer = run(question, until).map_err(|why| format!("git fetch {why}"))?;
    if answer.ok {
        return Ok(true);
    }
    let said = String::from_utf8_lossy(&answer.err);
    if said.contains(&format!("not our ref {commit}")) {
        return Ok(false);
    }
    Err(format!("git fetch failed: {}", answer.why()))
}

/// Fetch `commit` alone, without its files and what came before it. Asks nobody
/// for a password.
fn fetch_into(empty: &Path, url: &str, commit: &str) -> Command {
    let mut fetch = command();
    fetch
        .envs(qontinui_runner_lib::git_posture::non_interactive_git_env())
        // ssh would open a window of its own.
        .env("SSH_ASKPASS_REQUIRE", "never")
        .arg("--git-dir")
        .arg(empty)
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        // git would take the address of a remote without a name for its name, and
        // then refuse one that begins with a slash.
        .args(["-c", &format!("remote.asked.url={url}")])
        .args(["fetch", "--quiet", "--no-tags", "--no-write-fetch-head"])
        .args(["--depth=1", "--filter=tree:0", "asked", commit]);
    fetch
}

fn hash_of(commit: &str) -> &'static str {
    if commit.len() == 64 {
        "sha256"
    } else {
        "sha1"
    }
}

#[cfg(test)]
#[path = "remote_tests.rs"]
mod tests;
