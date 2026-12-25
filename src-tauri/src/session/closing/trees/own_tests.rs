use serde_json::json;

use super::super::testing::{link, unused_drive, write, World};
use super::*;

const SESSION: &str = "0b2f6c1e-5a55-4c0d-8f0e-3f5f3c6f7a10";

fn layout(world: &World) -> Result<Option<Layout>, String> {
    Ok(Some(Layout {
        workspace: world.workspace(),
        roots: vec![
            world.path("ws/qontinui-worktrees"),
            world.path("ws/agent-worktrees"),
        ],
    }))
}

/// Coord and the runner's records were read and name nothing.
fn nothing() -> Sources {
    Sources {
        allocated: Ok(Vec::new()),
        recorded: [Ok(Vec::new()), Ok(Vec::new())],
        folders: Vec::new(),
    }
}

fn in_folder(folder: &Path) -> Sources {
    Sources {
        folders: vec![folder.display().to_string()],
        ..nothing()
    }
}

fn allocated(path: &str) -> Sources {
    Sources {
        allocated: Ok(vec![path.into()]),
        ..nothing()
    }
}

/// A folder on a disk that is away.
fn out_of_reach(world: &World) -> PathBuf {
    unused_drive().unwrap_or_else(|| {
        let folder = world.path("away");
        assert!(link(&world.path("disk/trees"), &folder));
        folder
    })
}

/// The same folder by another name.
fn other_name(world: &World, folder: &Path) -> PathBuf {
    if cfg!(windows) {
        return folder.display().to_string().to_uppercase().into();
    }
    let other = world.path("other");
    assert!(link(folder, &other));
    other
}

#[test]
fn a_session_without_a_worktree_has_none() {
    let world = World::new();
    let found = nothing().settle(&layout(&world));
    assert_eq!((found.trees, found.unread), (vec![], vec![]));
    // The main checkout is shared with everybody.
    let found = in_folder(&world.app()).settle(&layout(&world));
    assert_eq!((found.trees, found.unread), (vec![], vec![]));
    let found = in_folder(&world.workspace()).settle(&layout(&world));
    assert_eq!((found.trees, found.unread), (vec![], vec![]));
    let found = allocated("app").settle(&layout(&world));
    assert_eq!((found.trees, found.unread), (vec![], vec![]));
}

#[test]
fn a_worktree_counts_once_whoever_names_it() {
    let world = World::new();
    let tree = world.worktree("a");
    let deep = tree.path.join("src/deep");
    std::fs::create_dir_all(&deep).unwrap();
    let sources = Sources {
        allocated: Ok(vec![
            "agent-worktrees/a/app".into(),
            "agent-worktrees/a/owner/app".into(),
            "agent-worktrees\\a\\app".into(),
            tree.path.display().to_string(),
        ]),
        recorded: [
            Ok(vec![tree.path.clone()]),
            Ok(vec![other_name(&world, &tree.path)]),
        ],
        folders: vec![
            tree.path.display().to_string(),
            deep.display().to_string(),
            String::new(),
        ],
    };
    let found = sources.settle(&layout(&world));
    assert_eq!((found.trees, found.unread), (vec![tree], vec![]));
}

#[test]
fn every_way_leads_to_a_worktree() {
    let world = World::new();
    let [a, b, c, d] = ["a", "b", "c", "d"].map(|name| world.worktree(name));
    let sources = Sources {
        allocated: Ok(vec!["agent-worktrees/a/app".into()]),
        recorded: [Ok(vec![b.path.clone()]), Ok(vec![c.path.clone()])],
        // The folder itself is gone, the worktree is not.
        folders: vec![d.path.join("src/gone").display().to_string()],
    };
    assert_eq!(sources.settle(&layout(&world)).trees, [a, b, c, d]);
}

/// Coord does not know which of the two folders this computer uses.
#[test]
fn a_worktree_is_looked_for_where_it_can_be() {
    let world = World::new();
    let layout = layout(&world);
    let places = |path: &str| places(path, &layout).unwrap();
    let there =
        |names: &[&str]| -> Vec<PathBuf> { names.iter().map(|name| world.path(name)).collect() };
    let both = there(&["ws/qontinui-worktrees/7/app", "ws/agent-worktrees/7/app"]);
    assert_eq!(places("agent-worktrees/7/app"), both);
    assert_eq!(places("qontinui-worktrees/7/app"), both);
    assert_eq!(places("elsewhere/7/app"), there(&["ws/elsewhere/7/app"]));
    let whole = world.path("away/7/app");
    assert_eq!(places(&whole.display().to_string()), [whole]);

    // In older rows the owner is part of the path.
    assert_eq!(
        places("agent-worktrees/7/owner/app"),
        there(&[
            "ws/qontinui-worktrees/7/owner/app",
            "ws/qontinui-worktrees/7/app",
            "ws/agent-worktrees/7/owner/app",
            "ws/agent-worktrees/7/app",
        ])
    );
}

