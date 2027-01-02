//! Tauri commands for Conductor-inspired durable execution features:
//! replay from arbitrary checkpoint, manual rollback, and iteration inspection.

use crate::commands::compartments::StorageCompartment;
use crate::database::pg::PgDb;
use crate::str_utils::truncate_str;
use crate::unified_workflow_executor::compensation::{CompensationManager, RollbackPreview};
use crate::unified_workflow_executor::replay::{ReplayManager, ReplayTarget};
use crate::unified_workflow_executor::types::ReplayPoint;
use std::path::Path;
use std::sync::Arc;
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::Runtime;
use tauri::State;

/// The folder a task run worked in: its worktree, or that of its parent run.
async fn resolve_working_dir(pg_db: &Arc<PgDb>, execution_id: &str) -> Result<String, String> {
    let worktrees = pg_db
        .list_worktrees(None)
        .await
        .map_err(|e| format!("The folder of this run could not be looked up: {e}"))?;
    let of_run = worktrees
        .iter()
        .find(|wt| wt.task_run_id.as_deref() == Some(execution_id));
    // execution_id might be a child, whose id starts with that of its parent
    let of_parent = || {
        worktrees.iter().find(|wt| {
            wt.task_run_id
                .as_deref()
                .is_some_and(|id| !id.is_empty() && execution_id.starts_with(id))
        })
    };
    of_run
        .or_else(of_parent)
        .map(|wt| wt.worktree_path.clone())
        .ok_or_else(|| "No folder of its own is recorded for this run.".to_string())
}

/// List all available replay points for a workflow execution.
///
/// Returns one entry per iteration with commit hash, verification pass/fail counts,
/// and timestamp. Used by the UI to show a timeline of iteration states.
#[tauri::command]
pub async fn list_replay_points(
    storage: State<'_, StorageCompartment>,
    execution_id: String,
) -> Result<Vec<ReplayPoint>, String> {
    let replay_manager = ReplayManager::new(storage.pg_db().clone());
    replay_manager.list_replay_points(&execution_id)
}

/// Replay a workflow from a specific iteration.
///
/// Resets git state to the commit before the target iteration, clears downstream
/// checkpoints, and returns a description of the prepared resume point.
/// The caller is responsible for re-entering the loop controller.
///
/// `target_phase` can be: "full" (re-run verification + agentic), "verification"
/// (re-run only verification), or "agentic" (re-run only agentic phase).
/// `working_dir` is optional — if omitted, resolved from the task's worktree.
#[tauri::command]
pub async fn replay_workflow(
    storage: State<'_, StorageCompartment>,
    execution_id: String,
    target_iteration: u32,
    working_dir: Option<String>,
    target_phase: Option<String>,
) -> Result<String, String> {
    let pg_db = storage.pg_db();
    let replay_manager = ReplayManager::new(pg_db.clone());

    let resolved_dir = match working_dir {
        Some(ref d) if !d.is_empty() && d != "." => d.clone(),
        _ => resolve_working_dir(pg_db, &execution_id).await?,
    };

    let target = match target_phase.as_deref() {
        Some("verification") => ReplayTarget::VerificationOnly {
            iteration: target_iteration,
        },
        Some("agentic") => ReplayTarget::AgenticOnly {
            iteration: target_iteration,
        },
        _ => ReplayTarget::FromIteration {
            iteration: target_iteration,
        },
    };

    let resume_point = replay_manager
        .prepare_replay(&execution_id, &target, std::path::Path::new(&resolved_dir))
        .await?;

    Ok(format!(
        "Replay prepared: {:?}. Re-launch execution {} to continue.",
        resume_point, execution_id
    ))
}

/// Say what [`rollback_workflow_to_iteration`] would do now, or why it cannot.
///
/// Read-only. The page asks its question with this answer, and passes the folder
/// and the current commit it showed on to the rollback.
#[tauri::command]
pub async fn preview_rollback(
    storage: State<'_, StorageCompartment>,
    execution_id: String,
    target_iteration: u32,
) -> Result<RollbackPreview, String> {
    preview(storage.pg_db(), &execution_id, target_iteration).await
}

async fn preview(
    pg_db: &Arc<PgDb>,
    execution_id: &str,
    target_iteration: u32,
) -> Result<RollbackPreview, String> {
    let folder = resolve_working_dir(pg_db, execution_id).await?;
    CompensationManager::new(pg_db.clone())
        .preview_rollback(execution_id, target_iteration, Path::new(&folder))
        .await
}

