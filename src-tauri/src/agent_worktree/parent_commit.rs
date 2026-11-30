//! Make a worktree's parent commit present in the source checkout BEFORE
//! `git worktree add` forks from it.
//!
//! Coord decides a row's `parent_sha` from GitHub (the default branch's head
//! as its canonical mirror last saw it). The checkout the runner forks from is
//! a separate clone with its own fetch history, so that sha can be newer than
//! anything this clone has. `git worktree add -b <branch> <sha>` then fails
//! with `fatal: invalid reference: <sha>`, and the spawn is refused.
//!
//! Measured 2026-11-16..30 from coord's CloudWatch logs: 12 of 21
//! coord-dispatched escalate-review launches were refused that way, on three
//! devices — coord finding `cb6af09b-4c16-4e75-85b5-aff1474b9e77` (Phase 0 of
//! plan `2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded`).
//! The coord-dispatched launch path (`agent_runtime::materialize_worktrees`)
//! did no fetch at all — the "locality fetch" lived only on the
//! runner-initiated allocate path ([`super::materialize_one_worktree`]), and
//! even there it was a best-effort `git fetch origin <default>` whose failure
//! was logged and ignored, followed by a `worktree add` that never checked the
//! object had arrived.
//!
//! [`ensure_parent_commit`] is the one guarantee both paths now share:
//!
//! 0. Refuse a `sha` that is not 40 or 64 hex digits before any git call — it
//!    reaches git's argv, so an option-shaped value (`--upload-pack=…`) must
//!    never get there. [`ParentCommitError::InvalidSha`].
//! 1. `git cat-file -e <sha>^{commit}` — present: done, nothing fetched.
//! 2. `git fetch --no-tags -- origin <sha>` — GitHub serves any reachable sha
//!    (protocol v2), so this fetches the exact commit coord chose, wherever it
//!    is reachable from.
//! 3. `git fetch --no-tags -- origin +refs/heads/<default>:refs/remotes/origin/<default>`
//!    — the fallback for a server that refuses a by-sha want. The explicit
//!    refspec updates `origin/<default>` even when the clone's configured
//!    `remote.origin.fetch` does not map it. `<default>` comes from
//!    [`super::resolve_local_default_branch`] (the shared `git_trunk`
//!    resolver, which verifies the ref), resolved inside this function so the
//!    async caller never runs it on a worker.
//!
//! Each fetch is bounded by [`PARENT_FETCH_TIMEOUT`] and every failure is
//! logged with git's stderr. If the commit is still absent after both, the
//! result is [`ParentCommitError::Missing`] naming the sha, the remote URL and
//! each attempt's outcome, so the spawn-failed reason says why rather than
//! repeating git's bare `invalid reference`.

use std::path::Path;
use std::time::Duration;

use tracing::{info, warn};

/// Upper bound on each fetch [`ensure_parent_commit`] runs. A fetch that
/// blocks on a credential prompt or an unreachable remote is cut off here and
/// reported as a timed-out attempt.
pub(crate) const PARENT_FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// Bound for the local, non-network probes (`cat-file`, `remote get-url`).
const LOCAL_GIT_TIMEOUT: Duration = Duration::from_secs(30);

/// How the parent commit came to be present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParentCommitSource {
    /// The checkout already had it; nothing was fetched.
    AlreadyPresent,
    /// `git fetch origin <sha>` brought it.
    FetchedBySha,
    /// The default-branch fetch brought it (the by-sha fetch did not).
    FetchedDefaultBranch,
}

/// One fetch [`ensure_parent_commit`] ran and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FetchAttempt {
    /// The git arguments, space-joined (`fetch --no-tags -- origin <sha>`).
    pub command: String,
    /// `ok`, or git's trimmed stderr / the spawn or timeout error.
    pub outcome: String,
}

/// The parent commit is absent from the checkout and no fetch brought it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParentCommitMissing {
    pub sha: String,
    pub checkout: String,
    /// `git remote get-url origin`, or why it could not be read.
    pub remote: String,
    pub attempts: Vec<FetchAttempt>,
}

impl std::fmt::Display for ParentCommitMissing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "parent commit {} is not present in {} and could not be fetched from origin ({})",
            self.sha, self.checkout, self.remote
        )?;
        for a in &self.attempts {
            write!(f, "; `git {}` -> {}", a.command, a.outcome)?;
        }
        Ok(())
    }
}

