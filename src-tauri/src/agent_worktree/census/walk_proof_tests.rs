//! Where the census meets [`super::super::walk_proof`]: what makes the walk
//! un-whole, and which body on the wire carries `walk_complete`.

use super::*;
use std::collections::VecDeque;

fn git(dir: &Path, args: &[&str]) {
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(dir);
    let out = crate::process_helpers::output_with_timeout(cmd, Duration::from_secs(60))
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A workspace root holding one real `qontinui-web` repo with one commit.
fn workspace() -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("qontinui-web");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "c"]);
    (root, repo)
}

fn walk(root: &Path) -> (Vec<WorktreeCensus>, WalkWholeness) {
    let mut rows = Vec::new();
    let wholeness = enumerate_worktrees_with(root, &mut |row| rows.push(row));
    (rows, wholeness)
}

/// Neither a missing `.claude/worktrees` nor a worktree that is registered but
/// gone from disk is a gap: both are ordinary, and the second is the very case
/// a hand-back waits on.
#[test]
fn a_missing_claude_dir_and_a_removed_worktree_leave_the_walk_whole() {
    let _mutant = crate::agent_worktree::walk_proof::arm("absence_is_a_gap");
    let _amb = crate::test_env::isolated_ambient();
    let (root, repo) = workspace();
    let gone = root.path().join("gone");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", gone.to_str().unwrap()],
    );
    std::fs::remove_dir_all(&gone).unwrap();

    let (rows, wholeness) = walk(root.path());
    assert_eq!(rows.len(), 1, "only the canonical checkout is on disk");
    assert_eq!(wholeness.gap(), None);
}

#[test]
fn an_unlistable_root_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_list_errors");
    let root = tempfile::tempdir().unwrap();
    let (_, wholeness) = walk(&root.path().join("not-there"));
    assert!(wholeness.gap().unwrap().contains("cannot list"));
}

#[test]
fn an_existing_claude_worktrees_that_cannot_be_listed_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_list_errors");
    let _amb = crate::test_env::isolated_ambient();
    let (root, repo) = workspace();
    std::fs::create_dir(repo.join(".claude")).unwrap();
    std::fs::write(repo.join(".claude").join("worktrees"), "a file").unwrap();
    let (_, wholeness) = walk(root.path());
    assert!(wholeness.gap().unwrap().contains("cannot list"));
}

#[test]
fn a_failed_git_worktree_list_is_a_gap_that_names_the_repo() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_git_failure");
    let _amb = crate::test_env::isolated_ambient();
    let (root, repo) = workspace();
    let broken = root.path().join("qontinui-broken");
    std::fs::create_dir(&broken).unwrap();
    git(&broken, &["init", "-q"]);
    std::fs::write(broken.join(".git").join("config"), "[[not a config").unwrap();

    let (rows, wholeness) = walk(root.path());
    let gap = wholeness.gap().unwrap();
    assert!(
        gap.contains("git worktree list") && gap.contains("qontinui-broken"),
        "{gap}"
    );
    assert!(
        rows.iter()
            .any(|r| Path::new(&r.path).ends_with("qontinui-web")),
        "one broken repo must not cost the others their rows: {}",
        repo.display()
    );
}

/// A symlink loop makes `metadata` fail with something other than not-found,
/// for root as well, which a permission bit would not.
#[cfg(unix)]
#[test]
fn a_candidate_that_cannot_be_examined_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_read_errors");
    let _amb = crate::test_env::isolated_ambient();
    let (root, repo) = workspace();
    let wts = repo.join(".claude").join("worktrees");
    std::fs::create_dir_all(&wts).unwrap();
    std::os::unix::fs::symlink(wts.join("loop"), wts.join("loop")).unwrap();
    let (_, wholeness) = walk(root.path());
    assert!(wholeness.gap().unwrap().contains("cannot examine"));
}

