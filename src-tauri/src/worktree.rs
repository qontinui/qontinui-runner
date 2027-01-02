//! Git Worktree Management for Isolated Workflow Execution
//!
//! Provides functions to create, track, and clean up git worktrees so that
//! workflows can run in isolation without affecting the main working directory.
//!
//! ## Usage
//!
//! When a workflow has `use_worktree: true`, the loop controller:
//! 1. Calls `create_worktree()` before execution to get an isolated copy
//! 2. Overrides `project_path` to point to the worktree
//! 3. After completion, the worktree and branch remain for review/merge
//! 4. The user can merge via `merge_worktree()` or discard via `remove_worktree()`
//!
//! Worktree records are persisted in the database for tracking across restarts.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::{error, info, warn};

use crate::str_utils::truncate_str;

// =============================================================================
// Types
// =============================================================================

/// Status of a managed worktree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeStatus {
    /// Worktree is active (workflow running or completed, not yet merged/removed).
    Active,
    /// Workflow completed successfully — ready for merge.
    Ready,
    /// Worktree has been merged back to source branch.
    Merged,
    /// Worktree has been removed/discarded.
    Removed,
    /// Worktree creation or workflow failed.
    Failed,
}

impl std::fmt::Display for WorktreeStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Active => write!(f, "active"),
            Self::Ready => write!(f, "ready"),
            Self::Merged => write!(f, "merged"),
            Self::Removed => write!(f, "removed"),
            Self::Failed => write!(f, "failed"),
        }
    }
}

impl WorktreeStatus {
    pub fn from_str(s: &str) -> Self {
        match s {
            "active" => Self::Active,
            "ready" => Self::Ready,
            "merged" => Self::Merged,
            "removed" => Self::Removed,
            "failed" => Self::Failed,
            _ => Self::Active,
        }
    }
}

/// Record of a managed worktree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRecord {
    /// Unique ID (typically the task_run_id).
    pub id: String,
    /// Absolute path to the worktree directory.
    pub worktree_path: String,
    /// Branch name created for this worktree.
    pub branch_name: String,
    /// Source branch the worktree was created from.
    pub source_branch: String,
    /// Commit hash the worktree was created from.
    pub source_commit: String,
    /// Path to the original repo (the main working directory).
    pub repo_path: String,
    /// Associated workflow run ID.
    pub task_run_id: Option<String>,
    /// Workflow name (for display).
    pub workflow_name: Option<String>,
    /// Current status.
    pub status: WorktreeStatus,
    /// ISO 8601 creation timestamp.
    pub created_at: String,
    /// ISO 8601 last update timestamp.
    pub updated_at: String,
}

/// Result of a worktree creation.
#[derive(Debug, Clone)]
pub struct WorktreeCreateResult {
    /// Absolute path to the new worktree.
    pub worktree_path: PathBuf,
    /// Branch name.
    pub branch_name: String,
    /// Source commit hash.
    pub source_commit: String,
    /// Source branch name.
    pub source_branch: String,
}

/// Result of creating worktrees across multiple repos in a monorepo.
#[derive(Debug, Clone)]
pub struct MultiRepoWorktreeResult {
    pub monorepo_root: PathBuf,
    pub path_mappings: Vec<(String, String)>, // (original_path, worktree_path)
    pub results: Vec<WorktreeCreateResult>,
    pub errors: Vec<String>,
}

/// Result of a merge attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeResult {
    /// Whether the merge completed successfully.
    pub success: bool,
    /// Merge commit hash (if successful).
    pub merge_commit: Option<String>,
    /// Conflicted files (if merge had conflicts).
    pub conflicts: Vec<String>,
    /// Human-readable summary.
    pub summary: String,
    /// Phase F pre-merge guard: when populated, the merge was REFUSED because
    /// the destination working tree had uncommitted edits that the merge
    /// would silently overwrite. The merge was not attempted. `success` is
    /// always `false` when this is `Some`. `conflicts` is empty (those are
    /// merge-time conflicts, a different concept).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub blocked: Option<MergeBlockedDetails>,
}

/// Phase F: structured payload for "would clobber sibling work" outcomes.
/// Surfaced to the API so callers can show a "force merge?" UI with the
/// list of files at risk and which sessions own them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeBlockedDetails {
    /// Files modified in destination AND about to change in the merge.
    pub conflicting_files: Vec<String>,
    /// Sessions known to have touched any of those files, deduped by
    /// `task_run_id` and ordered most-recent first. May contain a synthetic
    /// `task_run_id == "(unknown)"` entry for files that are dirty but not
    /// tracked by the per-session file-set tracker (manual edits, sessions
    /// from before Phase A).
    pub owning_sessions: Vec<OwningSession>,
}

/// Phase F: one session's slice of the conflicting-files set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwningSession {
    pub task_run_id: String,
    pub touched_files: Vec<String>,
}

// =============================================================================
// Core Operations
// =============================================================================

/// Create a git worktree for isolated workflow execution.
///
/// Creates a new branch and worktree directory from the current HEAD of the
/// source repo. The worktree is placed in a `.worktrees/` directory adjacent
/// to the repo root.
///
/// # Arguments
/// * `repo_path` — Path to the git repository
/// * `execution_id` — Unique ID for naming the branch and directory
/// * `workflow_name` — For the branch name (sanitized)
pub fn create_worktree(
    repo_path: &Path,
    execution_id: &str,
    workflow_name: &str,
) -> Result<WorktreeCreateResult, String> {
    // Verify repo_path is a git repo
    if !repo_path.join(".git").exists() && !repo_path.join("../.git").exists() {
        return Err(format!("Not a git repository: {}", repo_path.display()));
    }

    // Get current branch and commit
    let source_branch = get_current_branch(repo_path)?;
    let source_commit = get_head_commit(repo_path)?;

    // Sanitize workflow name for branch name
    let sanitized_name: String = workflow_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .chars()
        .take(40)
        .collect();

    let short_id = truncate_str(execution_id, 8);
    let branch_name = format!("worktree/{}-{}", sanitized_name, short_id);

    // Create worktree directory
    let worktrees_dir = repo_path.join(".worktrees");
    let worktree_dir_name = format!("{}-{}", sanitized_name, short_id);
    let worktree_path = worktrees_dir.join(&worktree_dir_name);

    // Ensure .worktrees directory exists
    if let Err(e) = std::fs::create_dir_all(&worktrees_dir) {
        return Err(format!("Failed to create .worktrees directory: {}", e));
    }

    // Add .worktrees to .gitignore if not already there
    let gitignore_path = repo_path.join(".gitignore");
    if gitignore_path.exists() {
        if let Ok(content) = std::fs::read_to_string(&gitignore_path) {
            if !content.contains(".worktrees") {
                if let Err(e) = std::fs::write(
                    &gitignore_path,
                    format!("{}\n.worktrees/\n", content.trim_end()),
                ) {
                    warn!("Failed to update .gitignore with .worktrees: {}", e);
                }
            }
        }
    }

    // Remove existing worktree at this path if it exists (stale from a previous run)
    if worktree_path.exists() {
        info!("Removing stale worktree at {}", worktree_path.display());
        let _ = run_git_command(
            repo_path,
            &[
                "worktree",
                "remove",
                "--force",
                &worktree_path.to_string_lossy(),
            ],
        );
        // Also try deleting the branch
        let _ = run_git_command(repo_path, &["branch", "-D", &branch_name]);
    }

    // Create the worktree with a new branch
    info!(
        "Creating worktree: branch={}, path={}, from={}@{}",
        branch_name,
        worktree_path.display(),
        source_branch,
        truncate_str(&source_commit, 8)
    );

    let output = run_git_command(
        repo_path,
        &[
            "worktree",
            "add",
            "-b",
            &branch_name,
            &worktree_path.to_string_lossy(),
            "HEAD",
        ],
    )?;

    info!("Worktree created successfully: {}", output.trim());

    Ok(WorktreeCreateResult {
        worktree_path,
        branch_name,
        source_commit,
        source_branch,
    })
}

/// Remove a git worktree and optionally delete its branch.
pub fn remove_worktree(
    repo_path: &Path,
    worktree_path: &Path,
    branch_name: &str,
    delete_branch: bool,
) -> Result<(), String> {
    info!("Removing worktree: {}", worktree_path.display());

    // Remove the worktree
    let result = run_git_command(
        repo_path,
        &[
            "worktree",
            "remove",
            "--force",
            &worktree_path.to_string_lossy(),
        ],
    );

    if let Err(e) = &result {
        warn!("git worktree remove failed: {}. Trying manual cleanup.", e);
        // Manual cleanup as fallback
        if worktree_path.exists() {
            if let Err(e2) = std::fs::remove_dir_all(worktree_path) {
                error!("Manual worktree cleanup also failed: {}", e2);
                return Err(format!("Failed to remove worktree: {}", e));
            }
        }
        // Prune stale worktree entries
        let _ = run_git_command(repo_path, &["worktree", "prune"]);
    }

    // Delete the branch if requested
    if delete_branch {
        info!("Deleting worktree branch: {}", branch_name);
        if let Err(e) = run_git_command(repo_path, &["branch", "-D", branch_name]) {
            warn!("Failed to delete branch {}: {}", branch_name, e);
        }
    }

    Ok(())
}

/// Merge a worktree branch back into the source branch.
///
/// This performs a fast-forward merge if possible, otherwise a regular merge.
/// Returns conflict information if the merge can't auto-resolve.
///
/// Phase F pre-merge guard: BEFORE running `git merge`, this function computes
/// the intersection of (a) files that the merge would change and (b) files
/// the destination working tree has uncommitted edits to. If non-empty, the
/// merge is REFUSED and a [`MergeBlockedDetails`] payload is returned so the
/// caller can surface which sibling sessions own the at-risk work.
///
/// Use [`merge_worktree_force`] to bypass the guard (it stashes the dirty
/// changes first so the user has an explicit recovery path).
pub fn merge_worktree(
    repo_path: &Path,
    branch_name: &str,
    source_branch: &str,
) -> Result<MergeResult, String> {
    info!(
        "Merging worktree branch '{}' into '{}'",
        branch_name, source_branch
    );

    // From the top of the tree: under `diff.relative` a subdirectory gets other
    // paths from `git diff` than from `git status`, or none at all.
    let root = worktree_root(repo_path)?;
    let repo_path = root.as_path();

    // Check if we're on the source branch
    let current = get_current_branch(repo_path)?;
    if current != source_branch {
        return Err(format!(
            "Not on source branch '{}' (currently on '{}'). Switch to the source branch first.",
            source_branch, current
        ));
    }

    refuse_unresolved_merge(repo_path)?;

    // Phase F: structured pre-merge guard. Compute "what would change" ∩
    // "what is currently dirty in destination" and refuse the merge if the
    // intersection is non-empty. Old behaviour ("just refuse if anything is
    // dirty") was unsafe because it gave callers no way to distinguish "your
    // sibling will lose work" from "you have an unrelated stray edit".
    let conflicting_files = compute_premerge_conflicts(repo_path, branch_name, true)?;
    if !conflicting_files.is_empty() {
        warn!(
            "WORKTREE: pre-merge guard blocked merge of '{}' into '{}' — \
             {} dirty file(s) would be overwritten",
            branch_name,
            source_branch,
            conflicting_files.len()
        );
        return Ok(MergeResult {
            success: false,
            merge_commit: None,
            conflicts: vec![],
            summary: format!(
                "Merge blocked: {} file(s) in '{}' have uncommitted or ignored local content that would be overwritten. \
                 Commit/stash them, or call force-merge to auto-stash.",
                conflicting_files.len(),
                source_branch,
            ),
            blocked: Some(MergeBlockedDetails {
                conflicting_files,
                // owning_sessions is populated by the caller (HTTP handler /
                // Tauri command) which has access to PgDb. The pure-git layer
                // can't reach the DB, and we don't want to make this fn async
                // just for a best-effort attribution lookup.
                owning_sessions: Vec::new(),
            }),
        });
    }

    refuse_staged(repo_path, branch_name, &[])?;

    // Try the merge
    let merge_result = run_merge(repo_path, branch_name);

    match merge_result {
        Ok(output) => {
            let merge_commit = get_head_commit(repo_path).unwrap_or_default();
            Ok(MergeResult {
                success: true,
                merge_commit: Some(merge_commit),
                conflicts: vec![],
                summary: format!(
                    "Merged '{}' into '{}': {}",
                    branch_name,
                    source_branch,
                    output.trim()
                ),
                blocked: None,
            })
        }
        Err(e) => {
            // Check for merge conflicts
            let conflicts = unmerged_paths(repo_path);

            if !conflicts.is_empty() {
                // Abort the merge so the user/AI can handle it
                abort_conflicted_merge(repo_path, &conflicts, None)?;
                Ok(MergeResult {
                    success: false,
                    merge_commit: None,
                    conflicts,
                    summary: "Merge conflicts detected. Merge aborted. Use AI merge to resolve."
                        .to_string(),
                    blocked: None,
                })
            } else {
                Err(format!("Merge failed: {}{}", e, open_merge_note(repo_path)))
            }
        }
    }
}

/// Phase F: compute the pre-merge conflict set for [`merge_worktree`].
///
/// Returns the intersection of:
///   - files that would change in `git merge <source_branch>` against
///     `repo_path`'s current HEAD (`git diff --raw -z HEAD..<branch>`)
///   - files dirty in `repo_path`'s working tree right now
///     (`git status --porcelain --untracked-files=all -z` parsed for
///     modified-tracked, plus optionally untracked when `include_untracked`
///     is true)
///
/// `repo_path` must be the top of the working tree.
///
/// Both reads are NUL-delimited so every path is spelled verbatim. Without
/// `-z` git C-quotes "unusual" paths, and the two commands disagree about
/// which are unusual: status quotes a path containing a space
/// (`"a b.rs"`) while `diff --name-only` does not, so the overlap was missed;
/// and a non-ASCII path came back quoted from both (`"caf\303\251.rs"`), so it
/// intersected but was then handed to `stash push --` as a pathspec that
/// matches no file.
///
/// "Modified tracked" means the porcelain entry has `M`, `D` or `T` in either
/// the index or working-tree column. This catches `M `, ` M`, `MM`, `AM`, ` D`,
/// `D `, ` T`, etc. — anything where the user has staged or unstaged content git
/// would refuse to clobber. Untracked entries (`??`) are added when
/// `include_untracked` is set; that's the safer default since the pre-merge
/// check is exactly the place to catch "scratch file the user hasn't added
/// yet that the merge will overwrite". `include_untracked` also adds the
/// git-ignored files the merge would overwrite (see [`untracked_in_the_way`]):
/// status never lists them, and `git merge` replaces them without a word.
///
/// A submodule the branch moves is NOT a conflict when its only local change is
/// unstaged (edited inside, another commit checked out, or the directory gone):
/// the merge rewrites the recorded commit and leaves the directory alone. Such
/// a path is dropped, because `git stash push` saves nothing for it.
pub(crate) fn compute_premerge_conflicts(
    repo_path: &Path,
    source_branch: &str,
    include_untracked: bool,
) -> Result<Vec<String>, String> {
    // Every read says `--ignore-submodules=none`: an `ignore = all` setting
    // hides the operator's own file standing where a submodule was, and the
    // merge deletes that file.

    // (a) files the merge could change. `git diff HEAD..<branch>` is
    // `git diff HEAD <branch>`: it also lists paths changed only on HEAD
    // since the fork, which over-reports (a stash too many) but never misses
    // one. `--no-renames`, whatever `diff.renames` says: a branch that
    // renames `old -> new` must list `old` too, or an operator's edit to
    // `old` reads as no conflict.
    let diff_output = run_git_command(
        repo_path,
        &[
            "diff",
            "--raw",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
            &format!("HEAD..{}", source_branch),
        ],
    )?;
    let changes = parse_raw_diff(&diff_output);
    let incoming: std::collections::HashSet<String> =
        changes.iter().map(|c| c.path.to_string()).collect();

    // With nothing coming in, git can still autostash: see
    // `untracked_in_the_way`.
    if incoming.is_empty() && !include_untracked {
        return Ok(Vec::new());
    }

    // (b) dirty paths in destination working tree. Every untracked FILE is
    // listed (`--untracked-files=all`): plain porcelain prints nothing for an
    // untracked file under `status.showUntrackedFiles=no`, and under the
    // default `normal` it collapses a new directory to `dir/`, which never
    // intersects the per-file incoming set. Either way a scratch file the
    // merge would overwrite read as no conflict, so the caller got git's raw
    // merge refusal instead of the typed `blocked` report (and the force path
    // never stashed it). `-z` keeps paths verbatim (see the doc above).
    let mut status_args = crate::agent_worktree::dirty::STATUS_PORCELAIN_ALL_UNTRACKED.to_vec();
    status_args.extend(["--ignore-submodules=none", "-z"]);
    let status_output = run_git_command(repo_path, &status_args)?;
    let dirty: std::collections::HashSet<String> =
        parse_dirty_paths(&status_output, include_untracked);

    // Intersection, sorted for determinism.
    let mut overlap: std::collections::BTreeSet<String> =
        incoming.intersection(&dirty).cloned().collect();
    if changes.iter().any(RawChange::moves_submodule) {
        let untouched = submodules_the_merge_leaves_alone(repo_path)?;
        for change in changes.iter().filter(|c| c.moves_submodule()) {
            if untouched.contains(change.path) {
                overlap.remove(change.path);
            }
        }
    }
    if include_untracked {
        overlap.extend(untracked_in_the_way(repo_path, source_branch)?);
    }
    Ok(overlap.into_iter().collect())
}

/// The file mode git records for a submodule.
const SUBMODULE_MODE: &str = "160000";
/// The mode git gives a directory in `ls-tree`.
const TREE_MODE: &str = "040000";
/// The mode of a symbolic link.
const LINK_MODE: &str = "120000";

/// One entry of `git diff --raw -z --no-renames`.
struct RawChange<'a> {
    old_mode: &'a str,
    new_mode: &'a str,
    status: &'a str,
    path: &'a str,
}

impl RawChange<'_> {
    /// A submodule before and after: only the recorded commit changes.
    fn moves_submodule(&self) -> bool {
        self.old_mode == SUBMODULE_MODE && self.new_mode == SUBMODULE_MODE
    }
}

/// Parse `git diff --raw -z --no-renames`, which alternates
/// `:<old mode> <new mode> <old id> <new id> <status>` and the path.
fn parse_raw_diff(raw: &str) -> Vec<RawChange<'_>> {
    let mut fields = raw.split('\0');
    let mut changes = Vec::new();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let mut parts = meta.trim_start_matches(':').split_whitespace();
        let (Some(old_mode), Some(new_mode), Some(status)) =
            (parts.next(), parts.next(), parts.nth(2))
        else {
            continue;
        };
        changes.push(RawChange {
            old_mode,
            new_mode,
            status,
            path,
        });
    }
    changes
}

/// Submodules whose only local change is an unstaged `M` or `D`. A type change
/// (`T`, the operator's own file where the submodule was) is not among them:
/// the merge deletes that file. Neither is a staged change, which makes git
/// refuse the merge.
fn submodules_the_merge_leaves_alone(
    repo_path: &Path,
) -> Result<std::collections::HashSet<String>, String> {
    let unstaged = run_git_command(
        repo_path,
        &[
            "diff",
            "--raw",
            "--no-renames",
            "--ignore-submodules=none",
            "-z",
        ],
    )?;
    let staged = staged_paths(repo_path)?;
    Ok(parse_raw_diff(&unstaged)
        .into_iter()
        .filter(|c| c.old_mode == SUBMODULE_MODE && matches!(c.status, "M" | "D"))
        .filter(|c| !staged.contains(c.path))
        .map(|c| c.path.to_string())
        .collect())
}

/// Whether git treats this checkout's disk as case-insensitive.
fn ignores_case(repo_path: &Path) -> bool {
    config_bool(repo_path, "core.ignorecase") == Some(true)
}

/// A yes/no git setting; `None` when it is not set, or set to something else.
fn config_bool(repo_path: &Path, key: &str) -> Option<bool> {
    let value = run_git_command(repo_path, &["config", "--bool", key]).ok()?;
    value.trim().parse().ok()
}

