#![cfg(test)]

use super::*;
use crate::agent_worktree::isolated_edit::IsolatedEditContext;
use crate::agent_worktree::remove_unspawned::{TreeProvenance, UnspawnedBase};
use crate::commands::terminal::BackendSpawnFailure;
use crate::terminal::spawn_refusal::SpawnFailure;

const ID: &str = "6f1c2a7e-0000-4000-8000-0000000c0a7e";

fn failure(f: SpawnFailure) -> BackendSpawnFailure {
    BackendSpawnFailure {
        failure: f,
        isolated_ctx: Some(Box::new(IsolatedEditContext::for_test_with_agent_id(
            ID.to_string(),
            Vec::new(),
            Vec::new(),
        ))),
    }
}

/// The continuation's failed create hands back its context, unparked, with
/// `child_started` true for a post-child failure AND for any failure on a
/// retry (a never-started attempt's PTY child already ran in the tree).
#[test]
fn a_continuation_create_failure_hands_back_the_context_with_its_child_flag() {
    let (ctx, started, msg) = continuation_create_failure_handoff(
        failure(SpawnFailure::before_child("resource_guard:critical: low")),
        1,
    );
    assert_eq!(ctx.map(|c| c.agent_id.clone()).as_deref(), Some(ID));
    assert!(!started, "a pre-child refusal on attempt 1 may be removed");
    assert_eq!(msg, "resource_guard:critical: low");

    let (_, started, _) =
        continuation_create_failure_handoff(failure(SpawnFailure::before_child("x")), 2);
    assert!(started, "a retry's tree already hosted a child");

    let (_, started, _) = continuation_create_failure_handoff(
        failure(SpawnFailure::after_child("Sessions lock poisoned")),
        1,
    );
    assert!(started, "a post-child failure is never removed");
}

fn base(p: &str) -> UnspawnedBase {
    UnspawnedBase {
        worktree_path: PathBuf::from(p),
        parent_sha: "abc".to_string(),
        provenance: TreeProvenance::Unrecorded,
    }
}

/// Review A8a, behavioural: `run_continuation_terminal`'s first exit (no
/// Tauri AppHandle — every unit test's state) runs before any create, so it
/// takes the continuation's fresh tree back off disk through the REAL
/// remover and resolver, with the workspace root pointed at a temp dir.
/// The remaining early exits need a live Tauri app; each is held to its
/// own removal by `every_other_allocating_door_removes_an_unspawned_allocation`.
#[tokio::test]
async fn a_continuation_refused_before_its_create_removes_its_fresh_tree() {
    let _amb = crate::test_env::isolated_ambient();
    assert!(
        crate::tauri_app_handle::current().is_none(),
        "this exit is the no-AppHandle one"
    );
    let ws = crate::workspace_paths::runner_workspace_root()
        .into_root()
        .expect("the isolated ambient workspace root");
    let canonical = ws.join("canon");
    std::fs::create_dir_all(&canonical).unwrap();
    git(&canonical, &["init", "-q", "-b", "main"]);
    std::fs::write(canonical.join("README.md"), "hi\n").unwrap();
    git(&canonical, &["add", "README.md"]);
    git(&canonical, &["commit", "-q", "-m", "init"]);
    let sha = git(&canonical, &["rev-parse", "HEAD"]);
    let agent_id = uuid::Uuid::new_v4();
    let tree = crate::agent_worktree::canonical_paths::agent_worktree_root(&canonical)
        .join(agent_id.to_string())
        .join("canon");
    let branch = format!("agent/{agent_id}-canon");
    git(
        &canonical,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            tree.to_str().unwrap(),
            &sha,
        ],
    );
    let mut ctx = IsolatedEditContext::for_test_with_agent_id(
        agent_id.to_string(),
        vec![crate::agent_worktree::MaterializedWorktree {
            repo: "canon".to_string(),
            branch,
            parent_sha: sha,
            worktree_path: tree.clone(),
            push_ref: String::new(),
            parent_sha_provenance: Default::default(),
        }],
        Vec::new(),
    );
    ctx.set_provenance_for_test(
        &tree,
        TreeProvenance::FreshWorktree {
            canonical: canonical.clone(),
        },
    );
    let payload: GateContinuationPayload = serde_json::from_value(serde_json::json!({
        "target_device_id": "55555555-5555-5555-5555-555555555555",
        "initial_prompt": "p",
        "source": GATE_CONTINUATION_SOURCE,
    }))
    .expect("a minimal continuation frame");

    let res = run_continuation_terminal(
        agent_id,
        &tree.to_string_lossy(),
        &payload,
        uuid::Uuid::new_v4(),
        claude_bin_path(),
        Some(ctx),
        AnchorReservation::none(),
        uuid::Uuid::new_v4(),
        None,
    )
    .await;

    assert!(res.is_err(), "no AppHandle refuses the continuation");
    assert!(!tree.exists(), "the fresh, unspawned tree was removed");
}

