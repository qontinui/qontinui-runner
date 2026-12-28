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
/// * `execution_id` — ID for naming the branch and directory (first 8 characters)
/// * `workflow_name` — For the branch name (sanitized)
///
/// Two runs can ask for the same name: workflow run ids share their first 8
/// characters. The later one gets `-2`, `-3` and so on. Nothing already there is
/// reused or removed, because it may be in use or hold unsaved work. `/worktrees`
/// lists the worktrees that are left over.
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
    // Create worktree directory
    let worktrees_dir = repo_path.join(".worktrees");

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

    // Take the first free name by creating its branch. Git does that atomically,
    // so of several runs asking at once each gets a name of its own.
    let base_name = format!("{}-{}", sanitized_name, short_id);
    let mut n = 1;
    let (worktree_path, branch_name) = loop {
        let name = match n {
            1 => base_name.clone(),
            n => format!("{base_name}-{n}"),
        };
        n += 1;
        let worktree_path = worktrees_dir.join(&name);
        let branch_name = format!("worktree/{name}");
        if worktree_path.exists() || branch_exists(repo_path, &branch_name)? {
            continue;
        }
        match run_git_command(
            repo_path,
            &["branch", "--no-track", &branch_name, &source_commit],
        ) {
            Ok(_) => break (worktree_path, branch_name),
            // Another run took it since the check.
            Err(_) if branch_exists(repo_path, &branch_name)? => continue,
            Err(e) => return Err(e),
        }
    };

    info!(
        "Creating worktree: branch={}, path={}, from={}@{}",
        branch_name,
        worktree_path.display(),
        source_branch,
        truncate_str(&source_commit, 8)
    );

    let path_arg = worktree_path.to_string_lossy();
    let output = run_git_command(repo_path, &["worktree", "add", &path_arg, &branch_name])
        .inspect_err(|_| {
            take_back_failed_worktree(repo_path, &path_arg, &branch_name, &source_commit)
        })?;

    info!("Worktree created successfully: {}", output.trim());

    Ok(WorktreeCreateResult {
        worktree_path,
        branch_name,
        source_commit,
        source_branch,
    })
}

/// Undo a `git worktree add` that failed, for a branch the caller has just created.
///
/// Only a worktree on that branch is removed: another one can be registered at the
/// same path while its directory is missing. The force is needed for a tree git was
/// still building (locked) or a hook wrote into, and nobody has been told of the
/// tree yet. The branch goes only while it is still at `commit`.
fn take_back_failed_worktree(repo_path: &Path, path: &str, branch_name: &str, commit: &str) {
    let branch_ref = format!("refs/heads/{branch_name}");
    let ours = format!("branch {branch_ref}");
    let undo = run_git_command(repo_path, &["worktree", "list", "--porcelain"])
        .and_then(|list| match list.lines().any(|line| line == ours) {
            true => run_git_command(repo_path, &["worktree", "remove", "-f", "-f", path]),
            false => Ok(String::new()),
        })
        .and_then(|_| run_git_command(repo_path, &["update-ref", "-d", &branch_ref, commit]));
    if let Err(e) = undo {
        warn!("Could not clean up failed worktree {path}: {e}");
    }
}

fn branch_exists(repo_path: &Path, branch_name: &str) -> Result<bool, String> {
    let branch_ref = format!("refs/heads/{branch_name}");
    let found = run_git_command(repo_path, &["for-each-ref", &branch_ref])?;
    Ok(!found.trim().is_empty())
}

/// A row id for a new [`WorktreeRecord`]. A run or session that is started again
/// under its old id gets another worktree, and that one needs its own row: replay
/// and rollback act on the newest row of the run.
pub fn new_record_id(owner_id: &str) -> String {
    format!("{owner_id}-{}", uuid::Uuid::new_v4())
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
                let _ = run_git_command(repo_path, &["merge", "--abort"]);
                Ok(MergeResult {
                    success: false,
                    merge_commit: None,
                    conflicts,
                    summary: "Merge conflicts detected. Merge aborted. Use AI merge to resolve."
                        .to_string(),
                    blocked: None,
                })
            } else {
                Err(format!("Merge failed: {}", e))
            }
        }
    }
}

