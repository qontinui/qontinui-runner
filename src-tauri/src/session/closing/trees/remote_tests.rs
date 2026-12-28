use super::super::checkout::{at, Checkout};
use super::super::testing::{commit, git, soon, write, World, THEN};
use super::*;

/// A remote at `url`, of a repository without settings of its own.
fn has(url: &str, commit: &str, folder: &Path, until: Instant) -> Result<bool, String> {
    let remote = Remote {
        name: "r".into(),
        reached_by: Ok(way_to("r", url.into(), &Vec::new())),
    };
    remote.has(commit, folder, until)
}

fn of(tree: &Checkout, names: &[&str]) -> Vec<Remote> {
    let git = Git {
        tree,
        until: soon(),
    };
    let names: Vec<String> = names.iter().map(|name| name.to_string()).collect();
    all(&git, &names)
}

#[test]
fn the_remote_says_what_it_has() {
    let world = World::new();
    let tree = world.worktree("a").path;
    let remote = world.path("remote.git").display().to_string();
    let mine = commit(&tree, "mine", "1", THEN);
    assert_eq!(has(&remote, &mine, &tree, soon()), Ok(false));
    git(&tree, &["push", "-q", "origin", "a"]);
    assert_eq!(has(&remote, &mine, &tree, soon()), Ok(true));
}

/// On Windows that is a place in the network.
#[test]
fn an_address_may_begin_with_a_slash() {
    let world = World::new();
    let tree = world.worktree("a").path;
    let remote = world.path("remote.git").display().to_string();
    let address = match remote.split_once(":/") {
        Some((drive, folder)) => format!("//localhost/{drive}$/{folder}"),
        None => remote,
    };
    // Not every computer shares its drives.
    if Path::new(&address).exists() {
        let theirs = git(&tree, &["rev-parse", "HEAD"]);
        assert_eq!(has(&address, &theirs, &tree, soon()), Ok(true));
    }
}

/// Why the question is not asked from the worktree itself.
#[test]
fn the_worktree_would_say_yes_by_itself_or_lose_its_history() {
    let world = World::new();
    let tree = world.worktree("a").path;
    let remote = world.path("remote.git").display().to_string();
    let mine = commit(&tree, "mine", "1", THEN);
    git(&tree, &["fetch", "-q", &remote, &mine]);
    assert_eq!(has(&remote, &mine, &tree, soon()), Ok(false));

    git(&tree, &["push", "-q", "origin", "a"]);
    assert_eq!(has(&remote, &mine, &tree, soon()), Ok(true));
    assert_eq!(git(&tree, &["rev-list", "--count", "HEAD"]), "2");
    git(&tree, &["fetch", "-q", "--depth=1", &remote, &mine]);
    assert_eq!(git(&tree, &["rev-list", "--count", "HEAD"]), "1");
}

#[test]
fn a_remote_that_is_not_there_says_nothing() {
    let world = World::new();
    let tree = world.worktree("a").path;
    let mine = commit(&tree, "mine", "1", THEN);
    let why = has("../nowhere.git", &mine, &tree, soon()).unwrap_err();
    assert!(why.starts_with("git fetch failed: "), "{why}");
}

#[test]
fn no_time_is_no_answer() {
    let world = World::new();
    let tree = world.worktree("a").path;
    let mine = commit(&tree, "mine", "1", THEN);
    let why = has("../nowhere.git", &mine, &tree, Instant::now()).unwrap_err();
    assert_eq!(why, "git init was not asked, no time was left");
}