/// A launch whose every attempt failed before a child hands every added
/// tree to the remover; one where any child ran hands over none.
#[test]
fn only_a_launch_no_child_ran_in_hands_its_trees_to_the_remover() {
    let added = vec![base("/a"), base("/b")];
    assert_eq!(launch_trees_to_remove(added.clone(), false).len(), 2);
    assert!(launch_trees_to_remove(added, true).is_empty());
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "user.name=t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?} failed: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Arms the planned-worktree seam through its real caller: a coord launch
/// payload is materialized under an isolated workspace root holding a real
/// repo, which the source-checkout resolver finds as `<root>/canon`. Of two
/// rows, the one whose path already exists is skipped; only the other is
/// added, on disk and in the returned bases, cut from that checkout.
#[tokio::test]
async fn materialize_worktrees_hands_back_only_the_launch_rows_it_added() {
    let _amb = crate::test_env::isolated_ambient();
    let ws = crate::workspace_paths::runner_workspace_root()
        .into_root()
        .expect("the isolated ambient workspace root");
    let canonical = ws.join("canon");
    std::fs::create_dir_all(&canonical).unwrap();
    git(&canonical, &["init", "-q", "-b", "main"]);
    std::fs::write(canonical.join("README.md"), "hi\n").unwrap();
    git(&canonical, &["add", "README.md"]);
    git(&canonical, &["commit", "-q", "-m", "init"]);
    let sha = git(&canonical, &["rev-parse", "HEAD"]);
    assert_eq!(
        crate::agent_worktree::canonical_paths::worktree_source_checkout("canon").ok(),
        Some(canonical.clone()),
        "the resolver finds the repo placed under the isolated root"
    );

    let agent = uuid::Uuid::new_v4();
    let base = ws.join("wt").join(agent.to_string());
    let existing = base.join("existing");
    std::fs::create_dir_all(&existing).unwrap();
    let fresh = base.join("canon");
    let row = |path: &Path, branch: &str| {
        serde_json::json!({
            "repo": "canon",
            "branch": branch,
            "parent_sha": sha,
            "worktree_path": path.to_string_lossy(),
            "status": "allocated",
        })
    };
    let payload: LaunchPayload = serde_json::from_value(serde_json::json!({
        "agent_id": agent,
        "target_device_id": uuid::Uuid::new_v4(),
        "worktrees": [row(&existing, "agent/existing"), row(&fresh, "agent/fresh")],
        "initial_prompt": "p",
        "claim_token": "t",
    }))
    .expect("a launch payload");

    let mut added = Vec::new();
    materialize_worktrees(&payload, &mut added)
        .await
        .expect("materialized");

    assert_eq!(added.len(), 1, "{added:?}");
    assert_eq!(added[0].worktree_path, fresh);
    assert_eq!(added[0].parent_sha, sha);
    // Structural, not a substring of the Debug render: on Windows `{:?}`
    // escapes each `\` as `\\`, so a raw path never occurs in it.
    assert_eq!(
        added[0].provenance,
        TreeProvenance::FreshWorktree {
            canonical: canonical.clone()
        }
    );
    assert!(fresh.join("README.md").exists(), "the added row is on disk");
    assert!(
        !existing.join("README.md").exists(),
        "the existing row is untouched"
    );
}

/// `materialize_worktrees`' add half records ONLY the rows it actually
/// added — an "already exists; skipping add" row is not this call's tree —
/// each as a fresh worktree cut from its resolved checkout.
#[tokio::test]
async fn only_the_rows_a_launch_added_become_removal_bases() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let canonical = tmp.path().join("canon");
    std::fs::create_dir_all(&canonical).unwrap();
    git(&canonical, &["init", "-q", "-b", "main"]);
    std::fs::write(canonical.join("README.md"), "hi\n").unwrap();
    git(&canonical, &["add", "README.md"]);
    git(&canonical, &["commit", "-q", "-m", "init"]);
    let sha = git(&canonical, &["rev-parse", "HEAD"]);

    let existing = tmp.path().join("wt").join(ID).join("existing");
    std::fs::create_dir_all(&existing).unwrap();
    let fresh = tmp.path().join("wt").join(ID).join("canon");
    let row = |path: &Path, branch: &str| AllocatedWorktree {
        repo: "canon".to_string(),
        branch: branch.to_string(),
        parent_sha: sha.clone(),
        worktree_path: path.to_string_lossy().into_owned(),
        status: "allocated".to_string(),
        push_ref: None,
        parent_sha_provenance: Default::default(),
    };
    let skipped = row(&existing, "agent/existing");
    let added_row = row(&fresh, "agent/fresh");
    let mut added = Vec::new();
    add_planned_worktrees(
        vec![
            (&skipped, canonical.clone()),
            (&added_row, canonical.clone()),
        ],
        &mut added,
    )
    .await
    .expect("materialized");

    assert_eq!(added.len(), 1, "{added:?}");
    assert_eq!(added[0].worktree_path, fresh);
    assert_eq!(added[0].parent_sha, sha);
    assert_eq!(
        added[0].provenance,
        TreeProvenance::FreshWorktree {
            canonical: canonical.clone()
        }
    );
    assert!(fresh.join("README.md").exists());
}