/// Why [`ensure_parent_commit`] could not vouch for the parent commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParentCommitError {
    /// `sha` is not 40 or 64 hex digits; no git command was run.
    InvalidSha { sha: String },
    /// The commit is absent and no fetch brought it.
    Missing(ParentCommitMissing),
    /// The presence check did not run to completion (its blocking task
    /// panicked or was cancelled). Whether the commit is present, and how far
    /// any fetch got, is UNKNOWN.
    Incomplete {
        sha: String,
        checkout: String,
        detail: String,
    },
}

impl std::fmt::Display for ParentCommitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSha { sha } => write!(
                f,
                "parent sha {sha:?} is not a 40- or 64-digit hex object id; no git command was run"
            ),
            Self::Missing(m) => m.fmt(f),
            Self::Incomplete {
                sha,
                checkout,
                detail,
            } => write!(
                f,
                "the presence check for parent commit {sha} in {checkout} did not complete \
                 (outcome unknown): {detail}"
            ),
        }
    }
}

impl std::error::Error for ParentCommitError {}

/// `true` for a full object id: 40 (SHA-1) or 64 (SHA-256) hex digits, either
/// case. Nothing else may reach git's argv as a parent.
fn is_object_id(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Run one git command in `checkout`, bounded by `timeout`. `Ok(stdout)` on
/// exit 0, else `Err` carrying git's stderr (or the spawn/timeout error).
fn git(checkout: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(args).current_dir(checkout);
    let out = crate::process_helpers::output_with_timeout(cmd, timeout)
        .map_err(|e| format!("failed to run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("exit {}", out.status)
        } else {
            stderr
        })
    }
}

/// `sha` must already have passed [`is_object_id`] (so it cannot read as an
/// option; `cat-file` takes no `--` before its object).
fn commit_present(checkout: &Path, sha: &str) -> bool {
    git(
        checkout,
        &["cat-file", "-e", &format!("{sha}^{{commit}}")],
        LOCAL_GIT_TIMEOUT,
    )
    .is_ok()
}

/// Run one fetch, log its outcome, and record it.
fn fetch(checkout: &Path, args: &[&str], attempts: &mut Vec<FetchAttempt>) {
    let command = args.join(" ");
    let outcome = match git(checkout, args, PARENT_FETCH_TIMEOUT) {
        Ok(_) => {
            info!("parent fetch ok: {} `git {command}`", checkout.display());
            "ok".to_string()
        }
        Err(e) => {
            warn!(
                "parent fetch failed: {} `git {command}`: {e}",
                checkout.display()
            );
            e
        }
    };
    attempts.push(FetchAttempt { command, outcome });
}

/// Guarantee `sha` names a commit present in `checkout`, fetching it from
/// `origin` when it is absent. Blocking. See the module doc for the order of
/// attempts.
pub(crate) fn ensure_parent_commit(
    checkout: &Path,
    sha: &str,
) -> Result<ParentCommitSource, ParentCommitError> {
    if !is_object_id(sha) {
        warn!("parent sha {sha:?} refused before any git call: not a hex object id");
        return Err(ParentCommitError::InvalidSha {
            sha: sha.to_string(),
        });
    }
    if commit_present(checkout, sha) {
        return Ok(ParentCommitSource::AlreadyPresent);
    }
    info!(
        "parent commit {sha} absent from {}; fetching it from origin",
        checkout.display()
    );
    let mut attempts = Vec::with_capacity(2);

    fetch(
        checkout,
        &["fetch", "--no-tags", "--", "origin", sha],
        &mut attempts,
    );
    if commit_present(checkout, sha) {
        return Ok(ParentCommitSource::FetchedBySha);
    }

    let default_branch = super::resolve_local_default_branch(checkout);
    let refspec = format!("+refs/heads/{default_branch}:refs/remotes/origin/{default_branch}");
    fetch(
        checkout,
        &["fetch", "--no-tags", "--", "origin", &refspec],
        &mut attempts,
    );
    if commit_present(checkout, sha) {
        return Ok(ParentCommitSource::FetchedDefaultBranch);
    }

    let remote = git(
        checkout,
        &["remote", "get-url", "origin"],
        LOCAL_GIT_TIMEOUT,
    )
    .map(|s| s.trim().to_string())
    .unwrap_or_else(|e| format!("origin URL unreadable: {e}"));
    let missing = ParentCommitMissing {
        sha: sha.to_string(),
        checkout: checkout.display().to_string(),
        remote,
        attempts,
    };
    warn!("{missing}");
    Err(ParentCommitError::Missing(missing))
}

