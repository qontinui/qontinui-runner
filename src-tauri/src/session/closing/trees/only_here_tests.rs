use std::path::PathBuf;

use session_lifecycle::closing::{HOUR, SECOND};

use super::super::testing::{commit, git, link, soon, write, World, THEN};
use super::*;
use crate::provenance::{command_canonical, skill_canonical, with_provenance};
use crate::session::closing::now;

fn look_at(world: &World, tree: &Checkout) -> Look {
    look(tree, Some(&world.workspace()), soon())
}

/// What is only in this worktree, when it has no submodules.
fn only_in(world: &World, tree: &Checkout) -> Option<Tree> {
    let mut found = look_at(world, tree).only_here;
    assert!(found.len() < 2, "{found:?}");
    found.pop()
}

/// A clock for files is not exact.
fn about_now(from: Ms, at: Ms) -> bool {
    (from - SECOND..=now() + SECOND).contains(&at)
}

#[test]
fn a_clean_worktree_holds_nothing() {
    let world = World::new();
    let found = look_at(&world, &world.worktree("a"));
    assert_eq!(found.only_here, []);
    assert_eq!(found.unread, Vec::<String>::new());
}

#[test]
fn changed_new_and_deleted_files_and_the_time_of_the_oldest() {
    let world = World::new();
    let tree = world.worktree("a");
    let began = now();
    write(&tree.path.join("read.me"), "changed");
    write(&tree.path.join("ein Überblick.md"), "new");
    let found = only_in(&world, &tree).unwrap();
    assert_eq!(found.path, tree.path);
    assert_eq!(found.files, ["read.me", "ein Überblick.md"]);
    assert_eq!(found.commits, Vec::<String>::new());
    assert!(about_now(began, found.since));

    // A commit nobody has, from long ago.
    let mine = commit(&tree.path, "f1", "1", THEN);
    std::fs::remove_file(tree.path.join("read.me")).unwrap();
    let found = only_in(&world, &tree).unwrap();
    assert_eq!(found.files, ["read.me", "ein Überblick.md"]);
    assert_eq!(found.commits, [mine]);
    assert_eq!(found.since, THEN);
}

#[test]
fn a_deleted_file_is_as_old_as_the_last_change_of_its_folder() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "docs/deep/one", "1", THEN);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    let began = now();
    std::fs::remove_dir_all(tree.path.join("docs/deep")).unwrap();
    let found = only_in(&world, &tree).unwrap();
    assert_eq!(found.files, ["docs/deep/one"]);
    assert!(about_now(began, found.since));
}

/// `cp -p`, `tar` and `git stash` leave files behind that look older than they
/// are.
#[test]
fn a_file_is_not_older_than_its_own_making() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("copy");
    let time = |ms: Ms| UNIX_EPOCH + std::time::Duration::from_millis(ms as u64);
    let began = now();
    write(&file, "1");
    let open = std::fs::File::options().write(true).open(&file).unwrap();
    open.set_modified(time(THEN)).unwrap();
    // Not every file system knows when a file was made.
    if file.metadata().unwrap().created().is_ok() {
        assert!(about_now(began, came_to_be(&file).unwrap()));
    }
    open.set_modified(time(began + HOUR)).unwrap();
    assert_eq!(came_to_be(&file).unwrap(), began + HOUR);
}

#[test]
fn a_time_that_cannot_be_read_is_said_and_not_guessed() {
    let root = std::env::temp_dir();
    let no_name = ["a\0b".to_string()];
    let mut unread = None;
    let began = now();
    let at = since(&root, &no_name, &[], &mut unread);
    assert!(about_now(began, at));
    let why = unread.take().unwrap();
    assert!(why.starts_with("when a\0b was written: "), "{why}");
    // What is known is older, so it counts all the same.
    let one = Commit {
        sha: "ab".into(),
        at: THEN,
    };
    assert_eq!(since(&root, &no_name, &[one], &mut unread), THEN);
}

