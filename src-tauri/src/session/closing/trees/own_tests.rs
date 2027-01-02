use serde_json::json;

use super::super::testing::{git, link, out_of_reach, soon, write, World};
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
        isolated: Ok(Vec::new()),
        recorded: Ok(Recorded::default()),
        folders: Vec::new(),
        unread: Vec::new(),
    }
}

fn ended_turns_in(trees: &[&Path]) -> Result<Recorded, String> {
    Ok(Recorded {
        trees: trees.iter().map(|tree| tree.to_path_buf()).collect(),
        ..Recorded::default()
    })
}

/// What coord says about a branch: which session has which worktree on it.
fn on_the_branch(branch: &str, rows: &[(&str, &str)]) -> Value {
    let sessions: Vec<Value> = rows
        .iter()
        .map(|(session, path)| {
            json!({
                "claudeCodeSessionId": session,
                "worktrees": [{ "worktreePath": path, "branch": branch }],
            })
        })
        .collect();
    json!({
        "filtersApplied": { "branch": branch, "repo": null },
        "sessionBridgeColumnPresent": true,
        "sessions": sessions,
        "nextCursor": null,
    })
}

/// The worktrees of the session, when coord knows of no other session's.
async fn found_by(sources: Sources, layout: &Result<Option<Layout>, String>) -> Found {
    let ask = |path: String| async move {
        let (_, branch) = path.split_once("?branch=").unwrap();
        Ok(on_the_branch(&urlencoding::decode(branch).unwrap(), &[]))
    };
    let settled = sources.settle(SESSION, layout);
    settled.without_those_of_others(SESSION, ask).await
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

/// The same folder by another name.
fn other_name(world: &World, folder: &Path) -> PathBuf {
    if cfg!(windows) {
        return folder.display().to_string().to_uppercase().into();
    }
    let other = world.path("other");
    link(folder, &other);
    other
}

#[tokio::test]
async fn a_session_without_a_worktree_has_none() {
    let world = World::new();
    let found = found_by(nothing(), &layout(&world)).await;
    assert_eq!((found.trees, found.unread), (vec![], vec![]));
    // The main checkout is shared with everybody.
    let found = found_by(in_folder(&world.app()), &layout(&world)).await;
    assert_eq!((found.trees, found.unread), (vec![], vec![]));
    let found = found_by(in_folder(&world.workspace()), &layout(&world)).await;
    assert_eq!((found.trees, found.unread), (vec![], vec![]));
    let found = found_by(allocated("app"), &layout(&world)).await;
    assert_eq!((found.trees, found.unread), (vec![], vec![]));
}

#[tokio::test]
async fn a_worktree_counts_once_whoever_names_it() {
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
        isolated: Ok(vec![tree.path.clone()]),
        recorded: ended_turns_in(&[&other_name(&world, &tree.path)]),
        folders: vec![
            tree.path.display().to_string(),
            deep.display().to_string(),
            String::new(),
        ],
        unread: Vec::new(),
    };
    let found = found_by(sources, &layout(&world)).await;
    assert_eq!((found.trees, found.unread), (vec![tree], vec![]));
}

