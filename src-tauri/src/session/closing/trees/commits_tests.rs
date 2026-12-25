use super::super::testing::{commit, git, soon, write, World, THEN};
use super::super::Checkout;
use super::*;

fn look(tree: &Checkout) -> Result<Vec<Commit>, String> {
    let git_of_it = Git {
        tree,
        until: soon(),
    };
    nowhere_else(&git_of_it, &git(&tree.path, &["rev-parse", "HEAD"]))
}

fn shas(commits: &[Commit]) -> Vec<&str> {
    commits.iter().map(|commit| commit.sha.as_str()).collect()
}

/// Nobody can be asked any more.
fn remote_is_away(world: &World) {
    std::fs::rename(world.path("remote.git"), world.path("away.git")).unwrap();
}

#[test]
fn a_commit_nobody_has_is_only_here() {
    let world = World::new();
    let tree = world.worktree("a");
    assert_eq!(look(&tree), Ok(vec![]));
    let first = commit(&tree.path, "f1", "1", THEN + 5 * SECOND);
    let second = commit(&tree.path, "f2", "2", THEN + 9 * SECOND);
    let found = look(&tree).unwrap();
    assert_eq!(shas(&found), [second, first]);
    assert_eq!(found[1].at, THEN + 5 * SECOND);
}

/// Of the other branches there may be thousands, and one of them broken.
#[test]
fn a_worktree_without_commits_of_its_own_needs_only_the_default_branch() {
    let world = World::new();
    let tree = world.worktree("a");
    let broken = world.app().join(".git/refs/remotes/origin/broken");
    write(&broken, &format!("{}\n", "1".repeat(40)));
    assert_eq!(look(&tree), Ok(vec![]));
    // git can go through none of them then, but the remote can be asked.
    let mine = commit(&tree.path, "f1", "1", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [mine]);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    world.remote_deletes_only_there("a");
    assert_eq!(look(&tree), Ok(vec![]));
}

#[test]
fn a_pushed_branch_is_elsewhere_and_nobody_is_asked() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    remote_is_away(&world);
    assert_eq!(look(&tree), Ok(vec![]));
}

#[test]
fn a_branch_that_was_deleted_at_the_remote_is_still_known_there() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    world.remote_deletes("a", false);
    assert_eq!(git(&tree.path, &["branch", "-r", "--contains", "HEAD"]), "");
    assert_eq!(look(&tree), Ok(vec![]));
}

#[test]
fn what_was_found_elsewhere_once_is_not_looked_for_again() {
    let world = World::new();
    let [pushed, worked_on] = ["a", "b"].map(|name| world.worktree(name));
    let on_a_branch = commit(&pushed.path, "f1", "1", THEN);
    git(&pushed.path, &["push", "-q", "origin", "a"]);
    assert_eq!(look(&pushed), Ok(vec![]));

    let at_the_remote = commit(&worked_on.path, "f1", "1", THEN);
    git(&worked_on.path, &["push", "-q", "origin", "b"]);
    world.remote_deletes("b", false);
    let newer = commit(&worked_on.path, "f2", "1", THEN);
    assert_eq!(shas(&look(&worked_on).unwrap()), [newer.as_str()]);

    // From here on, git fails whatever it is asked.
    let objects = world.app().join(".git/objects");
    std::fs::rename(objects, world.path("objects")).unwrap();
    let git = Git {
        tree: &worked_on,
        until: soon(),
    };
    assert_eq!(nowhere_else(&git, &on_a_branch), Ok(vec![]));
    assert_eq!(nowhere_else(&git, &at_the_remote), Ok(vec![]));
    let unknown = "1".repeat(40);
    nowhere_else(&git, &unknown).unwrap_err();
}

