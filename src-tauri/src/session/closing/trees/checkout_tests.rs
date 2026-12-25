use super::super::testing::{git, link, out_of_reach, write, World};
use super::*;

fn kind_at(path: &Path) -> Option<Kind> {
    at(path).unwrap().map(|checkout| checkout.kind)
}

#[test]
fn a_main_checkout_is_not_a_worktree_beside_it() {
    let world = World::new();
    let tree = world.worktree("a");
    assert_eq!(tree.kind, Kind::Linked);
    assert!(tree.git_dir.ends_with("app/.git/worktrees/app"));
    assert_eq!(kind_at(&world.app()), Some(Kind::Main));
    assert_eq!(kind_at(&world.workspace()), None);
    assert_eq!(kind_at(&world.path("nothing/there")), None);
    // Somebody keeps the repository apart from the checkout.
    let apart = world.path("apart");
    write(&apart.join(".git"), "gitdir: ../remote.git\n");
    assert_eq!(kind_at(&apart), Some(Kind::Main));
}

#[test]
fn the_checkouts_around_a_folder_come_from_the_inside_out() {
    let world = World::new();
    let tree = world.worktree("a");
    let module = tree.path.join("deep/module");
    let place = tree.git_dir.join("modules/module");
    write(&place.join("HEAD"), "ref: refs/heads/main\n");
    write(
        &module.join(".git"),
        &format!("gitdir: {}\n", place.display()),
    );
    let inside = module.join("src/not there any more");
    let found: Vec<Kind> = around(&inside).map(|found| found.unwrap().kind).collect();
    assert_eq!(found, [Kind::Submodule, Kind::Linked]);
}

#[test]
fn a_git_file_that_says_nothing_is_not_no_repository() {
    let world = World::new();
    write(&world.path("ws/broken/.git"), "nonsense");
    let why = at(&world.path("ws/broken")).unwrap_err();
    assert!(why.ends_with("ws/broken: its .git cannot be read"), "{why}");
}

/// The folder of a worktree stays when git cannot delete all of it, and the next
/// worktree of the same name gets its place.
#[test]
fn what_is_left_of_a_removed_worktree_is_not_read_with_the_index_of_another() {
    let world = World::new();
    let first = world.worktree("a").path;
    let its_git = std::fs::read_to_string(first.join(".git")).unwrap();
    let name = first.display().to_string();
    git(&world.app(), &["worktree", "remove", "--force", &name]);
    let second = world.worktree("b");
    write(&first.join(".git"), &its_git);
    write(&first.join("left over"), "");

    let why = at(&first).unwrap_err();
    let owner = second.path.display();
    let expected = format!("{name}: its place in the repository belongs to {owner} now");
    assert_eq!(why, expected);
    assert_eq!(at(&second.path), Ok(Some(second)));
}

#[test]
fn a_worktree_somebody_moved_is_still_one() {
    let world = World::new();
    let tree = world.worktree("a").path;
    let there = world.path("ws/moved");
    std::fs::rename(&tree, &there).unwrap();
    assert_eq!(kind_at(&there), Some(Kind::Linked));
}

#[test]
fn gone_is_not_the_same_as_out_of_reach() {
    let world = World::new();
    assert_eq!(is_there(&world.app()), Ok(true));
    assert_eq!(is_there(&world.path("ws/gone/app")), Ok(false));
    assert_eq!(is_there(&world.path("ws/app/read.me/x")), Ok(false));

    let why = is_there(&out_of_reach(&world).join("trees/a")).unwrap_err();
    let expected = match cfg!(windows) {
        true => "nothing on the way to it is there",
        false => "disk/trees is not there",
    };
    assert!(why.ends_with(expected), "{why}");
    // The folder worktrees are in may be a link to another disk.
    let trees = world.path("ws/linked");
    link(&world.path("disk/trees"), &trees);
    let why = is_there(&trees.join("a/app")).unwrap_err();
    assert!(why.ends_with("disk/trees is not there"), "{why}");
    std::fs::create_dir(world.path("disk")).unwrap();
    assert_eq!(is_there(&trees.join("a/app")), Ok(false));
    std::fs::create_dir_all(world.path("disk/trees/a/app")).unwrap();
    assert_eq!(is_there(&trees.join("a/app")), Ok(true));
}