/// A coord-served parent that landed upstream AFTER the box's checkout was
/// last fetched is fetched once and the worktree is cut from it, instead of
/// `git worktree add` refusing with `invalid reference` (coord finding
/// `5ee03a46`). MUTATION: drop the `ensure_parent_commit` call in
/// `parent_commit::add_worktree_serialized` and the add fails with
/// `fatal: invalid reference`.
#[tokio::test]
async fn a_parent_absent_from_the_checkout_is_fetched_before_the_add() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let upstream = tmp.path().join("upstream");
    std::fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "-q", "-b", "main"]);
    git(
        &upstream,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    std::fs::write(upstream.join("README.md"), "hi\n").unwrap();
    git(&upstream, &["add", "README.md"]);
    git(&upstream, &["commit", "-q", "-m", "init"]);
    let canonical = tmp.path().join("canon");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            &upstream.to_string_lossy(),
            &canonical.to_string_lossy(),
        ],
    );
    std::fs::write(upstream.join("LATER.md"), "later\n").unwrap();
    git(&upstream, &["add", "LATER.md"]);
    git(&upstream, &["commit", "-q", "-m", "later"]);
    let later = git(&upstream, &["rev-parse", "HEAD"]);
    let probe = format!("{later}^{{commit}}");
    assert!(
        !std::process::Command::new("git")
            .args(["-C", &canonical.to_string_lossy(), "cat-file", "-e", &probe])
            .status()
            .expect("git runs")
            .success(),
        "precondition: the checkout does not hold the newer parent"
    );

    let fresh = tmp.path().join("wt").join(ID).join("canon");
    let row = AllocatedWorktree {
        repo: "canon".to_string(),
        branch: "agent/fetched-parent".to_string(),
        parent_sha: later.clone(),
        worktree_path: fresh.to_string_lossy().into_owned(),
        status: "allocated".to_string(),
        push_ref: None,
        parent_sha_provenance: Default::default(),
    };
    let mut added = Vec::new();
    add_planned_worktrees(vec![(&row, canonical.clone())], &mut added)
        .await
        .expect("the absent parent is fetched and the worktree is cut from it");
    assert_eq!(added.len(), 1, "{added:?}");
    assert!(
        fresh.join("LATER.md").exists(),
        "cut from the fetched parent"
    );
}

