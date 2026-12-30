//! Questions to git, asked in a way that leaves the tree they are about as it is.

use std::ffi::OsStr;
use std::process::Command;
use std::time::{Duration, Instant};

use super::checkout::Checkout;
use crate::process_deadline::{run_with_deadline_keeping, DeadlineOutcome, NotStarted};
use crate::process_helpers::MAX_CAPTURED_BYTES;
use crate::session::served_residue::{probe_env, stderr_gist};

/// Long, because git is slow on a computer that is busy with something else.
const ONE_QUESTION: Duration = Duration::from_secs(60);

/// What a git printed before it ended.
pub(super) struct Printed {
    pub ok: bool,
    pub out: Vec<u8>,
    /// Its warnings, or why it failed.
    pub err: Vec<u8>,
    /// It printed more than is kept.
    pub cut: bool,
}

impl Printed {
    /// Why it failed, in one line: the first one that is not a warning.
    pub fn why(&self) -> String {
        let said = String::from_utf8_lossy(&self.err);
        let warns = |line: &str| line.to_lowercase().starts_with("warning:");
        let mut lines = said.lines().map(str::trim);
        let reason = lines.find(|line| !line.is_empty() && !warns(line));
        stderr_gist(reason.unwrap_or(&said).as_bytes())
    }
}

/// A git that speaks English, because some of what it says is looked for.
pub(super) fn command() -> Command {
    crate::process_helpers::scrubbed_git(OsStr::new("git"))
}

/// Run `git` to its end. `Err` when it has none by `until`; it is killed then,
/// with everything it started.
pub(super) fn run(git: Command, until: Instant) -> Result<Printed, String> {
    run_keeping(git, until, MAX_CAPTURED_BYTES)
}

/// The same, with up to `most` bytes of what it prints.
fn run_keeping(git: Command, until: Instant, most: usize) -> Result<Printed, String> {
    let given = until.saturating_duration_since(Instant::now());
    let run = run_with_deadline_keeping(git, until, most)
        .map_err(|e| format!("could not be started: {e}"))?;
    match run.outcome {
        DeadlineOutcome::Completed(output) => Ok(Printed {
            ok: output.status.success(),
            out: output.stdout,
            err: output.stderr,
            cut: run.truncation.is_some(),
        }),
        DeadlineOutcome::NotStarted(NotStarted::DeadlinePassed) => {
            Err("was not asked, no time was left".into())
        }
        DeadlineOutcome::NotStarted(NotStarted::SpawnPending)
        | DeadlineOutcome::TimedOut { .. } => {
            let seconds = given.as_millis().div_ceil(1000);
            Err(format!("did not answer within {seconds} seconds"))
        }
    }
}

/// git for one checkout.
pub(super) struct Git<'a> {
    pub tree: &'a Checkout,
    pub until: Instant,
}

impl Git<'_> {
    /// What git prints when it succeeds.
    pub fn ask(&self, args: &[&str]) -> Result<Printed, String> {
        self.ask_for(args, MAX_CAPTURED_BYTES)
    }

    /// The same, for an answer that may be long: up to `most` bytes are kept.
    pub fn ask_for(&self, args: &[&str], most: usize) -> Result<Printed, String> {
        let name = args.first().copied().unwrap_or_default();
        let until = self.until.min(Instant::now() + ONE_QUESTION);
        let printed = run_keeping(self.about_the_tree(args), until, most);
        match printed.map_err(|why| format!("git {name} {why}"))? {
            printed if printed.ok => Ok(printed),
            printed => Err(format!("git {name} failed: {}", printed.why())),
        }
    }

    /// All lines git prints.
    pub fn lines(&self, args: &[&str]) -> Result<Vec<String>, String> {
        let printed = self.ask(args)?;
        if printed.cut {
            let name = args.first().copied().unwrap_or_default();
            return Err(format!("git {name} printed more than can be kept"));
        }
        let text = String::from_utf8_lossy(&printed.out);
        Ok(text.lines().map(str::to_string).collect())
    }

    /// Both places are named, so that git neither looks for a repository
    /// further up nor refuses a folder that belongs to another user.
    fn about_the_tree(&self, args: &[&str]) -> Command {
        let mut git = command();
        let (inherited, own) = probe_env();
        for name in inherited {
            git.env_remove(name);
        }
        git.envs(own)
            // A file name is no pattern.
            .env("GIT_LITERAL_PATHSPECS", "1")
            .current_dir(&self.tree.path)
            .arg("--git-dir")
            .arg(&self.tree.git_dir)
            .arg("--work-tree")
            .arg(&self.tree.path)
            .args(["-c", "core.fsmonitor=false", "-c", "core.longpaths=true"])
            .args(args);
        git
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{soon, World};
    use super::*;

    /// A redirect would hide the warnings of git, and a setting could hide files.
    #[test]
    fn what_the_runner_was_started_with_does_not_reach_git() {
        let world = World::new();
        let git = Git {
            tree: &world.worktree("a"),
            until: soon(),
        };
        let question = git.about_the_tree(&["status"]);
        let taken_away = |name: &str| {
            let mut all = question.get_envs();
            all.any(|(key, value)| key == name && value.is_none())
        };
        for name in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_REDIRECT_STDERR",
            "GIT_CONFIG_COUNT",
        ] {
            assert!(taken_away(name), "{name}");
        }
    }

    #[test]
    fn a_warning_is_not_why_it_failed() {
        let why = |err: &str| {
            let printed = Printed {
                ok: false,
                out: Vec::new(),
                err: err.into(),
                cut: false,
            };
            printed.why()
        };
        let said = "Warning: Permanently added 'host'.\n\nremote: Not found.\nfatal: no\n";
        assert_eq!(why(said), "remote: Not found.");
        assert_eq!(why("warning: odd\nwarning: too\n"), "warning: odd");
    }
}