/// Several commits become one, so none of them is found on `main` by what it
/// changes.
#[test]
fn a_branch_that_landed_squashed_is_known_at_the_remote() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    commit(&tree.path, "f2", "2", THEN);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    world.at_the_remote(|main| {
        git(main, &["merge", "-q", "--squash", "origin/a"]);
        git(main, &["commit", "-q", "-m", "both"]);
    });
    world.remote_deletes("a", false);
    let cherry = git(&tree.path, &["cherry", "origin/main", "HEAD"]);
    assert_eq!(cherry.matches('+').count(), 2);
    assert_eq!(look(&tree), Ok(vec![]));
}

#[test]
fn a_branch_that_landed_rebased_is_elsewhere_by_what_it_changes() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    commit(&tree.path, "f2", "2", THEN);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    world.at_the_remote(|main| {
        commit(main, "other", "3", THEN);
        git(main, &["cherry-pick", "origin/main..origin/a"]);
    });
    world.remote_deletes("a", true);
    let head = git(&tree.path, &["rev-parse", "HEAD"]);
    let git_of_it = Git {
        tree: &tree,
        until: soon(),
    };
    let remotes = remote::all(&git_of_it, &["origin".to_string()]);
    let known = one_has(&git_of_it, &remotes, &head);
    assert_eq!(known, Ok(false), "so its content must show it");
    remote_is_away(&world);
    assert_eq!(look(&tree), Ok(vec![]));
}

#[test]
fn of_a_branch_that_landed_in_part_the_rest_is_only_here() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    world.at_the_remote(|main| {
        commit(main, "other", "3", THEN);
        git(main, &["cherry-pick", "origin/a"]);
    });
    world.remote_deletes("a", true);
    let rest = commit(&tree.path, "f2", "2", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [rest]);
}

/// Most merges only bring together what is elsewhere. In some, a conflict was
/// resolved.
#[test]
fn a_merge_counts_when_it_changes_something_itself() {
    let world = World::new();
    let text = |third: &str, fifth: &str| format!("1\n2\n{third}\n4\n{fifth}\n6\n");
    commit(&world.app(), "text", &text("3", "5"), THEN);
    git(&world.app(), &["push", "-q", "origin", "main"]);
    let [tree, other] = ["a", "b"].map(|name| world.worktree(name));
    commit(&other.path, "text", &text("3", "five"), THEN);
    git(&other.path, &["push", "-q", "origin", "b"]);

    let landed = commit(&tree.path, "text", &text("three", "5"), THEN);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    world.at_the_remote(|main| {
        commit(main, "other", "3", THEN);
        git(main, &["cherry-pick", "origin/a"]);
    });
    world.remote_deletes("a", true);

    git(&tree.path, &["merge", "-q", "--no-commit", "origin/b"]);
    let merge = commit(&tree.path, "read.me", "changed", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [merge]);

    git(&tree.path, &["reset", "-q", "--hard", &landed]);
    git(&tree.path, &["merge", "-q", "--no-edit", "origin/b"]);
    git(
        &tree.path,
        &["commit", "-q", "--allow-empty", "-m", "again"],
    );
    remote_is_away(&world);
    // The commits do not need it.
    std::fs::write(tree.git_dir.join("index"), "not an index at all").unwrap();
    assert_eq!(look(&tree), Ok(vec![]));
}

/// Pushed, deleted at the remote, and worked on.
#[test]
fn commits_the_remote_has_are_not_listed_with_the_newer_ones() {
    let world = World::new();
    let tree = world.worktree("a");
    for n in 0..5 {
        commit(&tree.path, &format!("f{n}"), "1", THEN);
    }
    git(&tree.path, &["push", "-q", "origin", "a"]);
    world.remote_deletes("a", false);
    let mut newer: Vec<String> = (5..8)
        .map(|n| commit(&tree.path, &format!("f{n}"), "1", THEN))
        .collect();
    newer.reverse();
    assert_eq!(shas(&look(&tree).unwrap()), newer);
}