/// The repositories the runner copies its files from, with a command and a skill
/// in them, and the commit they are at.
fn with_sources(world: &World) -> String {
    let config = world.clone_to("ws/qontinui-claude-config");
    commit(&config, ".claude/commands/go.md", "# Go\n", THEN);
    commit(&config, ".claude/skills/demo/SKILL.md", "# Demo\n", THEN);
    let head = commit(&config, ".claude/skills/demo/help.sh", "echo 1\n", THEN);
    git(&config, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    world.clone_to("ws/qontinui-runner");
    head.chars().take(12).collect()
}

#[test]
fn files_the_runner_put_there_are_nobodys_work() {
    let world = World::new();
    let from = with_sources(&world);
    let copy = |of: &str, text: &str| with_provenance(of, text, "canonical", Some(&from));
    let go = copy(&command_canonical("go"), "# Go\n");
    let demo = copy(&skill_canonical("demo"), "# Demo\n");
    let tree = world.worktree("a");
    let put = |name: &str, text: &str| write(&tree.path.join(name), text);
    put(".mcp.json", "{}");
    put(".coord-mcp-status", "degraded");
    put(".claude/settings.local.json", "{}");
    put(".claude/commands/go.md", &go);
    put(".claude/skills/demo/SKILL.md", &demo);
    put(".claude/skills/demo/help.sh", "echo 1\n");
    let found = look_at(&world, &tree);
    assert_eq!(found.only_here, []);
    assert_eq!(found.unread, Vec::<String>::new());

    // They are somebody's work once they are changed, and so is a command the
    // runner never had.
    put(".claude/commands/go.md", &go.replace("# Go", "# Went"));
    put(".claude/commands/mine.md", "# Mine\n");
    let found = only_in(&world, &tree).unwrap();
    let changed = [".claude/commands/go.md", ".claude/commands/mine.md"];
    assert_eq!(found.files, changed);
}

#[test]
fn a_file_that_cannot_be_told_from_the_runners_is_unread() {
    let world = World::new();
    let tree = world.worktree("a");
    let helper = tree.path.join(".claude/skills/demo/help.sh");
    write(&helper, "echo 1\n");
    let found = look(&tree, None, soon());
    assert_eq!(found.only_here, []);
    let expected = format!(
        "{}: whether the runner put .claude/skills/demo/help.sh there: ",
        tree.path.display()
    );
    assert_eq!(found.unread.len(), 1);
    assert!(found.unread[0].starts_with(&expected), "{:?}", found.unread);
}

#[test]
fn a_worktree_without_a_commit_can_hold_files() {
    let world = World::new();
    let tree = world.worktree("a");
    git(&tree.path, &["checkout", "-q", "--orphan", "new"]);
    git(&tree.path, &["rm", "-q", "-r", "--cached", "."]);
    let found = look_at(&world, &tree);
    assert_eq!(found.unread, Vec::<String>::new());
    assert_eq!(found.only_here[0].files, ["read.me"]);
    std::fs::remove_file(tree.path.join("read.me")).unwrap();
    assert_eq!(only_in(&world, &tree), None);
}

#[test]
fn what_could_be_read_counts_beside_what_could_not() {
    let world = World::new();
    let tree = world.worktree("a");
    let mine = commit(&tree.path, "f1", "1", THEN);
    std::fs::write(tree.git_dir.join("index"), "not an index at all").unwrap();
    let found = look_at(&world, &tree);
    assert_eq!(found.only_here[0].commits, [mine]);
    assert_eq!(found.unread.len(), 1);
    let expected = format!("{}: git status failed: ", tree.path.display());
    assert!(found.unread[0].starts_with(&expected), "{:?}", found.unread);

    std::fs::remove_file(tree.git_dir.join("index")).unwrap();
    git(&tree.path, &["reset", "-q", "--mixed"]);
    commit(&tree.path, "f3", "3", THEN);
    write(&tree.path.join("f2"), "2");
    std::fs::rename(world.path("remote.git"), world.path("away.git")).unwrap();
    let found = look_at(&world, &tree);
    assert_eq!(found.only_here[0].files, ["f2"]);
    assert_eq!(found.unread.len(), 1);
    assert!(found.unread[0].contains("whether origin has its commits"));
}

#[test]
fn without_time_nothing_is_claimed() {
    let world = World::new();
    let tree = world.worktree("a");
    write(&tree.path.join("f1"), "1");
    let found = look(&tree, None, Instant::now());
    assert_eq!(found.only_here, []);
    let expected = format!(
        "{}: git status was not asked, no time was left",
        tree.path.display()
    );
    assert_eq!(found.unread, [expected]);
}

/// Everything in a folder that could show that somebody was there.
fn traces(folder: &Path) -> Vec<(PathBuf, SystemTime, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).unwrap() {
        let path = entry.unwrap().path();
        let meta = path.symlink_metadata().unwrap();
        if meta.is_dir() {
            found.extend(traces(&path));
        }
        let text = std::fs::read(&path).unwrap_or_default();
        found.push((path, meta.modified().unwrap(), text));
    }
    found.sort();
    found
}