#[tokio::test]
async fn every_way_leads_to_a_worktree() {
    let world = World::new();
    let [a, b, c, d] = ["a", "b", "c", "d"].map(|name| world.worktree(name));
    let sources = Sources {
        allocated: Ok(vec!["agent-worktrees/a/app".into()]),
        isolated: Ok(vec![b.path.clone()]),
        recorded: ended_turns_in(&[&c.path]),
        // The folder itself is gone, the worktree is not.
        folders: vec![d.path.join("src/gone").display().to_string()],
        unread: Vec::new(),
    };
    assert_eq!(found_by(sources, &layout(&world)).await.trees, [a, b, c, d]);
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

#[tokio::test]
async fn a_place_out_of_reach_counts_only_when_the_worktree_is_at_no_other() {
    let world = World::new();
    let tree = world.worktree("a");
    let layout = Ok(Some(Layout {
        workspace: world.workspace(),
        roots: vec![out_of_reach(&world), world.path("ws/agent-worktrees")],
    }));
    let found = found_by(allocated("agent-worktrees/a/app"), &layout).await;
    assert_eq!((found.trees, found.unread), (vec![tree], vec![]));
    let found = found_by(allocated("agent-worktrees/b/app"), &layout).await;
    assert_eq!((found.trees, found.unread.len()), (vec![], 1));
}

#[tokio::test]
async fn what_is_gone_is_no_worktree_and_what_is_out_of_reach_is_unread() {
    let world = World::new();
    let gone = Sources {
        allocated: Ok(vec!["agent-worktrees/a/app".into()]),
        isolated: Ok(vec![world.path("ws/trees/b")]),
        recorded: ended_turns_in(&[&world.path("ws/trees/d")]),
        folders: vec![world.path("ws/trees/c").display().to_string()],
        unread: Vec::new(),
    };
    let found = found_by(gone, &layout(&world)).await;
    assert_eq!((found.trees, found.unread), (vec![], vec![]));

    let disk = out_of_reach(&world);
    let away = Sources {
        allocated: Ok(vec![disk.join("a/app").display().to_string()]),
        isolated: Ok(vec![disk.join("b")]),
        recorded: ended_turns_in(&[&disk.join("d")]),
        folders: vec![disk.join("c").display().to_string()],
        unread: Vec::new(),
    };
    let found = found_by(away, &layout(&world)).await;
    assert_eq!(found.trees, []);
    assert_eq!(found.unread.len(), 4, "{:?}", found.unread);
}

#[tokio::test]
async fn sources_that_were_not_read_are_unread_beside_what_the_others_name() {
    let world = World::new();
    let tree = world.worktree("a");
    let sources = Sources {
        allocated: Err("coord answered 503".into()),
        isolated: Err("the list is broken".into()),
        recorded: Ok(Recorded {
            trees: vec![tree.path.clone()],
            unread: vec!["one worktree is broken".into()],
            of_repositories: vec![
                (
                    tree.git_dir.parent().unwrap().into(),
                    "its repository is broken".into(),
                ),
                (world.path("else/.git/worktrees"), "another one is".into()),
            ],
        }),
        folders: Vec::new(),
        unread: vec!["what a subagent wrote is broken".into()],
    };
    let found = found_by(sources, &layout(&world)).await;
    assert_eq!(found.trees, [tree]);
    let expected = [
        "which worktrees coord gave it: coord answered 503",
        "which worktrees it worked in: the list is broken",
        "which worktrees it worked in: one worktree is broken",
        "which worktrees it worked in: what a subagent wrote is broken",
        "which worktrees it worked in: its repository is broken",
    ];
    assert_eq!(found.unread, expected);

    // Coord names a worktree, and nobody knows where to look for it.
    let named = |layout| {
        let settled = allocated("agent-worktrees/a/app").settle(SESSION, &layout);
        settled.found.unread
    };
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
    let entry_again = entry.clone();
    let both = ["agent-worktrees/1/app", "agent-worktrees/2/app"].map(str::to_string);
    assert_eq!(
        rows(&answer(entry.clone(), json!([])), SESSION),
        Ok(both.to_vec())
    );
    assert_eq!(rows(&answer(json!([]), entry), SESSION), Ok(both.to_vec()));
    let none = json!([{ "claudeCodeSessionId": SESSION, "worktrees": [] }]);
    assert_eq!(rows(&answer(json!([]), none.clone()), SESSION), Ok(vec![]));

    // It registered twice.
    let twice = json!([none[0], entry_again[0]]);
    assert_eq!(rows(&answer(twice, json!([])), SESSION), Ok(both.to_vec()));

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
    let accounts = [account.path().to_path_buf()];
    let of_the_tab = account.path().to_str();
    let read = || folders(SESSION, Some("D:/ws".into()), of_the_tab, &accounts);
    let all = || read().0;
    assert_eq!(all(), ["D:/ws"]);
    let transcript = session_transcript_in(account.path(), "D:/ws", SESSION);
    write(
        &transcript,
        "{\"type\":\"user\",\"cwd\":\"D:/ws\"}\n\
         {\"type\":\"assistant\",\"cwd\":\"D:/ws/.claude/worktrees/x\"}\n\
         {\"type\":\"summary\",\"text\":\"the \\\"cwd\\\":\\\"D:/no\\\"\"}\n\
         {\"type\":\"assistant\",\"cwd\":\"D:/ha",
    );
    assert_eq!(all(), ["D:/ws", "D:/ws/.claude/worktrees/x"]);

    let of_an_agent = transcript
        .with_extension("")
        .join("subagents/agent-1.jsonl");
    write(
        &of_an_agent,
        "{\"cwd\":\"D:/ws/.claude/worktrees/agent-1\"}\n",
    );
    let agents = "D:/ws/.claude/worktrees/agent-1";
    assert_eq!(all(), ["D:/ws", "D:/ws/.claude/worktrees/x", agents]);
    assert_eq!(read().1, Vec::<String>::new());

    // One that is there and cannot be read. (On some file systems an empty folder
    // reads like an empty file.)
    let break_it = |transcript: &Path| {
        std::fs::create_dir_all(transcript.join("x")).unwrap();
        format!("{} could not be read", transcript.display())
    };
    let of_another = break_it(&of_an_agent.with_file_name("agent-2.jsonl"));
    assert_eq!(all().len(), 3);
    assert_eq!(read().1, [of_another.clone()]);
    std::fs::remove_file(&transcript).unwrap();
    let its_own = break_it(&transcript);
    assert_eq!(all(), ["D:/ws", agents]);
    assert_eq!(read().1, [its_own, of_another]);
}

/// One may have been left behind when the session moved to another account, and
/// those of a workflow lie deeper than the others.
#[test]
fn the_transcripts_of_all_its_subagents_are_found() {
    let home = tempfile::tempdir().unwrap();
    let accounts = [home.path().join("one"), home.path().join("two")];
    assert!(of_subagents(&accounts, SESSION).is_empty());
    let beside = |account: &Path, file: &str| {
        let session = account.join("projects/-ws").join(SESSION);
        let file = session.join("subagents").join(file);
        write(&file, "{\"cwd\":\"D:/ws\"}\n");
        Ok(file)
    };
    let mut expected = [
        beside(&accounts[0], "agent-a.jsonl"),
        beside(&accounts[1], "workflows/wf_1/agent-b.jsonl"),
    ];
    let _ = beside(&accounts[1], "agent-a.meta.json");
    let _ = beside(&accounts[1], "workflows/wf_1/journal.jsonl");
    let found = || {
        let mut found = of_subagents(&accounts, SESSION);
        found.sort();
        found
    };
    expected.sort();
    assert_eq!(found(), expected);

    // The copies of it from before the session moved, and before it was in
    // another folder.
    for older in ["two/projects/-ws", "one/projects/-other"] {
        let folder = home.path().join(older).join(SESSION);
        write(&folder.join("subagents/agent-a.jsonl"), "{\"cwd\":");
    }
    assert_eq!(found(), expected);
}

/// It cannot be said then that there are no more of them.
#[cfg(unix)]
#[test]
fn a_folder_that_cannot_be_listed_is_not_an_empty_one() {
    use std::os::unix::fs::symlink;
    let home = tempfile::tempdir().unwrap();
    let unread = |account: &str| {
        let found = of_subagents(&[home.path().join(account)], SESSION);
        let [Err(why)] = &found[..] else {
            panic!("{found:?}");
        };
        why.clone()
    };
    // Links to themselves: the folder names them, and asking them fails.
    let projects = home.path().join("one/projects");
    std::fs::create_dir_all(projects.parent().unwrap()).unwrap();
    symlink(&projects, &projects).unwrap();
    assert!(unread("one").contains("one/projects"));
    let project = home.path().join("two/projects/-ws");
    std::fs::create_dir_all(project.parent().unwrap()).unwrap();
    symlink(&project, &project).unwrap();
    assert!(unread("two").contains("two/projects/-ws"));
}

/// The folder of a project belongs to root when somebody ran Claude Code there as
/// root. It must not keep the tabs of all sessions open.
#[cfg(unix)]
#[test]
fn a_folder_closed_to_this_user_has_nothing_of_the_session() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let accounts = [home.path().join("one"), home.path().join("two")];
    let closed = [
        accounts[0].join("projects"),
        accounts[1].join("projects/-ws"),
    ];
    let set_mode = |mode: u32| {
        for folder in &closed {
            std::fs::set_permissions(folder, PermissionsExt::from_mode(mode)).unwrap();
        }
    };
    for folder in &closed {
        std::fs::create_dir_all(folder).unwrap();
    }
    set_mode(0o000);
    let found = of_subagents(&accounts, SESSION);
    set_mode(0o700);
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn what_its_subagents_edited_is_in_their_transcripts() {
    let account = tempfile::tempdir().unwrap();
    let accounts = [account.path().to_path_buf()];
    let session = account.path().join("projects/-ws").join(SESSION);
    let agents = session.join("subagents");
    let edit = |file: &str| {
        let call = json!({ "type": "tool_use", "name": "Edit", "input": { "file_path": file } });
        let record = json!({
            "type": "assistant",
            "isSidechain": true,
            "timestamp": "2026-12-24T10:00:00.000Z",
            "message": { "content": [call] },
        });
        format!("{record}\n")
    };
    write(
        &agents.join("agent-a.jsonl"),
        &(edit("D:/a") + &edit("D:/b")),
    );
    let deeper = agents.join("workflows/wf_1/agent-b.jsonl");
    write(&deeper, &(edit("D:/b") + &edit("D:/c")));
    let edits = edited_by_subagents(&accounts, SESSION, soon());
    let files: Vec<&Path> = edits.files.iter().map(PathBuf::as_path).collect();
    assert_eq!(files, ["D:/a", "D:/b", "D:/c"].map(Path::new));
    assert_eq!(edits.unread, Vec::<String>::new());

    std::fs::create_dir(agents.join("agent-c.jsonl")).unwrap();
    let edits = edited_by_subagents(&accounts, SESSION, soon());
    assert_eq!((edits.files.len(), edits.unread.len()), (3, 1));
    // No time is left, not even for the rest of the one that is being read.
    let edits = edited_by_subagents(&accounts, SESSION, Instant::now());
    assert_eq!((edits.files.len(), edits.unread.len()), (0, 1));
    let cut = ledger::of_subagent(&deeper, Instant::now()).unwrap();
    assert!(cut.edits().is_empty());
}

#[test]
fn a_path_of_another_computer_is_not_a_missing_worktree() {
    let world = World::new();
    let other = if cfg!(windows) {
        "/home/me/agent-worktrees/7/app"
    } else {
        "D:\\trees\\agent-worktrees\\7\\app"
    };
    places(other, &layout(&world)).unwrap_err();
}

const OTHER: &str = "5d7f0a52-1f0e-4b53-9a51-5a4a3f0b7c22";

/// Somebody else's session worked in the worktree, too.
#[tokio::test]
async fn a_worktree_another_session_ended_a_turn_in_is_not_its_own() {
    let world = World::new();
    let tree = world.worktree("a");
    let slots = tree
        .git_dir
        .join(crate::agent_worktree::custody::CUSTODY_SLOT_DIR);
    let visited = || Sources {
        recorded: ended_turns_in(&[&tree.path]),
        ..in_folder(&tree.path)
    };
    write(&slots.join(format!("{SESSION}.json")), "{}");
    let found = found_by(visited(), &layout(&world)).await;
    assert_eq!(found.trees, std::slice::from_ref(&tree));
    write(&slots.join(format!("{OTHER}.json")), "{}");
    let found = found_by(visited(), &layout(&world)).await;
    assert_eq!((found.trees, found.unread), (vec![], vec![]));

    // Coord gave it to this one, whoever else was there.
    let sources = Sources {
        recorded: ended_turns_in(&[&tree.path]),
        ..allocated("agent-worktrees/a/app")
    };
    assert_eq!(found_by(sources, &layout(&world)).await.trees, [tree]);
}

#[tokio::test]
async fn a_worktree_coord_gave_to_another_session_is_not_its_own() {
    let world = World::new();
    let tree = world.worktree("a");
    git(&tree.path, &["checkout", "-q", "-b", "agent/1/ü&more"]);
    let found = |answer: Result<Value, String>| {
        let settled = in_folder(&tree.path).settle(SESSION, &layout(&world));
        settled.without_those_of_others(SESSION, move |path| {
            let expected = "/coord/sessions/worktrees?branch=agent%2F1%2F%C3%BC%26more";
            assert_eq!(path, expected);
            std::future::ready(answer.clone())
        })
    };
    let its = |rows: &[(&str, &str)]| Ok(on_the_branch("agent/1/ü&more", rows));
    let nobodys = [
        (SESSION, "agent-worktrees/a/app"),
        // The same branch of other repositories, and another worktree.
        (OTHER, "agent-worktrees/a/web"),
        (OTHER, "agent-worktrees/b/app"),
    ];
    let own = found(its(&nobodys)).await;
    assert_eq!((own.trees, own.unread.len()), (vec![tree.clone()], 0));
    for path in ["agent-worktrees/a/app", "agent-worktrees\\A\\owner\\app"] {
        let own = found(its(&[(OTHER, path)])).await;
        assert_eq!((own.trees, own.unread.len()), (vec![], 0), "{path}");
    }

    // Whose it is cannot be told.
    let mut old = on_the_branch("agent/1/ü&more", &[]);
    old["filtersApplied"] = json!(null);
    let mut in_part = on_the_branch("agent/1/ü&more", &[]);
    in_part["nextCursor"] = json!("x");
    for answer in [Err("coord answered 503".to_string()), Ok(old), Ok(in_part)] {
        let own = found(answer).await;
        assert_eq!((own.trees, own.unread.len()), (vec![], 1));
    }
}

#[tokio::test]
async fn a_worktree_that_is_on_no_branch() {
    let world = World::new();
    let tree = world.worktree("a");
    let head = git(&tree.path, &["rev-parse", "HEAD"]);
    git(&tree.path, &["checkout", "-q", "--detach"]);
    // It may be an allocated one.
    let found = found_by(in_folder(&tree.path), &layout(&world)).await;
    assert_eq!((found.trees, found.unread.len()), (vec![], 1));
    // A rebase will bring its branch back.
    write(
        &tree.git_dir.join("rebase-merge/head-name"),
        "refs/heads/a\n",
    );
    let found = found_by(in_folder(&tree.path), &layout(&world)).await;
    assert_eq!(found.trees, [tree]);

    // Nobody allocates them there.
    let path = world.path("ws/app/.claude/worktrees/x");
    let to = path.display().to_string();
    git(
        &world.app(),
        &["worktree", "add", "-q", "--detach", &to, &head],
    );
    let found = found_by(in_folder(&path), &layout(&world)).await;
    assert_eq!((found.trees.len(), found.unread.len()), (1, 0));
}
