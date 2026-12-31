use std::sync::mpsc::channel;

use session_lifecycle::closing::SECOND;

use super::super::now;
use super::testing::{commit, git, soon, write, World, THEN};
use super::*;

const SOON: Duration = Duration::from_secs(60);

fn a_tree() -> Tree {
    Tree {
        path: "D:/trees/a".into(),
        files: vec!["one".into()],
        commits: Vec::new(),
        since: 1,
    }
}

#[test]
fn work_that_was_found_outweighs_what_could_not_be_read() {
    let answer = |only_here: &[Option<Tree>], unread: &[&str]| {
        let mut looks: Vec<Look> = only_here
            .iter()
            .map(|only_here| Look {
                only_here: only_here.iter().cloned().collect(),
                unread: Vec::new(),
            })
            .collect();
        looks.push(Look {
            only_here: Vec::new(),
            unread: unread.iter().map(|why| why.to_string()).collect(),
        });
        Own::of(Found::default(), looks)
    };
    assert_eq!(answer(&[None], &[]).answer, OwnWork::Saved);
    assert_eq!(answer(&[None], &["b"]).answer, OwnWork::Unread);
    // What is in one of them says nothing about how many there are.
    assert!(answer(&[None], &["b"]).all_known);
    let both = answer(&[None, Some(a_tree())], &["b"]);
    assert_eq!(both.answer, OwnWork::OnlyHere);
    assert_eq!(both.only_here, [a_tree()]);
    assert_eq!(both.unread, ["b"]);

    // Which worktrees there are could not be read.
    let found = Found {
        trees: Vec::new(),
        unread: vec!["a".into()],
    };
    let own = Own::of(found, Vec::new());
    assert_eq!((own.answer, own.all_known), (OwnWork::Unread, false));
}

#[tokio::test]
async fn looks_stand_in_line_and_the_line_is_not_left_by_giving_up() {
    static LINE: Semaphore = Semaphore::const_new(1);
    let soon = || Instant::now() + Duration::from_millis(200);
    let (ends, end) = channel::<()>();
    let (starts, start) = channel::<()>();
    // One that does not end in time.
    let stuck = in_turn(&LINE, soon(), move || {
        starts.send(()).unwrap();
        end.recv().unwrap();
    });
    assert_eq!(stuck.await, None);
    start.recv().unwrap();
    // It still runs, so the next is not looked at.
    assert_eq!(in_turn(&LINE, soon(), || 2).await, None);
    ends.send(()).unwrap();
    let next = in_turn(&LINE, Instant::now() + SOON, || 3);
    assert_eq!(next.await, Some(3));
}

#[tokio::test]
async fn a_look_that_panics_is_no_answer_and_gives_its_turn_back() {
    static LINE: Semaphore = Semaphore::const_new(1);
    let until = Instant::now() + SOON;
    let broken = in_turn(&LINE, until, || -> u8 { panic!("on purpose") });
    assert_eq!(broken.await, None);
    assert_eq!(in_turn(&LINE, until, || 2).await, Some(2));
}

#[tokio::test]
async fn files_edited_elsewhere_are_named_or_said_to_be_unread() {
    let world = World::new();
    let file = world.app().join("new");
    write(&file, "new");
    let own = |all_known| Own {
        all_known,
        ..Own::of(Found::default(), Vec::new())
    };
    let edits = |files: &[&PathBuf]| Edits {
        files: files.iter().map(|file| file.to_path_buf()).collect(),
        unread: vec!["what one subagent wrote".into()],
    };
    let found = edited_elsewhere(edits(&[&file]), &own(true), SOON).await;
    let there = Elsewhere {
        root: world.app(),
        files: vec!["new".into()],
    };
    assert_eq!(found.still_modified, [there]);
    assert_eq!(found.unread, ["what one subagent wrote"]);

    let late = edited_elsewhere(edits(&[&file]), &own(true), Duration::ZERO).await;
    assert_eq!((late.still_modified.len(), late.unread.len()), (0, 2));
    // It may lie in a worktree of its own.
    let unsure = edited_elsewhere(edits(&[&file]), &own(false), SOON).await;
    assert_eq!((unsure.still_modified.len(), unsure.unread.len()), (0, 2));
    // Without a file, neither matters.
    let none = edited_elsewhere(edits(&[]), &own(false), Duration::ZERO).await;
    assert_eq!(none, Edited::unread("what one subagent wrote".into()));
}

/// The pass keeps an answer for a while. Whoever asks now does not wait for that.
#[tokio::test]
async fn a_push_is_seen_at_once_by_who_asks_and_later_by_the_pass() {
    let world = World::new();
    let [a, b] = ["a", "b"].map(|name| world.worktree(name));
    let look = |tree: &Checkout| {
        let tree = tree.clone();
        async move {
            let look = only_here::look(&tree, None, soon());
            let found = Found {
                trees: vec![tree],
                unread: Vec::new(),
            };
            Own::of(found, vec![look])
        }
    };
    let kept = Beside::default();
    let began = now();
    for tree in [&a, &b] {
        commit(&tree.path, "f1", "1", THEN);
        let name = tree.path.display().to_string();
        let asked = kept.ask_now(&name, began, SOON, look(tree)).await.unwrap();
        assert_eq!(asked.answer, OwnWork::OnlyHere);
        git(&tree.path, &["push", "-q", "origin", "HEAD"]);
    }
    let [asks, waits] = [&a, &b].map(|tree| tree.path.display().to_string());
    let asked = kept.ask_now(&asks, began + SECOND, SOON, look(&a)).await;
    assert_eq!(asked.unwrap().answer, OwnWork::Saved);

    let pass = |at| kept.answer(&waits, began, AGAIN, at, || look(&b)).unwrap();
    assert_eq!(pass(began + AGAIN - 1).answer, OwnWork::OnlyHere);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(pass(began + AGAIN - 1).answer, OwnWork::OnlyHere);
    // Now it asks again, and has the answer the next time.
    assert_eq!(pass(began + AGAIN).answer, OwnWork::OnlyHere);
    tokio::task::yield_now().await;
    assert_eq!(pass(began + AGAIN + 1).answer, OwnWork::Saved);
}