#[test]
fn a_look_leaves_no_trace() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "f1", "1", THEN);
    write(&tree.path.join("f2"), "2");
    // Written again with the same text: git would like to note the new time.
    std::thread::sleep(std::time::Duration::from_millis(20));
    write(&tree.path.join("read.me"), "one");
    let repository = world.app().join(".git");
    let before = [traces(&repository), traces(&tree.path)];
    let found = only_in(&world, &tree).unwrap();
    assert_eq!((found.files.len(), found.commits.len()), (1, 1));
    assert_eq!([traces(&repository), traces(&tree.path)], before);

    git(&tree.path, &["status"]);
    let index = [traces(&repository), traces(&tree.path)];
    assert_ne!(index, before, "so the test can see it");
}

/// The removal of worktrees goes by the same rule.
#[test]
fn a_hook_or_a_plan_somebody_wrote_is_work() {
    let world = World::new();
    let tree = world.worktree("a");
    let put = |name: &str| write(&tree.path.join(name), "x");
    put(".claude/worktrees/x/file");
    put(".claude/scheduled_tasks.lock");
    assert_eq!(only_in(&world, &tree), None);
    put(".claude/hooks/x.sh");
    put(".claude/plans/x.md");
    let found = only_in(&world, &tree).unwrap();
    assert_eq!(found.files, [".claude/hooks/x.sh", ".claude/plans/x.md"]);
}

#[test]
fn a_link_to_a_folder_all_worktrees_share_is_no_work() {
    let world = World::new();
    let tree = world.worktree("a");
    let shared = world.path("ws/shared");
    write(&shared.join("file"), "x");
    std::fs::create_dir_all(tree.path.join("web")).unwrap();
    link(&shared, &tree.path.join("web/node_modules"));
    assert_eq!(only_in(&world, &tree), None);
    // Any other link is something somebody made.
    link(&shared, &tree.path.join("web/lib"));
    let found = only_in(&world, &tree).unwrap();
    assert!(found.files[0].starts_with("web/lib"), "{found:?}");
    std::fs::remove_dir(tree.path.join("web/lib"))
        .or_else(|_| std::fs::remove_file(tree.path.join("web/lib")))
        .unwrap();

    // It is no link here, so what is in it is only here.
    write(&tree.path.join("node_modules/file"), "x");
    let found = only_in(&world, &tree).unwrap();
    assert_eq!(found.files, ["node_modules/file"]);
}

#[test]
fn all_commits_are_counted() {
    let world = World::new();
    let tree = world.worktree("a");
    for n in 0..21 {
        commit(&tree.path, &format!("f{n}"), "1", THEN);
    }
    assert_eq!(only_in(&world, &tree).unwrap().commits.len(), 21);
}

/// A worktree with a submodule `lib`, whose own remote is `lib.git`.
fn with_a_module(world: &World) -> (Checkout, PathBuf) {
    let lib = world.bare("lib.git");
    let first = world.path("lib");
    let to = first.display().to_string();
    git(&world.workspace(), &["clone", "-q", &lib, &to]);
    commit(&first, "read.me", "one", THEN);
    git(&first, &["push", "-q", "origin", "HEAD:main"]);
    let tree = world.worktree("a");
    let add = ["submodule", "--quiet", "add", "-b", "main", &lib, "lib"];
    let allow = ["-c", "protocol.file.allow=always"];
    git(&tree.path, &[&allow[..], &add[..]].concat());
    git(&tree.path, &["commit", "-q", "-m", "a module"]);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    let module = tree.path.join("lib");
    (tree, module)
}