/// Every path where the index differs from HEAD.
fn staged_paths(repo_path: &Path) -> Result<std::collections::HashSet<String>, String> {
    let staged = changed_paths(repo_path, &["--cached", "--ignore-submodules=none"])?;
    Ok(staged.into_iter().collect())
}

/// What `git diff` with `args` lists.
fn changed_paths(repo_path: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let mut all = vec!["diff", "--name-only", "--no-renames", "-z"];
    all.extend(args);
    Ok(run_git_command(repo_path, &all)?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect())
}

/// The staged paths for which `git merge` refuses a true merge. It leaves out a
/// submodule that a setting tells git to ignore.
fn staged_against_a_merge(root: &Path) -> Result<Vec<String>, String> {
    changed_paths(root, &["--cached"])
}

/// Whether `path` is one of `paths`, or below one.
fn is_at_or_below(path: &str, paths: &[String]) -> bool {
    paths.iter().any(|p| Path::new(path).starts_with(p))
}

/// Whether `merge.autostash` would stash anything beside `stashed`. Submodules
/// do not count.
fn has_changes_to_autostash(root: &Path, stashed: &[String]) -> Result<bool, String> {
    let mut changed = changed_paths(root, &["--ignore-submodules"])?;
    changed.extend(changed_paths(root, &["--cached", "--ignore-submodules"])?);
    Ok(changed.iter().any(|p| !is_at_or_below(p, stashed)))
}

/// How `git merge` will go about bringing a branch in.
#[derive(Clone, Copy, PartialEq)]
enum MergeStart {
    /// It leaves the working tree alone: nothing to bring in, or a merge that
    /// `merge.ff=only` forbids.
    Nothing,
    FastForward,
    /// It refuses this one when anything is staged.
    TrueMerge,
    Autostash,
}

/// `stashed` is what a force-merge takes out of the way first.
fn merge_start(root: &Path, source_branch: &str, stashed: &[String]) -> Result<MergeStart, String> {
    let range = format!("HEAD...{source_branch}");
    let counts = run_git_command(root, &["rev-list", "--left-right", "--count", &range])?;
    let mut counts = counts.split_whitespace();
    let (ours, theirs) = (counts.next(), counts.next());
    let descends = ours == Some("0");
    let only_ff = run_git_command(root, &["config", "merge.ff"]).is_ok_and(|v| v.trim() == "only");
    Ok(if theirs == Some("0") || (only_ff && !descends) {
        MergeStart::Nothing
    } else if config_bool(root, "merge.autostash") == Some(true)
        && has_changes_to_autostash(root, stashed)?
    {
        MergeStart::Autostash
    } else if descends && config_bool(root, "merge.ff") != Some(false) {
        MergeStart::FastForward
    } else {
        MergeStart::TrueMerge
    })
}

/// Refuse a merge that git would refuse because something other than `stashed`
/// is staged. Git would reset the tree after that, and a staged submodule
/// commit would be staged no more.
fn refuse_staged(root: &Path, source_branch: &str, stashed: &[String]) -> Result<(), String> {
    if merge_start(root, source_branch, stashed)? != MergeStart::TrueMerge {
        return Ok(());
    }
    let mut staged = staged_against_a_merge(root)?;
    staged.retain(|p| !is_at_or_below(p, stashed));
    if staged.is_empty() {
        return Ok(());
    }
    staged.sort();
    Err(format!(
        "git does not start this merge while changes are staged (merge NOT attempted). Commit \
         them first, or unstage them (which drops a staged version that differs from the file): \
         {}",
        staged.join(", ")
    ))
}

/// Local paths git does not track that sit where the merge would write,
/// ignored ones included (`.env` and the like), which `git status` never lists
/// and `git merge` overwrites without asking. Returned relative to the top of
/// the working tree.
///
/// "Would write" is read off the merge's own result (`merge-tree`), not off
/// either side's diff: a directory renamed on HEAD moves the branch's new files
/// somewhere neither diff names, and a file HEAD renamed is written at its new
/// path only. A file HEAD stopped tracking and the branch never touched is
/// absent from the result, so the usual "untrack and ignore it" commit does not
/// block later merges. A local file standing where the merge needs a directory
/// is reported under its own name.
///
/// Added to that are the tracked files git brings back when it autostashes,
/// where a directory now stands, or under a file.
fn untracked_in_the_way(repo_path: &Path, source_branch: &str) -> Result<Vec<String>, String> {
    let root = worktree_root(repo_path)?;
    let range = match merge_result_tree(&root, source_branch)? {
        Some(tree) => vec!["HEAD".to_string(), tree],
        // Older git cannot compute the result: what the branch changed since
        // the fork is the closest answer, and misses directory renames.
        None => {
            warn!("WORKTREE: git is older than 2.38; directory renames are not followed");
            vec![format!("HEAD...{source_branch}")]
        }
    };
    let mut args = vec![
        "diff",
        "--raw",
        "--no-renames",
        "--ignore-submodules=none",
        "--diff-filter=d",
        "-z",
    ];
    args.extend(range.iter().map(String::as_str));
    let mut changes = run_git_command(&root, &args)?;
    if merge_start(&root, source_branch, &[])? == MergeStart::Autostash {
        changes.push_str(&run_git_command(
            &root,
            &[
                "diff",
                "--raw",
                "--no-renames",
                "--ignore-submodules=none",
                "--diff-filter=D",
                "-z",
                "HEAD",
            ],
        )?);
    }
    // On a case-insensitive checkout `Foo` on disk IS the tracked `foo`.
    let ignore_case = ignores_case(&root);
    let fold = |p: &str| {
        if ignore_case {
            p.to_lowercase()
        } else {
            p.to_string()
        }
    };
    let index: std::collections::HashSet<String> = run_git_command(&root, &["ls-files", "-z"])?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(fold)
        .collect();
    let staged = staged_paths(&root)?;

    let mut found = std::collections::BTreeSet::new();
    for change in parse_raw_diff(&changes) {
        let path = change.path;
        // Gone here, and brought back by the reset.
        let comes_back = change.status == "D";
        let mode = if comes_back {
            change.old_mode
        } else {
            change.new_mode
        };
        let is_submodule = mode == SUBMODULE_MODE;
        // Walk `a`, `a/b`, `a/b/c`: the first non-directory ends the walk.
        let ends = path.match_indices('/').map(|(i, _)| i).chain([path.len()]);
        for end in ends {
            let Some(part) = path.get(..end) else {
                break;
            };
            let Ok(meta) = std::fs::symlink_metadata(path_on_disk(&root, part)) else {
                break;
            };
            if !meta.is_dir() {
                // Git itself keeps a file that was only taken out of the index.
                let kept = comes_back && end == path.len();
                if !kept && !index.contains(&fold(part)) {
                    found.insert(part.to_string());
                }
                break;
            }
            // A directory where the merge has a file: whatever untracked
            // content it holds goes when the file replaces it. A submodule is
            // itself a directory, so git leaves that content alone.
            if end == path.len() && !is_submodule {
                // The parent lists nothing inside a submodule, so each one at
                // or under this path is asked itself.
                let mut lost = has_untracked_inside(&root, part)?;
                // So does a file that is staged there and in no commit. (The
                // reset keeps those.)
                lost = lost
                    || (!comes_back
                        && staged
                            .iter()
                            .any(|p| Path::new(p).starts_with(part) && index.contains(&fold(p))));
                for sm in submodules_under(&root, part)? {
                    let dir = path_on_disk(&root, &sm);
                    lost = lost || (dir.is_dir() && submodule_has_local_changes(&dir)?);
                }
                if lost {
                    found.insert(part.to_string());
                }
            }
        }
    }
    Ok(found.into_iter().collect())
}

/// The top of the working tree `repo_path` is in: the base of every path git
/// reports, which is not `repo_path` when that is a subdirectory.
fn worktree_root(repo_path: &Path) -> Result<PathBuf, String> {
    let out = run_git_command(repo_path, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(out.trim_end_matches(['\n', '\r'])))
}

/// The pathspec for `path` and all it holds. A name that is not valid UTF-8
/// would match nothing, so for one it is the whole tree, and the caller drops
/// what is not under `path`.
fn pathspec_at_or_above(path: &str) -> String {
    if path.contains(char::REPLACEMENT_CHARACTER) {
        ".".to_string()
    } else {
        format!(":(literal){path}")
    }
}

/// Whether anything untracked, ignored files included, is inside the directory
/// `dir`.
fn has_untracked_inside(root: &Path, dir: &str) -> Result<bool, String> {
    let spec = pathspec_at_or_above(dir);
    Ok(
        run_git_command(root, &["ls-files", "--others", "-z", "--", &spec])?
            .split('\0')
            .any(|path| Path::new(path).starts_with(dir)),
    )
}

/// `root` joined with a path git reported. A name that is not valid UTF-8 was
/// read with replacement characters, so each such part is looked up in its
/// directory; without that, a file the merge would overwrite looks absent.
fn path_on_disk(root: &Path, path: &str) -> PathBuf {
    let mut full = root.to_path_buf();
    for part in path.split('/') {
        let real = part
            .contains(char::REPLACEMENT_CHARACTER)
            .then(|| std::fs::read_dir(&full).ok())
            .flatten()
            .and_then(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name())
                    .find(|name| name.to_string_lossy() == part)
            });
        match real {
            Some(name) => full.push(name),
            None => full.push(part),
        }
    }
    full
}

/// The submodules the index records at or under `path`.
fn submodules_under(root: &Path, path: &str) -> Result<Vec<String>, String> {
    let spec = pathspec_at_or_above(path);
    let staged = run_git_command(root, &["ls-files", "-s", "-z", "--", &spec])?;
    Ok(staged
        .split('\0')
        .filter(|e| e.starts_with("160000 "))
        .filter_map(|e| e.split_once('\t'))
        .map(|(_, sm)| sm.to_string())
        .filter(|sm| Path::new(sm).starts_with(path))
        .collect())
}

