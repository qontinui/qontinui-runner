use super::super::testing::{commit, git, soon, World, THEN};
use super::*;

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
    let question = fetch_into(Path::new("empty"), "url", "commit");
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
