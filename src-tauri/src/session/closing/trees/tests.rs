use std::sync::mpsc::channel;

use super::testing::{write, World};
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
                only_here: only_here.clone(),
                unread: Vec::new(),
            })
            .collect();
        looks.push(Look {
            only_here: None,
            unread: unread.iter().map(|why| why.to_string()).collect(),
        });
        Own::of(Found::default(), looks)
    };
    assert_eq!(answer(&[None], &[]).answer, OwnWork::Saved);
    assert_eq!(answer(&[None], &["b"]).answer, OwnWork::Unread);
    let both = answer(&[None, Some(a_tree())], &["b"]);
    assert_eq!(both.answer, OwnWork::OnlyHere);
    assert_eq!(both.only_here, [a_tree()]);
    assert_eq!(both.unread, ["b"]);

    // Which worktrees there are could not be read.
    let found = Found {
        trees: Vec::new(),
        unread: vec!["a".into()],
    };
    assert_eq!(Own::of(found, Vec::new()).answer, OwnWork::Unread);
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
    let edited = |limit| edited_elsewhere(vec![file.clone()], Vec::new(), limit);
    let there = Elsewhere {
        root: world.app(),
        files: vec!["new".into()],
    };
    assert_eq!(edited(SOON).await, Ok(vec![there]));
    edited(Duration::ZERO).await.unwrap_err();
    let none = edited_elsewhere(Vec::new(), Vec::new(), Duration::ZERO);
    assert_eq!(none.await, Ok(Vec::new()));
}