/// A worktree nobody can look inside is left out as a possible clone, so its
/// missing row must cost the walk its wholeness. A real clone is left out for
/// what it is, and costs nothing.
#[cfg(unix)]
#[test]
fn a_worktree_left_out_because_it_is_unreadable_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("undetermined_is_a_clone");
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let clone = dir.path().join("clone");
    std::fs::create_dir_all(clone.join(".git")).unwrap();
    let mut wholeness = WalkWholeness::default();
    assert!(!is_linked_worktree_dir(&clone, &mut wholeness));
    assert_eq!(wholeness.gap(), None);

    let wt = dir.path().join("wt");
    std::fs::create_dir(&wt).unwrap();
    std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o000)).unwrap();
    let linked = is_linked_worktree_dir(&wt, &mut wholeness);
    std::fs::set_permissions(&wt, std::fs::Permissions::from_mode(0o755)).unwrap();
    if linked {
        eprintln!("skipping: this process can read a mode-000 directory (root?)");
        return;
    }
    assert!(wholeness.gap().unwrap().contains("cannot tell whether"));
}

/// A `.git` that is a link is never followed, so the walk cannot say whether
/// the directory is a clone or a worktree it failed to report.
#[cfg(unix)]
#[test]
fn a_directory_whose_git_is_a_link_is_left_out_as_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("undetermined_is_a_clone");
    let _amb = crate::test_env::isolated_ambient();
    let (root, repo) = workspace();
    let wt = repo.join(".claude").join("worktrees").join("lane");
    std::fs::create_dir_all(&wt).unwrap();
    std::os::unix::fs::symlink(repo.join(".git"), wt.join(".git")).unwrap();
    let (rows, wholeness) = walk(root.path());
    assert_eq!(rows.len(), 1, "left out of the rows");
    let gap = wholeness.gap().expect("an undetermined directory");
    assert!(gap.contains("cannot tell whether") && gap.contains("lane"));
    assert!(gap.contains("remove the link"), "says what to do: {gap}");
}

/// Registered worktrees under a link to an unmounted volume all read as
/// not-found, which alone would look like removals.
#[cfg(unix)]
#[test]
fn a_dangling_agent_worktrees_link_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("skip_agent_worktrees");
    let _amb = crate::test_env::isolated_ambient();
    let (root, _repo) = workspace();
    let unmounted = root.path().join("unmounted");
    std::os::unix::fs::symlink(&unmounted, root.path().join("agent-worktrees")).unwrap();
    let (_, wholeness) = walk(root.path());
    let gap = wholeness.gap().expect("a dangling agent-worktrees link");
    assert!(gap.contains("dangling link") && gap.contains("agent-worktrees"));
}

/// The per-allocation links into an unmounted volume all dangle, and the
/// directory they point into is gone too. One that resolves proves the volume
/// is there, and the others are then leftovers.
#[cfg(unix)]
#[test]
fn agent_worktrees_links_that_all_dangle_are_one_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_dead_links");
    let dir = tempfile::tempdir().unwrap();
    let allocations = dir.path().join("agent-worktrees");
    std::fs::create_dir_all(allocations.join("a-real-dir")).unwrap();
    let gap_now = || {
        let mut wholeness = WalkWholeness::default();
        note_unread_worktree_links(&allocations, &mut wholeness);
        wholeness.gap().map(str::to_string)
    };
    assert_eq!(gap_now(), None, "no links at all");

    for id in ["01a", "01b"] {
        std::os::unix::fs::symlink(dir.path().join("unmounted").join(id), allocations.join(id))
            .unwrap();
    }
    let gap = gap_now().expect("no link resolves");
    assert!(gap.contains("every link in"), "{gap}");

    std::fs::create_dir_all(dir.path().join("unmounted").join("01b")).unwrap();
    assert_eq!(gap_now(), None, "01b resolves, 01a is a leftover");
}

/// A drained device keeps the links of allocations that are gone. Their volume
/// is there, so the walk read all there was to read.
#[cfg(unix)]
#[test]
fn leftover_links_into_a_volume_that_is_there_are_no_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("only_live_links_count");
    let dir = tempfile::tempdir().unwrap();
    let allocations = dir.path().join("agent-worktrees");
    std::fs::create_dir(&allocations).unwrap();
    std::fs::create_dir(dir.path().join("volume")).unwrap();
    let absolute = dir.path().join("volume").join("01a");
    for (id, target) in [("01a", absolute), ("01b", "../volume/01b".into())] {
        let link = allocations.join(id);
        std::os::unix::fs::symlink(target, &link).unwrap();
        let mut wholeness = WalkWholeness::default();
        note_unread_worktree_links(&allocations, &mut wholeness);
        assert_eq!(wholeness.gap(), None, "{id}");
        std::fs::remove_file(link).unwrap();
    }
}

