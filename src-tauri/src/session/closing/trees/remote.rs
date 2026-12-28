//! Does a remote have a commit?
//!
//! Asked from an empty repository that is made for the question. A repository
//! that has the commit itself says yes without asking. When it is told to fetch
//! this commit alone it does ask, but then cuts off its own history there.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use super::git::{command, run, Git};
use qontinui_runner_lib::git_posture::non_interactive_git_env;

const LIMIT: Duration = Duration::from_secs(30);

/// What a repository may say about how its remotes are reached. Not `url.*`: git
/// has already used that for the address.
const WAYS: [&str; 6] = [
    "core.gitproxy",
    "core.sshcommand",
    "credential.",
    "http.",
    "protocol.",
    "ssh.",
];

/// And about one remote.
const WAYS_TO_ONE: [&str; 4] = ["proxy", "proxyauthmethod", "uploadpack", "vcs"];

type Settings = Vec<(String, String)>;

pub(super) struct Remote {
    pub name: String,
    /// Its address and the way to it. In the question it is called `asked`,
    /// because git would take the address of a remote without a name for its
    /// name, and then refuse one that begins with a slash.
    reached_by: Result<Settings, String>,
}

/// The remotes called `names`, `origin` first. Reads the settings, asks nobody.
pub(super) fn all(git: &Git, names: &[String]) -> Vec<Remote> {
    let settings = settings(git);
    let one = |name: &String| {
        let reached_by = settings.clone().and_then(|settings| {
            let url = git.lines(&["remote", "get-url", name])?;
            let url = url.into_iter().next().ok_or("it has no address")?;
            Ok(way_to(name, url, &settings))
        });
        Remote {
            name: name.clone(),
            reached_by,
        }
    };
    let mut remotes: Vec<Remote> = names.iter().map(one).collect();
    remotes.sort_by_key(|remote| remote.name != "origin");
    remotes
}

/// All settings that count in the repository, the strongest last.
fn settings(git: &Git) -> Result<Settings, String> {
    let printed = git.ask(&["config", "--list", "--includes", "-z"])?;
    if printed.cut {
        return Err("git config printed more than can be kept".into());
    }
    let text = String::from_utf8_lossy(&printed.out);
    let records = text.split('\0').filter(|record| !record.is_empty());
    let pair = |record: &str| match record.split_once('\n') {
        Some((key, value)) => (key.to_string(), value.to_string()),
        // A key alone means yes.
        None => (record.to_string(), "true".to_string()),
    };
    Ok(records.map(pair).collect())
}

fn way_to(name: &str, url: String, settings: &Settings) -> Settings {
    // The question is asked with the settings of the user as well. An empty value
    // empties these lists, so that nothing is in them twice.
    let empty = ["credential.helper", "http.extraheader"];
    let mut way: Settings = empty.map(|key| (key.to_string(), String::new())).into();
    let of_it = format!("remote.{name}.");
    for (key, value) in settings {
        let key = match key.strip_prefix(&of_it) {
            Some(what) if WAYS_TO_ONE.contains(&what) => format!("remote.asked.{what}"),
            _ if WAYS.iter().any(|way| key.starts_with(way)) => key.clone(),
            _ => continue,
        };
        way.push((key, value.clone()));
    }
    way.push(("remote.asked.url".into(), url));
    way
}

impl Remote {
    /// Does it have `commit`? `Err` when it did not say so. `folder`: what a
    /// relative address starts from.
    pub fn has(&self, commit: &str, folder: &Path, until: Instant) -> Result<bool, String> {
        let reached_by = self.reached_by.as_ref().map_err(String::clone)?;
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

        let mut question = fetch_into(empty.path(), reached_by, commit);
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
}

/// Fetch `commit` alone, without its files and what came before it. Asks nobody
/// for a password.
fn fetch_into(empty: &Path, reached_by: &Settings, commit: &str) -> Command {
    let mut fetch = command();
    // An address or a header may have a password in it, and everybody can read
    // the command line.
    let mut settings = reached_by.clone();
    let mut key = None;
    for (name, value) in non_interactive_git_env() {
        if name.starts_with("GIT_CONFIG_KEY_") {
            key = Some(value);
        } else if name.starts_with("GIT_CONFIG_VALUE_") {
            settings.extend(key.take().map(|key| (key, value)));
        } else if name != "GIT_CONFIG_COUNT" {
            fetch.env(name, value);
        }
    }
    for (n, (key, value)) in settings.iter().enumerate() {
        fetch.env(format!("GIT_CONFIG_KEY_{n}"), key);
        fetch.env(format!("GIT_CONFIG_VALUE_{n}"), value);
    }
    fetch
        .env("GIT_CONFIG_COUNT", settings.len().to_string())
        // ssh would open a window of its own.
        .env("SSH_ASKPASS_REQUIRE", "never")
        .arg("--git-dir")
        .arg(empty)
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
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
