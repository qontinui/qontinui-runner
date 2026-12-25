use super::super::checkout::Checkout;
use super::super::testing::{git, unused_drive, write, World};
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

fn trees_of(found: &BySession, session: &str) -> Vec<PathBuf> {
    let trees = found.get(session).cloned().unwrap_or_default();
    let real = trees
        .iter()
        .map(|tree| std::fs::canonicalize(tree).unwrap());
    let mut real: Vec<PathBuf> = real.collect();
    real.sort();
    real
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
    assert_eq!(found.len(), 2, "{found:?}");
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

#[test]
fn a_list_that_cannot_be_read_is_not_an_empty_one() {
    let world = World::new();
    let tree = world.worktree("a");
    ended_a_turn("one", &tree.git_dir);
    // Unreadable to everybody: a folder where the file should be.
    let gitdir = tree.git_dir.join("gitdir");
    std::fs::remove_file(&gitdir).unwrap();
    assert_eq!(look_through(&layout(&world)), Ok(BySession::new()));
    std::fs::create_dir(&gitdir).unwrap();
    look_through(&layout(&world)).unwrap_err();

    // Nor can anybody read a folder of this name.
    let unreadable = Layout {
        workspace: "a\0b".into(),
        roots: Vec::new(),
    };
    look_through(&unreadable).unwrap_err();

    let Some(drive) = unused_drive() else { return };
    let mut away = layout(&World::new());
    away.roots.push(drive.join("trees"));
    look_through(&away).unwrap_err();
}