/// The same rule through the walk: it is the root entry's own check.
#[cfg(unix)]
#[test]
fn a_walk_reads_the_agent_worktrees_links() {
    let _mutant = crate::agent_worktree::walk_proof::arm("walk_skips_the_links");
    let _amb = crate::test_env::isolated_ambient();
    let (root, _repo) = workspace();
    let allocations = root.path().join("agent-worktrees");
    std::fs::create_dir(&allocations).unwrap();
    let target = root.path().join("unmounted").join("01a");
    std::os::unix::fs::symlink(target, allocations.join("01a")).unwrap();
    let (_, wholeness) = walk(root.path());
    assert!(wholeness.gap().expect("dangles").contains("every link in"));
}

/// An unmounted worktree root is an empty directory, so the worktrees git still
/// registers under it read as not-found. One directory left in the root proves
/// it is there, and the missing worktree is then a removed one.
#[test]
fn a_registered_worktree_missing_from_an_empty_root_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_empty_root");
    const OVERRIDES: &[&str] = &["QONTINUI_WORKTREE_ROOT", "COORD_WORKTREE_ROOT"];
    let _amb = crate::test_env::isolated_ambient();
    let _env = crate::test_env::EnvVarRestore::capture(OVERRIDES);
    for key in OVERRIDES {
        std::env::remove_var(key);
    }
    for worktree_root in ["qontinui-worktrees", "agent-worktrees"] {
        let (root, repo) = workspace();
        let dir = root.path().join(worktree_root);
        let wt = dir.join("01a").join("qontinui-web");
        let add = ["worktree", "add", "-q", "--detach", wt.to_str().unwrap()];
        git(&repo, &add);
        assert_eq!(walk(root.path()).1.gap(), None, "{worktree_root}: there");

        std::fs::remove_dir_all(dir.join("01a")).unwrap();
        let (_, wholeness) = walk(root.path());
        let gap = wholeness.gap().expect(worktree_root);
        assert!(gap.contains("holds no directory") && gap.contains(worktree_root));

        std::fs::create_dir(dir.join("01b")).unwrap();
        assert_eq!(walk(root.path()).1.gap(), None, "{worktree_root}: removed");
    }
}

/// `.claude/worktrees` also reads as not-found when `.claude` is a dangling
/// link. A `.claude` linked to a directory that is there, and holds no
/// `worktrees`, is ordinary.
#[cfg(unix)]
#[test]
fn a_dangling_claude_link_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_dangling_parent");
    let dir = tempfile::tempdir().unwrap();
    let unmounted = dir.path().join("unmounted");
    let claude = dir.path().join(".claude");
    let wts = claude.join("worktrees");

    std::os::unix::fs::symlink(&unmounted, &claude).unwrap();
    let mut wholeness = WalkWholeness::default();
    assert!(wholeness.list_dir_if_present(&wts).is_empty());
    assert!(wholeness.gap().is_some(), "`.claude` dangles");

    std::fs::create_dir(&unmounted).unwrap();
    let mut wholeness = WalkWholeness::default();
    assert!(wholeness.list_dir_if_present(&wts).is_empty());
    assert_eq!(wholeness.gap(), None, "`.claude` is linked and there");
}

#[cfg(unix)]
#[test]
fn a_dangling_claude_worktrees_link_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_dangling_dir");
    let dir = tempfile::tempdir().unwrap();
    let wts = dir.path().join("worktrees");
    std::os::unix::fs::symlink(dir.path().join("gone"), &wts).unwrap();
    let mut wholeness = WalkWholeness::default();
    assert!(wholeness.list_dir_if_present(&wts).is_empty());
    assert!(wholeness.gap().is_some());
}