/// Phase F: compute the pre-merge conflict set for [`merge_worktree`].
///
/// Returns the intersection of:
///   - files that would change in `git merge <source_branch>` against
///     `repo_path`'s current HEAD (`git diff --name-only -z HEAD..<branch>`)
///   - files dirty in `repo_path`'s working tree right now
///     (`git status --porcelain --untracked-files=all -z` parsed for
///     modified-tracked, plus optionally untracked when `include_untracked`
///     is true)
///
/// Both reads are NUL-delimited so every path is spelled verbatim. Without
/// `-z` git C-quotes "unusual" paths, and the two commands disagree about
/// which are unusual: status quotes a path containing a space
/// (`"a b.rs"`) while `diff --name-only` does not, so the overlap was missed;
/// and a non-ASCII path came back quoted from both (`"caf\303\251.rs"`), so it
/// intersected but was then handed to `stash push --` as a pathspec that
/// matches no file.
///
/// "Modified tracked" means the porcelain entry has `M` or `D` in either the
/// index or working-tree column. This catches `M `, ` M`, `MM`, `AM`, ` D`,
/// `D `, etc. — anything where the user has staged or unstaged content git
/// would refuse to clobber. Untracked entries (`??`) are added when
/// `include_untracked` is set; that's the safer default since the pre-merge
/// check is exactly the place to catch "scratch file the user hasn't added
/// yet that the merge will overwrite". `include_untracked` also adds the
/// git-ignored files the merge would overwrite (see [`untracked_in_the_way`]):
/// status never lists them, and `git merge` replaces them without a word.
pub(crate) fn compute_premerge_conflicts(
    repo_path: &Path,
    source_branch: &str,
    include_untracked: bool,
) -> Result<Vec<String>, String> {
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
            "--name-only",
            "--no-renames",
            "-z",
            &format!("HEAD..{}", source_branch),
        ],
    )?;
    let incoming: std::collections::HashSet<String> = diff_output
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(|l| l.to_string())
        .collect();

    if incoming.is_empty() {
        // Nothing's coming in (already merged, or empty branch). Can't
        // possibly clobber anything.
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
    status_args.push("-z");
    let status_output = run_git_command(repo_path, &status_args)?;
    let dirty: std::collections::HashSet<String> =
        parse_dirty_paths(&status_output, include_untracked);

    // Intersection, sorted for determinism.
    let mut overlap: std::collections::BTreeSet<String> =
        incoming.intersection(&dirty).cloned().collect();
    if include_untracked {
        overlap.extend(untracked_in_the_way(repo_path, source_branch)?);
    }
    Ok(overlap.into_iter().collect())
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
    let mut args = vec!["diff", "--raw", "--no-renames", "--diff-filter=d", "-z"];
    args.extend(range.iter().map(String::as_str));
    let changes = run_git_command(&root, &args)?;
    // `-z --raw` alternates `:<old mode> <new mode> .. <status>` and the path.
    let mut fields = changes.split('\0');
    let mut written: Vec<(bool, &str)> = Vec::new();
    while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
        let mut modes = meta.split_whitespace();
        let is_submodule = modes.nth(1) == Some("160000");
        written.push((is_submodule, path));
    }
    // On a case-insensitive checkout `Foo` on disk IS the tracked `foo`.
    let ignore_case = run_git_command(&root, &["config", "--bool", "core.ignorecase"])
        .is_ok_and(|v| v.trim() == "true");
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

    let mut found = std::collections::BTreeSet::new();
    for (is_submodule, path) in written {
        // Walk `a`, `a/b`, `a/b/c`: the first non-directory ends the walk.
        let ends = path.match_indices('/').map(|(i, _)| i).chain([path.len()]);
        for end in ends {
            let Some(part) = path.get(..end) else {
                break;
            };
            let Ok(meta) = std::fs::symlink_metadata(root.join(part)) else {
                break;
            };
            if !meta.is_dir() {
                if !index.contains(&fold(part)) {
                    found.insert(part.to_string());
                }
                break;
            }
            // A directory where the merge has a file: whatever untracked
            // content it holds goes when the file replaces it. A submodule is
            // itself a directory, so git leaves that content alone.
            if end == path.len() && !is_submodule {
                let spec = format!(":(literal){part}");
                let inside = run_git_command(&root, &["ls-files", "--others", "-z", "--", &spec])?;
                // The parent lists nothing inside a submodule, so each one at
                // or under this path is asked itself.
                let mut lost = !inside.is_empty();
                for sm in submodules_under(&root, part)? {
                    let dir = root.join(&sm);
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

/// The submodules the index records at or under `path`.
fn submodules_under(root: &Path, path: &str) -> Result<Vec<String>, String> {
    let spec = format!(":(literal){path}");
    let staged = run_git_command(root, &["ls-files", "-s", "-z", "--", &spec])?;
    Ok(staged
        .split('\0')
        .filter(|e| e.starts_with("160000 "))
        .filter_map(|e| e.split_once('\t'))
        .map(|(_, sm)| sm.to_string())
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
        let nested = dir.join(path);
        if nested.is_dir() && submodule_has_local_changes(&nested)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `git merge <branch_name>` into the current branch. The branch's configured
/// `mergeoptions` (`-s resolve`, `-Xno-renames`) are cleared, so the merge
/// writes what [`merge_result_tree`] predicted.
fn run_merge(repo_path: &Path, branch_name: &str) -> Result<String, String> {
    let current = get_current_branch(repo_path)?;
    let no_options = format!("branch.{current}.mergeoptions=");
    run_git_command_with_status(
        repo_path,
        &["-c", &no_options, "merge", branch_name, "--no-edit"],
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

/// Refuse a force-merge that would delete a nested git repository.
fn refuse_unstashable(repo_path: &Path, source_branch: &str) -> Result<(), String> {
    let root = worktree_root(repo_path)?;
    for path in untracked_in_the_way(repo_path, source_branch)? {
        let full = root.join(&path);
        let inside_repo = full
            .ancestors()
            .skip(1)
            .take_while(|dir| *dir != root.as_path())
            .any(|dir| dir.join(".git").exists());
        let holds = !submodules_under(&root, &path)?.is_empty()
            || inside_repo
            || (std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir())
                && holds_git_repo(&full).map_err(|e| {
                    format!("force-merge: cannot read {path} (merge NOT attempted): {e}")
                })?);
        if holds {
            return Err(format!(
                "force-merge: {path} is or holds part of a nested git repository, which the stash \
                 cannot save and the merge would overwrite (merge NOT attempted). Move it out of \
                 the way first."
            ));
        }
    }
    Ok(())
}

/// Parse `git status --porcelain -z` (v1, NUL-delimited) output into a set
/// of dirty paths.
///
/// Porcelain v1 `-z` entries are `XY <space> <path>` terminated by NUL, where
/// X is index status and Y is working-tree status (e.g. ` M file`,
/// `MM file`, `?? file`). Paths are verbatim — never C-quoted. We treat as
/// dirty:
///   - any entry whose X or Y is `M` (modified) or `D` (deleted)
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
        let is_modified_tracked = matches!(x, 'M' | 'D' | 'A' | 'R' | 'C' | 'U')
            || matches!(y, 'M' | 'D' | 'A' | 'R' | 'C' | 'U');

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
        refuse_unstashable(repo_path, branch_name)?;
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
        if let Err(e) = run_git_command(repo_path, &arg_refs) {
            // `stash push -- <paths>` can record its entry and THEN fail: with
            // the working tree intact (the source of a staged rename fails
            // git's post-save pathspec check), or with some files already
            // reverted (a later one could not be unlinked). In the second case
            // the entry may hold the only full copy, so name it and never call
            // it redundant.
            let leftover = find_ours()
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
        let Some(stash_ref) = find_ours() else {
            return Err(format!(
                "force-merge: `git stash push` saved nothing for {} conflicting file(s) \
                 (merge NOT attempted): {}",
                conflicting_files.len(),
                conflicting_files.join(", ")
            ));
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
                let _ = run_git_command(repo_path, &["merge", "--abort"]);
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
                // git refused before merging (e.g. an unrelated staged file).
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
                Err(format!("Force-merge failed: {e}.{recovery}"))
            }
        }
    }
}

/// Fail when the destination is in the middle of a merge or has unmerged paths.
/// A merge attempted then fails on the EARLIER one: the conflict arm's
/// `merge --abort` would discard the operator's half-finished resolution, and a
/// force-merge would first stash an already-staged one. A failed read is an
/// error, never "nothing unresolved".
fn refuse_unresolved_merge(repo_path: &Path) -> Result<(), String> {
    let unmerged = read_unmerged_paths(repo_path)?;
    let merge_head = run_git_command(repo_path, &["rev-parse", "--git-path", "MERGE_HEAD"])?;
    let merging = repo_path.join(merge_head.trim()).exists();
    if unmerged.is_empty() && !merging {
        return Ok(());
    }
    let detail = if unmerged.is_empty() {
        "a resolved merge is not committed yet".to_string()
    } else {
        format!("unresolved conflicts in {}", unmerged.join(", "))
    };
    Err(format!(
        "The destination has an earlier operation in progress (merge NOT attempted). \
         Commit or abort it first: {detail}"
    ))
}

/// How to get work back out of the stash entry `sha`. `stash apply` refuses an
/// untracked file whose path the merge has since created; that file's content
/// is in the entry's third parent.
pub(crate) fn stash_recovery_hint(sha: &str) -> String {
    format!(
        "Recover with: git stash apply {sha} (if it reports that an untracked file \
         already exists, read your version with: git show \"{sha}^3:<path>\")"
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
pub fn start_merge_with_conflicts(
    repo_path: &Path,
    branch_name: &str,
) -> Result<MergeResult, String> {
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
        Err(_) => {
            // Check for conflicts — don't abort, let AI resolve them
            let conflicts = unmerged_paths(repo_path);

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

    /// Creating a worktree under a name that is in use gives a new one and leaves
    /// the first exactly as it was, whatever it holds.
    #[test]
    fn creating_a_worktree_again_leaves_the_first_alone() {
        let (dir, _, _) = init_repo_with_branch();
        let repo = dir.path();
        // Two runs of one workflow: the ids differ only after 8 characters.
        let first = create_worktree(repo, "unified-workflow-a-1", "My Flow").expect("first");
        fs::write(first.worktree_path.join("foo.rs"), "// committed\n").unwrap();
        run(&first.worktree_path, &["commit", "-q", "-am", "work"]);
        fs::write(first.worktree_path.join("foo.rs"), "// edited\n").unwrap();
        fs::write(first.worktree_path.join("new.rs"), "// untracked\n").unwrap();
        let state = |wt: &Path| {
            run(wt, &["rev-parse", "HEAD"]) + &run(wt, &["status", "--porcelain", "--branch"])
        };
        let before = state(&first.worktree_path);

        let second = create_worktree(repo, "unified-workflow-a-2", "My Flow").expect("second");
        let third = create_worktree(repo, "unified-workflow-a-3", "My Flow").expect("third");

        assert_eq!(state(&first.worktree_path), before);
        let read = |name: &str| fs::read_to_string(first.worktree_path.join(name)).unwrap();
        assert_eq!(read("foo.rs"), "// edited\n");
        assert_eq!(read("new.rs"), "// untracked\n");
        assert_eq!(second.branch_name, format!("{}-2", first.branch_name));
        assert_eq!(third.branch_name, format!("{}-3", first.branch_name));
        for new in [&second, &third] {
            let head = run(&new.worktree_path, &["rev-parse", "HEAD"]);
            assert_eq!(head.trim(), new.source_commit);
        }
    }

    /// A branch whose directory is gone, or empty, still holds its commits.
    #[test]
    fn creating_a_worktree_keeps_a_branch_left_without_its_directory() {
        for leave_empty_dir in [false, true] {
            let (dir, _, _) = init_repo_with_branch();
            let repo = dir.path();
            let first = create_worktree(repo, "0123456789", "wf").expect("first");
            run(
                &first.worktree_path,
                &["commit", "-q", "--allow-empty", "-m", "work"],
            );
            let work = run(repo, &["rev-parse", &first.branch_name]);
            run(
                repo,
                &["worktree", "remove", &first.worktree_path.to_string_lossy()],
            );
            if leave_empty_dir {
                fs::create_dir(&first.worktree_path).unwrap();
            }

            let second = create_worktree(repo, "0123456789", "wf").expect("second");

            assert_ne!(second.branch_name, first.branch_name);
            assert_eq!(run(repo, &["rev-parse", &first.branch_name]), work);
        }
    }

    /// Runs that ask for one name at the same moment each get their own worktree.
    #[test]
    fn worktrees_created_at_the_same_moment_get_different_names() {
        const RUNS: usize = 6;
        let (dir, _, _) = init_repo_with_branch();
        let repo = dir.path();
        let start = std::sync::Barrier::new(RUNS);
        let created: std::collections::HashSet<PathBuf> = std::thread::scope(|scope| {
            let runs: Vec<_> = (0..RUNS)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        create_worktree(repo, "unified-1", "wf").expect("created")
                    })
                })
                .collect();
            runs.into_iter()
                .map(|run| run.join().unwrap().worktree_path)
                .collect()
        });
        assert_eq!(created.len(), RUNS, "{created:?}");
        assert!(created.iter().all(|path| path.join("foo.rs").is_file()));
    }

    fn write_post_checkout_hook(repo: &Path, script: &str) {
        let hooks = repo.join(".git/hooks");
        fs::create_dir_all(&hooks).unwrap();
        run(repo, &["config", "core.hooksPath", ".git/hooks"]);
        let hook = hooks.join("post-checkout");
        fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// A checkout that fails gives git's error and leaves no branch or directory.
    #[test]
    fn a_worktree_that_cannot_be_checked_out_leaves_nothing_behind() {
        let cases: [(&str, fn(&Path)); 3] = [
            ("filter", |repo| {
                fs::create_dir_all(repo.join(".git/info")).unwrap();
                fs::write(repo.join(".git/info/attributes"), "*.rs filter=broken\n").unwrap();
                run(repo, &["config", "filter.broken.smudge", "exit 1"]);
                run(repo, &["config", "filter.broken.required", "true"]);
            }),
            ("hook", |repo| write_post_checkout_hook(repo, "exit 1")),
            ("hook that writes a file", |repo| {
                write_post_checkout_hook(repo, "echo x > made-by-hook\nexit 1")
            }),
        ];
        for (name, break_checkout) in cases {
            let (dir, _, _) = init_repo_with_branch();
            let repo = dir.path();
            break_checkout(repo);
            let result = create_worktree(repo, "0123456789", "wf");
            assert!(result.is_err(), "{name}: {result:?}");
            assert_eq!(run(repo, &["branch", "--list", "worktree/*"]), "", "{name}");
            let left = fs::read_dir(repo.join(".worktrees")).unwrap().count();
            assert_eq!(left, 0, "{name}");
            let registered = run(repo, &["worktree", "list", "--porcelain"]);
            assert_eq!(registered.matches("worktree ").count(), 1, "{name}");
        }
    }

    /// A worktree whose directory is missing for now keeps its registration, which
    /// is all that holds the commits of its detached HEAD.
    #[test]
    fn a_failed_creation_keeps_another_worktree_registered_at_the_path() {
        let (dir, _, _) = init_repo_with_branch();
        let repo = dir.path();
        let first = create_worktree(repo, "0123456789", "wf").expect("first");
        run(&first.worktree_path, &["checkout", "-q", "--detach"]);
        run(repo, &["branch", "-D", &first.branch_name]);
        let moved = repo.join("moved-away");
        fs::rename(&first.worktree_path, &moved).unwrap();

        create_worktree(repo, "0123456789", "wf").expect_err("the path is registered");

        fs::rename(&moved, &first.worktree_path).unwrap();
        run(&first.worktree_path, &["rev-parse", "HEAD"]);
        assert_eq!(run(repo, &["branch", "--list", "worktree/*"]), "");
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

    #[test]
    fn test_force_merge_reports_stash_left_by_failed_push() {
        // git cannot path-stash the source of a staged rename: `stash push`
        // records an entry, then fails its pathspec check and leaves the tree
        // as it was. The error must name that entry, and nothing may merge.
        let (_dir, repo, branch) = init_repo_with_branch();
        run(&repo, &["config", "status.renames", "true"]);
        run(&repo, &["mv", "foo.rs", "moved.rs"]);

        let err = merge_worktree_force(&repo, &branch, "main").expect_err("must refuse");
        assert!(err.contains("merge NOT attempted"), "{err}");
        let left = run(&repo, &["stash", "list", "--format=%H"]);
        let sha = left.lines().next().expect("git left an entry");
        assert!(err.contains(sha), "error must name {sha}: {err}");
        assert!(err.contains("Keep the entry"), "{err}");
        // The working tree still holds the operator's rename.
        assert!(run(&repo, &["status", "--porcelain"]).starts_with("R  foo.rs -> moved.rs"));
    }

    #[test]
    fn test_force_merge_refused_after_stash_names_the_stash() {
        // Diverged branches, an overlapping edit (stashed), and an unrelated
        // staged file that makes git refuse the merge with no unmerged paths.
        let (_dir, repo, branch) = init_repo_with_branch();
        fs::write(repo.join("extra.rs"), "// main only\n").unwrap();
        run(&repo, &["add", "extra.rs"]);
        run(&repo, &["commit", "-q", "-m", "main: diverge"]);
        // Edit a path the branch did not touch, so only foo.rs is stashed.
        fs::write(repo.join("bar.rs"), "// staged, unrelated\n").unwrap();
        run(&repo, &["add", "bar.rs"]);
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
