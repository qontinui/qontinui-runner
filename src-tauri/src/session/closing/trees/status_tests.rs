use super::super::testing::{commit, git, soon, write, World, THEN};
use super::*;

#[test]
fn every_change_is_named_as_it_is_called() {
    let world = World::new();
    let tree = world.worktree("a");
    let path = &tree.path;
    for file in ["changed in place", "deleted", "old name", "both"] {
        commit(path, file, "1\n2\n3\n", THEN);
    }
    let head = git(path, &["rev-parse", "HEAD"]);
    let git_of_it = Git {
        tree: &tree,
        until: soon(),
    };
    let clean = Status {
        head: Some(head),
        ..Status::default()
    };
    assert_eq!(of(&git_of_it, &[]).as_ref(), Ok(&clean));

    write(&path.join("changed in place"), "4");
    std::fs::remove_file(path.join("deleted")).unwrap();
    git(path, &["mv", "old name", "new name"]);
    write(&path.join("Übersicht für alle.md"), "new");
    write(&path.join("folder/deep/one.txt"), "new");
    write(&path.join("one [12]"), "new");
    write(&path.join("one 1"), "new");
    let status = of(&git_of_it, &[]).unwrap();
    assert_eq!(status.head, clean.head);
    let changed = ["changed in place", "deleted", "new name", "old name"];
    assert_eq!(status.changed, changed);
    assert_eq!(
        status.untracked,
        [
            "folder/deep/one.txt",
            "one 1",
            "one [12]",
            "Übersicht für alle.md"
        ]
    );
    assert_eq!(status.incomplete, None);

    // A name is not a pattern.
    let asked = ["deleted", "one [12]", "both"].map(str::to_string);
    let some = of(&git_of_it, &asked).unwrap();
    assert_eq!(some.changed, ["deleted"]);
    assert_eq!(some.untracked, ["one [12]"]);
}

/// It warns, for one, about a folder it cannot open.
#[test]
fn after_a_warning_of_git_the_list_may_lack_something() {
    let world = World::new();
    let tree = world.worktree("a");
    // To compare the file, git reads this and does not like a line so long.
    write(&tree.path.join(".gitattributes"), &"x".repeat(3000));
    write(&tree.path.join("read.me"), "two");
    let git = Git {
        tree: &tree,
        until: soon(),
    };
    let status = of(&git, &[]).unwrap();
    assert_eq!(status.changed, ["read.me"]);
    let incomplete = status.incomplete.unwrap();
    let expected = "git status warned: ignoring overly long attributes";
    assert!(incomplete.starts_with(expected), "{incomplete}");
}

#[test]
fn a_conflict_is_a_change() {
    let world = World::new();
    let tree = world.worktree("a");
    commit(&tree.path, "one file", "0", THEN);
    let ours = commit(&tree.path, "one file", "ours", THEN);
    git(&tree.path, &["checkout", "-q", "--detach", "HEAD~1"]);
    let theirs = commit(&tree.path, "one file", "theirs", THEN);
    let merge = ["read-tree", "-m", "HEAD~1", &theirs, &ours];
    git(&tree.path, &merge);
    let git = Git {
        tree: &tree,
        until: soon(),
    };
    assert_eq!(of(&git, &[]).unwrap().changed, ["one file"]);
}

#[test]
fn a_record_that_was_cut_off_is_left_out_and_an_unknown_one_is_an_error() {
    let read = |text: &str| parse(text.as_bytes());
    let status = read("# branch.oid ab\0# branch.head a\0? one\0? tw").unwrap();
    assert_eq!(status.head.as_deref(), Some("ab"));
    assert_eq!(status.untracked, ["one"]);
    assert_eq!(read("# branch.oid (initial)\0").unwrap().head, None);
    assert!(read("? one\0").is_err(), "no commit named");
    assert!(read("# branch.oid ab\0x one\0").is_err());
    assert!(read("# branch.oid ab\x001 .M N...\0").is_err());
}