/// Whether replacing the submodule at `dir` would lose anything: edits, staged
/// changes, untracked and ignored files, here or in a submodule of its own. A
/// directory with no repository in it (not initialised) counts when it holds
/// anything at all, because no git command reports what is there.
fn submodule_has_local_changes(dir: &Path) -> Result<bool, String> {
    if !dir.join(".git").exists() {
        let mut entries =
            std::fs::read_dir(dir).map_err(|e| format!("Failed to read {}: {e}", dir.display()))?;
        return Ok(entries.next().is_some());
    }
    // A repository kept inside the submodule (not under the parent's
    // `.git/modules`) goes with it, local commits, branches and stashes too.
    if dir.join(".git").is_dir() {
        return Ok(true);
    }
    let status = run_git_command(
        dir,
        &[
            "status",
            "--porcelain",
            "--ignored",
            "--untracked-files=all",
        ],
    )?;
    if !status.is_empty() {
        return Ok(true);
    }
    // `status` does not look for ignored files inside a nested submodule.
    let staged = run_git_command(dir, &["ls-files", "-s", "-z"])?;
    for entry in staged.split('\0').filter(|e| e.starts_with("160000 ")) {
        let Some((_, path)) = entry.split_once('\t') else {
            continue;
        };
        let nested = path_on_disk(dir, path);
        if nested.is_dir() && submodule_has_local_changes(&nested)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `git merge <branch_name>` into the current branch. The branch's configured
/// `mergeoptions` (`-s resolve`, `-Xno-renames`) are cleared, so the merge
/// writes what [`merge_result_tree`] predicted. Under `submodule.recurse=true`
/// git would put submodules back too when it resets the tree, over local edits.
fn run_merge(repo_path: &Path, branch_name: &str) -> Result<String, String> {
    let current = get_current_branch(repo_path)?;
    let no_options = format!("branch.{current}.mergeoptions=");
    run_git_command_with_status(
        repo_path,
        &[
            "-c",
            &no_options,
            "-c",
            "submodule.recurse=false",
            "merge",
            branch_name,
            "--no-edit",
        ],
    )
}

/// The tree `git merge <source_branch>` would check out, conflicted paths
/// included. Touches neither the index nor the working tree. `merge-tree` exits
/// 1 when there are conflicts and still prints the tree. `None` on a git older
/// than 2.38, which rejects the option with exit 129.
fn merge_result_tree(root: &Path, source_branch: &str) -> Result<Option<String>, String> {
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args([
        "merge-tree",
        "--write-tree",
        "--no-messages",
        "HEAD",
        source_branch,
    ])
    .current_dir(root);
    let output = crate::process_helpers::output_with_timeout(cmd, WORKTREE_GIT_TIMEOUT)
        .map_err(|e| format!("Failed to run git: {}", e))?;
    let tree = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string();
    match output.status.code() {
        Some(0 | 1) if !tree.is_empty() => Ok(Some(tree)),
        Some(129) => Ok(None),
        _ => Err(format!(
            "git merge-tree failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// Whether a git repository sits anywhere inside the directory `dir`. `stash`
/// does not save one, yet the merge that replaces `dir` deletes it. An
/// unreadable directory is an error, never "none".
fn holds_git_repo(dir: &Path) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            return Ok(true);
        }
        if entry.file_type()?.is_dir() && holds_git_repo(&entry.path())? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the directory `dir` holds something a stash leaves behind: an empty
/// directory, or what is no file, link or directory (a socket, a pipe).
fn holds_stash_leftovers(dir: &Path) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let inner = entry.path();
            if std::fs::read_dir(&inner)?.next().is_none() || holds_stash_leftovers(&inner)? {
                return Ok(true);
            }
        } else if !kind.is_file() && !kind.is_symlink() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Refuse a force-merge when `git stash push` cannot save one of `conflicts`
/// (the set from [`compute_premerge_conflicts`]): a submodule, anything in or
/// around a nested git repository, a symbolic link that is none any more, a
/// staged delete, a name that is not UTF-8,
/// or a file replaced by a directory the stash cannot clear away. For most of
/// them git writes a stash entry and then fails, so every retry would
/// leave another entry behind.
fn refuse_unstashable(repo_path: &Path, conflicts: &[String]) -> Result<(), String> {
    let root = worktree_root(repo_path)?;
    let staged = staged_paths(&root)?;
    let ignore_case = ignores_case(&root);
    for path in conflicts {
        if !submodules_under(&root, path)?.is_empty() || head_has_submodule(&root, path)? {
            return Err(format!(
                "force-merge: {path} is or holds a submodule (a nested git repository) with local \
                 changes, which the stash cannot save (merge NOT attempted). Commit or unstage the \
                 submodule change, or move what is there out of the way, first."
            ));
        }

        let full = root.join(path);
        let on_disk = match std::fs::symlink_metadata(&full) {
            Ok(meta) => Some(meta),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                None
            }
            Err(e) => {
                return Err(format!(
                    "force-merge: cannot read {path} (merge NOT attempted): {e}"
                ))
            }
        };
        let spec = format!(":(literal){path}");
        let changes = run_git_command(
            &root,
            &[
                "diff",
                "--raw",
                "--no-renames",
                "--ignore-submodules=none",
                "-z",
                "HEAD",
                "--",
                &spec,
            ],
        )?;
        if let Some(link) = parse_raw_diff(&changes)
            .iter()
            .find(|c| c.old_mode == LINK_MODE && c.new_mode != LINK_MODE)
        {
            return Err(format!(
                "force-merge: {} is committed as a symbolic link and is none now, which the stash \
                 cannot undo (merge NOT attempted). Commit the change, or put the link back, first.",
                link.path
            ));
        }
        let in_index = !run_git_command(&root, &["ls-files", "-z", "--", &spec])?.is_empty();

        // Read back, a name that is not UTF-8 matches neither the disk nor the
        // index. Stashed beside another file, it fails after the entry is made.
        if on_disk.is_none() && !in_index && path.contains(char::REPLACEMENT_CHARACTER) {
            return Err(format!(
                "force-merge: cannot stash {path}, whose name is not valid UTF-8 (merge NOT \
                 attempted). Commit it, or undo the change, first."
            ));
        }
        if !in_index {
            // On a case-insensitive disk the new name of `foo` -> `Foo` answers
            // for the old one.
            let other_case = if ignore_case {
                index_entry_in_other_case(&root, path)?
            } else {
                None
            };
            if on_disk.is_none() || other_case.is_some() {
                let new_name = match other_case {
                    Some(name) => Some(name),
                    None => staged_rename_target(&root, path)?,
                };
                return Err(staged_delete_error(
                    &root,
                    &staged,
                    path,
                    new_name.as_deref(),
                )?);
            }
        }

        // The stash does save a tracked file, whatever repository sits around it.
        let inside_repo = !in_index
            && full
                .ancestors()
                .skip(1)
                .take_while(|dir| *dir != root.as_path())
                .any(|dir| dir.join(".git").exists());
        let is_dir = on_disk.is_some_and(|m| m.is_dir());
        let unreadable = |e| format!("force-merge: cannot read {path} (merge NOT attempted): {e}");
        let holds = inside_repo || (is_dir && holds_git_repo(&full).map_err(unreadable)?);
        if holds {
            return Err(format!(
                "force-merge: {path} is or holds part of a nested git repository, which the stash \
                 cannot save and the merge would overwrite (merge NOT attempted). Move it out of \
                 the way first."
            ));
        }

        // Where HEAD has a file the stash puts it back, and git fails to when
        // something it did not save is in the way.
        if is_dir {
            let in_head = run_git_command(&root, &["ls-tree", "-z", "HEAD", "--", &spec])?;
            let head_has_file = !in_head.is_empty() && !in_head.starts_with(TREE_MODE);
            if head_has_file && holds_stash_leftovers(&full).map_err(unreadable)? {
                return Err(format!(
                    "force-merge: the directory {path} stands where a file was and holds an empty \
                     directory, a socket or a pipe, which the stash cannot clear away (merge NOT \
                     attempted). Remove that first."
                ));
            }
        }
    }
    Ok(())
}

/// Whether HEAD records a submodule at or under `path`. The index alone misses
/// one the operator removed from it or replaced there with a file.
fn head_has_submodule(root: &Path, path: &str) -> Result<bool, String> {
    let spec = format!(":(literal){path}");
    let tree = run_git_command(root, &["ls-tree", "-r", "-z", "HEAD", "--", &spec])?;
    Ok(tree
        .split('\0')
        .any(|entry| entry.split(' ').next() == Some(SUBMODULE_MODE)))
}

/// The index entry that differs from `path` only in case.
fn index_entry_in_other_case(root: &Path, path: &str) -> Result<Option<String>, String> {
    let lower = path.to_lowercase();
    Ok(run_git_command(root, &["ls-files", "-z"])?
        .split('\0')
        .find(|entry| *entry != path && entry.to_lowercase() == lower)
        .map(str::to_string))
}

/// Why the staged delete of `path`, or its rename to `new_name`, cannot be
/// stashed, and what to do instead. Unstaging is offered only when it drops
/// nothing. When the disk has something else, it would drop what is staged under
/// the new name, and a file staged where a directory of `path` was.
fn staged_delete_error(
    root: &Path,
    staged: &std::collections::HashSet<String>,
    path: &str,
    new_name: Option<&str>,
) -> Result<String, String> {
    let replaced_dirs = path
        .match_indices('/')
        .map(|(i, _)| &path[..i])
        .filter(|dir| staged.contains(*dir));
    let mut at_risk = None;
    for name in replaced_dirs.chain(new_name) {
        let spec = format!(":(literal){name}");
        if !run_git_command(root, &["diff", "--name-only", "-z", "--", &spec])?.is_empty() {
            at_risk = Some(name);
            break;
        }
    }
    let names: Vec<&str> = [Some(path), new_name].into_iter().flatten().collect();
    let otherwise = if let Some(lost) = at_risk {
        format!(". Unstaging it would lose what is staged for {lost}")
    } else if names
        .iter()
        .any(|name| name.contains(char::REPLACEMENT_CHARACTER))
    {
        // The name as read is not the real one: no command can be given.
        " first".to_string()
    } else {
        let quoted: Vec<String> = names
            .iter()
            .map(|name| format!("':(top,literal){}'", name.replace('\'', r"'\''")))
            .collect();
        format!(
            ", or unstage it with: git restore --staged -- {}",
            quoted.join(" ")
        )
    };
    let what = match new_name {
        Some(new) => format!("the staged rename of {path} to {new}"),
        None => format!("the staged delete of {path}"),
    };
    Ok(format!(
        "force-merge: the stash cannot save {what} (merge NOT attempted). Commit it{otherwise}"
    ))
}

/// The new name when the staged delete of `path` is half of a staged rename.
fn staged_rename_target(root: &Path, path: &str) -> Result<Option<String>, String> {
    let renames = run_git_command(
        root,
        &[
            "diff",
            "--cached",
            "--name-status",
            "--find-renames",
            "--diff-filter=R",
            "-z",
        ],
    )?;
    // `R<score>`, the old name and the new name, each a field of its own.
    let fields: Vec<&str> = renames.split('\0').collect();
    Ok(fields
        .chunks_exact(3)
        .find(|entry| entry[1] == path)
        .map(|entry| entry[2].to_string()))
}

/// Parse `git status --porcelain -z` (v1, NUL-delimited) output into a set
/// of dirty paths.
///
/// Porcelain v1 `-z` entries are `XY <space> <path>` terminated by NUL, where
/// X is index status and Y is working-tree status (e.g. ` M file`,
/// `MM file`, `?? file`). Paths are verbatim — never C-quoted. We treat as
/// dirty:
///   - any entry whose X or Y is `M` (modified), `D` (deleted) or `T` (type
///     changed: a symlink or a file where git recorded something else)
///   - any entry whose X is `A` (added/staged-new) — those are uncommitted edits
///   - untracked (`??`) when `include_untracked` is true
///
/// A rename or copy entry (`R  new\0old\0`) carries its source path as the
/// NEXT NUL field. Both halves of a rename are dirty (the new path is what
/// lives in the working tree; the old one is a staged deletion), so both are
/// kept. A copy keeps only its new path, because its source is unchanged.
pub(crate) fn parse_dirty_paths(
    porcelain: &str,
    include_untracked: bool,
) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    let mut fields = porcelain.split('\0');
    while let Some(entry) = fields.next() {
        let (Some(xy), Some(rest)) = (entry.get(..2), entry.get(3..)) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        let mut xy_chars = xy.chars();
        let (Some(x), Some(y)) = (xy_chars.next(), xy_chars.next()) else {
            continue;
        };
        if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            // The source path is the next NUL field. A rename's source is a
            // staged deletion — dirty, and a path the merge may write — so it
            // is kept; a copy's source is unchanged, so it is skipped.
            let source = fields.next();
            if matches!(x, 'R') || matches!(y, 'R') {
                if let Some(src) = source.filter(|p| !p.is_empty()) {
                    out.insert(src.to_string());
                }
            }
        }

        let is_untracked = xy == "??";
        // `y == 'A'` is an intent-to-add entry (`git add -N`): the path is in
        // the index with worktree content a merge would overwrite. `U` on
        // either side (and `AA`/`DD`) is an unmerged entry from an earlier
        // conflict. Both are dirty.
        let is_modified_tracked = matches!(x, 'M' | 'D' | 'T' | 'A' | 'R' | 'C' | 'U')
            || matches!(y, 'M' | 'D' | 'T' | 'A' | 'R' | 'C' | 'U');

        if is_untracked {
            if include_untracked {
                out.insert(rest.to_string());
            }
            continue;
        }

        if !is_modified_tracked {
            continue;
        }

        out.insert(rest.to_string());
    }
    out
}

/// Phase F force-merge: stash the conflicting destination changes, then run
/// the merge. Returns the stash ref so the user has a recovery path.
///
/// If there's nothing to stash (the guard would have allowed the merge
/// anyway), this still works — it's just a no-op stash and a normal merge.
pub fn merge_worktree_force(
    repo_path: &Path,
    branch_name: &str,
    source_branch: &str,
) -> Result<ForceMergeResult, String> {
    info!(
        "WORKTREE: force-merging '{}' into '{}' (auto-stashing dirty overlap)",
        branch_name, source_branch
    );

    // From the top of the tree: under `diff.relative` a subdirectory gets other
    // paths from `git diff` than from `git status`, or none at all.
    let root = worktree_root(repo_path)?;
    let repo_path = root.as_path();

    let current = get_current_branch(repo_path)?;
    if current != source_branch {
        return Err(format!(
            "Not on source branch '{}' (currently on '{}'). Switch to the source branch first.",
            source_branch, current
        ));
    }

    refuse_unresolved_merge(repo_path)?;

    // Recompute the conflict set from scratch — caller may have raced with
    // the user, and we want the stash to actually capture what's dirty.
    let conflicting_files = compute_premerge_conflicts(repo_path, branch_name, true)?;
    refuse_unstashable(repo_path, &conflicting_files)?;
    refuse_staged(repo_path, branch_name, &conflicting_files)?;

    let stash_ref = if conflicting_files.is_empty() {
        None
    } else {
        // Unique per call: two force-merges of one branch name from two
        // worktrees share this stash stack and must not find each other's entry.
        let stash_msg = format!(
            "auto-stash before force-merge of {} [{}]",
            branch_name,
            uuid::Uuid::new_v4()
        );
        // `stash push --all -m <msg> -- <files>` is the most
        // surgical form (`--all`, not `--include-untracked`, so an ignored file
        // in the way is saved too): only the listed paths are stashed. We don't want
        // to wholesale-stash the user's working tree because it may contain
        // unrelated work we don't need to disturb. Each path is passed as a
        // `:(literal)` pathspec so a file named `[ab].rs` or `*.rs` stashes
        // itself and nothing else.
        let stash_before = stash_entries(repo_path)?;
        let mut args: Vec<String> = vec![
            "stash".into(),
            "push".into(),
            "--all".into(),
            "-m".into(),
            stash_msg.clone(),
            "--".into(),
        ];
        args.extend(
            conflicting_files
                .iter()
                .map(|f| format!(":(top,literal){f}")),
        );
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        // Find OUR entry: new since `stash_before` and carrying our message.
        // The stash stack is shared by every worktree of the repo, so the top
        // of it is not necessarily ours (a peer may push in between), and
        // `stash push` exits 0 with "No local changes to save" when its
        // pathspecs matched nothing — reporting the top entry then would name
        // someone else's stash, and the merge would hit git's raw overwrite
        // refusal. The entry is reported by commit SHA, because a positional
        // `stash@{n}` goes stale the moment anyone else pushes.
        let find_ours = || -> Option<String> {
            stash_entries(repo_path)
                .ok()?
                .into_iter()
                .find(|(sha, subject)| {
                    subject.ends_with(stash_msg.as_str())
                        && !stash_before.iter().any(|(before, _)| before == sha)
                })
                .map(|(sha, _)| sha)
        };
        let pushed = run_git_command(repo_path, &arg_refs);
        let stash_ref = match (pushed, find_ours()) {
            (Ok(_), Some(sha)) => sha,
            (Ok(_), None) => {
                return Err(format!(
                    "force-merge: `git stash push` saved nothing for {} conflicting file(s) \
                     (merge NOT attempted): {}",
                    conflicting_files.len(),
                    conflicting_files.join(", ")
                ))
            }
            // git writes the entry before it touches the tree, so when nothing
            // conflicts any more the entry holds all of it. `git rm --cached`
            // on a file that is still on disk ends here. A failed re-read is
            // not "nothing conflicts".
            (Err(e), Some(sha))
                if compute_premerge_conflicts(repo_path, branch_name, true)
                    .is_ok_and(|left| left.is_empty()) =>
            {
                warn!(
                    "WORKTREE: `git stash push` failed after saving everything to {}: {}",
                    sha, e
                );
                sha
            }
            // `stash push -- <paths>` can record its entry and THEN fail with
            // some files already reverted (a later one could not be unlinked).
            // The entry may hold the only full copy, so name it, and never drop
            // it or call it redundant, although a retry then adds another.
            (Err(e), entry) => {
                let leftover = entry
                    .map(|sha| {
                        format!(
                            " git left stash entry {sha} behind and may have reverted some \
                             files already. Keep the entry until you have compared it with \
                             your working tree: git stash show -p --include-untracked {sha}"
                        )
                    })
                    .unwrap_or_default();
                return Err(format!(
                    "force-merge: failed to stash dirty files (merge NOT attempted): {e}.{leftover}"
                ));
            }
        };
        info!(
            "WORKTREE: force-merge stashed {} file(s) as {}",
            conflicting_files.len(),
            stash_ref
        );
        Some(stash_ref)
    };

    // Now do the actual merge. We don't call `merge_worktree` here because
    // the guard would re-fire (it doesn't know we just stashed) — go
    // directly to the git layer.
    let merge_result = run_merge(repo_path, branch_name);

    match merge_result {
        Ok(output) => {
            let merge_commit = get_head_commit(repo_path).unwrap_or_default();
            Ok(ForceMergeResult {
                merge: MergeResult {
                    success: true,
                    merge_commit: Some(merge_commit),
                    conflicts: vec![],
                    summary: format!(
                        "Merged '{}' into '{}': {}",
                        branch_name,
                        source_branch,
                        output.trim()
                    ),
                    blocked: None,
                },
                stash_ref,
                stashed_files: conflicting_files,
            })
        }
        Err(e) => {
            // Real merge conflicts after the stash; surface them but keep
            // the stash_ref so the user can recover.
            let conflicts = unmerged_paths(repo_path);

            if !conflicts.is_empty() {
                abort_conflicted_merge(repo_path, &conflicts, stash_ref.as_deref())?;
                Ok(ForceMergeResult {
                    merge: MergeResult {
                        success: false,
                        merge_commit: None,
                        conflicts,
                        summary: format!(
                            "Merge conflicts detected after stash. Merge aborted. \
                             {}",
                            stash_ref.as_deref().map_or_else(
                                || "Nothing was stashed.".to_string(),
                                |sha| format!("Stash preserved. {}", stash_recovery_hint(sha)),
                            )
                        ),
                        blocked: None,
                    },
                    stash_ref,
                    stashed_files: conflicting_files,
                })
            } else {
                // git refused before merging (e.g. an unrelated staged file),
                // or a hook refused the merge commit.
                // The stashed files are already out of the tree, so the error
                // must say where they are.
                let recovery = stash_ref
                    .as_deref()
                    .map(|sha| {
                        format!(
                            " Your dirty changes were stashed before the merge. {}",
                            stash_recovery_hint(sha)
                        )
                    })
                    .unwrap_or_default();
                let open = open_merge_note(repo_path);
                Err(format!("Force-merge failed: {e}.{open}{recovery}"))
            }
        }
    }
}

/// What to add to the error of a failed merge without conflicts when the merge
/// is still open, as it is after a hook refused the merge commit.
fn open_merge_note(repo_path: &Path) -> &'static str {
    match crate::git_status_subset::unfinished_operation(repo_path) {
        Ok(Some("MERGE_HEAD")) => {
            " The merge is still in progress: finish it with `git commit`, or undo it with \
             `git -c submodule.recurse=false merge --abort`."
        }
        _ => "",
    }
}

/// Abort the merge that just conflicted in `conflicts`. With
/// `submodule.recurse=true` the abort either fails on a submodule that has
/// local changes or discards them, so that setting is off for it. When the
/// abort fails anyway the merge is still in progress, and the error says so and
/// names `stash_ref`.
fn abort_conflicted_merge(
    repo_path: &Path,
    conflicts: &[String],
    stash_ref: Option<&str>,
) -> Result<(), String> {
    run_git_command(
        repo_path,
        &["-c", "submodule.recurse=false", "merge", "--abort"],
    )
    .map(drop)
    .map_err(|e| {
        let recovery = stash_ref
            .map(|sha| {
                format!(
                    " Your dirty changes were stashed before the merge. {}",
                    stash_recovery_hint(sha)
                )
            })
            .unwrap_or_default();
        format!(
            "Merge conflicts in {}, and aborting the merge failed, so the merge is still in \
             progress: {e}.{recovery}",
            conflicts.join(", ")
        )
    })
}

/// Fail when the destination is in the middle of a merge, cherry-pick, revert
/// or `git am`, or has unmerged paths. A bisect holds no resolution and passes,
/// and so does the `sequencer` directory git can leave behind once everything in
/// the index is committed.
/// A merge attempted then fails on the EARLIER one: the conflict arm's
/// `merge --abort` would discard the operator's half-finished resolution, and a
/// force-merge would first stash an already-staged one. A failed read is an
/// error, never "nothing unresolved".
fn refuse_unresolved_merge(repo_path: &Path) -> Result<(), String> {
    let unmerged = read_unmerged_paths(repo_path)?;
    let detail = if unmerged.is_empty() {
        let Some(marker) = crate::git_status_subset::unfinished_operation(repo_path)? else {
            return Ok(());
        };
        if marker == "sequencer" && staged_paths(repo_path)?.is_empty() {
            return Ok(());
        }
        match marker {
            "MERGE_HEAD" => "a resolved merge is not committed yet".to_string(),
            "CHERRY_PICK_HEAD" => "a cherry-pick is not finished".to_string(),
            "REVERT_HEAD" => "a revert is not finished".to_string(),
            "rebase-merge" => UNFINISHED_REBASE.to_string(),
            "rebase-apply" if is_applying_rebase(repo_path)? => UNFINISHED_REBASE.to_string(),
            "rebase-apply" => "a `git am` is not finished (end it with: git am --continue, or \
                               git am --quit to keep what is there)"
                .to_string(),
            "sequencer" => "a cherry-pick or revert of several commits is not finished (when it \
                            is, clear it with: git cherry-pick --quit, or git revert --quit)"
                .to_string(),
            other => format!("git's `{other}` marks an operation that is not finished"),
        }
    } else {
        format!("unresolved conflicts in {}", unmerged.join(", "))
    };
    Err(format!(
        "The destination has an earlier operation in progress (merge NOT attempted). \
         Commit or abort it first: {detail}"
    ))
}

const UNFINISHED_REBASE: &str = "a rebase is not finished (end it with: git rebase --continue, \
                                 or git rebase --quit to keep what is there)";

/// Whether the `rebase-apply` directory is a rebase's and not `git am`'s.
fn is_applying_rebase(repo_path: &Path) -> Result<bool, String> {
    let marker = run_git_command(
        repo_path,
        &["rev-parse", "--git-path", "rebase-apply/rebasing"],
    )?;
    Ok(repo_path
        .join(marker.trim_end_matches(['\n', '\r']))
        .exists())
}

/// How to get work back out of the stash entry `sha`. `stash apply` refuses an
/// untracked file whose path the merge has since created; that file's content
/// is in the entry's third parent. It restores nothing, and says nothing, for
/// content that was staged and then undone on disk; that is in the second.
pub(crate) fn stash_recovery_hint(sha: &str) -> String {
    format!(
        "Recover with: git stash apply {sha} (if it reports that an untracked file \
         already exists, read your version with: git show \"{sha}^3:<path>\"; content \
         that was only staged: git show \"{sha}^2:<path>\")"
    )
}

/// Every stash entry as `(commit sha, subject)`, newest first. An empty stash
/// is an empty list.
fn stash_entries(repo_path: &Path) -> Result<Vec<(String, String)>, String> {
    let out = run_git_command(repo_path, &["stash", "list", "--format=%H%x1f%s"])?;
    Ok(out
        .lines()
        .filter_map(|l| l.split_once('\x1f'))
        .map(|(sha, subject)| (sha.to_string(), subject.to_string()))
        .collect())
}

/// Paths left unmerged by a conflicted merge, verbatim (`-z`, so a path git
/// would C-quote is reported as the file's real name). Empty when the read
/// fails.
fn unmerged_paths(repo_path: &Path) -> Vec<String> {
    read_unmerged_paths(repo_path).unwrap_or_default()
}

/// [`unmerged_paths`], with a failed read reported instead of read as none.
fn read_unmerged_paths(repo_path: &Path) -> Result<Vec<String>, String> {
    let out = run_git_command(repo_path, &["diff", "--name-only", "-z", "--diff-filter=U"])?;
    Ok(out
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect())
}

/// Result of a force-merge: the underlying merge plus stash bookkeeping so
/// the user knows where their dirty changes went.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForceMergeResult {
    pub merge: MergeResult,
    /// Commit SHA of the stash entry the dirty files were saved to (recover
    /// with `git stash apply <sha>`), or `None` if there was nothing to
    /// stash. A SHA, not `stash@{n}`: the stash stack is shared by every
    /// worktree of the repo, so a position goes stale when anyone pushes.
    pub stash_ref: Option<String>,
    /// The exact files that were stashed before the merge.
    pub stashed_files: Vec<String>,
}

/// Get a summary of changes in a worktree branch compared to its source.
pub fn get_worktree_diff_summary(
    repo_path: &Path,
    branch_name: &str,
    source_branch: &str,
) -> Result<String, String> {
    // Get commit count
    let log = run_git_command(
        repo_path,
        &[
            "log",
            "--oneline",
            &format!("{}..{}", source_branch, branch_name),
        ],
    )?;
    let commit_count = log.lines().count();

    // Get diffstat
    let diffstat = run_git_command(
        repo_path,
        &[
            "diff",
            "--stat",
            &format!("{}...{}", source_branch, branch_name),
        ],
    )?;

    Ok(format!(
        "{} commit(s) ahead of '{}':\n{}\nDiff:\n{}",
        commit_count,
        source_branch,
        log.trim(),
        diffstat.trim()
    ))
}

/// List all active worktrees for a repo.
pub fn list_worktrees(repo_path: &Path) -> Result<Vec<String>, String> {
    let output = run_git_command(repo_path, &["worktree", "list", "--porcelain"])?;
    let paths: Vec<String> = output
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .map(|l| l.trim_start_matches("worktree ").to_string())
        .collect();
    Ok(paths)
}

// =============================================================================
// AI-Assisted Merge
// =============================================================================

/// Get the full diff for AI review before merging.
pub fn get_full_diff(
    repo_path: &Path,
    branch_name: &str,
    source_branch: &str,
) -> Result<String, String> {
    run_git_command(
        repo_path,
        &["diff", &format!("{}...{}", source_branch, branch_name)],
    )
}

/// Get conflict markers content for AI resolution.
/// Call this DURING a merge (after merge starts, before abort/commit).
pub fn get_conflict_content(repo_path: &Path, file_path: &str) -> Result<String, String> {
    let full_path = repo_path.join(file_path);
    std::fs::read_to_string(&full_path)
        .map_err(|e| format!("Failed to read conflict file {}: {}", file_path, e))
}

/// Start a merge without aborting on conflicts — leaves conflict markers in files.
/// It does not look for local content the merge would overwrite: call
/// [`merge_worktree`] first, which does.
pub fn start_merge_with_conflicts(
    repo_path: &Path,
    branch_name: &str,
) -> Result<MergeResult, String> {
    // As in `merge_worktree`: a subdirectory would miss conflicts outside it.
    let root = worktree_root(repo_path)?;
    let repo_path = root.as_path();
    refuse_unresolved_merge(repo_path)?;
    refuse_staged(repo_path, branch_name, &[])?;
    let result = run_merge(repo_path, branch_name);

    match result {
        Ok(output) => {
            let merge_commit = get_head_commit(repo_path).unwrap_or_default();
            Ok(MergeResult {
                success: true,
                merge_commit: Some(merge_commit),
                conflicts: vec![],
                summary: format!("Clean merge: {}", output.trim()),
                blocked: None,
            })
        }
        Err(e) => {
            // Check for conflicts — don't abort, let AI resolve them
            let conflicts = unmerged_paths(repo_path);
            if conflicts.is_empty() {
                return Err(format!("Merge failed: {}{}", e, open_merge_note(repo_path)));
            }

            Ok(MergeResult {
                success: false,
                merge_commit: None,
                conflicts,
                summary: "Merge has conflicts. Files contain conflict markers for resolution."
                    .to_string(),
                blocked: None,
            })
        }
    }
}