#[test]
fn a_remote_that_does_not_answer_is_neither_yes_nor_no() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    remote_is_away(&world);
    let why = look(&tree).unwrap_err();
    let expected = "whether origin has its commits: git fetch failed: ";
    assert!(why.starts_with(expected), "{why}");
}

#[test]
fn one_of_several_remotes_is_enough_and_a_no_takes_all_of_them() {
    let world = World::new();
    let fork = world.bare("fork.git");
    git(&world.app(), &["remote", "add", "fork", &fork]);
    git(&world.app(), &["remote", "add", "gone", "../gone.git"]);

    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    let why = look(&tree).unwrap_err();
    assert!(why.starts_with("whether gone has its commits: "), "{why}");

    git(&tree.path, &["push", "-q", &fork, "a"]);
    assert_eq!(look(&tree), Ok(vec![]));

    git(&world.app(), &["remote", "remove", "gone"]);
    let newer = commit(&tree.path, "f2", "2", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [newer]);
}

#[test]
fn a_detached_head_is_looked_at_like_a_branch() {
    let world = World::new();
    let tree = world.worktree("a");
    git(&tree.path, &["checkout", "-q", "--detach"]);
    let mine = commit(&tree.path, "f1", "1", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [mine]);
}

#[test]
fn without_a_remote_the_repositorys_own_main_counts() {
    let world = World::new();
    git(&world.app(), &["remote", "remove", "origin"]);
    let path = world.path("ws/trees/a");
    let to = path.display().to_string();
    git(
        &world.app(),
        &["worktree", "add", "-q", "-b", "a", &to, "main"],
    );
    let tree = super::super::checkout::at(&path).unwrap().unwrap();
    assert_eq!(look(&tree), Ok(vec![]));
    let mine = commit(&path, "f1", "1", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [mine]);
}

/// A branch of our own that is called like the remote's says nothing about what
/// the remote has.
#[test]
fn a_branch_called_like_the_remotes_is_not_the_remotes() {
    let world = World::new();
    let tree = world.worktree("a");
    let mine = commit(&tree.path, "f1", "1", THEN);
    git(&tree.path, &["branch", "origin/main"]);
    assert_eq!(shas(&look(&tree).unwrap()), [mine]);
}

#[test]
fn the_newest_known_commit_is_found_with_few_questions() {
    let commits: Vec<Commit> = (0..64)
        .map(|n| Commit {
            sha: n.to_string(),
            at: 0,
        })
        .collect();
    for known in 1..64 {
        let asked = std::cell::Cell::new(0);
        let has = |sha: &str| {
            asked.set(asked.get() + 1);
            sha.parse::<usize>().unwrap() >= known
        };
        assert_eq!(newest_known(&commits, has), Some(known.to_string()));
        assert!(asked.get() <= QUESTIONS);
    }
    assert_eq!(newest_known(&commits, |_| false), None);
    assert_eq!(newest_known(&commits[..1], |_| true), None);
}

/// It was only here when the remote was last asked, and nothing has changed since
/// but that it does not answer.
#[test]
fn what_was_only_here_stays_so_while_the_remote_is_silent() {
    let world = World::new();
    let tree = world.worktree("a");
    let first = commit(&tree.path, "f1", "1", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [first.as_str()]);
    remote_is_away(&world);
    assert_eq!(shas(&look(&tree).unwrap()), [first.as_str()]);
    // Nobody was asked about this one.
    commit(&tree.path, "f2", "2", THEN);
    look(&tree).unwrap_err();
    // And when it answers again, that counts.
    std::fs::rename(world.path("away.git"), world.path("remote.git")).unwrap();
    git(&tree.path, &["push", "-q", "origin", "a"]);
    assert_eq!(look(&tree), Ok(vec![]));
}