#[test]
fn worktree_list_output_that_is_not_utf8_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("ignore_bad_utf8");
    let mut wholeness = WalkWholeness::default();
    let out = b"worktree /w/a\nHEAD 1\n\nworktree /w/\xff\n";
    let paths = parse_worktree_list(out, Path::new("/w/repo"), &mut wholeness);
    assert_eq!(paths.len(), 2);
    let gap = wholeness.gap().expect("a path that cannot be read");
    assert!(gap.contains("not UTF-8") && gap.contains("/w/repo"));
}

#[test]
fn worktree_list_paths_are_kept_verbatim() {
    let _mutant = crate::agent_worktree::walk_proof::arm("trim_paths");
    let mut wholeness = WalkWholeness::default();
    let out = b"worktree /w/ends in a space \nHEAD 1\n\nworktree C:/w/b\r\nHEAD 2\r\n";
    let paths = parse_worktree_list(out, Path::new("/w/repo"), &mut wholeness);
    let want = ["/w/ends in a space ", "C:/w/b"].map(PathBuf::from);
    assert_eq!(paths, want);
    assert_eq!(wholeness.gap(), None);
}

/// A checkout or worktree that is a link to an unmounted volume is skipped by
/// the walk, so its rows are missing though nothing was removed. An entry that
/// is gone altogether, link included, is ordinary.
#[cfg(unix)]
#[test]
fn a_listed_entry_that_is_a_dangling_link_is_a_gap() {
    let _mutant = crate::agent_worktree::walk_proof::arm("dangling_is_absent");
    let _amb = crate::test_env::isolated_ambient();
    let (root, repo) = workspace();
    let unmounted = root.path().join("unmounted");

    let checkout = root.path().join("qontinui-coord");
    std::os::unix::fs::symlink(&unmounted, &checkout).unwrap();
    let (_, wholeness) = walk(root.path());
    let gap = wholeness.gap().expect("a dangling checkout link");
    assert!(gap.contains("dangling link") && gap.contains("qontinui-coord"));
    std::fs::remove_file(&checkout).unwrap();

    let wts = repo.join(".claude").join("worktrees");
    std::fs::create_dir_all(&wts).unwrap();
    std::os::unix::fs::symlink(&unmounted, wts.join("lane")).unwrap();
    let (_, wholeness) = walk(root.path());
    let gap = wholeness.gap().expect("a dangling worktree link");
    assert!(gap.contains("dangling link") && gap.contains("lane"));

    let mut wholeness = WalkWholeness::default();
    assert!(!wholeness.is_listed_dir(&root.path().join("removed-since")));
    assert_eq!(wholeness.gap(), None);
}

/// An unrelated entry of the workspace root is not a place a census looks.
#[cfg(unix)]
#[test]
fn an_unreadable_entry_that_is_no_repo_costs_nothing() {
    let _mutant = crate::agent_worktree::walk_proof::arm("examine_every_entry");
    let _amb = crate::test_env::isolated_ambient();
    let (root, _repo) = workspace();
    let other = root.path().join("scratch");
    std::os::unix::fs::symlink(&other, &other).unwrap();
    assert_eq!(walk(root.path()).1.gap(), None);
}