/// After AI resolves conflicts, stage the resolved files and commit.
pub fn complete_merge_after_resolution(
    repo_path: &Path,
    resolved_files: &[&str],
) -> Result<String, String> {
    // Stage resolved files
    for file in resolved_files {
        run_git_command(repo_path, &["add", file])?;
    }

    // Check if there are still unresolved conflicts
    let remaining =
        run_git_command(repo_path, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();

    if !remaining.trim().is_empty() {
        return Err(format!(
            "Still have unresolved conflicts in: {}",
            remaining.trim()
        ));
    }

    // Complete the merge commit
    run_git_command(repo_path, &["commit", "--no-edit"])?;
    get_head_commit(repo_path)
}

/// Abort an in-progress merge.
pub fn abort_merge(repo_path: &Path) -> Result<(), String> {
    run_git_command(repo_path, &["merge", "--abort"])?;
    Ok(())
}

/// Build the AI merge prompt for reviewing and merging worktree changes.
pub fn build_ai_merge_prompt(
    branch_name: &str,
    source_branch: &str,
    diff_summary: &str,
    full_diff: &str,
    workflow_name: &str,
    conflicts: Option<&[String]>,
) -> String {
    let conflict_section = if let Some(conflicts) = conflicts {
        if conflicts.is_empty() {
            String::new()
        } else {
            format!(
                r#"
## Merge Conflicts

The following files have conflicts that need resolution:
{}

The conflict markers are in the working directory. For each conflicted file:
1. Read the file to see the conflict markers (<<<<<<< / ======= / >>>>>>>)
2. Understand what both sides changed and why
3. Write the correct merged version (remove all conflict markers)
4. The merged version should incorporate the intent of both changes

After resolving all conflicts, stage the files with `git add` and run `git commit --no-edit` to complete the merge.
"#,
                conflicts
                    .iter()
                    .map(|f| format!("- `{}`", f))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        }
    } else {
        String::new()
    };

    let truncated_diff = if full_diff.len() > 50000 {
        format!(
            "{}...\n[diff truncated, {} more chars]",
            truncate_str(&full_diff, 50000),
            full_diff.len() - 50000
        )
    } else {
        full_diff.to_string()
    };

    format!(
        r#"You are reviewing and merging changes from an isolated workflow run.

## Context
- **Workflow:** {workflow_name}
- **Branch:** `{branch_name}` → `{source_branch}`

## Change Summary
{diff_summary}

## Full Diff
```diff
{truncated_diff}
```
{conflict_section}
## Your Task

1. **Review the changes.** Are they correct? Do they introduce any bugs, security issues, or regressions?
2. **If there are conflicts**, resolve them by reading each conflicted file and writing the correct merged version.
3. **If changes look good** (no conflicts or all resolved), complete the merge.
4. **If changes have problems**, describe what's wrong. Do NOT merge broken code — leave it on the branch for the user to decide.

After review, summarize:
- What the changes do
- Any concerns or issues found
- Whether the merge was completed or left for manual review"#,
        workflow_name = workflow_name,
        branch_name = branch_name,
        source_branch = source_branch,
        diff_summary = diff_summary,
        truncated_diff = truncated_diff,
        conflict_section = conflict_section,
    )
}

/// Build a prompt for comparing two worktree implementations.
pub fn build_comparison_prompt(
    branches: &[(String, String, String)], // (branch_name, diff_summary, workflow_result_summary)
    workflow_name: &str,
    source_branch: &str,
) -> String {
    let mut branch_sections = String::new();
    for (i, (branch, diff_summary, result_summary)) in branches.iter().enumerate() {
        branch_sections.push_str(&format!(
            r#"
### Implementation {num} — `{branch}`

**Workflow Result:** {result_summary}

**Changes:**
{diff_summary}
"#,
            num = i + 1,
            branch = branch,
            result_summary = result_summary,
            diff_summary = diff_summary,
        ));
    }

    format!(
        r#"You are comparing {count} different implementations of the same workflow task.

## Task
**Workflow:** {workflow_name}
**Source branch:** `{source_branch}`

Each implementation ran in an isolated worktree from the same starting point.

{branch_sections}

## Your Task

Compare all implementations and produce a structured analysis:

### 1. Approach Comparison
For each implementation, describe:
- What approach/strategy was used
- Key architectural decisions
- Trade-offs made

### 2. Quality Assessment
Rate each implementation on:
- **Correctness** (1-5): Does it work? Does it pass verification?
- **Code quality** (1-5): Clean, maintainable, well-structured?
- **Completeness** (1-5): Does it fully address the task?
- **Robustness** (1-5): Error handling, edge cases?

### 3. Differences
Highlight the key differences between implementations:
- Files that differ between implementations
- Different algorithms or patterns used
- Features present in one but not others

### 4. Recommendation
Which implementation should be merged? Why?
If none is clearly best, describe what a hybrid of the best parts would look like.

### 5. Summary Table
| Metric | {header_row} |
|--------|{header_sep}|
| Correctness | ... |
| Code Quality | ... |
| Completeness | ... |
| Robustness | ... |
| **Overall** | ... |"#,
        count = branches.len(),
        workflow_name = workflow_name,
        source_branch = source_branch,
        branch_sections = branch_sections,
        header_row = branches
            .iter()
            .enumerate()
            .map(|(i, _)| format!("Impl {} ", i + 1))
            .collect::<Vec<_>>()
            .join("| "),
        header_sep = branches
            .iter()
            .map(|_| "------")
            .collect::<Vec<_>>()
            .join("|"),
    )
}

// =============================================================================
// Multi-Repo Operations
// =============================================================================

/// Discover all git repositories under the given root directory.
/// Returns a list of (repo_name, repo_path) for each directory containing a .git folder.
pub fn discover_repos(root: &Path) -> Vec<(String, PathBuf)> {
    let mut repos = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && path.join(".git").exists() {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unknown")
                    .to_string();
                repos.push((name, path));
            }
        }
    }
    repos.sort_by(|a, b| a.0.cmp(&b.0));
    repos
}

/// Create worktrees in all git repos under the monorepo root.
/// Returns a mapping of original_repo_path -> worktree_path.
pub fn create_multi_repo_worktrees(
    monorepo_root: &Path,
    execution_id: &str,
    workflow_name: &str,
) -> Result<MultiRepoWorktreeResult, String> {
    let repos = discover_repos(monorepo_root);
    if repos.is_empty() {
        return Err(format!(
            "No git repos found under {}",
            monorepo_root.display()
        ));
    }

    let mut path_mappings: Vec<(String, String)> = Vec::new();
    let mut results: Vec<WorktreeCreateResult> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for (name, repo_path) in &repos {
        match create_worktree(repo_path, execution_id, workflow_name) {
            Ok(result) => {
                path_mappings.push((
                    repo_path.to_string_lossy().to_string(),
                    result.worktree_path.to_string_lossy().to_string(),
                ));
                results.push(result);
            }
            Err(e) => {
                // Non-fatal — some repos might have uncommitted changes or other issues
                warn!("Failed to create worktree for {}: {}", name, e);
                errors.push(format!("{}: {}", name, e));
            }
        }
    }

    if results.is_empty() {
        return Err(format!(
            "Failed to create worktrees in any repo: {:?}",
            errors
        ));
    }

    Ok(MultiRepoWorktreeResult {
        monorepo_root: monorepo_root.to_path_buf(),
        path_mappings,
        results,
        errors,
    })
}

// =============================================================================
// Git Helpers
// =============================================================================