/// Manually rollback a workflow execution to a specific iteration's commit.
///
/// This performs a `git reset --hard` to the commit recorded at the target
/// iteration. `shown` is the answer of [`preview_rollback`] that the user said
/// yes to; when the folder, a commit or anything that would be lost has changed
/// since, nothing is rolled back.
#[tauri::command]
pub async fn rollback_workflow_to_iteration(
    storage: State<'_, StorageCompartment>,
    execution_id: String,
    target_iteration: u32,
    shown: RollbackPreview,
) -> Result<String, String> {
    rollback_as_shown(storage.pg_db(), &execution_id, target_iteration, &shown).await
}

async fn rollback_as_shown(
    pg_db: &Arc<PgDb>,
    execution_id: &str,
    target_iteration: u32,
    shown: &RollbackPreview,
) -> Result<String, String> {
    let now = preview(pg_db, execution_id, target_iteration)
        .await
        .map_err(|e| format!("{e} Nothing was rolled back."))?;
    let folder = &shown.folder;
    let changed = if now.folder != *folder {
        format!(
            "The folder of this run is now {}, not {folder}.",
            now.folder
        )
    } else if now.current_commit != shown.current_commit {
        format!(
            "{folder} was at commit {} when you were asked and is at {} now.",
            truncate_str(&shown.current_commit, 8),
            truncate_str(&now.current_commit, 8)
        )
    } else if now.target_commit != shown.target_commit {
        format!(
            "Iteration {target_iteration} had commit {} when you were asked and has {} now.",
            truncate_str(&shown.target_commit, 8),
            truncate_str(&now.target_commit, 8)
        )
    } else if now != *shown {
        format!("Files in {folder} have changed since you were asked.")
    } else {
        String::new()
    };
    if !changed.is_empty() {
        return Err(format!(
            "{changed} Nothing was rolled back. Press Rollback again to see what would be lost."
        ));
    }

    let commit = CompensationManager::new(pg_db.clone())
        .rollback_to_iteration(execution_id, target_iteration, Path::new(folder))
        .await
        .map_err(|e| {
            format!("{e}. Some files in {folder} may already be changed; `git status` there shows which.")
        })?;

    Ok(format!(
        "Rolled back {folder} to iteration {target_iteration} (commit {}).",
        truncate_str(&commit, 8)
    ))
}

/// Get the structured iteration diffs for a workflow execution.
///
/// Returns the JSON array of IterationDiff objects showing what changed
/// in each iteration (files modified, insertions, deletions, commit hashes).
#[tauri::command]
pub async fn get_iteration_diffs(
    storage: State<'_, StorageCompartment>,
    execution_id: String,
) -> Result<Vec<crate::unified_workflow_executor::types::IterationDiff>, String> {
    storage.pg_db().get_iteration_diffs(&execution_id).await
}

/// Get the commit checkpoints for a workflow execution.
///
/// Returns the JSON array of IterationCommit objects mapping each iteration
/// to its git commit hash.
#[tauri::command]
pub async fn get_iteration_commits(
    storage: State<'_, StorageCompartment>,
    execution_id: String,
) -> Result<Vec<crate::unified_workflow_executor::types::IterationCommit>, String> {
    storage.pg_db().get_iteration_commits(&execution_id).await
}

/// Get the structured phase-level results for a workflow execution.
///
/// Returns the JSON array of PhaseResult objects — one row per phase
/// executed, with step-level breakdown, timing, and failure context.
/// Powers the Phase Timeline tab in the run recap.
///
/// Applies `get_parent_task_id` remapping to mirror the write side
/// (`emit_and_persist_phase_result` keys on the parent task id) so that
/// composed-run children surface their parent's phase timeline rather
/// than returning an empty list.
#[tauri::command]
pub async fn get_phase_results(
    storage: State<'_, StorageCompartment>,
    execution_id: String,
) -> Result<Vec<crate::unified_workflow_executor::types::PhaseResult>, String> {
    let parent_id = crate::step_executor::get_parent_task_id(&execution_id);
    storage.pg_db().get_phase_results(&parent_id).await
}