/// The remote said no, and then the time was over, before the search for older
/// commits it may have.
#[test]
fn a_no_of_the_remote_outlives_the_end_of_the_time() {
    let world = World::new();
    let tree = world.worktree("a");
    let mut mine: Vec<String> = (0..4)
        .map(|n| commit(&tree.path, &format!("f{n}"), "1", THEN))
        .collect();
    mine.reverse();
    // It answers one question, and no other.
    let hook = world.path("once.sh");
    let asked = world.path("asked");
    write(
        &hook,
        &format!(
            "#!/bin/sh\nmkdir '{}' && exec git-upload-pack \"$@\"\n",
            asked.display()
        ),
    );
    let program = format!("sh '{}'", hook.display());
    git(
        &tree.path,
        &["config", "remote.origin.uploadpack", &program],
    );
    let found = look(&tree).unwrap();
    assert_eq!(shas(&found), mine);
    assert!(asked.exists());
}

#[test]
fn white_space_may_be_the_work() {
    let world = World::new();
    let tree = world.worktree("a");
    let mine = commit(&tree.path, "f1.py", "if a:\n    b\n    c\n", THEN);
    let other = commit(&tree.path, "f2", "1", THEN);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    world.at_the_remote(|main| {
        commit(main, "f1.py", "if a:\n    b\nc\n", THEN);
        git(main, &["cherry-pick", "origin/a"]);
    });
    world.remote_deletes("a", true);
    let cherry = git(&tree.path, &["cherry", "origin/main", "HEAD"]);
    assert_eq!(
        cherry.matches('-').count(),
        2,
        "git takes them for the same"
    );
    let found = look(&tree).unwrap();
    assert_eq!(shas(&found), [mine.as_str()]);
    assert_ne!(mine, other);
}

/// And in a repository that a program wrote, the default branch may be known by
/// its name alone.
#[test]
fn what_landed_at_a_remote_with_another_name_is_elsewhere() {
    let world = World::new();
    git(&world.app(), &["remote", "rename", "origin", "upstream"]);
    git(&world.app(), &["remote", "set-head", "upstream", "-d"]);
    let to = world.path("ws/trees/a");
    let name = to.display().to_string();
    let add = ["worktree", "add", "-q", "--no-track", "-b", "a", &name];
    git(&world.app(), &[&add[..], &["upstream/main"]].concat());
    let tree = super::super::checkout::at(&to).unwrap().unwrap();
    commit(&to, "f1", "1", THEN);
    git(&to, &["push", "-q", "upstream", "a"]);
    world.at_the_remote(|main| {
        commit(main, "other", "3", THEN);
        git(main, &["cherry-pick", "origin/a"]);
    });
    world.remote_deletes("a", true);
    assert_eq!(look(&tree), Ok(vec![]));
    let mine = commit(&to, "f2", "2", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [mine]);
}

/// Not that nothing landed.
#[test]
fn a_default_branch_that_cannot_be_read_is_no_answer() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    let broken = world.app().join(".git/refs/remotes/origin/main");
    write(&broken, "nonsense\n");
    look(&tree).unwrap_err();
}

#[test]
fn without_a_remote_its_main_checkout_says_what_the_main_branch_is() {
    let world = World::new();
    let app = world.app();
    git(&app, &["remote", "remove", "origin"]);
    git(&app, &["branch", "-m", "trunk"]);
    let path = world.path("ws/trees/a");
    let to = path.display().to_string();
    git(&app, &["worktree", "add", "-q", "-b", "a", &to, "trunk"]);
    let tree = super::super::checkout::at(&path).unwrap().unwrap();
    assert_eq!(look(&tree), Ok(vec![]));
    let mine = commit(&path, "f1", "1", THEN);
    assert_eq!(shas(&look(&tree).unwrap()), [mine]);
    git(&app, &["merge", "-q", "a"]);
    assert_eq!(look(&tree), Ok(vec![]));
}

/// A date nobody could have meant.
#[test]
fn an_absurd_date_is_read() {
    let far = super::commit("9223372036854775807 ab");
    assert_eq!(far.unwrap().at, Ms::MAX);
}