fn get_current_branch(repo_path: &Path) -> Result<String, String> {
    let output = run_git_command(repo_path, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    Ok(output.trim().to_string())
}

fn get_head_commit(repo_path: &Path) -> Result<String, String> {
    let output = run_git_command(repo_path, &["rev-parse", "HEAD"])?;
    Ok(output.trim().to_string())
}

/// Budget for a worktree-management git command.
///
/// Generous because `create_worktree` fetches and `merge_worktree` merges —
/// both can legitimately take a while on a large repo — but bounded, because
/// the hang classes here are `index.lock`, a credential prompt and an
/// unreachable remote, and these run on blocking threads driven by MCP tools
/// an agent can invoke in a loop.
const WORKTREE_GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

pub(crate) fn run_git_command(repo_path: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(args).current_dir(repo_path);
    let output = crate::process_helpers::output_with_timeout(cmd, WORKTREE_GIT_TIMEOUT)
        .map_err(|e| format!("Failed to run git: {}", e))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn run_git_command_with_status(repo_path: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = crate::process_helpers::no_window("git");
    cmd.args(args).current_dir(repo_path);
    let output = crate::process_helpers::output_with_timeout(cmd, WORKTREE_GIT_TIMEOUT)
        .map_err(|e| format!("Failed to run git: {}", e))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_worktree_status_roundtrip() {
        assert_eq!(WorktreeStatus::from_str("active"), WorktreeStatus::Active);
        assert_eq!(WorktreeStatus::from_str("ready"), WorktreeStatus::Ready);
        assert_eq!(WorktreeStatus::from_str("merged"), WorktreeStatus::Merged);
        assert_eq!(WorktreeStatus::from_str("removed"), WorktreeStatus::Removed);
        assert_eq!(WorktreeStatus::from_str("failed"), WorktreeStatus::Failed);
        assert_eq!(WorktreeStatus::from_str("unknown"), WorktreeStatus::Active);
    }

    // ------------------------------------------------------------------------
    // Phase F pre-merge guard tests
    //
    // Mirrors the harness pattern from auto_commit.rs::tests — temp git repo
    // with one initial commit, then drive scenarios via plain `git` calls.
    // ------------------------------------------------------------------------

    fn run(cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap_or_else(|e| panic!("failed to spawn git {:?}: {}", args, e));
        assert!(
            out.status.success(),
            "git {:?} in {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            cwd,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    }

    /// Build a repo with main + an initial committed `foo.rs`. Then create a
    /// branch `feat-x` that modifies `foo.rs`. Returns to main with a clean
    /// tree. The caller dirties or doesn't dirty `foo.rs` to drive the
    /// guard scenarios.
    fn init_repo_with_branch() -> (TempDir, PathBuf, String) {
        let dir = TempDir::new().expect("tempdir");
        let path = dir.path().canonicalize().expect("canonicalize");

        run(&path, &["init", "-q", "-b", "main"]);
        run(&path, &["config", "user.email", "test@example.com"]);
        run(&path, &["config", "user.name", "Test User"]);
        run(&path, &["config", "commit.gpgsign", "false"]);
        // Checkouts must write the committed bytes: Git for Windows defaults to
        // core.autocrlf=true, which turns `\n` into `\r\n` on every checkout,
        // stash and merge, and the tests compare file contents exactly.
        run(&path, &["config", "core.autocrlf", "false"]);

        // Initial commit: foo.rs and bar.rs live on main.
        fs::write(path.join("foo.rs"), "// main version of foo\n").unwrap();
        fs::write(path.join("bar.rs"), "// main version of bar\n").unwrap();
        run(&path, &["add", "."]);
        run(&path, &["commit", "-q", "-m", "init"]);

        // Branch off and modify foo.rs there. Return to main clean.
        run(&path, &["checkout", "-q", "-b", "feat-x"]);
        fs::write(path.join("foo.rs"), "// branch version of foo\n").unwrap();
        run(&path, &["commit", "-q", "-am", "feat-x: change foo"]);
        run(&path, &["checkout", "-q", "main"]);

        (dir, path, "feat-x".to_string())
    }

    #[test]
    fn test_parse_dirty_paths_modified_tracked() {
        let porcelain = " M foo.rs\0MM bar.rs\0?? scratch.txt\0 D gone.rs\0 A ita.rs\0UU both.rs\0";
        let dirty = parse_dirty_paths(porcelain, false);
        assert!(dirty.contains("foo.rs"));
        assert!(dirty.contains("bar.rs"));
        assert!(dirty.contains("gone.rs"));
        assert!(dirty.contains("ita.rs"), "intent-to-add is dirty");
        assert!(dirty.contains("both.rs"), "unmerged is dirty");
        assert!(
            !dirty.contains("scratch.txt"),
            "untracked excluded by default"
        );
        assert_eq!(dirty.len(), 5);

        let dirty_with_untracked = parse_dirty_paths(porcelain, true);
        assert!(dirty_with_untracked.contains("scratch.txt"));
        assert_eq!(dirty_with_untracked.len(), 6);
    }

    #[test]
    fn test_parse_dirty_paths_renames() {
        // Rename under -z: "R  new\0old\0" — both halves are dirty (old is a
        // staged deletion). A copy "C  copy\0orig\0" keeps only the copy. The
        // source field is consumed, never parsed as an entry of its own.
        let porcelain = "R  new.rs\0old.rs\0C  copy.rs\0orig.rs\0 M spaced name.rs\0";
        let dirty = parse_dirty_paths(porcelain, true);
        let mut got: Vec<&str> = dirty.iter().map(String::as_str).collect();
        got.sort_unstable();
        assert_eq!(got, vec!["copy.rs", "new.rs", "old.rs", "spaced name.rs"]);
    }

    /// Main + a branch `feat-q` that adds `a b.rs` and `café.rs`, both of
    /// which git C-quotes without `-z`. Returns to main clean.
    fn init_repo_with_quoted_paths_branch() -> (TempDir, PathBuf, String) {
        let (dir, path, _) = init_repo_with_branch();
        run(&path, &["checkout", "-q", "-b", "feat-q"]);
        fs::write(path.join("a b.rs"), "// branch\n").unwrap();
        fs::write(path.join("café.rs"), "// branch\n").unwrap();
        run(&path, &["add", "."]);
        run(&path, &["commit", "-q", "-m", "feat-q: add quoted paths"]);
        run(&path, &["checkout", "-q", "main"]);
        // Pin git's defaults so a global config cannot change what we measure.
        run(&path, &["config", "core.quotePath", "true"]);
        run(&path, &["config", "status.showUntrackedFiles", "normal"]);
        (dir, path, "feat-q".to_string())
    }

    #[test]
    fn test_premerge_conflicts_see_paths_git_quotes() {
        let (_dir, repo, branch) = init_repo_with_quoted_paths_branch();
        fs::write(repo.join("a b.rs"), "// operator scratch\n").unwrap();
        fs::write(repo.join("café.rs"), "// operator scratch\n").unwrap();
        // The fixture measures the blinded case: without -z, status quotes
        // the spaced path and diff does not, so the two sets never meet.
        assert_eq!(
            run(&repo, &["status", "--porcelain"]),
            "?? \"a b.rs\"\n?? \"caf\\303\\251.rs\"\n"
        );
        assert!(run(&repo, &["diff", "--name-only", "HEAD..feat-q"])
            .lines()
            .any(|l| l == "a b.rs"));

        let got = compute_premerge_conflicts(&repo, &branch, true).expect("conflicts");
        assert_eq!(got, vec!["a b.rs".to_string(), "café.rs".to_string()]);
    }

    #[test]
    fn test_force_merge_stashes_paths_git_quotes() {
        let (_dir, repo, branch) = init_repo_with_quoted_paths_branch();
        fs::write(repo.join("a b.rs"), "// operator scratch\n").unwrap();
        fs::write(repo.join("café.rs"), "// operator scratch\n").unwrap();

        let result = merge_worktree_force(&repo, &branch, "main").expect("merge_worktree_force");
        assert!(result.merge.success, "force-merge must succeed: {result:?}");
        assert_eq!(
            result.stashed_files,
            vec!["a b.rs".to_string(), "café.rs".to_string()]
        );
        assert!(result.stash_ref.is_some());
        // The branch's versions landed; the operator's scratch is in the stash.
        assert_eq!(
            fs::read_to_string(repo.join("café.rs")).unwrap(),
            "// branch\n"
        );
        let stashed = run(
            &repo,
            &[
                "-c",
                "core.quotePath=false",
                "stash",
                "show",
                "--include-untracked",
                "--name-only",
            ],
        );
        assert!(
            stashed.contains("a b.rs") && stashed.contains("café.rs"),
            "{stashed}"
        );
    }

    #[test]
    fn test_premerge_conflicts_see_source_of_staged_rename() {
        // The branch modifies foo.rs; the operator has staged `git mv foo.rs
        // moved.rs`. foo.rs is a staged deletion the merge would write over.
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["config", "status.renames", "true"]);
        run(&repo, &["mv", "foo.rs", "moved.rs"]);
        assert!(run(&repo, &["status", "--porcelain"]).starts_with("R  foo.rs -> moved.rs"));

        let got = compute_premerge_conflicts(&repo, &branch, true).expect("conflicts");
        assert_eq!(got, vec!["foo.rs".to_string()]);
    }

    /// main tracks `d/foo.rs`, and the returned branch changes it.
    fn init_repo_with_file_in_directory() -> (TempDir, PathBuf, String) {
        let (dir, path, _) = init_repo_with_branch();
        fs::create_dir(path.join("d")).unwrap();
        fs::write(path.join("d/foo.rs"), "// main\n").unwrap();
        run(&path, &["add", "d"]);
        run(&path, &["commit", "-q", "-m", "main: add d"]);
        run(&path, &["checkout", "-q", "-b", "deep"]);
        fs::write(path.join("d/foo.rs"), "// branch\n").unwrap();
        run(&path, &["commit", "-q", "-am", "deep: change d/foo.rs"]);
        run(&path, &["checkout", "-q", "main"]);
        (dir, path, "deep".to_string())
    }

    #[cfg(unix)]
    #[test]
    fn test_force_merge_reports_stash_left_by_failed_push() {
        use std::os::unix::fs::PermissionsExt;
        // In a read-only directory `stash push` records its entry and then
        // cannot put the old file back. The error must name that entry, and
        // nothing may merge.
        let (_dir, repo, branch) = init_repo_with_file_in_directory();
        let d = repo.join("d");
        fs::write(d.join("foo.rs"), "// operator edit\n").unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::write(d.join("probe"), "").is_ok() {
            println!("skipped: a read-only directory is writable for this user (root)");
            return;
        }

        let result = merge_worktree_force(&repo, &branch, "main");
        fs::set_permissions(&d, fs::Permissions::from_mode(0o755)).unwrap();

        let err = result.expect_err("must refuse");
        assert!(err.contains("merge NOT attempted"), "{err}");
        let left = run(&repo, &["stash", "list", "--format=%H"]);
        let sha = left.lines().next().expect("git left an entry");
        assert!(err.contains(sha), "error must name {sha}: {err}");
        assert!(err.contains("Keep the entry"), "{err}");
        assert_eq!(
            fs::read_to_string(d.join("foo.rs")).unwrap(),
            "// operator edit\n"
        );
    }

    /// Everything a refused merge must leave alone: HEAD, the index, the
    /// status and the stash.
    fn snapshot(repo: &Path) -> [String; 4] {
        [
            run(repo, &["rev-parse", "HEAD"]),
            run(repo, &["ls-files", "-s"]),
            run(repo, &["status", "--porcelain", "--ignore-submodules=none"]),
            run(repo, &["stash", "list"]),
        ]
    }

    /// Force-merge twice; each call must refuse and change nothing.
    fn assert_force_refused_twice(repo: &Path, branch: &str) -> String {
        let before = snapshot(repo);
        assert_eq!(before[3], "", "the fixture must start with an empty stash");
        let mut last = String::new();
        for _ in 0..2 {
            last = merge_worktree_force(repo, branch, "main").expect_err("must refuse");
            assert!(last.contains("merge NOT attempted"), "{last}");
            assert_eq!(snapshot(repo), before, "{last}");
        }
        last
    }

    #[test]
    fn test_force_merge_refuses_a_staged_delete_without_stashing() {
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["rm", "-q", "foo.rs"]);

        let err = assert_force_refused_twice(&repo, &branch);
        assert!(
            err.contains("git restore --staged -- ':(top,literal)foo.rs'"),
            "{err}"
        );
    }

    #[test]
    fn test_force_merge_refuses_a_staged_rename_until_it_is_unstaged() {
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["mv", "foo.rs", "moved.rs"]);

        let err = assert_force_refused_twice(&repo, &branch);
        assert!(
            err.contains("git restore --staged -- ':(top,literal)foo.rs' ':(top,literal)moved.rs'"),
            "{err}"
        );

        // The command the message gives clears the refusal.
        let names = [":(top,literal)foo.rs", ":(top,literal)moved.rs"];
        run(&repo, &["restore", "--staged", "--", names[0], names[1]]);
        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        assert_eq!(
            fs::read_to_string(repo.join("moved.rs")).unwrap(),
            "// main version of foo\n"
        );
    }

    #[test]
    fn test_force_merge_does_not_advise_dropping_what_a_rename_staged() {
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["mv", "foo.rs", "moved.rs"]);
        let on_disk = fs::read_to_string(repo.join("moved.rs")).unwrap();
        fs::write(repo.join("moved.rs"), format!("{on_disk}// staged only\n")).unwrap();
        run(&repo, &["add", "moved.rs"]);
        fs::write(repo.join("moved.rs"), on_disk).unwrap();

        let err = assert_force_refused_twice(&repo, &branch);
        assert!(err.contains("staged rename of foo.rs to moved.rs"), "{err}");
        assert!(!err.contains("git restore"), "{err}");
    }

    #[test]
    fn test_force_merge_refuses_a_case_only_rename() {
        // `foo.rs` written back stands in for a case-insensitive disk, where
        // looking up the old name finds the new one. Rewritten content is no
        // longer a rename to git.
        for rewritten in [false, true] {
            let (_dir, repo, branch) = init_repo_with_branch();
            run(&repo, &["mv", "foo.rs", "Foo.rs"]);
            if rewritten {
                fs::write(repo.join("Foo.rs"), "fn nothing_like_it() {}\n").unwrap();
                run(&repo, &["add", "Foo.rs"]);
            }
            fs::copy(repo.join("Foo.rs"), repo.join("foo.rs")).unwrap();
            run(&repo, &["config", "core.ignorecase", "true"]);

            let err = assert_force_refused_twice(&repo, &branch);
            assert!(err.contains("staged rename of foo.rs to Foo.rs"), "{err}");
        }
    }

    #[test]
    fn test_force_merge_refuses_a_directory_replaced_by_a_staged_file() {
        for differs_on_disk in [false, true] {
            let (_dir, repo, branch) = init_repo_with_file_in_directory();
            run(&repo, &["rm", "-q", "-r", "d"]);
            fs::write(repo.join("d"), "staged\n").unwrap();
            run(&repo, &["add", "d"]);
            if differs_on_disk {
                fs::write(repo.join("d"), "on disk\n").unwrap();
            }

            let err = assert_force_refused_twice(&repo, &branch);
            assert!(err.contains("staged delete of d/foo.rs"), "{err}");
            // Unstaging `d/foo.rs` takes the staged `d` out of the index.
            assert_eq!(err.contains("git restore"), !differs_on_disk, "{err}");
        }
    }

    #[test]
    fn test_force_merge_refuses_an_empty_directory_inside_a_replaced_file() {
        let (_dir, repo, branch) = init_repo_with_branch();
        fs::remove_file(repo.join("foo.rs")).unwrap();
        fs::create_dir_all(repo.join("foo.rs/a/empty")).unwrap();
        fs::write(repo.join("foo.rs/a/x"), "operator\n").unwrap();

        let err = assert_force_refused_twice(&repo, &branch);
        assert!(err.contains("empty directory"), "{err}");

        // Following the advice, the merge saves the rest.
        fs::remove_dir(repo.join("foo.rs/a/empty")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("x", repo.join("foo.rs/a/link")).unwrap();
        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        let sha = result.stash_ref.expect("an entry");
        assert_eq!(
            run(&repo, &["show", &format!("{sha}^3:foo.rs/a/x")]),
            "operator\n"
        );
    }

    #[test]
    fn test_force_merge_goes_on_over_an_empty_directory_where_no_file_was() {
        for tracked_dir in [false, true] {
            let (_dir, repo, branch) = init_repo_with_branch();
            if tracked_dir {
                fs::create_dir(repo.join("arrives")).unwrap();
                fs::write(repo.join("arrives/t"), "tracked\n").unwrap();
                run(&repo, &["add", "arrives"]);
                run(&repo, &["commit", "-q", "-m", "main: a directory"]);
            }
            run(&repo, &["checkout", "-q", "-B", &branch]);
            if tracked_dir {
                run(&repo, &["rm", "-q", "-r", "arrives"]);
            }
            fs::write(repo.join("arrives"), "// branch\n").unwrap();
            run(&repo, &["add", "arrives"]);
            run(&repo, &["commit", "-q", "-m", "a file arrives"]);
            run(&repo, &["checkout", "-q", "main"]);
            fs::create_dir_all(repo.join("arrives/empty")).unwrap();
            fs::write(repo.join("arrives/x"), "operator\n").unwrap();

            let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
            assert!(result.merge.success, "{result:?}");
            let sha = result.stash_ref.expect("an entry");
            assert_eq!(
                run(&repo, &["show", &format!("{sha}^3:arrives/x")]),
                "operator\n"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_force_merge_refuses_a_socket_inside_a_replaced_file() {
        let (_dir, repo, branch) = init_repo_with_branch();
        fs::remove_file(repo.join("foo.rs")).unwrap();
        fs::create_dir(repo.join("foo.rs")).unwrap();
        fs::write(repo.join("foo.rs/x"), "operator\n").unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(repo.join("foo.rs/s")).unwrap();

        let err = assert_force_refused_twice(&repo, &branch);
        assert!(err.contains("a socket or a pipe"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_merges_ask_what_is_inside_a_directory_whose_name_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let (_dir, repo, _) = init_repo_with_branch();
        let dir = repo.join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("t"), "tracked\n").unwrap();
        run(&repo, &["add", "-A"]);
        run(&repo, &["commit", "-q", "-m", "main: a directory"]);
        run(&repo, &["checkout", "-q", "-b", "latin"]);
        fs::remove_dir_all(&dir).unwrap();
        fs::write(&dir, "branch\n").unwrap();
        run(&repo, &["add", "-A"]);
        run(&repo, &["commit", "-q", "-m", "latin: a file instead"]);
        run(&repo, &["checkout", "-q", "main"]);
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::write(repo.join(".git/info/exclude"), "*.env\n").unwrap();
        fs::write(dir.join("x.env"), "operator secret\n").unwrap();

        let plain = merge_worktree(&repo, "latin", "main").expect("blocked, not an error");
        assert!(plain.blocked.is_some(), "{plain:?}");
        assert!(dir.join("x.env").exists());

        fs::remove_file(dir.join("x.env")).unwrap();
        fs::write(repo.join("elsewhere.env"), "operator\n").unwrap();
        let merged = merge_worktree(&repo, "latin", "main").expect("merge");
        assert!(merged.success, "{merged:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_premerge_finds_a_submodule_in_a_directory_whose_name_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let (_dir, repo, _) = init_repo_with_branch();
        let parent = repo.join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
        let sm = parent.join("sm");
        fs::create_dir_all(&sm).unwrap();
        run(&sm, &["init", "-q"]);
        run(&sm, &["config", "user.email", "test@example.com"]);
        run(&sm, &["config", "user.name", "Test User"]);
        run(&sm, &["config", "commit.gpgsign", "false"]);
        run(&sm, &["commit", "-q", "--allow-empty", "-m", "sm"]);
        run(&repo, &["add", "-A"]);
        run(&repo, &["commit", "-q", "-m", "main: a submodule"]);

        let aside = TempDir::new().expect("tempdir");
        fs::rename(&sm, aside.path().join("sm")).unwrap();
        fs::remove_dir(&parent).unwrap();
        fs::write(&parent, "branch\n").unwrap();
        run(&repo, &["checkout", "-q", "-b", "latin"]);
        run(&repo, &["add", "-A"]);
        run(&repo, &["commit", "-q", "-m", "latin: a file instead"]);
        run(&repo, &["checkout", "-q", "main"]);
        fs::remove_dir(&sm).unwrap();
        fs::rename(aside.path().join("sm"), &sm).unwrap();
        fs::write(sm.join("x"), "operator\n").unwrap();

        let overlap = compute_premerge_conflicts(&repo, "latin", true).expect("premerge");
        assert!(overlap.contains(&"caf\u{fffd}".to_string()), "{overlap:?}");

        // One elsewhere is not taken for it.
        let entry = format!("160000,{},other", run(&sm, &["rev-parse", "HEAD"]).trim());
        run(&repo, &["update-index", "--add", "--cacheinfo", &entry]);
        assert_eq!(
            submodules_under(&repo, "caf\u{fffd}").unwrap(),
            vec!["caf\u{fffd}/sm".to_string()]
        );
    }

    #[test]
    fn test_merges_keep_a_new_staged_file_where_the_branch_has_a_file() {
        let (_dir, repo, _) = init_repo_with_branch();
        run(&repo, &["checkout", "-q", "-b", "adds"]);
        fs::write(repo.join("n"), "// branch\n").unwrap();
        run(&repo, &["add", "n"]);
        run(&repo, &["commit", "-q", "-m", "add n"]);
        run(&repo, &["checkout", "-q", "main"]);
        fs::create_dir(repo.join("n")).unwrap();
        fs::write(repo.join("n/k"), "operator\n").unwrap();
        run(&repo, &["add", "n/k"]);

        let plain = merge_worktree(&repo, "adds", "main").expect("blocked, not an error");
        let blocked = plain.blocked.expect("blocked");
        assert_eq!(blocked.conflicting_files, vec!["n".to_string()]);

        let result = merge_worktree_force(&repo, "adds", "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        let sha = result.stash_ref.expect("an entry");
        assert_eq!(run(&repo, &["show", &format!("{sha}:n/k")]), "operator\n");
    }

    /// The branch touches neither `bar.rs` nor `d`, which the operator replaced.
    #[test]
    fn test_merges_keep_untracked_files_git_would_reset_over() {
        for (setup, resets) in [
            ("staged", false),
            ("autostash", true),
            ("squashed", true),
            ("no-ff", false),
            ("ff", false),
            ("diverged", false),
            ("merged", false),
        ] {
            let (_dir, repo, branch) = init_repo_with_branch();
            fs::create_dir(repo.join("d")).unwrap();
            for file in ["bar.rs", "d/t", "e.rs"] {
                fs::write(repo.join(file), "// main\n").unwrap();
            }
            run(&repo, &["add", "."]);
            run(&repo, &["commit", "-q", "-m", "main: files"]);
            run(&repo, &["checkout", "-q", "-B", &branch]);
            fs::write(repo.join("foo.rs"), "// branch\n").unwrap();
            run(&repo, &["commit", "-q", "-am", "branch"]);
            run(&repo, &["checkout", "-q", "main"]);
            match setup {
                "autostash" => drop(run(&repo, &["config", "merge.autostash", "true"])),
                "squashed" => {
                    run(&repo, &["config", "merge.autostash", "true"]);
                    run(&repo, &["merge", "-q", "--squash", &branch]);
                    run(&repo, &["commit", "-q", "-m", "main: squashed"]);
                }
                "no-ff" => drop(run(&repo, &["config", "merge.ff", "false"])),
                "merged" => drop(run(&repo, &["merge", "-q", "--ff-only", &branch])),
                _ => {}
            }
            if matches!(setup, "staged" | "diverged" | "merged") {
                fs::write(repo.join("more.rs"), "// main\n").unwrap();
                run(&repo, &["add", "."]);
                run(&repo, &["commit", "-q", "-m", "main goes on"]);
            }
            if matches!(setup, "staged" | "no-ff" | "ff" | "merged") {
                fs::write(repo.join("e.rs"), "// staged\n").unwrap();
                run(&repo, &["add", "e.rs"]);
            }
            fs::remove_file(repo.join("bar.rs")).unwrap();
            fs::create_dir(repo.join("bar.rs")).unwrap();
            fs::write(repo.join("bar.rs/x"), "operator\n").unwrap();
            fs::remove_dir_all(repo.join("d")).unwrap();
            fs::write(repo.join("d"), "operator\n").unwrap();

            let found = untracked_in_the_way(&repo, &branch).expect("premerge");
            if resets {
                assert_eq!(
                    found,
                    vec!["bar.rs".to_string(), "d".to_string()],
                    "{setup}"
                );
                let plain = merge_worktree(&repo, &branch, "main").expect("blocked");
                assert!(plain.blocked.is_some(), "{setup}: {plain:?}");
                let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
                assert!(result.merge.success, "{setup}: {result:?}");
                let sha = result.stash_ref.expect("an entry");
                for path in ["bar.rs/x", "d"] {
                    let text = run(&repo, &["show", &format!("{sha}^3:{path}")]);
                    assert_eq!(text, "operator\n", "{setup}");
                }
            } else {
                assert!(found.is_empty(), "{setup}: {found:?}");
                if matches!(setup, "staged" | "no-ff") {
                    let plain = merge_worktree(&repo, &branch, "main").expect_err("refused");
                    for err in [plain, assert_force_refused_twice(&repo, &branch)] {
                        assert!(
                            err.ends_with("differs from the file): e.rs"),
                            "{setup}: {err}"
                        );
                    }
                    continue;
                }
                let merged = merge_worktree(&repo, &branch, "main").expect("merge");
                assert!(merged.success, "{setup}: {merged:?}");
                for path in ["bar.rs/x", "d"] {
                    let text = fs::read_to_string(repo.join(path)).unwrap();
                    assert_eq!(text, "operator\n", "{setup}");
                }
            }
        }
    }

    #[test]
    fn test_force_merge_stashes_a_staged_edit_when_the_branches_diverged() {
        let (_dir, repo, branch) = init_repo_with_branch();
        fs::write(repo.join("more.rs"), "// main\n").unwrap();
        run(&repo, &["add", "more.rs"]);
        run(&repo, &["commit", "-q", "-m", "main: diverge"]);
        fs::write(repo.join("foo.rs"), "// staged\n").unwrap();
        run(&repo, &["add", "foo.rs"]);

        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        let sha = result.stash_ref.expect("an entry");
        assert_eq!(
            run(&repo, &["show", &format!("{sha}:foo.rs")]),
            "// staged\n"
        );
    }

    #[test]
    fn test_a_merge_forbidden_by_ff_only_resets_nothing() {
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["config", "merge.ff", "only"]);
        assert!(merge_start(&repo, &branch, &[]).unwrap() == MergeStart::FastForward);
        fs::write(repo.join("more.rs"), "// main\n").unwrap();
        run(&repo, &["add", "."]);
        run(&repo, &["commit", "-q", "-m", "main: diverge"]);
        fs::write(repo.join("new.rs"), "// staged\n").unwrap();
        run(&repo, &["add", "."]);
        fs::remove_file(repo.join("bar.rs")).unwrap();
        fs::create_dir(repo.join("bar.rs")).unwrap();
        fs::write(repo.join("bar.rs/x"), "operator\n").unwrap();

        merge_worktree(&repo, &branch, "main").expect_err("git refuses");
        let err = merge_worktree_force(&repo, &branch, "main").expect_err("git refuses");
        assert!(err.contains("Force-merge failed"), "{err}");
        assert!(run(&repo, &["stash", "list"]).is_empty());
        assert!(repo.join("bar.rs/x").exists());
    }

    #[test]
    fn test_premerge_asks_what_stands_where_a_submodule_comes_back() {
        for in_its_parent in [false, true] {
            let (_dir, repo, branch) = init_repo_with_branch();
            let head = run(&repo, &["rev-parse", "HEAD"]);
            let entry = format!("160000,{},q/sm", head.trim());
            run(&repo, &["update-index", "--add", "--cacheinfo", &entry]);
            run(&repo, &["commit", "-q", "-m", "main: a submodule"]);
            run(&repo, &["config", "merge.autostash", "true"]);
            fs::write(repo.join("bar.rs"), "// to autostash\n").unwrap();
            run(&repo, &["rm", "-q", "--cached", "q/sm"]);
            let _ = fs::remove_dir_all(repo.join("q"));
            let (file, expected) = if in_its_parent {
                (repo.join("q"), vec!["q".to_string()])
            } else {
                fs::create_dir_all(repo.join("q/sm")).unwrap();
                (repo.join("q/sm/x"), vec![])
            };
            fs::write(&file, "operator\n").unwrap();

            let found = untracked_in_the_way(&repo, &branch).expect("premerge");
            assert_eq!(found, expected);
        }
    }

    /// Both sides record a submodule at `at`, which is not checked out; the
    /// branch changes only foo.rs.
    fn init_repo_with_submodule_on_both_sides(at: &str) -> (TempDir, PathBuf, String) {
        let (dir, repo, branch) = init_repo_with_branch();
        let head = run(&repo, &["rev-parse", "HEAD"]);
        let entry = format!("160000,{},{at}", head.trim());
        run(&repo, &["update-index", "--add", "--cacheinfo", &entry]);
        run(&repo, &["commit", "-q", "-m", "main: a submodule"]);
        run(&repo, &["checkout", "-q", "-B", &branch]);
        fs::write(repo.join("foo.rs"), "// branch\n").unwrap();
        run(&repo, &["commit", "-q", "-m", "branch", "foo.rs"]);
        run(&repo, &["checkout", "-q", "main"]);
        (dir, repo, branch)
    }

    /// In a fast-forward, git neither autostashes a submodule nor resets for one.
    #[test]
    fn test_a_removed_submodule_alone_is_nothing_to_autostash() {
        for (removal_staged, edit) in [
            (false, "none"),
            (false, "on disk"),
            (true, "none"),
            (true, "staged"),
        ] {
            let (_dir, repo, branch) = init_repo_with_submodule_on_both_sides("q/sm");
            run(&repo, &["config", "merge.autostash", "true"]);
            let _ = fs::remove_dir_all(repo.join("q"));
            fs::write(repo.join("q"), "operator\n").unwrap();
            if removal_staged {
                run(&repo, &["rm", "-q", "--cached", "q/sm"]);
            }
            let edited = edit != "none";
            if edited {
                fs::write(repo.join("bar.rs"), "// edited\n").unwrap();
            }
            if edit == "staged" {
                run(&repo, &["add", "bar.rs"]);
            }

            let merged = merge_worktree(&repo, &branch, "main").expect("merge");
            assert_eq!(merged.blocked.is_some(), edited, "{merged:?}");
            assert_eq!(merged.success, !edited, "{merged:?}");
            assert_eq!(fs::read_to_string(repo.join("q")).unwrap(), "operator\n");
        }
    }

    #[test]
    fn test_force_merge_goes_on_beside_a_staged_submodule_git_ignores() {
        let (_dir, repo, branch) = init_repo_with_staged_submodule();
        fs::write(repo.join("foo.rs"), "// operator edit\n").unwrap();

        let err = assert_force_refused_twice(&repo, &branch);
        assert!(err.ends_with(": sm"), "{err}");
        run(&repo, &["config", "diff.ignoreSubmodules", "all"]);
        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
    }

    #[test]
    fn test_autostash_keeps_a_staged_file_where_a_file_comes_back() {
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["config", "merge.autostash", "true"]);
        fs::remove_file(repo.join("bar.rs")).unwrap();
        fs::create_dir(repo.join("bar.rs")).unwrap();
        fs::write(repo.join("bar.rs/x"), "operator\n").unwrap();
        run(&repo, &["add", "-A"]);

        let merged = merge_worktree(&repo, &branch, "main").expect("merge");
        assert!(merged.success, "{merged:?}");
        let text = fs::read_to_string(repo.join("bar.rs/x")).unwrap();
        assert_eq!(text, "operator\n");
    }

    #[test]
    fn test_an_unfinished_rebase_is_not_called_git_am() {
        let (_dir, repo, _) = init_repo_with_branch();
        fs::create_dir(repo.join(".git/rebase-apply")).unwrap();
        let err = refuse_unresolved_merge(&repo).unwrap_err();
        assert!(err.contains("git am --continue"), "{err}");
        fs::write(repo.join(".git/rebase-apply/rebasing"), "").unwrap();
        let err = refuse_unresolved_merge(&repo).unwrap_err();
        assert!(err.contains("git rebase --continue"), "{err}");
        assert!(!err.contains("git am"), "{err}");

        fs::remove_dir_all(repo.join(".git/rebase-apply")).unwrap();
        fs::create_dir(repo.join(".git/rebase-merge")).unwrap();
        let err = refuse_unresolved_merge(&repo).unwrap_err();
        assert!(err.contains("git rebase --quit"), "{err}");
    }

    #[test]
    fn test_premerge_leaves_a_file_only_taken_out_of_the_index() {
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["config", "merge.autostash", "true"]);
        run(&repo, &["rm", "-q", "--cached", "bar.rs"]);
        let found = compute_premerge_conflicts(&repo, &branch, true).expect("premerge");
        assert!(found.is_empty(), "{found:?}");
    }

    #[cfg(unix)]
    #[test]
    fn test_force_merge_refuses_a_link_that_is_none_any_more() {
        use std::os::unix::fs::symlink;
        for now in ["file", "nothing", "another link"] {
            let (_dir, repo, _) = init_repo_with_branch();
            let link = repo.join("link");
            symlink("foo.rs", &link).unwrap();
            run(&repo, &["add", "link"]);
            run(&repo, &["commit", "-q", "-m", "main: a link"]);
            run(&repo, &["checkout", "-q", "-b", "moves"]);
            fs::remove_file(&link).unwrap();
            symlink("bar.rs", &link).unwrap();
            run(&repo, &["commit", "-q", "-am", "move the link"]);
            run(&repo, &["checkout", "-q", "main"]);
            fs::remove_file(&link).unwrap();
            match now {
                "file" => fs::write(&link, "operator\n").unwrap(),
                "another link" => symlink("elsewhere", &link).unwrap(),
                _ => {}
            }

            if now == "another link" {
                let result = merge_worktree_force(&repo, "moves", "main").expect("force-merge");
                assert!(result.merge.success, "{result:?}");
            } else {
                let err = assert_force_refused_twice(&repo, "moves");
                assert!(
                    err.contains("link is committed as a symbolic link"),
                    "{err}"
                );
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_a_nested_submodule_whose_name_is_not_utf8_is_asked_too() {
        use std::os::unix::ffi::OsStrExt;
        let dir = TempDir::new().expect("tempdir");
        let sm = dir.path().join("sm");
        let nested = sm.join(std::ffi::OsStr::from_bytes(b"n\xe9"));
        fs::create_dir_all(&nested).unwrap();
        let separate = format!("--separate-git-dir={}", dir.path().join("sm.git").display());
        run(&sm, &["init", "-q", &separate]);
        run(&nested, &["init", "-q"]);
        for repo in [&nested, &sm] {
            run(repo, &["config", "user.email", "test@example.com"]);
            run(repo, &["config", "user.name", "Test User"]);
            run(repo, &["config", "commit.gpgsign", "false"]);
            run(repo, &["add", "-A"]);
            run(repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        }
        assert!(run(&sm, &["status", "--porcelain", "--ignored"]).is_empty());
        // The nested one keeps its own repository, which would go with it.
        assert!(submodule_has_local_changes(&sm).unwrap());
    }

    #[test]
    fn test_start_merge_with_conflicts_reports_a_merge_git_refused() {
        let (_dir, repo, branch) = init_repo_with_branch();
        fs::write(repo.join("foo.rs"), "// operator edit\n").unwrap();
        let err = start_merge_with_conflicts(&repo, &branch).unwrap_err();
        assert!(err.contains("Merge failed"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_merges_keep_an_ignored_file_whose_name_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let (_dir, repo, _) = init_repo_with_branch();
        let file = repo.join(std::ffi::OsStr::from_bytes(b"caf\xe9.env"));
        run(&repo, &["checkout", "-q", "-b", "latin"]);
        fs::write(&file, "branch\n").unwrap();
        run(&repo, &["add", "-A"]);
        run(&repo, &["commit", "-q", "-m", "latin: add"]);
        run(&repo, &["checkout", "-q", "main"]);
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::write(repo.join(".git/info/exclude"), "*.env\n").unwrap();
        fs::write(&file, "operator secret\n").unwrap();

        let plain = merge_worktree(&repo, "latin", "main").expect("blocked, not an error");
        assert!(plain.blocked.is_some(), "{plain:?}");
        let err = assert_force_refused_twice(&repo, "latin");
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "operator secret\n");

        // Without a local file in the way, the same branch merges.
        fs::remove_file(&file).unwrap();
        let merged = merge_worktree(&repo, "latin", "main").expect("merge");
        assert!(merged.success, "{merged:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_a_rename_to_a_name_that_is_not_utf8_gets_no_command() {
        use std::os::unix::ffi::OsStrExt;
        let (_dir, repo, branch) = init_repo_with_branch();
        let to = repo.join(std::ffi::OsStr::from_bytes(b"caf\xe9.rs"));
        fs::rename(repo.join("foo.rs"), &to).unwrap();
        run(&repo, &["add", "-A"]);

        let err = assert_force_refused_twice(&repo, &branch);
        assert!(err.contains("staged rename of foo.rs"), "{err}");
        assert!(!err.contains("git restore"), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_force_merge_refuses_a_name_that_is_not_utf8() {
        use std::os::unix::ffi::OsStrExt;
        let (_dir, repo, _) = init_repo_with_branch();
        let file = repo.join(std::ffi::OsStr::from_bytes(b"caf\xe9.rs"));
        fs::write(&file, "// main\n").unwrap();
        run(&repo, &["add", "-A"]);
        run(&repo, &["commit", "-q", "-m", "main: add"]);
        run(&repo, &["checkout", "-q", "-b", "latin"]);
        fs::write(&file, "// branch\n").unwrap();
        fs::write(repo.join("foo.rs"), "// branch\n").unwrap();
        run(&repo, &["commit", "-q", "-am", "latin: change"]);
        run(&repo, &["checkout", "-q", "main"]);
        fs::write(&file, "// operator edit\n").unwrap();
        fs::write(repo.join("foo.rs"), "// operator edit\n").unwrap();

        let err = assert_force_refused_twice(&repo, "latin");
        assert!(err.contains("not valid UTF-8"), "{err}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "// operator edit\n");
    }

    #[cfg(unix)]
    #[test]
    fn test_a_merge_commit_refused_by_a_hook_is_reported_as_open() {
        use std::os::unix::fs::PermissionsExt;
        for merge in ["plain", "force", "start"] {
            let (_dir, repo, branch) = init_repo_with_branch();
            fs::write(repo.join("more.rs"), "// main\n").unwrap();
            run(&repo, &["add", "more.rs"]);
            run(&repo, &["commit", "-q", "-m", "main: diverge"]);
            let hooks = repo.join(".git/test-hooks");
            fs::create_dir(&hooks).unwrap();
            fs::write(hooks.join("commit-msg"), "#!/bin/sh\nexit 1\n").unwrap();
            fs::set_permissions(hooks.join("commit-msg"), fs::Permissions::from_mode(0o755))
                .unwrap();
            run(
                &repo,
                &["config", "core.hooksPath", hooks.to_str().unwrap()],
            );

            let err = match merge {
                "plain" => merge_worktree(&repo, &branch, "main").map(drop),
                "force" => merge_worktree_force(&repo, &branch, "main").map(drop),
                _ => start_merge_with_conflicts(&repo, &branch).map(drop),
            }
            .expect_err("the hook refuses");
            assert!(err.contains("still in progress"), "{err}");
            // Without the setting the abort can discard submodule edits.
            assert!(
                err.contains("-c submodule.recurse=false merge --abort"),
                "{err}"
            );
            assert!(repo.join(".git/MERGE_HEAD").exists());
        }
    }

    #[test]
    fn test_force_merge_still_stashes_a_staged_delete_with_a_new_file_in_its_place() {
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["rm", "-q", "foo.rs"]);
        fs::write(repo.join("foo.rs"), "// written anew\n").unwrap();

        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        assert!(result.stash_ref.is_some());
        assert_eq!(
            fs::read_to_string(repo.join("foo.rs")).unwrap(),
            "// branch version of foo\n"
        );
        let saved = ["refs/stash:foo.rs", "refs/stash^3:foo.rs"]
            .iter()
            .any(|at| run_git_command(&repo, &["show", at]).is_ok_and(|c| c.contains("anew")));
        assert!(saved, "the entry must hold the new file");
    }

    #[test]
    fn test_force_merge_goes_on_when_a_failed_push_saved_everything() {
        // `stash push` exits 1 in both states, after its entry is complete.
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["rm", "-q", "--cached", "foo.rs"]);
        let result = merge_worktree_force(&repo, &branch, "main").expect("untracked");
        assert!(result.merge.success, "{result:?}");
        assert!(result.stash_ref.is_some());

        let (_dir, repo, branch) = init_repo_with_branch();
        fs::write(repo.join("foo.rs"), "// staged only\n").unwrap();
        run(&repo, &["add", "foo.rs"]);
        fs::write(repo.join("foo.rs"), "// main version of foo\n").unwrap();
        let result = merge_worktree_force(&repo, &branch, "main").expect("staged only");
        assert!(result.merge.success, "{result:?}");
        let sha = result.stash_ref.expect("an entry");
        assert_eq!(
            run(&repo, &["show", &format!("{sha}^2:foo.rs")]),
            "// staged only\n"
        );
    }

    #[test]
    fn test_parse_dirty_paths_type_change() {
        let dirty = parse_dirty_paths(" T a\0T  b\0", false);
        assert!(dirty.contains("a") && dirty.contains("b"), "{dirty:?}");
    }

    #[cfg(unix)]
    #[test]
    fn test_force_merge_stashes_a_file_replaced_by_a_symlink() {
        let (_dir, repo, branch) = init_repo_with_branch();
        fs::remove_file(repo.join("foo.rs")).unwrap();
        std::os::unix::fs::symlink("bar.rs", repo.join("foo.rs")).unwrap();

        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        let sha = result.stash_ref.expect("the symlink must be saved");
        assert_eq!(run(&repo, &["show", &format!("{sha}:foo.rs")]), "bar.rs");
    }

    #[test]
    fn test_force_merge_stashes_a_tracked_file_beside_a_nested_repository() {
        let (_dir, repo, branch) = init_repo_with_file_in_directory();
        run(&repo.join("d"), &["init", "-q"]);
        fs::write(repo.join("d/foo.rs"), "// operator edit\n").unwrap();

        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        let sha = result.stash_ref.expect("an entry");
        assert_eq!(
            run(&repo, &["show", &format!("{sha}:d/foo.rs")]),
            "// operator edit\n"
        );
        assert!(repo.join("d/.git").exists());
    }

    /// main records the submodule `sm` at one commit. The branch `bumps` records
    /// a second one and changes foo.rs. `sm` is clean at main's commit, with its
    /// repository where `git submodule` keeps it.
    fn init_repo_with_moved_submodule() -> (TempDir, PathBuf, String) {
        let (dir, path, _) = init_repo_with_branch();
        let sm = path.join("sm");
        fs::create_dir(&sm).unwrap();
        fs::create_dir_all(path.join(".git/modules")).unwrap();
        let git_dir = path.join(".git/modules/sm");
        let separate = format!("--separate-git-dir={}", git_dir.display());
        run(&sm, &["init", "-q", &separate]);
        for (key, value) in [
            ("user.email", "test@example.com"),
            ("user.name", "Test User"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
            ("core.worktree", "../../../sm"),
        ] {
            run(&sm, &["config", key, value]);
        }
        fs::write(sm.join("f"), "one\n").unwrap();
        run(&sm, &["add", "f"]);
        run(&sm, &["commit", "-q", "-m", "one"]);
        let one = run(&sm, &["rev-parse", "HEAD"]).trim().to_string();
        fs::write(sm.join("f"), "two\n").unwrap();
        run(&sm, &["commit", "-q", "-am", "two"]);
        let two = run(&sm, &["rev-parse", "HEAD"]).trim().to_string();
        run(&sm, &["checkout", "-q", "--detach", &one]);

        fs::write(
            path.join(".gitmodules"),
            "[submodule \"sm\"]\n\tpath = sm\n\turl = ./sm-origin\n",
        )
        .unwrap();
        run(&path, &["config", "submodule.sm.url", "./sm-origin"]);
        run(&path, &["config", "submodule.sm.active", "true"]);
        run(&path, &["add", ".gitmodules"]);
        let entry = format!("160000,{one},sm");
        run(&path, &["update-index", "--add", "--cacheinfo", &entry]);
        run(&path, &["commit", "-q", "-m", "submodule"]);

        run(&path, &["checkout", "-q", "-b", "bumps"]);
        let entry = format!("160000,{two},sm");
        run(&path, &["update-index", "--cacheinfo", &entry]);
        fs::write(path.join("foo.rs"), "// branch version of foo\n").unwrap();
        run(&path, &["add", "foo.rs"]);
        run(&path, &["commit", "-q", "-m", "bumps: move sm, change foo"]);
        run(&path, &["checkout", "-q", "main"]);
        assert_eq!(run(&path, &["status", "--porcelain"]), "");
        (dir, path, "bumps".to_string())
    }

    #[test]
    fn test_merges_leave_an_edited_submodule_alone() {
        for (force, hidden) in [(false, false), (true, false), (false, true), (true, true)] {
            let (_dir, repo, branch) = init_repo_with_moved_submodule();
            if hidden {
                run(&repo, &["config", "diff.ignoreSubmodules", "all"]);
            }
            fs::write(repo.join("sm/f"), "operator edit\n").unwrap();

            let merged = if force {
                let result = merge_worktree_force(&repo, &branch, "main").expect("force");
                assert_eq!(result.stash_ref, None);
                result.merge
            } else {
                merge_worktree(&repo, &branch, "main").expect("merge")
            };
            assert!(merged.success, "force={force}: {merged:?}");
            assert_eq!(
                fs::read_to_string(repo.join("sm/f")).unwrap(),
                "operator edit\n"
            );
            assert_eq!(run(&repo, &["stash", "list"]), "");
        }
    }

    #[test]
    fn test_force_merge_goes_on_without_the_submodule_directory() {
        let (_dir, repo, branch) = init_repo_with_moved_submodule();
        fs::rename(repo.join("sm"), repo.join(".git/sm.aside")).unwrap();
        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        assert_eq!(result.stash_ref, None);
    }

    #[test]
    fn test_premerge_conflicts_see_a_file_where_a_hidden_submodule_arrives() {
        let (_dir, repo, branch) = init_repo_with_moved_submodule();
        run(&repo, &["config", "diff.ignoreSubmodules", "all"]);
        fs::rename(repo.join("sm"), repo.join(".git/sm.aside")).unwrap();
        run(&repo, &["checkout", "-q", "--detach", "main~1"]);
        fs::create_dir_all(repo.join(".git/info")).unwrap();
        fs::write(repo.join(".git/info/exclude"), "sm\n").unwrap();
        fs::write(repo.join("sm"), "ignored operator file\n").unwrap();
        assert_eq!(
            compute_premerge_conflicts(&repo, &branch, true).expect("conflicts"),
            vec!["sm".to_string()]
        );
    }

    #[test]
    fn test_force_merge_refuses_a_submodule_staged_over_a_file() {
        let (_dir, repo, branch) = init_repo_with_branch();
        let head = run(&repo, &["rev-parse", "HEAD"]);
        let entry = format!("160000,{},foo.rs", head.trim());
        run(&repo, &["update-index", "--cacheinfo", &entry]);
        let err = assert_force_refused_twice(&repo, &branch);
        assert!(err.contains("holds a submodule"), "{err}");
    }

    #[test]
    fn test_merges_leave_another_submodule_checkout_alone() {
        for force in [false, true] {
            let (_dir, repo, branch) = init_repo_with_moved_submodule();
            let sm = repo.join("sm");
            run(&sm, &["commit", "-q", "--allow-empty", "-m", "operator"]);
            let mine = run(&sm, &["rev-parse", "HEAD"]);

            let merged = if force {
                let result = merge_worktree_force(&repo, &branch, "main").expect("force");
                assert_eq!(result.stash_ref, None);
                result.merge
            } else {
                merge_worktree(&repo, &branch, "main").expect("merge")
            };
            assert!(merged.success, "force={force}: {merged:?}");
            assert_eq!(run(&sm, &["rev-parse", "HEAD"]), mine);
            assert_eq!(run(&repo, &["stash", "list"]), "");
        }
    }

    #[test]
    fn test_force_merge_stashes_only_the_file_beside_an_edited_submodule() {
        let (_dir, repo, branch) = init_repo_with_moved_submodule();
        fs::write(repo.join("sm/f"), "operator edit\n").unwrap();
        fs::write(repo.join("foo.rs"), "// operator edit\n").unwrap();

        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        assert_eq!(result.stashed_files, vec!["foo.rs".to_string()]);
        assert!(result.stash_ref.is_some());
        assert_eq!(
            fs::read_to_string(repo.join("sm/f")).unwrap(),
            "operator edit\n"
        );
    }

    #[test]
    fn test_force_merge_refuses_a_staged_submodule_pointer() {
        for (edited_since, hidden) in [(false, false), (true, false), (true, true)] {
            let (_dir, repo, branch) = init_repo_with_moved_submodule();
            let sm = repo.join("sm");
            run(&sm, &["commit", "-q", "--allow-empty", "-m", "operator"]);
            run(&repo, &["add", "sm"]);
            if edited_since {
                fs::write(sm.join("f"), "operator edit\n").unwrap();
            }
            if hidden {
                run(&repo, &["config", "diff.ignoreSubmodules", "all"]);
            }
            fs::write(repo.join("foo.rs"), "// operator edit\n").unwrap();

            let err = assert_force_refused_twice(&repo, &branch);
            assert!(err.contains("nested git repository"), "{err}");
            assert!(err.contains("Commit or unstage"), "{err}");
            assert_eq!(
                fs::read_to_string(repo.join("foo.rs")).unwrap(),
                "// operator edit\n"
            );
        }
    }

    #[test]
    fn test_force_merge_refuses_a_submodule_taken_out_of_the_index() {
        for state in ["file", "staged file", "empty directory"] {
            let (_dir, repo, branch) = init_repo_with_moved_submodule();
            let sm = repo.join("sm");
            run(&repo, &["rm", "-q", "--cached", "sm"]);
            fs::rename(&sm, repo.join(".git/sm.aside")).unwrap();
            if state == "empty directory" {
                fs::create_dir(&sm).unwrap();
            } else {
                fs::write(&sm, "operator file\n").unwrap();
            }
            if state == "staged file" {
                run(&repo, &["add", "sm"]);
            }

            let err = assert_force_refused_twice(&repo, &branch);
            assert!(err.contains("nested git repository"), "{state}: {err}");
            if state != "empty directory" {
                assert_eq!(fs::read_to_string(&sm).unwrap(), "operator file\n");
            }
        }
    }

    #[test]
    fn test_merges_keep_the_operators_file_where_a_submodule_was() {
        // The settings hide every submodule change from a plain diff or status.
        for hide in [
            None,
            Some("submodule.sm.ignore"),
            Some("diff.ignoreSubmodules"),
        ] {
            let (_dir, repo, branch) = init_repo_with_moved_submodule();
            if let Some(key) = hide {
                run(&repo, &["config", key, "all"]);
            }
            let sm = repo.join("sm");
            fs::rename(&sm, repo.join(".git/sm.aside")).unwrap();
            fs::write(&sm, "operator file\n").unwrap();

            let plain = merge_worktree(&repo, &branch, "main").expect("blocked, not an error");
            let blocked = plain.blocked.expect("blocked");
            assert_eq!(blocked.conflicting_files, vec!["sm".to_string()]);
            assert_eq!(fs::read_to_string(&sm).unwrap(), "operator file\n");

            let err = assert_force_refused_twice(&repo, &branch);
            assert!(err.contains("nested git repository"), "{hide:?}: {err}");
            assert_eq!(fs::read_to_string(&sm).unwrap(), "operator file\n");
        }
    }

    #[test]
    fn test_conflicting_merges_abort_over_an_edited_submodule_with_recurse_on() {
        for force in [false, true] {
            let (_dir, repo, branch) = init_repo_with_moved_submodule();
            fs::write(repo.join("foo.rs"), "// main diverged\n").unwrap();
            run(&repo, &["commit", "-q", "-am", "main: change foo"]);
            run(&repo, &["config", "submodule.recurse", "true"]);
            fs::write(repo.join("sm/f"), "operator edit\n").unwrap();

            let merged = if force {
                merge_worktree_force(&repo, &branch, "main")
                    .expect("force")
                    .merge
            } else {
                merge_worktree(&repo, &branch, "main").expect("merge")
            };
            assert_eq!(merged.conflicts, vec!["foo.rs".to_string()]);
            assert!(!repo.join(".git/MERGE_HEAD").exists(), "force={force}");
            assert_eq!(
                fs::read_to_string(repo.join("foo.rs")).unwrap(),
                "// main diverged\n"
            );
            assert_eq!(
                fs::read_to_string(repo.join("sm/f")).unwrap(),
                "operator edit\n"
            );
        }
    }

    /// The guard does not see the edit to an assume-unchanged file. Git refuses
    /// the merge for it and resets the tree, which loses that edit.
    #[test]
    fn test_a_refused_merge_keeps_an_edited_submodule_with_recurse_on() {
        for force in [false, true] {
            let (_dir, repo, branch) = init_repo_with_moved_submodule();
            fs::write(repo.join("bar.rs"), "// main diverged\n").unwrap();
            run(&repo, &["commit", "-q", "-am", "main: change bar"]);
            run(&repo, &["config", "submodule.recurse", "true"]);
            run(&repo, &["update-index", "--assume-unchanged", "foo.rs"]);
            fs::write(repo.join("foo.rs"), "// hidden edit\n").unwrap();
            fs::write(repo.join("sm/f"), "operator edit\n").unwrap();

            let err = if force {
                merge_worktree_force(&repo, &branch, "main").expect_err("force")
            } else {
                merge_worktree(&repo, &branch, "main").expect_err("plain")
            };
            assert!(err.contains("foo.rs"), "{err}");
            assert_eq!(
                fs::read_to_string(repo.join("sm/f")).unwrap(),
                "operator edit\n"
            );
        }
    }

    /// Both sides record a submodule at `sm`, the branches have diverged, and
    /// another commit for `sm` is staged.
    fn init_repo_with_staged_submodule() -> (TempDir, PathBuf, String) {
        let (dir, repo, branch) = init_repo_with_submodule_on_both_sides("sm");
        fs::write(repo.join("more.rs"), "// main\n").unwrap();
        run(&repo, &["add", "more.rs"]);
        run(&repo, &["commit", "-q", "-m", "main: diverge"]);
        let head = run(&repo, &["rev-parse", "HEAD"]);
        let entry = format!("160000,{},sm", head.trim());
        run(&repo, &["update-index", "--cacheinfo", &entry]);
        (dir, repo, branch)
    }

    #[test]
    fn test_merges_refuse_and_keep_a_staged_submodule() {
        let (_dir, repo, branch) = init_repo_with_staged_submodule();
        let before = snapshot(&repo);
        for err in [
            merge_worktree(&repo, &branch, "main").expect_err("plain"),
            merge_worktree_force(&repo, &branch, "main").expect_err("force"),
            start_merge_with_conflicts(&repo, &branch).expect_err("for the AI"),
        ] {
            assert!(err.ends_with(": sm"), "{err}");
            assert_eq!(snapshot(&repo), before);
            let staged = run(&repo, &["diff", "--cached", "--name-only"]);
            assert_eq!(staged, "sm\n");
        }
    }

    #[test]
    fn test_force_merge_counts_what_is_left_to_autostash() {
        let (_dir, repo, branch) = init_repo_with_staged_submodule();
        run(&repo, &["config", "merge.autostash", "true"]);
        fs::write(repo.join("foo.rs"), "// operator edit\n").unwrap();
        let err = assert_force_refused_twice(&repo, &branch);
        assert!(err.ends_with(": sm"), "{err}");
    }

    #[test]
    fn test_force_merge_leaves_a_directory_the_merge_does_not_touch() {
        let (_dir, repo, branch) = init_repo_with_branch();
        fs::write(repo.join("more.rs"), "// main\n").unwrap();
        run(&repo, &["add", "more.rs"]);
        run(&repo, &["commit", "-q", "-m", "main: diverge"]);
        fs::write(repo.join("foo.rs"), "// staged\n").unwrap();
        run(&repo, &["add", "foo.rs"]);
        fs::remove_file(repo.join("bar.rs")).unwrap();
        fs::create_dir_all(repo.join("bar.rs/empty")).unwrap();
        fs::write(repo.join("bar.rs/x"), "operator\n").unwrap();

        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
        assert!(repo.join("bar.rs/empty").is_dir());
        let text = fs::read_to_string(repo.join("bar.rs/x")).unwrap();
        assert_eq!(text, "operator\n");
    }

    #[test]
    fn test_a_failed_abort_is_reported_as_a_merge_in_progress() {
        // With no merge to abort, `git merge --abort` fails.
        let (_dir, repo, _) = init_repo_with_branch();
        let err = abort_conflicted_merge(&repo, &["foo.rs".to_string()], Some("abc123"))
            .expect_err("git has nothing to abort");
        assert!(err.contains("still in progress"), "{err}");
        assert!(err.contains("foo.rs"), "{err}");
        assert!(err.contains("git stash apply abc123"), "{err}");
        assert!(err.contains("abc123^2:<path>"), "{err}");
    }

    #[test]
    fn test_merges_refuse_and_keep_an_unfinished_operation() {
        for (operation, marker, says) in [
            ("cherry-pick", "CHERRY_PICK_HEAD", "a cherry-pick is not"),
            ("revert", "REVERT_HEAD", "a revert is not"),
            ("am", "rebase-apply", "`git am`"),
            ("cherry-pick -n", "sequencer", "several commits"),
        ] {
            // feat-x changes foo.rs, the file the operator has just resolved.
            let (dir, repo, branch) = init_repo_with_branch();
            run(&repo, &["checkout", "-q", "-b", "other"]);
            for (file, text) in [("foo.rs", "// other\n"), ("more.rs", "// more\n")] {
                fs::write(repo.join(file), text).unwrap();
                run(&repo, &["add", file]);
                run(&repo, &["commit", "-q", "-m", file]);
            }
            run(&repo, &["checkout", "-q", "main"]);
            for text in ["// ours 1\n", "// ours 2\n"] {
                fs::write(repo.join("foo.rs"), text).unwrap();
                run(&repo, &["commit", "-q", "-am", text]);
            }
            let patch = dir.path().join(".git/other.patch");
            let args = match operation {
                "cherry-pick" => vec!["cherry-pick", "other~1"],
                "revert" => vec!["revert", "--no-edit", "HEAD~1"],
                "am" => {
                    let text = run(&repo, &["format-patch", "-1", "--stdout", "other~1"]);
                    fs::write(&patch, text).unwrap();
                    vec!["am", "-3", ".git/other.patch"]
                }
                _ => vec!["cherry-pick", "-n", "other~1", "other"],
            };
            assert!(run_git_command(&repo, &args).is_err(), "{operation}");
            fs::write(repo.join("foo.rs"), "// resolved by hand\n").unwrap();
            run(&repo, &["add", "foo.rs"]);
            assert!(read_unmerged_paths(&repo).unwrap().is_empty());
            let before = snapshot(&repo);

            for err in [
                merge_worktree(&repo, &branch, "main").expect_err("must refuse"),
                merge_worktree_force(&repo, &branch, "main").expect_err("must refuse"),
                start_merge_with_conflicts(&repo, &branch).expect_err("must refuse"),
            ] {
                assert!(err.contains("merge NOT attempted"), "{operation}: {err}");
                assert!(err.contains(says), "{operation}: {err}");
            }
            assert_eq!(snapshot(&repo), before, "{operation}");
            assert_eq!(before[3], "", "{operation}");
            assert!(repo.join(".git").join(marker).exists(), "{operation}");
            assert_eq!(
                fs::read_to_string(repo.join("foo.rs")).unwrap(),
                "// resolved by hand\n"
            );
        }
    }

    #[test]
    fn test_force_merge_goes_on_past_a_sequencer_left_after_the_commit() {
        // Git keeps `sequencer` when the resolution of `cherry-pick -n A B` is
        // committed by hand. Nothing is left that a merge could harm.
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["checkout", "-q", "-b", "other"]);
        for (file, text) in [("bar.rs", "// other\n"), ("more.rs", "// more\n")] {
            fs::write(repo.join(file), text).unwrap();
            run(&repo, &["add", file]);
            run(&repo, &["commit", "-q", "-m", file]);
        }
        run(&repo, &["checkout", "-q", "main"]);
        fs::write(repo.join("bar.rs"), "// ours\n").unwrap();
        run(&repo, &["commit", "-q", "-am", "main: change bar"]);
        assert!(run_git_command(&repo, &["cherry-pick", "-n", "other~1", "other"]).is_err());
        fs::write(repo.join("bar.rs"), "// resolved by hand\n").unwrap();
        run(&repo, &["commit", "-q", "-am", "resolved"]);
        assert!(repo.join(".git/sequencer").exists(), "the fixture's point");

        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
    }

    #[test]
    fn test_merges_from_a_subdirectory_see_the_whole_tree_under_diff_relative() {
        for force in [false, true] {
            let (_dir, repo, branch) = init_repo_with_branch();
            fs::create_dir(repo.join("d")).unwrap();
            fs::write(repo.join("d/other.rs"), "// other\n").unwrap();
            fs::write(repo.join("foo.rs"), "// main diverged\n").unwrap();
            run(&repo, &["add", "."]);
            run(&repo, &["commit", "-q", "-m", "main: diverge"]);
            run(&repo, &["config", "diff.relative", "true"]);

            let merged = if force {
                merge_worktree_force(&repo.join("d"), &branch, "main")
                    .expect("force")
                    .merge
            } else {
                merge_worktree(&repo.join("d"), &branch, "main").expect("merge")
            };
            assert_eq!(merged.conflicts, vec!["foo.rs".to_string()]);
            assert!(!repo.join(".git/MERGE_HEAD").exists(), "force={force}");

            fs::write(repo.join("foo.rs"), "// operator edit\n").unwrap();
            let blocked = merge_worktree(&repo.join("d"), &branch, "main")
                .expect("blocked, not an error")
                .blocked
                .expect("blocked");
            assert_eq!(blocked.conflicting_files, vec!["foo.rs".to_string()]);

            run(&repo, &["checkout", "-q", "--", "foo.rs"]);
            let left = start_merge_with_conflicts(&repo.join("d"), &branch).expect("conflicts");
            assert_eq!(left.conflicts, vec!["foo.rs".to_string()]);
        }
    }

    #[test]
    fn test_force_merge_goes_on_during_a_bisect() {
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["bisect", "start"]);
        let result = merge_worktree_force(&repo, &branch, "main").expect("force-merge");
        assert!(result.merge.success, "{result:?}");
    }

    #[test]
    fn test_force_merge_refused_after_stash_names_the_stash() {
        // Diverged branches, an overlapping edit (stashed), and a setting that
        // makes git refuse the merge with no unmerged paths.
        let (_dir, repo, branch) = init_repo_with_branch();
        fs::write(repo.join("extra.rs"), "// main only\n").unwrap();
        run(&repo, &["add", "extra.rs"]);
        run(&repo, &["commit", "-q", "-m", "main: diverge"]);
        run(&repo, &["config", "merge.ff", "only"]);
        fs::write(repo.join("foo.rs"), "// operator edit\n").unwrap();

        let err = merge_worktree_force(&repo, &branch, "main").expect_err("git must refuse");
        let sha = run(&repo, &["rev-parse", "refs/stash"]);
        assert!(err.contains(sha.trim()), "error must name the stash: {err}");
        assert_eq!(
            run(&repo, &["show", "refs/stash:foo.rs"]),
            "// operator edit\n"
        );
    }

    #[test]
    fn test_merges_refuse_and_keep_an_unresolved_merge() {
        // bar.rs is mid-resolution from another merge; feat-x touches only
        // foo.rs, so the overlap guard alone lets the merge through and its
        // conflict arm would `merge --abort` the operator's resolution.
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["checkout", "-q", "-b", "feat-bar"]);
        fs::write(repo.join("bar.rs"), "// theirs\n").unwrap();
        run(&repo, &["commit", "-q", "-am", "feat-bar: change bar"]);
        run(&repo, &["checkout", "-q", "main"]);
        fs::write(repo.join("bar.rs"), "// ours\n").unwrap();
        run(&repo, &["commit", "-q", "-am", "main: change bar"]);
        // feat-x must not differ from main on bar.rs, or the guard would fire.
        run(&repo, &["checkout", "-q", &branch]);
        run(&repo, &["checkout", "-q", "main", "--", "bar.rs"]);
        run(&repo, &["commit", "-q", "-m", "feat-x: same bar"]);
        run(&repo, &["checkout", "-q", "main"]);
        assert!(run_git_command(&repo, &["merge", "feat-bar", "--no-edit"]).is_err());
        fs::write(repo.join("bar.rs"), "// resolved by hand\n").unwrap();
        assert_eq!(
            compute_premerge_conflicts(&repo, &branch, true).expect("conflicts"),
            Vec::<String>::new(),
            "the fixture must get past the overlap guard"
        );

        let err = merge_worktree(&repo, &branch, "main").expect_err("must refuse");
        assert!(err.contains("bar.rs"), "{err}");
        let err = merge_worktree_force(&repo, &branch, "main").expect_err("must refuse");
        assert!(err.contains("bar.rs"), "{err}");
        assert_eq!(
            fs::read_to_string(repo.join("bar.rs")).unwrap(),
            "// resolved by hand\n"
        );
        run(&repo, &["rev-parse", "--verify", "MERGE_HEAD"]);

        // Resolved and staged but not committed: no unmerged path is left, and
        // the merge is still the operator's to conclude.
        run(&repo, &["add", "bar.rs"]);
        for err in [
            merge_worktree(&repo, &branch, "main").expect_err("must refuse"),
            merge_worktree_force(&repo, &branch, "main").expect_err("must refuse"),
        ] {
            assert!(err.contains("not committed yet"), "{err}");
        }
        assert_eq!(run(&repo, &["stash", "list"]), "");
        run(&repo, &["rev-parse", "--verify", "MERGE_HEAD"]);
    }

    #[test]
    fn test_premerge_conflicts_see_source_of_branch_rename() {
        // The branch renames bar.rs -> baz.rs; the operator has an uncommitted
        // edit to bar.rs. With rename detection the incoming diff names only
        // baz.rs, so the overlap was missed.
        let (_dir, repo, _) = init_repo_with_branch();
        run(&repo, &["config", "diff.renames", "true"]);
        run(&repo, &["checkout", "-q", "-b", "feat-mv"]);
        run(&repo, &["mv", "bar.rs", "baz.rs"]);
        run(&repo, &["commit", "-q", "-m", "feat-mv: rename bar"]);
        run(&repo, &["checkout", "-q", "main"]);
        fs::write(repo.join("bar.rs"), "// operator edit\n").unwrap();
        assert_eq!(
            run(&repo, &["diff", "--name-only", "HEAD..feat-mv"]),
            "baz.rs\n"
        );

        let got = compute_premerge_conflicts(&repo, "feat-mv", true).expect("conflicts");
        assert_eq!(got, vec!["bar.rs".to_string()]);
    }

    #[test]
    fn test_force_merge_stashes_untracked_file_in_new_directory() {
        let (_dir, repo, branch) = init_repo_with_adding_branch();
        run(&repo, &["config", "status.showUntrackedFiles", "normal"]);
        fs::create_dir_all(repo.join("newdir")).unwrap();
        fs::write(repo.join("newdir/added.rs"), "// operator scratch\n").unwrap();

        let result = merge_worktree_force(&repo, &branch, "main").expect("merge_worktree_force");
        assert!(result.merge.success, "force-merge must succeed: {result:?}");
        assert_eq!(result.stashed_files, vec!["newdir/added.rs".to_string()]);
        assert_eq!(
            fs::read_to_string(repo.join("newdir/added.rs")).unwrap(),
            "// branch\n"
        );
        let stashed = run(
            &repo,
            &["stash", "show", "--include-untracked", "--name-only"],
        );
        assert!(stashed.contains("newdir/added.rs"), "{stashed}");
    }

    /// A repo whose branch adds `local.cfg`, `gen/out.rs` and `slot`, while the
    /// destination holds ignored local content at each: a file, a file where a
    /// directory is needed, and a directory where a file is needed.
    fn init_repo_with_ignored_files_in_the_way() -> (TempDir, PathBuf, String) {
        let (dir, path, branch) = init_repo_with_branch();
        run(&path, &["checkout", "-q", &branch]);
        fs::create_dir(path.join("gen")).unwrap();
        for f in ["local.cfg", "gen/out.rs", "slot"] {
            fs::write(path.join(f), "// from branch\n").unwrap();
        }
        run(&path, &["add", "."]);
        run(&path, &["commit", "-q", "-m", "add"]);
        run(&path, &["checkout", "-q", "main"]);

        fs::create_dir_all(path.join(".git/info")).unwrap();
        fs::write(
            path.join(".git/info/exclude"),
            "local.cfg\ngen\nslot/\nkeep.ign\n",
        )
        .unwrap();
        fs::write(path.join("local.cfg"), "mine\n").unwrap();
        fs::write(path.join("gen"), "mine\n").unwrap();
        fs::create_dir(path.join("slot")).unwrap();
        fs::write(path.join("slot/inner"), "mine\n").unwrap();
        fs::write(path.join("keep.ign"), "unrelated\n").unwrap();
        (dir, path, branch)
    }

    #[test]
    fn test_merge_is_blocked_by_ignored_files_in_the_way() {
        let (_dir, path, branch) = init_repo_with_ignored_files_in_the_way();

        let result = merge_worktree(&path, &branch, "main").expect("merge_worktree");

        assert!(!result.success);
        assert_eq!(
            result.blocked.expect("blocked").conflicting_files,
            vec!["gen", "local.cfg", "slot"]
        );
        assert_eq!(
            fs::read_to_string(path.join("local.cfg")).unwrap(),
            "mine\n"
        );
    }

    #[test]
    fn test_force_merge_saves_ignored_files_before_overwriting_them() {
        let (_dir, path, branch) = init_repo_with_ignored_files_in_the_way();

        let result = merge_worktree_force(&path, &branch, "main").expect("force merge");

        assert!(result.merge.success, "{}", result.merge.summary);
        let sha = result.stash_ref.expect("stash");
        for saved in ["local.cfg", "gen", "slot/inner"] {
            assert_eq!(run(&path, &["show", &format!("{sha}^3:{saved}")]), "mine\n");
        }
        assert_eq!(
            fs::read_to_string(path.join("keep.ign")).unwrap(),
            "unrelated\n",
            "an ignored file the merge does not write is left alone"
        );
    }

    #[test]
    fn test_premerge_ignores_a_file_the_destination_untracked_and_the_branch_never_touched() {
        let (_dir, path, branch) = init_repo_with_branch();
        // main stops tracking bar.rs and ignores it; feat-x still carries it,
        // unchanged since the fork, so the merge will not write it.
        run(&path, &["rm", "-q", "--cached", "bar.rs"]);
        run(&path, &["commit", "-q", "-m", "untrack bar"]);
        fs::create_dir_all(path.join(".git/info")).unwrap();
        fs::write(path.join(".git/info/exclude"), "bar.rs\n").unwrap();

        let overlap = compute_premerge_conflicts(&path, &branch, true).expect("premerge");

        assert!(overlap.is_empty(), "{overlap:?}");
    }

    #[test]
    fn test_premerge_follows_a_directory_renamed_on_the_destination() {
        let (_dir, path, _) = init_repo_with_branch();
        fs::create_dir(path.join("old")).unwrap();
        fs::write(path.join("old/f"), "// f\n").unwrap();
        run(&path, &["add", "."]);
        run(&path, &["commit", "-q", "-m", "old"]);
        run(&path, &["checkout", "-q", "-b", "adds"]);
        fs::write(path.join("old/x"), "// from branch\n").unwrap();
        run(&path, &["add", "."]);
        run(&path, &["commit", "-q", "-m", "add x"]);
        run(&path, &["checkout", "-q", "main"]);
        run(&path, &["mv", "old", "new"]);
        run(&path, &["commit", "-q", "-m", "rename"]);
        fs::create_dir_all(path.join(".git/info")).unwrap();
        fs::write(path.join(".git/info/exclude"), "new/x\n").unwrap();
        fs::write(path.join("new/x"), "mine\n").unwrap();

        let overlap = compute_premerge_conflicts(&path, "adds", true).expect("premerge");

        assert_eq!(overlap, vec!["new/x"]);
    }

    #[test]
    fn test_force_merge_from_a_subdirectory_saves_ignored_files() {
        let (_dir, path, branch) = init_repo_with_ignored_files_in_the_way();
        let sub = path.join("sub");
        fs::create_dir(&sub).unwrap();

        let result = merge_worktree_force(&sub, &branch, "main").expect("force merge");

        assert!(result.merge.success, "{}", result.merge.summary);
        let sha = result.stash_ref.expect("stash");
        assert_eq!(
            run(&path, &["show", &format!("{sha}^3:local.cfg")]),
            "mine\n"
        );
    }

    #[test]
    fn test_force_merge_refuses_to_delete_a_nested_repository() {
        let (_dir, path, branch) = init_repo_with_ignored_files_in_the_way();
        let nested = path.join("slot/clone");
        fs::create_dir(&nested).unwrap();
        run(&nested, &["init", "-q"]);
        fs::write(nested.join("work"), "mine\n").unwrap();

        let err = merge_worktree_force(&path, &branch, "main")
            .err()
            .expect("must refuse");

        assert!(err.contains("nested git repository"), "{err}");
        assert!(nested.join("work").exists());
        assert!(run(&path, &["stash", "list"]).is_empty());
        assert_eq!(
            fs::read_to_string(path.join("local.cfg")).unwrap(),
            "mine\n"
        );
    }

    #[test]
    fn test_premerge_ignores_the_old_name_of_a_file_the_destination_renamed() {
        let (_dir, path, branch) = init_repo_with_branch();
        run(&path, &["mv", "foo.rs", "moved.rs"]);
        run(&path, &["commit", "-q", "-m", "rename foo"]);
        fs::create_dir_all(path.join(".git/info")).unwrap();
        fs::write(path.join(".git/info/exclude"), "foo.rs\n").unwrap();
        fs::write(path.join("foo.rs"), "mine\n").unwrap();

        let overlap = compute_premerge_conflicts(&path, &branch, true).expect("premerge");

        assert!(overlap.is_empty(), "{overlap:?}");
    }

    #[test]
    fn test_premerge_leaves_a_directory_alone_where_the_branch_adds_a_submodule() {
        let (_dir, path, _) = init_repo_with_branch();
        let head = run(&path, &["rev-parse", "HEAD"]);
        run(&path, &["checkout", "-q", "-b", "adds-sm"]);
        let entry = format!("160000,{},sm", head.trim());
        run(&path, &["update-index", "--add", "--cacheinfo", &entry]);
        run(&path, &["commit", "-q", "-m", "submodule"]);
        run(&path, &["checkout", "-q", "-f", "main"]);
        let _ = fs::remove_dir(path.join("sm"));
        fs::create_dir(path.join("sm")).unwrap();
        fs::write(path.join("sm/local"), "mine\n").unwrap();

        let overlap = compute_premerge_conflicts(&path, "adds-sm", true).expect("premerge");

        assert!(overlap.is_empty(), "{overlap:?}");
    }

    #[test]
    fn test_force_merge_refuses_to_overwrite_a_file_in_a_nested_repository() {
        let (_dir, path, _) = init_repo_with_branch();
        run(&path, &["checkout", "-q", "-b", "adds"]);
        fs::create_dir(path.join("vendor")).unwrap();
        fs::write(path.join("vendor/x"), "// from branch\n").unwrap();
        fs::write(path.join("local.cfg"), "// from branch\n").unwrap();
        run(&path, &["add", "."]);
        run(&path, &["commit", "-q", "-m", "add"]);
        run(&path, &["checkout", "-q", "main"]);
        fs::create_dir_all(path.join(".git/info")).unwrap();
        fs::write(path.join(".git/info/exclude"), "vendor/\nlocal.cfg\n").unwrap();
        fs::create_dir(path.join("vendor")).unwrap();
        run(&path.join("vendor"), &["init", "-q"]);
        fs::write(path.join("vendor/x"), "mine\n").unwrap();
        fs::write(path.join("local.cfg"), "mine\n").unwrap();

        let err = merge_worktree_force(&path, "adds", "main")
            .err()
            .expect("must refuse");

        assert!(err.contains("nested git repository"), "{err}");
        assert_eq!(fs::read_to_string(path.join("vendor/x")).unwrap(), "mine\n");
        assert!(run(&path, &["stash", "list"]).is_empty());
    }

    #[test]
    fn test_premerge_blocks_replacing_a_submodule_that_holds_ignored_files() {
        let (_dir, path, _) = init_repo_with_branch();
        fs::create_dir(path.join("sm")).unwrap();
        let sm = path.join("sm");
        let git_home = TempDir::new().expect("tempdir");
        let git_dir = git_home.path().join("sm.git");
        let separate = format!("--separate-git-dir={}", git_dir.display());
        run(&sm, &["init", "-q", &separate]);
        run(&sm, &["config", "user.email", "test@example.com"]);
        run(&sm, &["config", "user.name", "Test User"]);
        run(&sm, &["config", "commit.gpgsign", "false"]);
        run(&sm, &["commit", "-q", "--allow-empty", "-m", "sm"]);
        let entry = format!("160000,{},sm", run(&sm, &["rev-parse", "HEAD"]).trim());
        run(&path, &["update-index", "--add", "--cacheinfo", &entry]);
        run(&path, &["commit", "-q", "-m", "submodule"]);
        // The branch replaces the submodule with a plain file.
        run(&path, &["checkout", "-q", "-b", "replaces"]);
        run(&path, &["rm", "-q", "--cached", "sm"]);
        fs::rename(&sm, path.join("sm.aside")).unwrap();
        fs::write(&sm, "// file\n").unwrap();
        run(&path, &["add", "sm"]);
        run(&path, &["commit", "-q", "-m", "file"]);
        fs::remove_file(&sm).unwrap();
        fs::rename(path.join("sm.aside"), &sm).unwrap();
        run(&path, &["reset", "-q"]);
        run(&path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run(&path, &["reset", "-q"]);
        // A custom init template may ship no `info/`.
        fs::create_dir_all(git_dir.join("info")).unwrap();
        fs::write(git_dir.join("info/exclude"), ".env\n").unwrap();
        fs::write(sm.join(".env"), "mine\n").unwrap();

        let overlap = compute_premerge_conflicts(&path, "replaces", true).expect("premerge");

        assert_eq!(overlap, vec!["sm"]);
    }

    #[test]
    fn test_merge_ignores_per_branch_merge_options() {
        let (_dir, path, branch) = init_repo_with_branch();
        // Diverge, so the merge needs a commit that `--no-commit` would withhold.
        fs::write(path.join("bar.rs"), "// main moved\n").unwrap();
        run(&path, &["commit", "-q", "-am", "main moves"]);
        run(
            &path,
            &["config", "branch.main.mergeoptions", "--no-commit"],
        );

        let result = merge_worktree(&path, &branch, "main").expect("merge_worktree");

        assert!(result.success, "{}", result.summary);
        assert!(run(&path, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn test_force_merge_refuses_to_replace_a_submodule_with_local_edits() {
        let (_dir, path, _) = init_repo_with_branch();
        let sm = path.join("sm");
        fs::create_dir(&sm).unwrap();
        let git_home = TempDir::new().expect("tempdir");
        let git_dir = git_home.path().join("sm.git");
        let separate = format!("--separate-git-dir={}", git_dir.display());
        run(&sm, &["init", "-q", &separate]);
        run(&sm, &["config", "user.email", "test@example.com"]);
        run(&sm, &["config", "user.name", "Test User"]);
        run(&sm, &["config", "commit.gpgsign", "false"]);
        fs::write(sm.join("f"), "committed\n").unwrap();
        run(&sm, &["add", "f"]);
        run(&sm, &["commit", "-q", "-m", "sm"]);
        let entry = format!("160000,{},sm", run(&sm, &["rev-parse", "HEAD"]).trim());
        run(&path, &["update-index", "--add", "--cacheinfo", &entry]);
        run(&path, &["commit", "-q", "-m", "submodule"]);
        // The branch replaces the submodule with a file and adds another file.
        run(&path, &["checkout", "-q", "-b", "replaces"]);
        run(&path, &["rm", "-q", "--cached", "sm"]);
        fs::rename(&sm, path.join("sm.aside")).unwrap();
        fs::write(&sm, "// file\n").unwrap();
        fs::write(path.join("local.cfg"), "// from branch\n").unwrap();
        run(&path, &["add", "sm", "local.cfg"]);
        run(&path, &["commit", "-q", "-m", "file"]);
        fs::remove_file(&sm).unwrap();
        fs::remove_file(path.join("local.cfg")).unwrap();
        fs::rename(path.join("sm.aside"), &sm).unwrap();
        run(&path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run(&path, &["reset", "-q"]);
        fs::write(sm.join("f"), "edited\n").unwrap();
        fs::write(path.join("local.cfg"), "mine\n").unwrap();

        let err = merge_worktree_force(&path, "replaces", "main")
            .err()
            .expect("must refuse");

        assert!(err.contains("nested git repository"), "{err}");
        assert_eq!(fs::read_to_string(sm.join("f")).unwrap(), "edited\n");
        assert!(run(&path, &["stash", "list"]).is_empty());
    }

    #[test]
    fn test_force_merge_refuses_to_replace_an_uninitialised_submodule_with_files() {
        let (_dir, path, _) = init_repo_with_branch();
        let head = run(&path, &["rev-parse", "HEAD"]);
        let entry = format!("160000,{},sm", head.trim());
        run(&path, &["update-index", "--add", "--cacheinfo", &entry]);
        run(&path, &["commit", "-q", "-m", "submodule"]);
        run(&path, &["checkout", "-q", "-b", "replaces"]);
        run(&path, &["rm", "-q", "--cached", "sm"]);
        fs::write(path.join("sm"), "// file\n").unwrap();
        fs::write(path.join("local.cfg"), "// from branch\n").unwrap();
        run(&path, &["add", "sm", "local.cfg"]);
        run(&path, &["commit", "-q", "-m", "file"]);
        fs::remove_file(path.join("sm")).unwrap();
        fs::remove_file(path.join("local.cfg")).unwrap();
        fs::create_dir(path.join("sm")).unwrap();
        run(&path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run(&path, &["reset", "-q"]);
        fs::write(path.join("sm/stray"), "mine\n").unwrap();
        fs::write(path.join("local.cfg"), "mine\n").unwrap();

        let err = merge_worktree_force(&path, "replaces", "main")
            .err()
            .expect("must refuse");

        assert!(err.contains("nested git repository"), "{err}");
        assert_eq!(fs::read_to_string(path.join("sm/stray")).unwrap(), "mine\n");
        assert!(run(&path, &["stash", "list"]).is_empty());
    }

    #[test]
    fn test_force_merge_refuses_to_replace_a_directory_holding_a_submodule() {
        let (_dir, path, _) = init_repo_with_branch();
        fs::create_dir_all(path.join("d/sm")).unwrap();
        fs::write(path.join("d/a"), "// a\n").unwrap();
        let sm = path.join("d/sm");
        let git_home = TempDir::new().expect("tempdir");
        let git_dir = git_home.path().join("sm.git");
        let separate = format!("--separate-git-dir={}", git_dir.display());
        run(&sm, &["init", "-q", &separate]);
        run(&sm, &["config", "user.email", "test@example.com"]);
        run(&sm, &["config", "user.name", "Test User"]);
        run(&sm, &["config", "commit.gpgsign", "false"]);
        run(&sm, &["commit", "-q", "--allow-empty", "-m", "sm"]);
        let entry = format!("160000,{},d/sm", run(&sm, &["rev-parse", "HEAD"]).trim());
        run(&path, &["add", "d/a"]);
        run(&path, &["update-index", "--add", "--cacheinfo", &entry]);
        run(&path, &["commit", "-q", "-m", "submodule"]);
        // The branch replaces all of `d` with a file and adds another file.
        run(&path, &["checkout", "-q", "-b", "replaces"]);
        run(&path, &["rm", "-r", "-q", "--cached", "d"]);
        fs::rename(path.join("d"), path.join("d.aside")).unwrap();
        fs::write(path.join("d"), "// file\n").unwrap();
        fs::write(path.join("local.cfg"), "// from branch\n").unwrap();
        run(&path, &["add", "d", "local.cfg"]);
        run(&path, &["commit", "-q", "-m", "file"]);
        fs::remove_file(path.join("d")).unwrap();
        fs::remove_file(path.join("local.cfg")).unwrap();
        fs::rename(path.join("d.aside"), path.join("d")).unwrap();
        run(&path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run(&path, &["reset", "-q"]);
        // A custom init template may ship no `info/`.
        fs::create_dir_all(git_dir.join("info")).unwrap();
        fs::write(git_dir.join("info/exclude"), ".env\n").unwrap();
        fs::write(sm.join(".env"), "mine\n").unwrap();
        fs::write(path.join("local.cfg"), "mine\n").unwrap();

        let err = merge_worktree_force(&path, "replaces", "main")
            .err()
            .expect("must refuse");

        assert!(err.contains("nested git repository"), "{err}");
        assert_eq!(fs::read_to_string(sm.join(".env")).unwrap(), "mine\n");
        assert!(run(&path, &["stash", "list"]).is_empty());
    }

    #[test]
    fn test_premerge_blocks_replacing_a_clean_submodule_that_keeps_its_own_repository() {
        let (_dir, path, _) = init_repo_with_branch();
        let sm = path.join("sm");
        fs::create_dir(&sm).unwrap();
        run(&sm, &["init", "-q"]);
        run(&sm, &["config", "user.email", "test@example.com"]);
        run(&sm, &["config", "user.name", "Test User"]);
        run(&sm, &["config", "commit.gpgsign", "false"]);
        run(&sm, &["commit", "-q", "--allow-empty", "-m", "sm"]);
        let entry = format!("160000,{},sm", run(&sm, &["rev-parse", "HEAD"]).trim());
        run(&path, &["update-index", "--add", "--cacheinfo", &entry]);
        run(&path, &["commit", "-q", "-m", "submodule"]);
        run(&path, &["checkout", "-q", "-b", "replaces"]);
        run(&path, &["rm", "-q", "--cached", "sm"]);
        fs::rename(&sm, path.join("sm.aside")).unwrap();
        fs::write(&sm, "// file\n").unwrap();
        run(&path, &["add", "sm"]);
        run(&path, &["commit", "-q", "-m", "file"]);
        fs::remove_file(&sm).unwrap();
        fs::rename(path.join("sm.aside"), &sm).unwrap();
        run(&path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        run(&path, &["reset", "-q"]);

        let overlap = compute_premerge_conflicts(&path, "replaces", true).expect("premerge");

        assert_eq!(overlap, vec!["sm"]);
    }

    #[test]
    fn test_premerge_guard_blocks_when_dirty_overlaps() {
        let (_dir, repo, branch) = init_repo_with_branch();

        // Dirty foo.rs on main. Branch also touched foo.rs => overlap.
        fs::write(repo.join("foo.rs"), "// SIBLING'S uncommitted edit\n").unwrap();

        let result = merge_worktree(&repo, &branch, "main").expect("merge_worktree");
        assert!(!result.success, "merge must be refused");
        assert_eq!(result.merge_commit, None);
        let blocked = result.blocked.expect("blocked details must be populated");
        assert!(
            blocked.conflicting_files.iter().any(|f| f == "foo.rs"),
            "foo.rs must be in conflicting_files: {:?}",
            blocked.conflicting_files
        );
        // Sibling edit still present — guard didn't touch it.
        let foo_now = fs::read_to_string(repo.join("foo.rs")).unwrap();
        assert!(
            foo_now.contains("SIBLING"),
            "sibling edit must survive guard"
        );
    }

    /// Main + a branch `feat-new` that ADDS `newdir/added.rs` and `added.rs`.
    /// Returns to main clean; the caller drops untracked copies of those paths.
    fn init_repo_with_adding_branch() -> (TempDir, PathBuf, String) {
        let (dir, path, _) = init_repo_with_branch();
        run(&path, &["checkout", "-q", "-b", "feat-new"]);
        fs::create_dir_all(path.join("newdir")).unwrap();
        fs::write(path.join("newdir/added.rs"), "// branch\n").unwrap();
        fs::write(path.join("added.rs"), "// branch\n").unwrap();
        run(&path, &["add", "."]);
        run(&path, &["commit", "-q", "-m", "feat-new: add files"]);
        run(&path, &["checkout", "-q", "main"]);
        (dir, path, "feat-new".to_string())
    }

    #[test]
    fn test_premerge_conflicts_see_untracked_under_show_untracked_no() {
        let (_dir, repo, branch) = init_repo_with_adding_branch();
        run(&repo, &["config", "status.showUntrackedFiles", "no"]);
        fs::write(repo.join("added.rs"), "// operator scratch\n").unwrap();
        // The fixture measures the blinded case: plain porcelain is silent.
        assert_eq!(run(&repo, &["status", "--porcelain"]), "");

        let got = compute_premerge_conflicts(&repo, &branch, true).expect("conflicts");
        assert_eq!(got, vec!["added.rs".to_string()]);
    }

    #[test]
    fn test_premerge_conflicts_see_untracked_file_in_new_directory() {
        let (_dir, repo, branch) = init_repo_with_adding_branch();
        // Pin the default so a global `status.showUntrackedFiles` cannot
        // change what this test measures.
        run(&repo, &["config", "status.showUntrackedFiles", "normal"]);
        fs::create_dir_all(repo.join("newdir")).unwrap();
        fs::write(repo.join("newdir/added.rs"), "// operator scratch\n").unwrap();
        // Default `normal` collapses the directory to `newdir/`.
        assert_eq!(run(&repo, &["status", "--porcelain"]), "?? newdir/\n");

        let got = compute_premerge_conflicts(&repo, &branch, true).expect("conflicts");
        assert_eq!(got, vec!["newdir/added.rs".to_string()]);
        // include_untracked=false still ignores untracked entries.
        assert!(compute_premerge_conflicts(&repo, &branch, false)
            .expect("conflicts")
            .is_empty());
    }

    #[test]
    fn test_premerge_guard_allows_unrelated_dirty() {
        let (_dir, repo, branch) = init_repo_with_branch();

        // Dirty bar.rs on main — branch only touched foo.rs. No overlap, so
        // merge should proceed normally (this is the load-bearing
        // "we don't break the happy path" assertion).
        fs::write(repo.join("bar.rs"), "// unrelated dirty edit\n").unwrap();

        let result = merge_worktree(&repo, &branch, "main").expect("merge_worktree");
        assert!(
            result.success,
            "merge must succeed when dirty file doesn't overlap incoming changes; got: {:?}",
            result
        );
        assert!(result.blocked.is_none());
        // bar.rs still dirty (we didn't touch it).
        let bar_now = fs::read_to_string(repo.join("bar.rs")).unwrap();
        assert!(bar_now.contains("unrelated"));
        // foo.rs got the branch's version.
        let foo_now = fs::read_to_string(repo.join("foo.rs")).unwrap();
        assert!(foo_now.contains("branch version"));
    }

    #[test]
    fn test_premerge_guard_allows_clean_destination() {
        let (_dir, repo, branch) = init_repo_with_branch();
        // No dirty files at all — the canonical happy path.
        let result = merge_worktree(&repo, &branch, "main").expect("merge_worktree");
        assert!(result.success);
        assert!(result.blocked.is_none());
    }

    #[test]
    fn test_force_merge_stashes_then_merges() {
        let (_dir, repo, branch) = init_repo_with_branch();

        // Sibling has dirty edits to foo.rs (which the branch also touched).
        fs::write(repo.join("foo.rs"), "// SIBLING'S uncommitted edit\n").unwrap();

        let result = merge_worktree_force(&repo, &branch, "main").expect("merge_worktree_force");
        assert!(
            result.merge.success,
            "force-merge must succeed: {:?}",
            result
        );
        // The ref is the entry's commit SHA, not a position on the shared
        // stash stack.
        assert_eq!(
            result.stash_ref.as_deref(),
            Some(run(&repo, &["rev-parse", "refs/stash"]).trim()),
            "stash_ref must name our stash entry by SHA"
        );
        assert!(
            result.stashed_files.iter().any(|f| f == "foo.rs"),
            "foo.rs must be in stashed_files: {:?}",
            result.stashed_files
        );

        // foo.rs is now the branch version (merge applied), sibling work is
        // safe in the stash.
        let foo_after = fs::read_to_string(repo.join("foo.rs")).unwrap();
        assert!(
            foo_after.contains("branch version"),
            "foo.rs should have branch's content after force-merge: {}",
            foo_after
        );
        // Verify stash contains the sibling work.
        let stash_show = run(&repo, &["stash", "show", "-p"]);
        assert!(
            stash_show.contains("SIBLING") || stash_show.contains("uncommitted"),
            "stash must contain the sibling's edit: {}",
            stash_show
        );
    }
}