#[test]
fn a_place_out_of_reach_counts_only_when_the_worktree_is_at_no_other() {
    let world = World::new();
    let tree = world.worktree("a");
    let layout = Ok(Some(Layout {
        workspace: world.workspace(),
        roots: vec![out_of_reach(&world), world.path("ws/agent-worktrees")],
    }));
    let found = allocated("agent-worktrees/a/app").settle(&layout);
    assert_eq!((found.trees, found.unread), (vec![tree], vec![]));
    let found = allocated("agent-worktrees/b/app").settle(&layout);
    assert_eq!((found.trees, found.unread.len()), (vec![], 1));
}

#[test]
fn what_is_gone_is_no_worktree_and_what_is_out_of_reach_is_unread() {
    let world = World::new();
    let gone = Sources {
        allocated: Ok(vec!["agent-worktrees/a/app".into()]),
        recorded: [Ok(vec![world.path("ws/trees/b")]), Ok(Vec::new())],
        folders: vec![world.path("ws/trees/c").display().to_string()],
    };
    let found = gone.settle(&layout(&world));
    assert_eq!((found.trees, found.unread), (vec![], vec![]));

    let disk = out_of_reach(&world);
    let away = Sources {
        allocated: Ok(vec![disk.join("a/app").display().to_string()]),
        recorded: [Ok(vec![disk.join("b")]), Ok(Vec::new())],
        folders: vec![disk.join("c").display().to_string()],
    };
    let found = away.settle(&layout(&world));
    assert_eq!(found.trees, []);
    assert_eq!(found.unread.len(), 3, "{:?}", found.unread);
}

#[test]
fn sources_that_were_not_read_are_unread_beside_what_the_others_name() {
    let world = World::new();
    let tree = world.worktree("a");
    let sources = Sources {
        allocated: Err("coord answered 503".into()),
        recorded: [
            Err("the list is broken".into()),
            Ok(vec![tree.path.clone()]),
        ],
        folders: Vec::new(),
    };
    let found = sources.settle(&layout(&world));
    assert_eq!(found.trees, [tree]);
    let expected = [
        "which worktrees coord gave it: coord answered 503",
        "which worktrees it worked in: the list is broken",
    ];
    assert_eq!(found.unread, expected);

    // Coord names a worktree, and nobody knows where to look for it.
    let named = |layout| allocated("agent-worktrees/a/app").settle(&layout).unread;
    let expected = "agent-worktrees/a/app: this runner has no workspace to look for it in";
    assert_eq!(named(Ok(None)), [expected]);
    let expected = "agent-worktrees/a/app: the workspace is away";
    assert_eq!(named(Err("the workspace is away".into())), [expected]);
}

#[test]
fn what_coord_says_about_a_session() {
    let answer = |sessions, unknown| {
        json!({
            "claudeCodeSessionIds": [SESSION],
            "sessionBridgeColumnPresent": true,
            "sessions": sessions,
            "unknown": unknown,
        })
    };
    let entry = json!([{
        "claudeCodeSessionId": SESSION.to_uppercase(),
        "worktrees": [
            { "worktreePath": "agent-worktrees/1/app", "ledgerStatus": "allocated" },
            { "worktreePath": "agent-worktrees/2/app", "ledgerStatus": "abandoned" },
        ],
    }]);
    let both = ["agent-worktrees/1/app", "agent-worktrees/2/app"].map(str::to_string);
    assert_eq!(
        rows(&answer(entry.clone(), json!([])), SESSION),
        Ok(both.to_vec())
    );
    assert_eq!(rows(&answer(json!([]), entry), SESSION), Ok(both.to_vec()));
    let none = json!([{ "claudeCodeSessionId": SESSION, "worktrees": [] }]);
    assert_eq!(rows(&answer(json!([]), none.clone()), SESSION), Ok(vec![]));

    // An answer that does not speak of the session says nothing about it.
    let unread = |answer: &Value| rows(answer, SESSION).unwrap_err();
    unread(&answer(json!([]), json!([])));
    let unnamed = json!([{ "claudeCodeSessionId": SESSION, "worktrees": [{ "repo": "app" }] }]);
    unread(&answer(unnamed, json!([])));
    unread(&json!({ "sessions": [], "nextCursor": null }));
    let mut old = answer(none, json!([]));
    old["sessionBridgeColumnPresent"] = json!(false);
    unread(&old);
}

#[test]
fn the_last_folder_of_the_transcript_counts_beside_that_of_the_tab() {
    let account = tempfile::tempdir().unwrap();
    let account = account.path().to_str().unwrap();
    let all = || folders(SESSION, Some("D:/ws".into()), Some(account));
    assert_eq!(all(), ["D:/ws"]);
    let transcript = session_transcript_in(Path::new(account), "D:/ws", SESSION);
    write(
        &transcript,
        "{\"type\":\"user\",\"cwd\":\"D:/ws\"}\n\
         {\"type\":\"assistant\",\"cwd\":\"D:/ws/.claude/worktrees/x\"}\n\
         {\"type\":\"summary\",\"text\":\"the \\\"cwd\\\":\\\"D:/no\\\"\"}\n\
         {\"type\":\"assistant\",\"cwd\":\"D:/ha",
    );
    assert_eq!(all(), ["D:/ws", "D:/ws/.claude/worktrees/x"]);
}
