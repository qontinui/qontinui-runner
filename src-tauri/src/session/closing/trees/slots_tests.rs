use super::super::checkout::Checkout;
use super::super::testing::{git, link, out_of_reach, write, World};
use super::*;

fn layout(world: &World) -> Layout {
    Layout {
        workspace: world.workspace(),
        roots: vec![
            // This computer does not use it.
            world.path("ws/qontinui-worktrees"),
            world.path("ws/agent-worktrees"),
        ],
    }
}

/// The session ended a turn in the worktree.
fn ended_a_turn(session: &str, git_dir: &Path) {
    let record = git_dir.join(CUSTODY_SLOT_DIR).join(session);
    write(&record.with_extension("json"), "{}");
}

fn trees_of(found: &Looked, session: &str) -> Vec<PathBuf> {
    let trees = found.at(session).trees;
    let real = trees
        .iter()
        .map(|tree| std::fs::canonicalize(tree).unwrap());
    let mut real: Vec<PathBuf> = real.collect();
    real.sort();
    real
}

fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap()
}

fn real(trees: &[&Checkout]) -> Vec<PathBuf> {
    let mut real: Vec<PathBuf> = trees
        .iter()
        .map(|tree| std::fs::canonicalize(&tree.path).unwrap())
        .collect();
    real.sort();
    real
}

#[test]
fn the_worktrees_a_session_ended_its_turns_in() {
    let world = World::new();
    let [a, b, unused] = ["a", "b", "c"].map(|name| world.worktree(name));
    ended_a_turn("one", &a.git_dir);
    ended_a_turn("ONE", &b.git_dir);
    ended_a_turn("two", &b.git_dir);
    write(&b.git_dir.join(CUSTODY_SLOT_DIR).join("three.tmp"), "");
    // Everybody ends turns in the main checkout.
    ended_a_turn("one", &world.app().join(".git"));
    // Leftovers.
    write(&world.path("ws/agent-worktrees/d/.cargo/config.toml"), "");
    std::fs::create_dir_all(unused.git_dir.join(CUSTODY_SLOT_DIR)).unwrap();

    let found = look_through(&layout(&world)).unwrap();
    assert_eq!(trees_of(&found, "one"), real(&[&a, &b]));
    assert_eq!(trees_of(&found, "two"), real(&[&b]));
    assert_eq!(found.by_session.len(), 2, "{found:?}");
    assert!(found.unread.is_empty());
}

#[test]
fn worktrees_are_found_wherever_they_and_their_repositories_lie() {
    let world = World::new();
    let outside = world.path("somewhere/else");
    let to = outside.display().to_string();
    git(&world.app(), &["worktree", "add", "-q", "--detach", &to]);
    let outside = super::super::checkout::at(&outside).unwrap().unwrap();
    ended_a_turn("one", &outside.git_dir);

    // A repository that is no neighbour of the others.
    let nested = world.clone_to("ws/product/back");
    let to = world.path("ws/agent-worktrees/n/back");
    let name = to.display().to_string();
    git(&nested, &["worktree", "add", "-q", "--detach", &name]);
    let nested = super::super::checkout::at(&to).unwrap().unwrap();
    ended_a_turn("one", &nested.git_dir);

    let found = look_through(&layout(&world)).unwrap();
    assert_eq!(trees_of(&found, "one"), real(&[&outside, &nested]));
}

/// Two people clone a repository of the same name, one of them outside of the
/// workspace.
#[test]
fn repositories_with_the_same_name_are_two_and_one_with_two_names_is_one() {
    let world = World::new();
    let ours = world.worktree("a");
    ended_a_turn("one", &ours.git_dir);
    let theirs = world.clone_to("elsewhere/app");
    let path = world.path("ws/agent-worktrees/b/app");
    let to = path.display().to_string();
    git(&theirs, &["worktree", "add", "-q", "--detach", &to]);
    let theirs = super::super::checkout::at(&path).unwrap().unwrap();
    ended_a_turn("one", &theirs.git_dir);
    link(&world.app(), &world.path("ws/other name"));

    let found = look_through(&layout(&world)).unwrap();
    assert_eq!(trees_of(&found, "one"), real(&[&ours, &theirs]));
    assert_eq!(found.at("one").trees.len(), 2);
}

#[test]
fn what_cannot_be_read_is_unread_for_those_it_may_be_about() {
    let world = World::new();
    let [broken, whole] = ["a", "b"].map(|name| world.worktree(name));
    ended_a_turn("one", &broken.git_dir);
    ended_a_turn("two", &whole.git_dir);
    let gitdir = broken.git_dir.join("gitdir");
    std::fs::remove_file(&gitdir).unwrap();
    let found = look_through(&layout(&world)).unwrap();
    assert_eq!(found.at("one"), Recorded::default());
    // Unreadable to everybody: a folder where the file should be.
    std::fs::create_dir(&gitdir).unwrap();
    let mut away = layout(&world);
    let found = look_through(&away).unwrap();
    assert_eq!(found.at("one").unread.len(), 1);
    assert_eq!(found.at("two").unread, Vec::<String>::new());

    // It serves only to find more repositories.
    away.roots.push(out_of_reach(&world));
    let found = look_through(&away).unwrap();
    assert_eq!(trees_of(&found, "two"), real(&[&whole]));
    assert_eq!(found.at("two").unread, Vec::<String>::new());
    assert_eq!(found.at("two").of_repositories, vec![]);

    // There may be a record of anybody who works in this repository.
    let slots = broken.git_dir.join(CUSTODY_SLOT_DIR);
    std::fs::remove_dir_all(&slots).unwrap();
    link(&slots, &slots);
    let found = look_through(&layout(&world)).unwrap();
    let list = real_path(broken.git_dir.parent().unwrap());
    for session in ["two", "three"] {
        let [(of, _)] = &found.at(session).of_repositories[..] else {
            panic!("{found:?}");
        };
        assert_eq!(real_path(of), list);
    }

    // Nor can anybody read a folder of this name.
    let unreadable = Layout {
        workspace: "a\0b".into(),
        roots: Vec::new(),
    };
    look_through(&unreadable).unwrap_err();
}

#[test]
fn the_others_in_a_worktree() {
    let world = World::new();
    let tree = world.worktree("a");
    let others = || others(&tree.git_dir, "One");
    assert_eq!(others(), Ok(vec![]));
    ended_a_turn("one", &tree.git_dir);
    assert_eq!(others(), Ok(vec![]));
    ended_a_turn("two", &tree.git_dir);
    assert_eq!(others(), Ok(vec!["two".to_string()]));
}
