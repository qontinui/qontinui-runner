use super::super::testing::{commit, git, link, soon, unused_drive, write, World, THEN};
use super::*;

fn modified(files: &[PathBuf], own: &[PathBuf]) -> Vec<(PathBuf, Vec<String>)> {
    let found = still_modified(files, own, soon()).unwrap();
    let found = found.into_iter().map(|there| (there.root, there.files));
    found.collect()
}

#[test]
fn only_what_the_session_edited_and_nobody_committed() {
    let world = World::new();
    let app = world.app();
    commit(&app, "src/two words.rs", "1", THEN);
    commit(&app, "src/gone.rs", "1", THEN);
    write(&app.join(".git/info/exclude"), "*.log\n");
    write(&app.join("read.me"), "changed");
    write(&app.join("src/two words.rs"), "changed");
    write(&app.join("new/ü.md"), "new");
    write(&app.join("a.log"), "ignored");
    write(&app.join("somebody else's"), "new");
    std::fs::remove_file(app.join("src/gone.rs")).unwrap();

    let edited = ["src/two words.rs", "new/ü.md", "a.log", "src/gone.rs"];
    let edited = edited.map(|name| app.join(name));
    let names = ["src/gone.rs", "src/two words.rs", "new/ü.md"].map(str::to_string);
    assert_eq!(modified(&edited, &[]), [(app.clone(), names.to_vec())]);

    git(&app, &["add", "-A"]);
    git(&app, &["commit", "-q", "-m", "all"]);
    assert_eq!(modified(&edited, &[]), []);
}

#[test]
fn its_own_worktrees_and_files_outside_of_every_repository_do_not_count() {
    let world = World::new();
    let [own, other] = ["a", "b"].map(|name| world.worktree(name).path);
    let edited = [
        own.join("new"),
        other.join("new"),
        world.path("ws/note.txt"),
        world.path("ws/gone/for/ever.txt"),
    ];
    for file in &edited {
        write(file, "new");
    }
    std::fs::remove_dir_all(world.path("ws/gone")).unwrap();
    let new = vec!["new".to_string()];
    assert_eq!(modified(&edited, &[own]), [(other, new)]);
}

/// In the workspace, `CLAUDE.md` and `.claude` are links into a repository.
#[test]
fn a_link_is_followed_to_the_repository_it_leads_to() {
    let world = World::new();
    commit(&world.app(), "notes/a.md", "1", THEN);
    if !link(&world.path("ws/app/notes"), &world.path("ws/notes")) {
        return;
    }
    write(&world.app().join("notes/a.md"), "2");
    let edited = [world.path("ws/notes/a.md")];
    let name = vec!["notes/a.md".to_string()];
    assert_eq!(modified(&edited, &[]), [(world.app(), name)]);
}

#[test]
fn many_files_are_asked_for_in_parts() {
    let world = World::new();
    let names = (0..=2 * AT_ONCE).map(|n| format!("n{n:03}"));
    let names: Vec<String> = names.collect();
    let edited: Vec<PathBuf> = names.iter().map(|name| world.app().join(name)).collect();
    for file in &edited {
        write(file, "new");
    }
    assert_eq!(modified(&edited, &[]), [(world.app(), names)]);
}

#[test]
fn what_cannot_be_read_is_no_answer_unless_something_was_found() {
    let world = World::new();
    write(&world.path("ws/broken/.git"), "nonsense");
    let broken = world.path("ws/broken/one");
    let why = still_modified(std::slice::from_ref(&broken), &[], soon()).unwrap_err();
    assert!(why.ends_with("ws/broken: its .git cannot be read"), "{why}");

    let new = world.app().join("new");
    write(&new, "new");
    let both = [broken, new.clone()];
    assert_eq!(modified(&both, &[]).len(), 1);

    let why = still_modified(&[new], &[], Instant::now()).unwrap_err();
    assert!(why.contains("ws/app: git status was not asked"), "{why}");
    // git warns about this when it reads a file again to compare it.
    write(&world.app().join(".gitattributes"), &"x".repeat(3000));
    let as_it_was = world.app().join("read.me");
    write(&as_it_was, "one");
    let why = still_modified(&[as_it_was], &[], soon()).unwrap_err();
    assert!(why.contains("ws/app: git status warned"), "{why}");
    if let Some(drive) = unused_drive() {
        still_modified(&[drive.join("app/new")], &[], soon()).unwrap_err();
    }
}