/// [`ensure_parent_commit`] on the blocking pool, serialised against every
/// other materialisation of the same checkout (the lock
/// [`super::materialize_serial`] documents). For async callers — the
/// coord-dispatched launch path. A blocking task that does not complete is
/// [`ParentCommitError::Incomplete`], never `Missing`.
pub(crate) async fn ensure_parent_commit_serialized(
    checkout: &Path,
    sha: &str,
) -> Result<ParentCommitSource, ParentCommitError> {
    let serialized = super::checkout_materialize_lock(checkout)
        .lock_owned()
        .await;
    let (c, s) = (checkout.to_path_buf(), sha.to_string());
    qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        let _serialized = serialized;
        ensure_parent_commit(&c, &s)
    })
    .await
    .unwrap_or_else(|e| {
        Err(ParentCommitError::Incomplete {
            sha: sha.to_string(),
            checkout: checkout.display().to_string(),
            detail: e.to_string(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn run(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A bare `origin`, a `pusher` clone that writes to it, and a `checkout`
    /// cloned BEFORE the commit under test was pushed.
    struct Fixture {
        _dir: tempfile::TempDir,
        pusher: PathBuf,
        checkout: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let origin = dir.path().join("origin.git");
        let pusher = dir.path().join("pusher");
        let checkout = dir.path().join("checkout");
        run(
            dir.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                origin.to_str().unwrap(),
            ],
        );
        let url = origin.to_str().unwrap();
        run(dir.path(), &["clone", "-q", url, pusher.to_str().unwrap()]);
        for (k, v) in [
            ("user.email", "t@t"),
            ("user.name", "t"),
            ("commit.gpgsign", "false"),
        ] {
            run(&pusher, &["config", k, v]);
        }
        run(&pusher, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        std::fs::write(pusher.join("a.txt"), "1\n").unwrap();
        run(&pusher, &["add", "a.txt"]);
        run(&pusher, &["commit", "-q", "-m", "one"]);
        run(&pusher, &["push", "-q", "origin", "main"]);
        run(
            dir.path(),
            &["clone", "-q", url, checkout.to_str().unwrap()],
        );
        Fixture {
            _dir: dir,
            pusher,
            checkout,
        }
    }

    /// Commit in `pusher` and push it to `origin` as `refspec`; returns the sha.
    fn push_new_commit(pusher: &Path, refspec: &str) -> String {
        std::fs::write(pusher.join("a.txt"), uuid::Uuid::new_v4().to_string()).unwrap();
        run(pusher, &["commit", "-q", "-am", "next"]);
        run(pusher, &["push", "-q", "origin", refspec]);
        run(pusher, &["rev-parse", "HEAD"])
    }

    fn worktree_add(checkout: &Path, sha: &str) -> std::process::Output {
        let target = checkout.parent().unwrap().join("wt");
        Command::new("git")
            .args([
                "worktree",
                "add",
                target.to_str().unwrap(),
                "-b",
                "agent/x",
                sha,
            ])
            .current_dir(checkout)
            .output()
            .unwrap()
    }

    /// The measured defect: coord's parent is origin/main's NEW head, which
    /// this clone has never fetched. Kills the mutant that skips the fetch —
    /// the add then fails with `invalid reference`, as the precondition below
    /// shows.
    #[test]
    fn fetches_a_parent_newer_than_the_clone_then_worktree_add_succeeds() {
        let fx = fixture();
        let sha = push_new_commit(&fx.pusher, "main");
        assert!(!commit_present(&fx.checkout, &sha), "precondition: absent");
        let pre = worktree_add(&fx.checkout, &sha);
        assert!(!pre.status.success());
        assert!(
            String::from_utf8_lossy(&pre.stderr).contains("invalid reference"),
            "the unfixed shape: {}",
            String::from_utf8_lossy(&pre.stderr)
        );

        let got = ensure_parent_commit(&fx.checkout, &sha);
        assert_eq!(got, Ok(ParentCommitSource::FetchedBySha));
        assert!(commit_present(&fx.checkout, &sha));
        let add = worktree_add(&fx.checkout, &sha);
        assert!(
            add.status.success(),
            "{}",
            String::from_utf8_lossy(&add.stderr)
        );
    }

    /// A parent reachable on origin but NOT from the default branch: only the
    /// by-sha fetch brings it. Kills the mutant that drops the by-sha fetch and
    /// relies on the default-branch refspec alone.
    #[test]
    fn the_by_sha_fetch_brings_a_parent_off_the_default_branch() {
        let fx = fixture();
        run(&fx.pusher, &["checkout", "-q", "-b", "side"]);
        let sha = push_new_commit(&fx.pusher, "side");
        let got = ensure_parent_commit(&fx.checkout, &sha);
        assert_eq!(got, Ok(ParentCommitSource::FetchedBySha));
    }

    #[test]
    fn a_present_parent_runs_no_fetch() {
        let fx = fixture();
        let sha = run(&fx.checkout, &["rev-parse", "HEAD"]);
        assert_eq!(
            ensure_parent_commit(&fx.checkout, &sha),
            Ok(ParentCommitSource::AlreadyPresent)
        );
    }

    /// A sha no ref on origin reaches: the typed error names the sha, the
    /// remote and both attempts. Kills the mutant that returns a generic error
    /// (or swallows the fetch failures).
    #[test]
    fn an_unfetchable_parent_is_a_typed_error_naming_the_sha_and_remote() {
        let fx = fixture();
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let err = match ensure_parent_commit(&fx.checkout, sha) {
            Err(ParentCommitError::Missing(m)) => m,
            other => panic!("expected Missing, got {other:?}"),
        };
        assert_eq!(err.sha, sha);
        assert!(err.remote.ends_with("origin.git"), "{}", err.remote);
        assert_eq!(err.attempts.len(), 2, "{:?}", err.attempts);
        assert_eq!(
            err.attempts[0].command,
            format!("fetch --no-tags -- origin {sha}")
        );
        assert_ne!(
            err.attempts[0].outcome, "ok",
            "a by-sha want of a missing object fails"
        );
        assert_eq!(
            err.attempts[1].command,
            "fetch --no-tags -- origin +refs/heads/main:refs/remotes/origin/main"
        );
        assert_eq!(err.attempts[1].outcome, "ok");
        let msg = err.to_string();
        assert!(
            msg.starts_with(&format!("parent commit {sha} is not present in ")),
            "{msg}"
        );
        assert!(msg.contains("could not be fetched from origin ("), "{msg}");
        assert!(
            msg.contains(&format!("`git fetch --no-tags -- origin {sha}` -> ")),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn the_serialized_door_fetches_too() {
        let fx = fixture();
        let sha = push_new_commit(&fx.pusher, "main");
        assert_eq!(
            ensure_parent_commit_serialized(&fx.checkout, &sha).await,
            Ok(ParentCommitSource::FetchedBySha)
        );
    }

    /// An option-shaped parent never reaches git's argv. The fixture's origin
    /// would accept the fetch, so a mutant that drops the validation runs
    /// `git fetch --no-tags -- origin --upload-pack=…` and fails differently
    /// (a `Missing` carrying two attempts), never `InvalidSha`.
    #[test]
    fn an_option_shaped_parent_is_refused_before_any_git_call() {
        let fx = fixture();
        let head_before = run(&fx.checkout, &["rev-parse", "origin/main"]);
        for sha in [
            "--upload-pack=touch pwned",
            "0123456789abcdef0123456789abcdef0123456",
            "0123456789abcdef0123456789abcdef0123456g",
            "",
        ] {
            assert_eq!(
                ensure_parent_commit(&fx.checkout, sha),
                Err(ParentCommitError::InvalidSha {
                    sha: sha.to_string()
                }),
                "{sha:?}"
            );
        }
        assert!(!fx.checkout.join("pwned").exists());
        assert_eq!(
            run(&fx.checkout, &["rev-parse", "origin/main"]),
            head_before
        );
        assert_eq!(
            ParentCommitError::InvalidSha {
                sha: "--upload-pack=x".to_string()
            }
            .to_string(),
            "parent sha \"--upload-pack=x\" is not a 40- or 64-digit hex object id; no git command was run"
        );
    }

    #[test]
    fn object_ids_of_both_hash_lengths_and_cases_are_accepted() {
        assert!(is_object_id("0123456789ABCDEF0123456789abcdef01234567"));
        assert!(is_object_id(&"a".repeat(64)));
        assert!(!is_object_id(&"a".repeat(41)));
        assert!(!is_object_id(&"a".repeat(63)));
    }

    /// A blocking task that did not finish reads as UNKNOWN, never as a
    /// missing commit.
    #[test]
    fn an_incomplete_check_says_the_outcome_is_unknown() {
        let e = ParentCommitError::Incomplete {
            sha: "abc".to_string(),
            checkout: "/c".to_string(),
            detail: "task panicked".to_string(),
        };
        assert_eq!(
            e.to_string(),
            "the presence check for parent commit abc in /c did not complete (outcome unknown): task panicked"
        );
    }
}