/// Not tried with a remote that wants a password: the credential manager of Git
/// for Windows writes every new address into the settings of the user.
#[test]
fn nobody_is_asked_for_a_password() {
    let question = fetch_into(Path::new("empty"), &Vec::new(), "commit");
    let set = |name: &str| {
        let mut all = question.get_envs();
        let (_, value) = all.find(|(key, _)| *key == name)?;
        value.map(|value| value.to_string_lossy().into_owned())
    };
    assert_eq!(set("GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
    assert_eq!(set("GCM_INTERACTIVE").as_deref(), Some("never"));
    assert_eq!(set("SSH_ASKPASS_REQUIRE").as_deref(), Some("never"));
    assert!(set("GIT_ASKPASS").is_some_and(|program| !program.is_empty()));
}

#[test]
fn a_commit_of_the_newer_kind_is_asked_for_as_one() {
    let folder = tempfile::tempdir().unwrap();
    let theirs = folder.path().join("theirs");
    std::fs::create_dir(&theirs).unwrap();
    git(
        &theirs,
        &["init", "-q", "-b", "main", "--object-format=sha256"],
    );
    let mine = commit(&theirs, "mine", "1", THEN);
    assert_eq!(mine.len(), 64);
    assert_eq!(has("theirs", &mine, folder.path(), soon()), Ok(true));
    let other = "cd".repeat(32);
    assert_eq!(has("theirs", &other, folder.path(), soon()), Ok(false));
}

/// Of a repository of its own, git would take all of these by itself.
#[test]
fn the_settings_of_the_repository_say_how_a_remote_is_reached() {
    let world = World::new();
    let app = at(&world.app()).unwrap().unwrap();
    let head = git(&app.path, &["rev-parse", "HEAD"]);
    // The remote is only found by a program that the repository names.
    let upload_pack = world.path("upload pack.sh");
    write(
        &upload_pack,
        "#!/bin/sh\nshift $(($# - 1))\nexec git-upload-pack \"$1/remote.git\"\n",
    );
    let program = format!("sh '{}'", upload_pack.display());
    let folder = world.path(".").display().to_string();
    git(&app.path, &["remote", "add", "Odd.Name", &folder]);
    let odd = || of(&app, &["Odd.Name"]).remove(0);
    odd().has(&head, &app.path, soon()).unwrap_err();
    git(
        &app.path,
        &["config", "remote.Odd.Name.uploadpack", &program],
    );
    assert_eq!(odd().has(&head, &app.path, soon()), Ok(true));
    git(&app.path, &["config", "protocol.file.allow", "never"]);
    odd().has(&head, &app.path, soon()).unwrap_err();
}

#[test]
fn what_is_secret_is_not_on_the_command_line_and_nothing_counts_twice() {
    let world = World::new();
    let app = at(&world.app()).unwrap().unwrap();
    let url = "https://me:secret@example.org/a.git";
    git(&app.path, &["remote", "add", "far", url]);
    let header = "Authorization: secret";
    git(
        &app.path,
        &["config", "http.https://example.org/.extraheader", header],
    );
    git(&app.path, &["config", "credential.helper", "mine"]);
    git(&app.path, &["config", "user.name", "nobody"]);
    let far = of(&app, &["far"]).remove(0);
    let question = fetch_into(Path::new("empty"), &far.reached_by.unwrap(), "commit");
    for part in question.get_args() {
        assert!(!part.to_string_lossy().contains("secret"), "{part:?}");
    }
    let set = |name: String| {
        let mut all = question.get_envs();
        let (_, value) = all.find(|(key, _)| *key == name.as_str())?;
        value.map(|value| value.to_string_lossy().into_owned())
    };
    let count: usize = set("GIT_CONFIG_COUNT".into()).unwrap().parse().unwrap();
    let settings: Vec<(String, String)> = (0..count)
        .map(|n| {
            let [key, value] = ["KEY", "VALUE"].map(|what| format!("GIT_CONFIG_{what}_{n}"));
            (set(key).unwrap(), set(value).unwrap())
        })
        .collect();
    let at_place = |key: &str, value: &str| {
        let mut all = settings.iter();
        all.position(|(k, v)| (k.as_str(), v.as_str()) == (key, value))
    };
    assert!(at_place("remote.asked.url", url).is_some());
    assert!(at_place("http.https://example.org/.extraheader", header).is_some());
    let emptied = at_place("credential.helper", "").unwrap();
    assert!(emptied < at_place("credential.helper", "mine").unwrap());
    assert!(at_place(
        "credential.https://github.com.helper",
        "!gh auth git-credential"
    )
    .is_some());
    assert!(!settings.iter().any(|(key, _)| key.starts_with("user.")));
}

#[test]
fn origin_is_asked_first() {
    let world = World::new();
    let app = at(&world.app()).unwrap().unwrap();
    git(&app.path, &["remote", "add", "fork", "../fork.git"]);
    let names: Vec<String> = of(&app, &["fork", "origin"])
        .into_iter()
        .map(|remote| remote.name)
        .collect();
    assert_eq!(names, ["origin", "fork"]);
}