/// The measured 2026-11 defect on the coord-dispatched launch path: coord's
/// `parent_sha` is origin's NEW default-branch head, which the source
/// checkout has never fetched. Driven through `materialize_worktrees` —
/// the function `run_launch` calls — with a coord launch payload, so the
/// checkout is resolved by the production resolver. Kills the mutant that
/// skips `ensure_parent_commit` in `add_worktree_serialized` (and the
/// pre-fix launch path): the add then fails with
/// `fatal: invalid reference: <sha>`.
#[tokio::test]
async fn a_launch_fetches_a_parent_the_checkout_has_never_seen() {
    let _amb = crate::test_env::isolated_ambient();
    let ws = crate::workspace_paths::runner_workspace_root()
        .into_root()
        .expect("the isolated ambient workspace root");
    let origin = ws.join("origin.git");
    let pusher = ws.join("pusher");
    let canonical = ws.join("canon");
    git(
        &ws,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(
        &ws,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            pusher.to_str().unwrap(),
        ],
    );
    git(&pusher, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    // No newline: a box with `core.autocrlf` checks out CRLF.
    std::fs::write(pusher.join("README.md"), "one").unwrap();
    git(&pusher, &["add", "README.md"]);
    git(&pusher, &["commit", "-q", "-m", "one"]);
    git(&pusher, &["push", "-q", "origin", "main"]);
    git(
        &ws,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            canonical.to_str().unwrap(),
        ],
    );
    std::fs::write(pusher.join("README.md"), "two").unwrap();
    git(&pusher, &["commit", "-q", "-am", "two"]);
    git(&pusher, &["push", "-q", "origin", "main"]);
    let sha = git(&pusher, &["rev-parse", "HEAD"]);
    let unfetched = std::process::Command::new("git")
        .arg("-C")
        .arg(&canonical)
        .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .status()
        .expect("git runs");
    assert!(
        !unfetched.success(),
        "precondition: the checkout lacks {sha}"
    );
    assert_eq!(
        crate::agent_worktree::canonical_paths::worktree_source_checkout("canon").ok(),
        Some(canonical.clone()),
        "the resolver finds the repo placed under the isolated root"
    );

    let agent = uuid::Uuid::new_v4();
    let fresh = ws.join("wt").join(agent.to_string()).join("canon");
    let payload: LaunchPayload = serde_json::from_value(serde_json::json!({
        "agent_id": agent,
        "target_device_id": uuid::Uuid::new_v4(),
        "worktrees": [{
            "repo": "canon",
            "branch": "agent/fresh",
            "parent_sha": sha,
            "worktree_path": fresh.to_string_lossy(),
            "status": "allocated",
        }],
        "initial_prompt": "p",
        "claim_token": "t",
    }))
    .expect("a launch payload");

    let mut added = Vec::new();
    materialize_worktrees(&payload, &mut added)
        .await
        .expect("materialized after fetching the parent");

    assert_eq!(added.len(), 1, "{added:?}");
    assert_eq!(added[0].worktree_path, fresh);
    assert_eq!(added[0].parent_sha, sha);
    assert_eq!(git(&fresh, &["rev-parse", "HEAD"]), sha);
    assert_eq!(
        std::fs::read_to_string(fresh.join("README.md")).unwrap(),
        "two"
    );
}

/// A parent no ref on origin reaches: the launch fails with the typed
/// reason naming the sha — not git's bare `invalid reference`. Kills the
/// mutant that maps the miss to a generic error.
#[tokio::test]
async fn a_launch_with_an_unfetchable_parent_names_the_sha() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let origin = tmp.path().join("origin.git");
    let canonical = tmp.path().join("canon");
    git(
        tmp.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            canonical.to_str().unwrap(),
        ],
    );
    git(&canonical, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    std::fs::write(canonical.join("README.md"), "one\n").unwrap();
    git(&canonical, &["add", "README.md"]);
    git(&canonical, &["commit", "-q", "-m", "one"]);
    git(&canonical, &["push", "-q", "origin", "main"]);
    let sha = "0123456789abcdef0123456789abcdef01234567";

    let row = AllocatedWorktree {
        repo: "canon".to_string(),
        branch: "agent/fresh".to_string(),
        parent_sha: sha.to_string(),
        worktree_path: tmp.path().join("wt").to_string_lossy().into_owned(),
        status: "allocated".to_string(),
        push_ref: None,
        parent_sha_provenance: Default::default(),
    };
    let mut added = Vec::new();
    let err = add_planned_worktrees(vec![(&row, canonical.clone())], &mut added)
        .await
        .expect_err("an unfetchable parent refuses");
    let msg = format!("{err:#}");
    assert!(
        msg.starts_with(&format!(
            "worktree add for canon: git worktree add not attempted: parent commit {sha} is not present in "
        )),
        "{msg}"
    );
    assert!(msg.contains("could not be fetched from origin ("), "{msg}");
    assert!(added.is_empty());
    assert!(!tmp.path().join("wt").exists());
}