#[test]
fn a_submodule_at_a_commit_nobody_has() {
    let world = World::new();
    let (tree, module) = with_a_module(&world);
    let found = look_at(&world, &tree);
    assert_eq!((found.only_here, found.unread), (vec![], vec![]));

    // The worktree itself is all pushed, and names a commit nobody can get.
    let mine = commit(&module, "mine", "1", THEN);
    git(&tree.path, &["commit", "-q", "-a", "-m", "a newer one"]);
    git(&tree.path, &["push", "-q", "origin", "a"]);
    let found = only_in(&world, &tree).unwrap();
    assert_eq!((found.path, found.commits), (module.clone(), vec![mine]));
    git(&module, &["push", "-q", "origin", "HEAD:main"]);
    assert_eq!(only_in(&world, &tree), None);

    write(&module.join("new"), "1");
    git(&tree.path, &["config", "submodule.lib.ignore", "all"]);
    assert_eq!(only_in(&world, &tree).unwrap().files, ["lib"]);
}

#[test]
fn a_submodule_that_is_not_checked_out_holds_only_what_was_put_there() {
    let world = World::new();
    let (tree, _) = with_a_module(&world);
    let other = world.worktree("b");
    git(&other.path, &["reset", "-q", "--hard", "origin/a"]);
    let found = look_at(&world, &other);
    assert_eq!((found.only_here, found.unread), (vec![], vec![]));

    // Git does not tell of it, and would remove it with the worktree.
    write(&other.path.join("lib/mine"), "1");
    assert_eq!(git(&other.path, &["status", "--porcelain"]), "");
    let found = look_at(&world, &other);
    assert_eq!(found.only_here, []);
    let expected = "lib is not checked out, and there are files in it";
    assert!(found.unread[0].ends_with(expected), "{:?}", found.unread);
    assert_eq!(found.unread.len(), 1);
    drop(tree);
}

#[test]
fn changes_git_was_told_to_overlook_are_unread() {
    let world = World::new();
    let tree = world.worktree("a");
    for flag in ["assume-unchanged", "skip-worktree"] {
        let set = format!("--{flag}");
        git(&tree.path, &["update-index", &set, "read.me"]);
        write(&tree.path.join("read.me"), "one");
        assert_eq!(look_at(&world, &tree).unread, Vec::<String>::new());
        write(&tree.path.join("read.me"), "two");
        let found = look_at(&world, &tree);
        assert_eq!(found.only_here, []);
        assert_eq!(found.unread.len(), 1, "{flag}");
        let expected = "git was told to overlook changes in read.me";
        assert!(found.unread[0].ends_with(expected), "{:?}", found.unread);
        let clear = format!("--no-{flag}");
        git(&tree.path, &["update-index", &clear, "read.me"]);
        git(&tree.path, &["checkout", "-q", "--", "read.me"]);
    }
    // A part of the repository that is not checked out.
    git(&tree.path, &["update-index", "--skip-worktree", "read.me"]);
    std::fs::remove_file(tree.path.join("read.me")).unwrap();
    assert_eq!(look_at(&world, &tree).unread, Vec::<String>::new());
}

/// The computer of somebody who has none of the repositories the runner's files
/// come from. What the runner writes there it knows by itself.
#[test]
fn without_a_workspace_the_runners_own_files_are_nobodys_work() {
    let world = World::new();
    let tree = world.worktree("a");
    let put = |name: &str, text: &str| write(&tree.path.join(name), text);
    let look = || {
        let mut found = look(&tree, None, soon());
        assert_eq!(found.unread, Vec::<String>::new());
        found.only_here.pop().map(|tree| tree.files)
    };
    let agents = crate::fleet_agents::bundled_texts();
    assert!(!agents.is_empty());
    for (name, text) in &agents {
        put(&format!(".claude/agents/{name}"), text);
    }
    let go = with_provenance(&command_canonical("go"), "# Go\n", "builtin", None);
    put(".claude/commands/go.md", &go);
    assert_eq!(look(), None);

    let (name, text) = &agents[0];
    let edited = format!(".claude/agents/{name}");
    put(&edited, &format!("{text}\nand mine\n"));
    assert_eq!(look(), Some(vec![edited.clone()]));
    // The runner tells git to hide what it writes.
    write(&world.app().join(".git/info/exclude"), ".claude/agents/\n");
    assert_eq!(look(), Some(vec![edited]));
    // But what the repository ignores is not meant to be kept.
    write(&world.app().join(".git/info/exclude"), ".gitignore\n");
    put(".gitignore", ".claude/\n");
    assert_eq!(look(), None);
}