/// A loopback coord that answers each census POST with the next scripted
/// `(status, body)` (then `stored: true`) and keeps every body it was sent.
async fn loopback_coord(
    replies: Vec<(u16, &'static str)>,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let script = Arc::new(Mutex::new(VecDeque::from(replies)));
    let sink = seen.clone();
    let app = axum::Router::new().route(
        "/census",
        axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            sink.lock().unwrap().push(body);
            let (status, reply) = script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((200, r#"{"stored":true}"#));
            async move { (axum::http::StatusCode::from_u16(status).unwrap(), reply) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/census", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

fn poster_to(url: String) -> ChunkPoster {
    ChunkPoster {
        dest: Some((reqwest::Client::new(), url)),
        device_id: Uuid::nil(),
        tenant_id: None,
        posted: 0,
        failed: 0,
        proof: WalkProof::begin(),
    }
}

/// Send a three-chunk walk, the first two answered as scripted; return every
/// body coord saw.
async fn send_walk(replies: Vec<(u16, &'static str)>) -> Vec<serde_json::Value> {
    let _amb = crate::test_env::isolated_ambient();
    let root = tempfile::tempdir().unwrap();
    let (url, seen) = loopback_coord(replies).await;
    let mut poster = poster_to(url);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut emitter = ChunkEmitter::new(Chunker::new(1, Duration::from_secs(3600)), tx);
    for name in ["a", "b"] {
        let dir = root.path().join(name);
        std::fs::create_dir(&dir).unwrap();
        emitter.on_row(capture_worktree("r", &dir));
    }
    emitter.finish(Vec::new(), WalkWholeness::default());
    while let Some(chunk) = rx.recv().await {
        poster.post(chunk).await;
    }
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 3);
    bodies
}

const STORED: (u16, &str) = (200, r#"{"accepted":1,"persisted":1,"stored":true}"#);

#[tokio::test]
async fn only_the_final_chunk_of_a_stored_walk_carries_walk_complete() {
    let _mutant = crate::agent_worktree::walk_proof::arm("every_chunk_declares");
    let bodies = send_walk(vec![STORED, STORED]).await;
    for body in &bodies[..2] {
        assert!(body.get("walk_complete").is_none(), "{body}");
    }
    let elapsed = bodies[2]["walk_complete"]["elapsed_secs"].as_u64();
    assert!(
        elapsed.is_some_and(|s| s >= census_post_timeout_secs()),
        "{}",
        bodies[2]
    );
}

#[tokio::test]
async fn one_unproven_chunk_keeps_walk_complete_off_the_wire() {
    let _mutant = crate::agent_worktree::walk_proof::arm("forget_outcomes");
    for bad in [
        (503, r#"{"stored":true}"#),
        (200, r#"{"accepted":1,"persisted":0,"stored":false}"#),
        (200, r#"{"accepted":1,"persisted":1}"#),
        (200, "not json"),
    ] {
        let bodies = send_walk(vec![bad, STORED]).await;
        assert!(
            bodies[2].get("walk_complete").is_none(),
            "after {bad:?}: {}",
            bodies[2]
        );
    }
}

/// The path the periodic census runs: a real walk of a real workspace.
#[tokio::test]
async fn a_real_walk_declares_itself_and_a_broken_one_does_not() {
    let _mutant = crate::agent_worktree::walk_proof::arm("never_declare");
    let _amb = crate::test_env::isolated_ambient();
    let (root, repo) = workspace();
    let (url, seen) = loopback_coord(Vec::new()).await;

    let mut poster = poster_to(url.clone());
    stream_walk(&mut poster, root.path().to_path_buf(), |_| {})
        .await
        .unwrap();
    let last = seen.lock().unwrap().last().cloned().unwrap();
    assert!(last["walk_complete"]["elapsed_secs"].is_u64(), "{last}");
    assert_eq!(poster.proof.summary(), "declared whole to coord");

    std::fs::write(repo.join(".git").join("config"), "[[not a config").unwrap();
    let mut poster = poster_to(url);
    stream_walk(&mut poster, root.path().to_path_buf(), |_| {})
        .await
        .unwrap();
    let last = seen.lock().unwrap().last().cloned().unwrap();
    assert!(last.get("walk_complete").is_none(), "{last}");
    assert!(poster.proof.summary().contains("git worktree list failed"));
}

/// A volumes-only body says nothing about worktrees, so it never vouches for
/// them.
#[tokio::test]
async fn a_volumes_only_body_never_carries_walk_complete() {
    let _mutant = crate::agent_worktree::walk_proof::arm("volumes_declare");
    let _amb = crate::test_env::isolated_ambient();
    let (url, seen) = loopback_coord(Vec::new()).await;
    let volume = VolumeReport {
        volume: "/".to_string(),
        drive_letter: None,
        total_bytes: 100,
        free_bytes: 40,
        removable: false,
        read_only: false,
        inodes: InodeReading::default(),
    };
    poster_to(url).post_volumes(vec![volume], None, None).await;
    let bodies = seen.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].get("walk_complete").is_none(), "{}", bodies[0]);
}