/// Build the Tauri plugin that registers this module's command handlers.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    PluginBuilder::new("qontinui_durable_execution")
        .invoke_handler(tauri::generate_handler![
            list_replay_points,
            replay_workflow,
            preview_rollback,
            rollback_workflow_to_iteration,
            get_iteration_diffs,
            get_iteration_commits,
            get_phase_results,
        ])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree::{WorktreeRecord, WorktreeStatus};
    use tempfile::TempDir;

    const RUN: &str = "rollback-test-run";

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = crate::process_helpers::no_window("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath="])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn commit(dir: &Path, text: &str) -> String {
        std::fs::write(dir.join("app.txt"), text).unwrap();
        git(dir, &["add", "app.txt"]);
        git(dir, &["commit", "-q", "-m", text]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn app(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("app.txt")).unwrap()
    }

    async fn record_folder(db: &PgDb, folder: &Path) {
        db.insert_worktree(&WorktreeRecord {
            id: RUN.to_string(),
            worktree_path: folder.display().to_string(),
            branch_name: "b".to_string(),
            source_branch: "main".to_string(),
            source_commit: String::new(),
            repo_path: folder.display().to_string(),
            task_run_id: Some(RUN.to_string()),
            workflow_name: None,
            status: WorktreeStatus::Active,
            created_at: chrono::Utc::now().to_rfc3339(),
            updated_at: chrono::Utc::now().to_rfc3339(),
        })
        .await
        .expect("record the folder");
    }

    struct Run {
        db: Arc<PgDb>,
        /// Keeps the folder; the run works in `repo`.
        _dir: TempDir,
        repo: std::path::PathBuf,
        commits: [String; 2],
    }

    /// A run with two iterations, each with its commit, in a folder of its own.
    async fn run_with_two_iterations() -> Run {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("todo-app");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        let commits = [commit(&repo, "one"), commit(&repo, "two")];

        let db = PgDb::new_for_test().await;
        db.create_task_run(&crate::database::CreateTaskRunInput::new(RUN, "test"))
            .await
            .expect("seed task_run");
        record_folder(&db, &repo).await;
        let manager = CompensationManager::new(db.clone());
        for (i, hash) in (1..).zip(&commits) {
            manager.record_iteration_commit(RUN, i, hash).unwrap();
        }
        Run {
            db,
            _dir: dir,
            repo,
            commits,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn preview_says_what_would_be_lost_and_changes_nothing() {
        let run = run_with_two_iterations().await;
        std::fs::write(run.repo.join("app.txt"), "mine").unwrap();
        std::fs::write(run.repo.join("untracked.txt"), "new").unwrap();

        let shown = preview(&run.db, RUN, 1).await.unwrap();
        assert_eq!(
            shown,
            RollbackPreview {
                folder: run.repo.display().to_string(),
                current_commit: run.commits[1].clone(),
                target_commit: run.commits[0].clone(),
                changed_files: 1,
                overwritten_files: 0,
                commits_after: 1,
                losses_digest: shown.losses_digest.clone(),
            }
        );
        assert_eq!(app(&run.repo), "mine");

        let done = rollback_as_shown(&run.db, RUN, 1, &shown).await.unwrap();
        assert!(done.contains("to iteration 1"), "{done}");
        assert_eq!(app(&run.repo), "one");
        assert!(run.repo.join("untracked.txt").exists());

        let after = preview(&run.db, RUN, 1).await.unwrap();
        assert_eq!((after.changed_files, after.commits_after), (0, 0));
        assert_eq!(after.current_commit, after.target_commit);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_folder_is_the_reason_and_nothing_is_rolled_back() {
        let run = run_with_two_iterations().await;
        let shown = preview(&run.db, RUN, 1).await.unwrap();
        std::fs::remove_dir_all(&run.repo).unwrap();

        let reason = preview(&run.db, RUN, 1).await.unwrap_err();
        assert!(reason.contains("no longer there"), "{reason}");
        let refused = rollback_as_shown(&run.db, RUN, 1, &shown)
            .await
            .unwrap_err();
        assert!(refused.contains("Nothing was rolled back"), "{refused}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_without_a_folder_or_a_commit_says_so() {
        let run = run_with_two_iterations().await;
        let reason = preview(&run.db, RUN, 7).await.unwrap_err();
        assert!(
            reason.contains("No commit was recorded for iteration 7"),
            "{reason}"
        );
        let reason = preview(&run.db, "another", 1).await.unwrap_err();
        assert!(reason.contains("No folder"), "{reason}");
    }

    /// Git would walk up and reset the repository around the folder.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_plain_folder_inside_a_repository_is_refused() {
        let run = run_with_two_iterations().await;
        std::fs::remove_dir_all(run.repo.join(".git")).unwrap();
        let around = run.repo.parent().unwrap();
        git(around, &["init", "-q"]);

        let reason = preview(&run.db, RUN, 1).await.unwrap_err();
        assert!(
            reason.contains("not a git repository of its own"),
            "{reason}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_made_since_the_question_stops_the_rollback() {
        let run = run_with_two_iterations().await;
        let shown = preview(&run.db, RUN, 1).await.unwrap();
        commit(&run.repo, "three");
        std::fs::write(run.repo.join("app.txt"), "mine").unwrap();

        let refused = rollback_as_shown(&run.db, RUN, 1, &shown)
            .await
            .unwrap_err();
        assert!(refused.contains("Nothing was rolled back"), "{refused}");
        assert_eq!(app(&run.repo), "mine");
    }

    async fn assert_refused(run: &Run, shown: &RollbackPreview) {
        let refused = rollback_as_shown(&run.db, RUN, 1, shown).await.unwrap_err();
        assert!(refused.contains("Nothing was rolled back"), "{refused}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_folder_or_target_than_the_one_shown_stops_the_rollback() {
        let run = run_with_two_iterations().await;
        let shown = preview(&run.db, RUN, 1).await.unwrap();
        for other in [
            RollbackPreview {
                folder: "/somewhere/else".to_string(),
                ..shown.clone()
            },
            RollbackPreview {
                target_commit: run.commits[1].clone(),
                ..shown.clone()
            },
        ] {
            assert_refused(&run, &other).await;
        }
        assert_eq!(app(&run.repo), "two");
    }

    /// HEAD does not move when a file is saved, and neither does the number of
    /// changed files when the file was changed before.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_saved_since_the_question_stops_the_rollback() {
        let run = run_with_two_iterations().await;
        let clean = preview(&run.db, RUN, 1).await.unwrap();
        std::fs::write(run.repo.join("app.txt"), "first edit").unwrap();
        assert_refused(&run, &clean).await;

        let edited = preview(&run.db, RUN, 1).await.unwrap();
        std::fs::write(run.repo.join("app.txt"), "other edit").unwrap();
        assert_eq!(
            preview(&run.db, RUN, 1).await.unwrap().changed_files,
            edited.changed_files
        );
        assert_refused(&run, &edited).await;
        assert_eq!(app(&run.repo), "other edit");
    }

    /// `git status` is silent about these, and the reset destroys them.
    #[tokio::test(flavor = "multi_thread")]
    async fn untracked_files_in_the_way_are_counted_and_guarded() {
        let run = run_with_two_iterations().await;
        let repo = &run.repo;
        let write = |path: &str, text: &str| {
            let path = repo.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        // The target commit has these four; the current one has none of them.
        for path in ["plain", "ignored", "file", "folder/inside"] {
            write(path, "theirs");
        }
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "three"]);
        let target = git(repo, &["rev-parse", "HEAD"]);
        git(
            repo,
            &["rm", "-q", "-r", "plain", "ignored", "file", "folder"],
        );
        git(repo, &["commit", "-q", "-m", "four"]);
        CompensationManager::new(run.db.clone())
            .record_iteration_commit(RUN, 3, &target)
            .unwrap();
        write(".git/info/exclude", "ignored\n");

        write("plain", "mine");
        write("ignored", "mine");
        write("file/a", "mine"); // a folder where the target has a file
        write("file/deep/b", "mine");
        write("folder", "mine"); // a file where the target has a folder
        write("elsewhere", "mine");

        let shown = preview(&run.db, RUN, 3).await.unwrap();
        assert_eq!((shown.changed_files, shown.overwritten_files), (0, 5));

        write("file/deep/b", "mine, edited");
        let refused = rollback_as_shown(&run.db, RUN, 3, &shown)
            .await
            .unwrap_err();
        assert!(refused.contains("have changed"), "{refused}");
        assert!(repo.join("file/deep/b").exists());

        let shown = preview(&run.db, RUN, 3).await.unwrap();
        rollback_as_shown(&run.db, RUN, 3, &shown).await.unwrap();
        // All five are gone, as counted, and the sixth stays.
        for path in ["plain", "ignored", "file", "folder/inside"] {
            assert_eq!(std::fs::read_to_string(repo.join(path)).unwrap(), "theirs");
        }
        assert_eq!(
            std::fs::read_to_string(repo.join("elsewhere")).unwrap(),
            "mine"
        );
    }

    /// Add a submodule `lib` with one file, `app.txt`, and stage it.
    fn add_submodule(run: &Run) {
        let library = run.repo.parent().unwrap().join("library");
        std::fs::create_dir(&library).unwrap();
        git(&library, &["init", "-q"]);
        commit(&library, "library");
        git(
            &run.repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "--quiet",
                "add",
                library.to_str().unwrap(),
                "lib",
            ],
        );
    }

    /// The preview leaves submodules out, so the reset must leave them alone.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rollback_keeps_edits_in_a_submodule() {
        let run = run_with_two_iterations().await;
        add_submodule(&run);
        git(&run.repo, &["commit", "-q", "-m", "three"]);
        let target = git(&run.repo, &["rev-parse", "HEAD"]);
        commit(&run.repo, "four");
        CompensationManager::new(run.db.clone())
            .record_iteration_commit(RUN, 3, &target)
            .unwrap();
        git(&run.repo, &["config", "submodule.recurse", "true"]);
        std::fs::write(run.repo.join("lib/app.txt"), "mine").unwrap();

        let shown = preview(&run.db, RUN, 3).await.unwrap();
        rollback_as_shown(&run.db, RUN, 3, &shown).await.unwrap();
        assert_eq!(app(&run.repo), "two");
        assert_eq!(app(&run.repo.join("lib")), "mine");
    }

    /// Git does not say a word about a file in the place of a submodule, with
    /// the submodule in the current commit or without.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_in_the_place_of_a_submodule_is_counted_and_a_folder_is_not() {
        let run = run_with_two_iterations().await;
        let repo = &run.repo;
        add_submodule(&run);
        git(repo, &["commit", "-q", "-m", "three"]);
        let target = git(repo, &["rev-parse", "HEAD"]);
        commit(repo, "four");
        CompensationManager::new(run.db.clone())
            .record_iteration_commit(RUN, 3, &target)
            .unwrap();
        let lib = repo.join("lib");

        for submodule_in_head in [true, false] {
            if !submodule_in_head {
                git(repo, &["rm", "-q", "-f", "--cached", "lib"]);
                git(repo, &["commit", "-q", "-m", "without lib"]);
                std::fs::remove_file(&lib).unwrap();
                std::fs::create_dir(&lib).unwrap();
                std::fs::write(lib.join("mine"), "mine").unwrap();
            }
            let shown = preview(&run.db, RUN, 3).await.unwrap();
            assert_eq!(shown.overwritten_files, 0, "{submodule_in_head}");

            std::fs::remove_dir_all(&lib).unwrap();
            std::fs::write(&lib, "mine").unwrap();
            let refused = rollback_as_shown(&run.db, RUN, 3, &shown)
                .await
                .unwrap_err();
            assert!(refused.contains("have changed"), "{refused}");
            let shown = preview(&run.db, RUN, 3).await.unwrap();
            assert_eq!(shown.overwritten_files, 1, "{submodule_in_head}");
            assert_eq!(std::fs::read_to_string(&lib).unwrap(), "mine");
        }
    }

    /// `git status` is silent about both marks.
    #[tokio::test(flavor = "multi_thread")]
    async fn edits_hidden_from_git_stop_the_rollback_or_survive_it() {
        let run = run_with_two_iterations().await;
        let repo = &run.repo;
        let read = |path: &str| std::fs::read_to_string(repo.join(path)).unwrap();
        // `same` is the same in both commits, so a reset is not refused by git.
        std::fs::write(repo.join("same"), "theirs").unwrap();
        git(repo, &["add", "same"]);
        let target = commit(repo, "three");
        commit(repo, "four");
        CompensationManager::new(run.db.clone())
            .record_iteration_commit(RUN, 3, &target)
            .unwrap();

        // Marked, but not changed: nothing to refuse.
        git(repo, &["update-index", "--assume-unchanged", "same"]);
        let shown = preview(&run.db, RUN, 3).await.unwrap();
        std::fs::write(repo.join("same"), "mine").unwrap();
        let reason = preview(&run.db, RUN, 3).await.unwrap_err();
        assert!(reason.contains("1 file is changed"), "{reason}");
        rollback_as_shown(&run.db, RUN, 3, &shown)
            .await
            .unwrap_err();
        assert_eq!(
            (read("same").as_str(), read("app.txt").as_str()),
            ("mine", "four")
        );

        // Git itself keeps a `skip-worktree` file.
        git(repo, &["update-index", "--no-assume-unchanged", "same"]);
        git(repo, &["update-index", "--skip-worktree", "same"]);
        let shown = preview(&run.db, RUN, 3).await.unwrap();
        rollback_as_shown(&run.db, RUN, 3, &shown).await.unwrap();
        assert_eq!(
            (read("same").as_str(), read("app.txt").as_str()),
            ("mine", "three")
        );

        // And it refuses, whole, when the target has another version of it.
        git(repo, &["update-index", "--skip-worktree", "app.txt"]);
        std::fs::write(repo.join("app.txt"), "mine").unwrap();
        let shown = preview(&run.db, RUN, 1).await.unwrap();
        rollback_as_shown(&run.db, RUN, 1, &shown)
            .await
            .unwrap_err();
        assert_eq!(read("app.txt"), "mine");
        assert_eq!(git(repo, &["rev-parse", "HEAD"]), target);
    }
}
