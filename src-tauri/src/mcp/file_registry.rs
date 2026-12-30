//! File Registry MCP API
//!
//! HTTP endpoints for the advisory file registry. Sessions (workflows and
//! AI terminal sessions) use these to register files they're working on,
//! check for conflicts, and release registrations.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use tracing::warn;

use crate::database::pg::session_touched_files::{HotFileRow, HotSessionRow};
use crate::executor::file_registry::{FileConflict, FileLockInfo, FileRegistryInfo};
use crate::mcp::types::ApiState;
use crate::util::path_extraction::{extract_paths_via_ai, AiContextBundle, ExtractError};

// =============================================================================
// Request / Response Types
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct RegisterFilesRequest {
    /// Files being actively developed.
    pub file_paths: Vec<String>,
    /// Task run ID of the registering session.
    pub task_run_id: String,
    /// Human-readable session/workflow name.
    pub holder_name: String,
    /// Optional worktree ID — registrations are scoped per-worktree.
    /// `None` (default) means the main tree (historical behavior).
    #[serde(default)]
    pub worktree_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RegisterFilesResponse {
    /// Number of files registered.
    pub registered: usize,
    /// Files that are also being worked on by other sessions.
    pub conflicts: Vec<FileConflict>,
}

#[derive(Debug, Deserialize)]
pub struct UnregisterFilesRequest {
    /// Files to unregister.
    pub file_paths: Vec<String>,
    /// Task run ID of the session releasing the files.
    pub task_run_id: String,
    /// Optional worktree ID — unregistration is scoped per-worktree.
    /// `None` (default) means the main tree.
    #[serde(default)]
    pub worktree_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReleaseAllRequest {
    /// Task run ID of the session releasing all files.
    pub task_run_id: String,
}

#[derive(Debug, Deserialize)]
pub struct CheckConflictsRequest {
    /// Task run ID of the querying session (excluded from conflicts).
    pub task_run_id: String,
    /// Optional: only check these specific files. If empty, checks all.
    #[serde(default)]
    pub file_paths: Vec<String>,
    /// Optional worktree ID — when `file_paths` is non-empty, conflicts are
    /// scoped to this worktree. Ignored when `file_paths` is empty (the
    /// global `check_conflicts` query is inherently cross-worktree).
    #[serde(default)]
    pub worktree_id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CheckConflictsResponse {
    /// Files under active development by other sessions.
    pub conflicts: Vec<FileConflict>,
}

#[derive(Debug, Deserialize)]
pub struct ProbeConflictsRequest {
    /// Free-form text (the launch prompt) to extract candidate paths from.
    /// `None` skips extraction; only `live_holdings` is populated.
    pub prompt: Option<String>,
    /// Working directory of the session being launched. Used to resolve
    /// relative tokens in `prompt` so candidates can be compared
    /// symmetrically against the registry's normalized keys. Pass an empty
    /// string to disable resolution.
    pub cwd: String,
    /// Optional explicit file hints from callers that already know the
    /// paths (drag-and-drop into the launch sheet, plan-derived launches).
    /// These bypass the extractor and are unioned into the candidate set
    /// at confidence 1.0 (after `normalize_path` so they compare
    /// symmetrically against registry keys).
    #[serde(default)]
    pub hinted_files: Option<Vec<String>>,
}

/// A historical (non-live) editor of a probed file, derived from
/// `project.session_touched_files`. Surfaces "the last session that touched
/// this file is X" hints when no live registration exists.
#[derive(Debug, Serialize)]
pub struct RecentEditor {
    /// File path (already normalized by the upstream record).
    pub file_path: String,
    /// Task run ID of the prior editor.
    pub task_run_id: String,
}

/// A predicted collision between an inbound launch prompt's candidate
/// paths and a live registration. Wraps `FileConflict` with a `confidence`
/// score so the frontend can bracket warnings (1.0 / 0.7 / 0.4):
///   - `1.0` — an extracted candidate (or a `hinted_files` entry) matches
///     the conflict path literally.
///   - `0.7` — a candidate matches the conflict's basename, is a trailing
///     run of the conflict's path components, or is a directory containing
///     the conflict.
///   - `0.4` — only directory-level overlap (the conflict lies under a
///     candidate's parent dir, compared by whole path components).
///
///   A directory that is the probe's `cwd` (the repo root), an ancestor of
///   it, or a filesystem root never scores: it would make every holding a collision.
#[derive(Debug, Serialize)]
pub struct PredictedCollision {
    /// Flatten so the JSON shape is `FileConflict`'s fields plus
    /// `confidence`, preserving wire compatibility on the existing fields.
    #[serde(flatten)]
    pub conflict: FileConflict,
    /// 0..1 confidence score; see struct docs for the rubric.
    pub confidence: f32,
}

/// Status of the AI-side path extractor in a `ConflictReport`. The TS
/// frontend (Phase 3b) renders a small badge for any non-`Ok` value.
/// Variants serialize as their PascalCase names — DO NOT add
/// `#[serde(rename_all = ...)]`; the TS side consumes
/// `"Ok" | "Offline" | "Disabled" | "RateLimited"`.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub enum AiStatus {
    /// AI extractor ran and returned (possibly empty) paths.
    Ok,
    /// AI provider unreachable, timed out, or returned a transport-level
    /// error. The regex extractor still ran.
    Offline,
    /// User setting `ai_path_prediction_enabled` is false. Regex still ran.
    Disabled,
    /// Provider responded with a rate-limit error. Regex still ran.
    RateLimited,
}

#[derive(Debug, Serialize)]
pub struct ConflictReport {
    /// Live snapshot of every file currently held in the registry,
    /// regardless of prompt. Drives the launch menu's "Currently editing"
    /// panel.
    pub live_holdings: Vec<FileRegistryInfo>,
    /// Subset of live registrations whose path matches a prompt-extracted
    /// candidate (or a `hinted_files` entry). Each row carries a
    /// `confidence` score (see `PredictedCollision`). Drives the
    /// predictive yellow warning.
    pub predicted_collisions: Vec<PredictedCollision>,
    /// For each prompt-extracted candidate, the most recent prior editor
    /// (from `session_touched_files`). May be empty for a stale repo or
    /// when no candidates were extracted.
    pub recent_editors: Vec<RecentEditor>,
    /// What the extractor produced (plus any `hinted_files` entries,
    /// normalized) — exposed so the frontend can render a dev-only
    /// tooltip when the warning looks wrong.
    pub extracted_candidates: Vec<String>,
    /// Status of the AI extractor's call. `Ok` = AI ran and returned
    /// (possibly empty) paths. `Offline` = AI provider unreachable or
    /// timed out (5s cap); regex still ran. `Disabled` = user setting
    /// `ai_path_prediction_enabled` is false. `RateLimited` = provider
    /// said no for the moment. Frontend renders a small badge for any
    /// non-Ok value.
    pub ai_status: AiStatus,
    /// Telemetry: how many candidates the AI extractor contributed
    /// (post-dedupe with regex). Always 0 when `ai_status != Ok`.
    pub ai_extracted_count: usize,
    /// Telemetry: how many candidates the regex extractor contributed.
    /// Always present regardless of AI status.
    pub regex_extracted_count: usize,
}

/// Compute the `PredictedCollision.confidence` for a single conflict.
///
/// Compares `conflict_path` against every candidate in `candidates`
/// (already normalized) and `hinted_set` (already normalized). Hits in
/// `hinted_set` are always treated as 1.0 matches when the path matches
/// literally; otherwise the same scoring rubric as extracted candidates
/// applies (basename / path-suffix or containing directory / parent-dir
/// overlap).
///
/// Every path comparison is by whole components (`Path::starts_with` /
/// `Path::ends_with`), never by raw string prefix, so `/repo/src` does not
/// match `/repo/src-tauri/...`. A directory that is the probe's `repo_root`
/// (its `cwd`) or any ancestor of it, a filesystem root, or empty is too broad to say anything: it
/// would make every holding in the repo a collision, so it scores nothing.
///
/// Returns the highest confidence found across all candidates.
fn confidence_for_conflict(
    conflict_path: &str,
    candidates: &[String],
    hinted_set: &std::collections::HashSet<String>,
    repo_root: Option<&str>,
) -> f32 {
    use std::path::Path;

    // Fast path: literal match against any hinted entry or candidate.
    if hinted_set.contains(conflict_path) || candidates.iter().any(|c| c == conflict_path) {
        return 1.0;
    }

    let repo_root = repo_root
        .map(|r| r.trim_end_matches('/'))
        .filter(|r| !r.is_empty())
        .map(Path::new);
    // A directory that covers the whole repo (or more) narrows nothing.
    // That is the repo root itself and every directory above it.
    let too_broad = |dir: &Path| {
        dir.as_os_str().is_empty()
            || dir.parent().is_none()
            || repo_root.is_some_and(|root| root.starts_with(dir))
    };

    let conflict_p = Path::new(conflict_path);
    let conflict_basename = conflict_p
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    let mut best: f32 = 0.0;

    for candidate in candidates {
        // Already covered the literal-match case above; here we look for
        // basename / suffix / directory-overlap matches.
        let candidate_p = Path::new(candidate);
        let candidate_basename = candidate_p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");

        // 0.7 — basename match (e.g. candidate "foo.rs" or
        // "src/foo.rs", conflict "/repo/src/foo.rs").
        if !candidate_basename.is_empty() && candidate_basename == conflict_basename {
            best = best.max(0.7);
            continue;
        }

        // 0.7 — the candidate is a trailing run of the conflict's components
        // (candidate "src/foo", conflict "/repo/src/foo"), or a directory that
        // contains the conflict and is narrower than the repo.
        if !candidate.is_empty()
            && (conflict_p.ends_with(candidate_p)
                || (conflict_p.starts_with(candidate_p) && !too_broad(candidate_p)))
        {
            best = best.max(0.7);
            continue;
        }

        // 0.4 — directory-level overlap: the conflict lies under the
        // candidate's parent directory, compared by whole components, and
        // that directory is narrower than the repo.
        if let Some(candidate_parent) = candidate_p.parent() {
            if !too_broad(candidate_parent) && conflict_p.starts_with(candidate_parent) {
                best = best.max(0.4);
            }
        }
    }

    best
}

/// Union the extracted candidates with the caller's `hinted_files`.
///
/// Hints are normalized the way the registry normalizes its keys, so they
/// compare symmetrically against them. The union keeps the extracted order and
/// appends each hint not already present. The returned set holds the
/// normalized hints alone, for [`confidence_for_conflict`]'s literal-hint fast
/// path.
fn union_hinted(
    extracted: Vec<String>,
    hinted_files: Option<&[String]>,
) -> (Vec<String>, std::collections::HashSet<String>) {
    let hinted_normalized: Vec<String> = hinted_files
        .unwrap_or(&[])
        .iter()
        .map(|p| crate::executor::file_registry::normalize_path(p))
        .collect();
    let hinted_set: std::collections::HashSet<String> = hinted_normalized.iter().cloned().collect();

    let mut candidates = extracted;
    let mut seen: std::collections::HashSet<String> = candidates.iter().cloned().collect();
    for h in hinted_normalized {
        if seen.insert(h.clone()) {
            candidates.push(h);
        }
    }
    (candidates, hinted_set)
}

/// Predict which live holdings the probed `candidates` would collide with.
///
/// A holding collides when it is held at exactly a candidate path (confidence
/// 1.0), OR when [`confidence_for_conflict`] scores it above zero against the
/// candidate set: a basename, path-suffix or containing-directory match (0.7)
/// or a shared parent directory (0.4). Exact-path detection alone never reached those two arms,
/// because the registry is keyed by full path, so the rubric scored only
/// conflicts that were already literal matches.
async fn predict_collisions(
    registry: &crate::executor::file_registry::FileRegistryManager,
    candidates: &[String],
    hinted_set: &std::collections::HashSet<String>,
    repo_root: Option<&str>,
) -> Vec<PredictedCollision> {
    if candidates.is_empty() {
        return Vec::new();
    }
    // `<probe>` is a sentinel task_run_id — distinct from any real session
    // UUID, so every holder of every candidate is returned (no self-exclusion).
    let mut conflicts = registry
        .check_conflicts_for_files(candidates, "<probe>", None)
        .await;

    let exact: std::collections::HashSet<String> =
        conflicts.iter().map(|c| c.file_path.clone()).collect();
    let mut fuzzy: std::collections::BTreeMap<String, Vec<_>> = std::collections::BTreeMap::new();
    for holding in registry.info().await {
        if holding.worktree_id.is_some() || exact.contains(&holding.file_path) {
            continue;
        }
        if confidence_for_conflict(&holding.file_path, candidates, hinted_set, repo_root) > 0.0 {
            fuzzy.entry(holding.file_path.clone()).or_default().push(
                crate::executor::file_registry::ConflictHolder {
                    task_run_id: holding.holder_task_run_id,
                    holder_name: holding.holder_name,
                    registered_at: holding.registered_at,
                },
            );
        }
    }
    for (file_path, other_holders) in fuzzy {
        conflicts.push(crate::executor::file_registry::FileConflict {
            file_path,
            worktree_id: None,
            other_holders,
        });
    }

    conflicts
        .into_iter()
        .map(|conflict| {
            let confidence =
                confidence_for_conflict(&conflict.file_path, candidates, hinted_set, repo_root);
            PredictedCollision {
                conflict,
                confidence,
            }
        })
        .collect()
}

// =============================================================================
// Handlers
// =============================================================================

/// POST /file-registry/register
///
/// Register files as under active development. Returns any conflicts with
/// other sessions. Registration always succeeds (advisory, not exclusive).
async fn register_files(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<RegisterFilesRequest>,
) -> Result<Json<RegisterFilesResponse>, (StatusCode, String)> {
    if req.file_paths.is_empty() {
        return Ok(Json(RegisterFilesResponse {
            registered: 0,
            conflicts: vec![],
        }));
    }

    let conflicts = state
        .app_state
        .file_registry_manager
        .register(
            &req.file_paths,
            &req.task_run_id,
            &req.holder_name,
            req.worktree_id.clone(),
        )
        .await;

    Ok(Json(RegisterFilesResponse {
        registered: req.file_paths.len(),
        conflicts,
    }))
}

/// POST /file-registry/unregister
///
/// Unregister specific files for a session.
async fn unregister_files(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<UnregisterFilesRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .app_state
        .file_registry_manager
        .unregister(&req.file_paths, &req.task_run_id, req.worktree_id.clone())
        .await;

    Ok(Json(serde_json::json!({ "success": true })))
}

/// POST /file-registry/release-all
///
/// Release all file registrations for a session. Called when a session ends.
async fn release_all(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<ReleaseAllRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    state
        .app_state
        .file_registry_manager
        .release_all(&req.task_run_id)
        .await;

    Ok(Json(serde_json::json!({ "success": true })))
}

/// POST /file-registry/check-conflicts
///
/// Check which files are under active development by other sessions.
/// If `file_paths` is provided, only checks those files. Otherwise checks all.
async fn check_conflicts(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<CheckConflictsRequest>,
) -> Result<Json<CheckConflictsResponse>, (StatusCode, String)> {
    let conflicts = if req.file_paths.is_empty() {
        state
            .app_state
            .file_registry_manager
            .check_conflicts(&req.task_run_id)
            .await
    } else {
        state
            .app_state
            .file_registry_manager
            .check_conflicts_for_files(&req.file_paths, &req.task_run_id, req.worktree_id.clone())
            .await
    };

    Ok(Json(CheckConflictsResponse { conflicts }))
}

/// GET /file-registry/info
///
/// Get a snapshot of all current file registrations across all sessions.
async fn get_info(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<Vec<FileRegistryInfo>>, (StatusCode, String)> {
    let info = state.app_state.file_registry_manager.info().await;
    Ok(Json(info))
}

// =============================================================================
// File Activity Heatmap
// =============================================================================

#[derive(Debug, Deserialize)]
pub struct HeatmapQuery {
    /// Time window for the windowed aggregates, in seconds. Defaults to
    /// 3600 (1 hour). Clamped to a sane upper bound below.
    #[serde(default)]
    pub window_secs: Option<i64>,
    /// Cap on the number of hot rows returned in each list. Defaults to
    /// 25. Clamped to 100 to keep responses bounded.
    #[serde(default)]
    pub limit: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct HeatmapResponse {
    /// Live `FileRegistryManager.info()` snapshot, pass-through. Always
    /// reflects the current process; not affected by `window_secs`.
    pub live: Vec<FileRegistryInfo>,
    /// Top files by distinct-toucher count in the window.
    pub hot_files: Vec<HotFileRow>,
    /// Top sessions by distinct-file count in the window.
    pub hot_sessions: Vec<HotSessionRow>,
    /// Echo of the resolved window for the UI's selector.
    pub window_secs: i64,
    /// Echo of the resolved limit.
    pub limit: i64,
}

/// GET /file-activity/heatmap?window_secs=3600&limit=25
///
/// Composes the live `FileRegistryManager.info()` snapshot with two
/// windowed aggregates over `project.session_touched_files`:
///   - top files by distinct-toucher count
///   - top sessions by distinct-file count
///
/// The aggregates use a >= NOW() - INTERVAL filter that exploits
/// `idx_session_touched_files_recorded_at`. PG returns empty lists when
/// no rows fall in the window — caller renders the empty-state copy.
async fn get_heatmap(
    State(state): State<Arc<ApiState>>,
    Query(q): Query<HeatmapQuery>,
) -> Result<Json<HeatmapResponse>, (StatusCode, String)> {
    let window_secs = q.window_secs.unwrap_or(3600).clamp(60, 86_400);
    let limit = q.limit.unwrap_or(25).clamp(1, 100);

    let live = state.app_state.file_registry_manager.info().await;

    let hot_files = state
        .app_state
        .pg_db
        .hot_files(window_secs, limit)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("hot_files: {e}")))?;
    let hot_sessions = state
        .app_state
        .pg_db
        .hot_sessions(window_secs, limit)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("hot_sessions: {e}"),
            )
        })?;

    Ok(Json(HeatmapResponse {
        live,
        hot_files,
        hot_sessions,
        window_secs,
        limit,
    }))
}

/// GET /file-activity/heatmap-live
///
/// Coordination Phase 6 (§4.8) — the live-state replacement for
/// `/file-activity/heatmap`. Proxies coord's
/// `GET /coord/worktree-dirty?heatmap=true` (the Redis snapshot of
/// per-agent `git status`, fed by the `events.worktree.dirty.*`
/// dual-publish) and passes the `{ agents, heatmap, count,
/// generated_at }` body through verbatim. The frontend's
/// `useLiveDirtyHeatmap` hook polls this on the same 5s cadence the
/// legacy heatmap used.
///
/// Why a runner-side proxy rather than the dashboard subscribing to
/// coord directly: bottleneck-tracker Row 6 — one aggregation point
/// per machine's dashboard instead of every dashboard joining the
/// full fleet fanout. Fail-soft: coord unreachable → 200 with empty
/// lists + `degraded: true` so the panel ages gracefully instead of
/// erroring (same "keep last good, don't flip to loading" contract
/// as the legacy heatmap).
///
/// Phase 6 is the *pivot*: `/file-activity/heatmap` (above) and its
/// `project.session_touched_files` substrate stay live until Phase 7's
/// deletion sweep.
async fn get_heatmap_live(
    State(_state): State<Arc<ApiState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let (base, _coord_base_source) = qontinui_runner_lib::profiles::coord_base_with_source();
    let url = format!(
        "{}/coord/worktree-dirty?heatmap=true",
        base.trim_end_matches('/')
    );
    let client = qontinui_runner_lib::outbound_net::client();
    match crate::coord_http::coord_get(&client, &url)
        .timeout(std::time::Duration::from_secs(3))
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
            Ok(mut v) => {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("degraded".into(), serde_json::Value::Bool(false));
                }
                Ok(Json(v))
            }
            Err(e) => Ok(Json(serde_json::json!({
                "agents": [], "heatmap": [], "count": 0,
                "degraded": true, "error": format!("decode: {e}"),
            }))),
        },
        Ok(resp) => Ok(Json(serde_json::json!({
            "agents": [], "heatmap": [], "count": 0,
            "degraded": true, "error": format!("coord HTTP {}", resp.status()),
        }))),
        Err(e) => Ok(Json(serde_json::json!({
            "agents": [], "heatmap": [], "count": 0,
            "degraded": true, "error": format!("coord unreachable: {e}"),
        }))),
    }
}

/// GET /file-locks/info
///
/// Get a snapshot of all currently held exclusive file locks.
async fn get_lock_info(
    State(state): State<Arc<ApiState>>,
) -> Result<Json<Vec<FileLockInfo>>, (StatusCode, String)> {
    let info = state.app_state.file_lock_manager.info().await;
    Ok(Json(info))
}

// =============================================================================
// Lock-Yield Protocol (Phase 1)
// =============================================================================
//
// Two sibling routes on `/file-locks/*` that expose the lock-yield protocol
// to the frontend:
//
// - `POST /file-locks/yield`        — hold-side single-file release.
// - `POST /file-locks/yield-request` — wait-side broadcast asking the holder
//                                       to yield.
//
// See `D:/qontinui-root/plans/lock-yield-protocol-plan.md` Phase 1 for the
// protocol motivation and `release()` callsite history (Critical findings
// #1 documents that this endpoint is the first production caller of
// `FileLockManager::release(file, task_run)`).
//
// Emission shape mirrors the existing `file-lock-released` template used at
// `claude_session/session.rs:498-512`, `mcp/ai_session.rs:959-979`,
// `graphql/mutation.rs:326-340`, and `mcp/task_runs.rs:230-245` — same
// `{type, file_path, task_run_id, holder_name}` shape so frontend listeners
// in `useFileLockTracking.ts` don't need a new branch. The yield-request
// shape is documented inline in `request_yield`.

#[derive(Debug, Deserialize)]
pub struct YieldLockRequest {
    /// Absolute or repo-relative path of the file lock to release.
    pub file_path: String,
    /// Task run ID of the session that holds the lock and is yielding it.
    /// `release()` is idempotent — silently no-ops if this id is not the
    /// current holder, so the handler checks `info()` first to set
    /// `released` truth in the response.
    pub task_run_id: String,
}

#[derive(Debug, Serialize)]
pub struct YieldLockResponse {
    /// True if the caller actually held the lock and it was released.
    /// False if the lock was not held by this caller (idempotent no-op,
    /// e.g. the stdout reader exited between the banner click and the
    /// POST). The frontend treats both cases as success.
    pub released: bool,
    /// Echo of the request path (already normalized by the registry).
    pub file_path: String,
    /// Echo of the holder's task_run_id from the request.
    pub task_run_id: String,
}

#[derive(Debug, Deserialize)]
pub struct YieldRequestRequest {
    /// File the waiter wants the holder to release.
    pub file_path: String,
    /// Task run ID of the session asking the holder to yield.
    pub requester_task_run_id: String,
    /// Human-readable name of the requester (rendered on the holder's
    /// banner — "Session **A** is asking you to yield").
    pub requester_name: String,
    /// Task run ID of the session that currently holds the lock. Used by
    /// the frontend's `useFileLockTracking.ts` listener to route the
    /// incoming banner to the correct tab.
    pub holder_task_run_id: String,
}

#[derive(Debug, Serialize)]
pub struct YieldRequestResponse {
    /// Always `true` after the emit completes. The yield-request is a
    /// fire-and-forget broadcast — the holder may or may not actually
    /// release the lock; no state change is guaranteed by this endpoint.
    pub requested: bool,
}

/// Phase 3 (stuck-session heartbeat): hold-side fire-and-forget signal
/// to every waiter that the holder expects to be busy with this lock for
/// a while. Distinct from yielding — the lock is NOT released; this is
/// advisory only so the waiter can decide whether to cancel and re-route
/// elsewhere. Listener at `useFileLockTracking.ts` routes the event to
/// each tab currently waiting on `file_path`.
#[derive(Debug, Deserialize)]
pub struct SignalLongWaitRequest {
    /// File the holder will be busy with.
    pub file_path: String,
    /// Task run ID of the session holding the lock.
    pub holder_task_run_id: String,
    /// Human-readable name of the holder ("Session **B** says they'll be
    /// a while" on the waiter's banner).
    pub holder_name: String,
    /// Optional estimate of how much longer the holder expects to hold
    /// the lock, in milliseconds. `None` when the holder declined to
    /// provide an estimate; the waiter banner omits the "(~Xm)" suffix
    /// in that case.
    pub estimated_remaining_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct SignalLongWaitResponse {
    /// Always `true` after the emit completes. Mirrors
    /// `YieldRequestResponse.requested` — fire-and-forget; no state
    /// change is guaranteed.
    pub signaled: bool,
}

/// POST /file-locks/yield
///
/// Hold-side: the caller releases a single file lock it holds (without
/// ending the session). Idempotent — `released: false` if the caller is
/// not the current holder at request time (covers the race where the
/// stdout reader released the lock between the banner click and the POST).
///
/// Emits `file-lock-released` (mirroring `session.rs:498-512`) so frontends
/// clear "blocked on X at Y" banners without waiting on the next
/// `/file-locks/info` poll. Emits via BOTH `app_handle.emit` (Tauri webview
/// path) AND `event_broadcast.send` (SSE/headless consumers), matching the
/// dispatcher's `file-lock-waiting` / `file-lock-acquired` pattern at
/// `dispatcher.rs:440-441,460-461`.
async fn yield_lock(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<YieldLockRequest>,
) -> Result<Json<YieldLockResponse>, (StatusCode, String)> {
    let YieldLockRequest {
        file_path,
        task_run_id,
    } = req;

    // Check holder identity BEFORE release, so we can set `released` truth.
    // `release()` is silently idempotent — calling it then asking "did it
    // change anything?" requires a second query, which races other
    // sessions. A single pre-check is sufficient: any concurrent release
    // by a parallel `release_all` is a no-op for our `task_run_id` (only
    // the same task_run_id can release that holder's entry).
    let info_before = state.app_state.file_lock_manager.info().await;
    let normalized = crate::executor::file_registry::normalize_path(&file_path);
    let held_by_caller = info_before
        .iter()
        .any(|entry| entry.file_path == normalized && entry.holder_task_run_id == task_run_id);

    // Always call release — even when `held_by_caller == false` the call is
    // a no-op, but doing it unconditionally keeps the surface trivially
    // racy-safe (the call between info() and release() may flip ownership
    // in either direction; release() handles both).
    state
        .app_state
        .file_lock_manager
        .release(&file_path, &task_run_id)
        .await;

    if held_by_caller {
        // Mirror the per-path emit shape from session.rs:504-512 and
        // ai_session.rs:970-979 — `holder_name` uses `task_run_id` because
        // every release_all callsite in the repo treats `task.id` /
        // `fallback_id` as the friendly name for terminal sessions. Phase
        // 2+ may extend the response with a richer name once the
        // requester-aware banner work lands, but the emit shape stays
        // stable so the listener doesn't need a new branch.
        use tauri::Emitter;
        let payload = serde_json::json!({
            "type": "file-lock-released",
            "file_path": &normalized,
            "task_run_id": &task_run_id,
            "holder_name": &task_run_id,
        });
        let _ = state.app_handle.emit("file-lock-released", &payload);
        let _ = state.app_state.event_broadcast.send(payload);
    }

    Ok(Json(YieldLockResponse {
        released: held_by_caller,
        file_path: normalized,
        task_run_id,
    }))
}

/// POST /file-locks/yield-request
///
/// Wait-side: the caller broadcasts a request to the lock's current
/// holder asking them to yield. Fire-and-forget — `requested: true` only
/// means the emit went out, not that the holder acted on it. The
/// `file-lock-yield-requested` event is consumed by Phase 3's
/// `useFileLockTracking.ts` listener which surfaces a banner on the
/// holder's tab.
///
/// Emits BOTH `app_handle.emit` (Tauri webview) AND `event_broadcast.send`
/// (SSE/headless consumers), matching the dispatcher's wait emit at
/// `dispatcher.rs:440-441`. Empty `file_path` is permitted — the holder
/// listener filters by `(holder_task_run_id, file_path)` and a malformed
/// request just produces a no-match banner-less broadcast.
async fn request_yield(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<YieldRequestRequest>,
) -> Result<Json<YieldRequestResponse>, (StatusCode, String)> {
    let YieldRequestRequest {
        file_path,
        requester_task_run_id,
        requester_name,
        holder_task_run_id,
    } = req;

    let requested_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    use tauri::Emitter;
    let payload = serde_json::json!({
        "type": "file-lock-yield-requested",
        "file_path": &file_path,
        "requester_task_run_id": &requester_task_run_id,
        "requester_name": &requester_name,
        "holder_task_run_id": &holder_task_run_id,
        "requested_at": requested_at_ms,
    });
    let _ = state.app_handle.emit("file-lock-yield-requested", &payload);
    let _ = state.app_state.event_broadcast.send(payload);

    Ok(Json(YieldRequestResponse { requested: true }))
}

/// POST /file-locks/signal-long-wait
///
/// Hold-side fire-and-forget channel: the holder broadcasts that they
/// expect to be busy with `file_path` for a while. Every tab currently
/// waiting on this path consumes the resulting
/// `file-lock-long-wait-signaled` event via
/// `useFileLockTracking.ts`'s listener and surfaces an advisory line on
/// the `WaitingLockBanner` — the lock is NOT released; the waiter just
/// gains a hint to decide whether to cancel and re-route elsewhere.
///
/// Mirrors `request_yield` line-for-line: builds the payload via
/// `serde_json::json!` (no struct round-trip), dual-emits via
/// `app_handle.emit()` + `event_broadcast.send()`. `signaled: true` only
/// means the emit went out, not that any waiter acted on it. An empty
/// `file_path` still broadcasts — the waiter listener filters by
/// `file_path`, so a malformed signal produces a no-match broadcast.
async fn signal_long_wait(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<SignalLongWaitRequest>,
) -> Result<Json<SignalLongWaitResponse>, (StatusCode, String)> {
    let SignalLongWaitRequest {
        file_path,
        holder_task_run_id,
        holder_name,
        estimated_remaining_ms,
    } = req;

    let signaled_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    use tauri::Emitter;
    let payload = serde_json::json!({
        "type": "file-lock-long-wait-signaled",
        "file_path": &file_path,
        "holder_task_run_id": &holder_task_run_id,
        "holder_name": &holder_name,
        "estimated_remaining_ms": estimated_remaining_ms,
        "signaled_at": signaled_at_ms,
    });
    let _ = state
        .app_handle
        .emit("file-lock-long-wait-signaled", &payload);
    let _ = state.app_state.event_broadcast.send(payload);

    Ok(Json(SignalLongWaitResponse { signaled: true }))
}

/// POST /file-registry/probe-conflicts
///
/// Pre-launch predictive-conflict probe. Given a launch prompt and cwd,
/// returns:
///   - `live_holdings`: every file currently registered (always — drives
///     the ambient "Currently editing" panel).
///   - `predicted_collisions`: live holdings whose path matches a
///     prompt-extracted candidate (the yellow warning).
///   - `recent_editors`: prior editors of the candidates, from
///     `session_touched_files` (the "X knows this file" hint).
///   - `extracted_candidates`: what the path extractor produced (for
///     dev-tooltip debugging).
///
/// Designed to be debounced on every keystroke in the launch menu —
/// `info()` is in-memory, `check_conflicts_for_files` is in-memory, and
/// `get_sessions_for_files` is one indexed PG query.
async fn probe_conflicts(
    State(state): State<Arc<ApiState>>,
    Json(req): Json<ProbeConflictsRequest>,
) -> Result<Json<ConflictReport>, (StatusCode, String)> {
    let live_holdings = state.app_state.file_registry_manager.info().await;

    // Regex extractor — synchronous, <1ms. Always runs first. Same call
    // shape as today.
    let regex_paths =
        crate::util::path_extraction::extract_candidate_paths(req.prompt.as_deref(), &req.cwd);
    let regex_extracted_count = regex_paths.len();

    // Decide whether to invoke the AI extractor. Skip when the user has
    // disabled it OR the prompt is None / empty (nothing to infer from).
    // The "no prompt" case is `Ok` (not a failure), the disabled case is
    // `Disabled`.
    let ai_enabled = crate::settings::get_ai_settings().ai_path_prediction_enabled;
    let trimmed_prompt = req.prompt.as_deref().map(|s| s.trim()).unwrap_or("");

    let (ai_paths, ai_status) = run_ai_extractor(ai_enabled, trimmed_prompt, &req.cwd).await;

    // Union regex ∪ AI (regex order preserved, AI-only paths appended,
    // capped at MAX_CANDIDATES = 50). `ai_only_count` is the number of
    // AI-contributed paths post-dedupe and post-cap — exactly the
    // telemetry the report exposes when `ai_status == Ok`.
    let (ai_union, ai_only_count) =
        union_and_dedupe(regex_paths.clone(), ai_paths, MAX_PROBE_CANDIDATES);

    let ai_extracted_count = if ai_status == AiStatus::Ok {
        ai_only_count
    } else {
        0
    };

    // (regex ∪ AI) ∪ hinted_files: the candidate list / `extracted_candidates`.
    let (candidates, hinted_set) = union_hinted(ai_union, req.hinted_files.as_deref());

    let repo_root = crate::executor::file_registry::normalize_path(&req.cwd);
    let predicted_collisions = predict_collisions(
        &state.app_state.file_registry_manager,
        &candidates,
        &hinted_set,
        Some(&repo_root),
    )
    .await;

    let recent_editors = if candidates.is_empty() {
        Vec::new()
    } else {
        state
            .app_state
            .pg_db
            .get_sessions_for_files(&candidates)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|(file_path, task_run_id)| RecentEditor {
                file_path,
                task_run_id,
            })
            .collect()
    };

    Ok(Json(ConflictReport {
        live_holdings,
        predicted_collisions,
        recent_editors,
        extracted_candidates: candidates,
        ai_status,
        ai_extracted_count,
        regex_extracted_count,
    }))
}

/// Hard cap on the candidate union (regex ∪ AI). Mirrors
/// `path_extraction::MAX_CANDIDATES`. Past this point we are almost
/// certainly extracting noise.
const MAX_PROBE_CANDIDATES: usize = 50;

/// Run the AI extractor and translate its result to `(paths, AiStatus)`.
///
/// Factored out of `probe_conflicts` so the AI-or-not branch is testable
/// without going through the live HTTP handler (which requires
/// `Arc<ApiState>` with 30+ fields). Pass `enabled = false` to short-circuit
/// to `(vec![], AiStatus::Disabled)` without any network I/O. Pass an empty
/// `prompt` to short-circuit to `(vec![], AiStatus::Ok)` — there's nothing
/// to extract from, so it's not a failure.
async fn run_ai_extractor(enabled: bool, prompt: &str, cwd: &str) -> (Vec<String>, AiStatus) {
    if !enabled {
        return (Vec::new(), AiStatus::Disabled);
    }
    if prompt.trim().is_empty() {
        // No prompt to enrich. Not an AI failure — surface as Ok with 0
        // counts so the frontend doesn't render an unwarranted badge.
        // `probe_conflicts` already trims at the boundary; defending here
        // too so a direct caller (test or future code) passing whitespace
        // doesn't burn an AI call on it.
        return (Vec::new(), AiStatus::Ok);
    }

    let bundle = build_context_bundle(cwd).await;
    match extract_paths_via_ai(prompt, &bundle).await {
        Ok(paths) => (paths, AiStatus::Ok),
        Err(ExtractError::Offline) => (Vec::new(), AiStatus::Offline),
        Err(ExtractError::RateLimited) => (Vec::new(), AiStatus::RateLimited),
        Err(ExtractError::Disabled) => {
            // Defensive — shouldn't fire since we already gated on `enabled`.
            (Vec::new(), AiStatus::Disabled)
        }
        Err(ExtractError::ParseFailure(msg)) => {
            warn!("file_registry.probe_conflicts.ai_parse_failure: {}", msg);
            (Vec::new(), AiStatus::Offline)
        }
        Err(ExtractError::Other(msg)) => {
            warn!("file_registry.probe_conflicts.ai_error: {}", msg);
            (Vec::new(), AiStatus::Offline)
        }
    }
}

/// Build the small context bundle the AI extractor sees. All best-effort
/// — anything that fails (missing dir, no git, timeout) reduces to an
/// empty string so the AI call still proceeds with whatever signal we
/// could gather.
async fn build_context_bundle(cwd: &str) -> AiContextBundle {
    AiContextBundle {
        cwd: cwd.to_string(),
        repo_tree_snippet: build_repo_tree_snippet(cwd).await,
        recent_git_log: build_recent_git_log(cwd).await,
    }
}

/// Two-level directory snippet (top-level entries plus immediate children
/// of each top-level dir). Capped at ~80 entries / ~3 KB to stay under the
/// AI extractor's per-call user-message budget. Skips `.`-prefixed dirs
/// and the standard build-output / dependency dirs that the AI extractor's
/// blacklist would drop anyway. Returns `String::new()` on any error
/// (missing dir, permission denied, etc.) — the AI extractor still works
/// without it, just with fewer ground-truth signals.
async fn build_repo_tree_snippet(cwd: &str) -> String {
    const MAX_ENTRIES: usize = 80;
    const MAX_BYTES: usize = 3072;

    if cwd.is_empty() {
        return String::new();
    }

    fn should_skip(name: &str) -> bool {
        if name.starts_with('.') {
            return true;
        }
        matches!(name, "node_modules" | "target" | "dist" | "build")
    }

    let mut out = String::new();
    let mut count: usize = 0;

    let Ok(mut top) = tokio::fs::read_dir(cwd).await else {
        return String::new();
    };

    let mut top_dirs: Vec<std::path::PathBuf> = Vec::new();

    loop {
        if count >= MAX_ENTRIES || out.len() >= MAX_BYTES {
            return out;
        }
        let entry = match top.next_entry().await {
            Ok(Some(e)) => e,
            Ok(None) => break,
            Err(_) => break,
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip(&name_str) {
            continue;
        }

        let is_dir = match entry.file_type().await {
            Ok(ft) => ft.is_dir(),
            Err(_) => false,
        };
        if is_dir {
            out.push_str(&name_str);
            out.push_str("/\n");
            top_dirs.push(entry.path());
        } else {
            out.push_str(&name_str);
            out.push('\n');
        }
        count += 1;
    }

    for dir in top_dirs {
        if count >= MAX_ENTRIES || out.len() >= MAX_BYTES {
            return out;
        }
        let parent_name = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        let Ok(mut children) = tokio::fs::read_dir(&dir).await else {
            continue;
        };

        loop {
            if count >= MAX_ENTRIES || out.len() >= MAX_BYTES {
                return out;
            }
            let entry = match children.next_entry().await {
                Ok(Some(e)) => e,
                Ok(None) => break,
                Err(_) => break,
            };
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if should_skip(&name_str) {
                continue;
            }

            let is_dir = match entry.file_type().await {
                Ok(ft) => ft.is_dir(),
                Err(_) => false,
            };

            out.push_str(&parent_name);
            out.push('/');
            out.push_str(&name_str);
            if is_dir {
                out.push('/');
            }
            out.push('\n');
            count += 1;
        }
    }

    out
}

/// `git log --oneline -5` in `cwd`, with a 2-second hard timeout. Returns
/// `String::new()` on any error (no git, not a repo, command failure, or
/// timeout). Trailing newline is trimmed.
async fn build_recent_git_log(cwd: &str) -> String {
    if cwd.is_empty() {
        return String::new();
    }

    let mut cmd = crate::process_helpers::tokio_no_window("git");
    cmd.args(["log", "-5", "--oneline"]);
    cmd.current_dir(cwd);

    let fut = cmd.output();
    let output = match tokio::time::timeout(Duration::from_secs(2), fut).await {
        Ok(Ok(out)) => out,
        Ok(Err(_)) | Err(_) => return String::new(),
    };

    if !output.status.success() {
        return String::new();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.trim_end_matches('\n').to_string()
}

/// Union the AI extractor's output into the regex extractor's output:
/// regex paths come first (preserving the regex order), then any AI-only
/// paths (i.e. those NOT already in `regex`) are appended. The combined
/// list is capped at `cap` total entries.
///
/// Returns `(union, ai_only_count)` where `ai_only_count` is the number
/// of AI-contributed paths that actually made it into the final union
/// (after dedupe AND after the cap). This is the telemetry the
/// `ConflictReport` surfaces as `ai_extracted_count`.
fn union_and_dedupe(regex: Vec<String>, ai: Vec<String>, cap: usize) -> (Vec<String>, usize) {
    let mut out: Vec<String> = Vec::with_capacity((regex.len() + ai.len()).min(cap));
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for p in regex {
        if out.len() >= cap {
            return (out, 0);
        }
        if seen.insert(p.clone()) {
            out.push(p);
        }
    }

    let mut ai_only_count: usize = 0;
    for p in ai {
        if out.len() >= cap {
            break;
        }
        if seen.insert(p.clone()) {
            out.push(p);
            ai_only_count += 1;
        }
    }

    (out, ai_only_count)
}

// =============================================================================
// Routes
// =============================================================================

pub fn routes() -> Router<Arc<ApiState>> {
    Router::new()
        .route("/file-registry/register", post(register_files))
        .route("/file-registry/unregister", post(unregister_files))
        .route("/file-registry/release-all", post(release_all))
        .route("/file-registry/check-conflicts", post(check_conflicts))
        .route("/file-registry/info", get(get_info))
        .route("/file-registry/probe-conflicts", post(probe_conflicts))
        .route("/file-locks/info", get(get_lock_info))
        .route("/file-locks/yield", post(yield_lock))
        .route("/file-locks/yield-request", post(request_yield))
        .route("/file-locks/signal-long-wait", post(signal_long_wait))
        .route("/file-activity/heatmap", get(get_heatmap))
        // Coordination Phase 6 — live-state heatmap (§4.8). The legacy
        // route above stays live until Phase 7's deletion sweep.
        .route("/file-activity/heatmap-live", get(get_heatmap_live))
}

// =============================================================================
// Tests
// =============================================================================
//
// `probe_conflicts` is a fan-in of independently testable pieces:
// `FileRegistryManager.info()`, `extract_candidate_paths`, `union_hinted`,
// `predict_collisions` and `PgDb.get_sessions_for_files()`. Its
// `Arc<ApiState>` argument is impractical to construct in a unit test (30+
// fields including `tauri::AppHandle`), so these tests drive the same pieces.
// Everything but `recent_editors` is in-memory and needs no database; the one
// `recent_editors` test runs on a fresh database from the test harness
// (`PgDb::new_for_test`).

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::pg::PgDb;
    use crate::executor::file_registry::{normalize_path, FileRegistryManager};

    /// The in-memory half of `probe_conflicts` (AI extraction aside, which
    /// `run_ai_extractor`'s own tests cover): the candidate union and the
    /// predicted collisions, built from the same functions the handler calls.
    async fn predict(
        registry: &FileRegistryManager,
        prompt: Option<&str>,
        cwd: &str,
        hinted_files: Option<&[String]>,
    ) -> (Vec<String>, Vec<PredictedCollision>) {
        let extracted = crate::util::path_extraction::extract_candidate_paths(prompt, cwd);
        let (candidates, hinted_set) = union_hinted(extracted, hinted_files);
        let repo_root = normalize_path(cwd);
        let predicted =
            predict_collisions(registry, &candidates, &hinted_set, Some(&repo_root)).await;
        (candidates, predicted)
    }

    fn unique_task_run_id(label: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(
            "test-probe-{}-{}-{:?}",
            label,
            nanos,
            std::thread::current().id()
        )
    }

    /// The one collision predicted for `path`, or a panic naming what was.
    fn collision_at<'a>(predicted: &'a [PredictedCollision], path: &str) -> &'a PredictedCollision {
        let normalized = normalize_path(path);
        predicted
            .iter()
            .find(|c| c.conflict.file_path == normalized)
            .unwrap_or_else(|| panic!("no predicted collision at {normalized}: {predicted:?}"))
    }

    #[tokio::test]
    async fn probe_conflicts_empty_prompt_empty_registry() {
        let registry = FileRegistryManager::new();

        let (candidates, predicted) = predict(&registry, None, "/repo", None).await;

        assert!(registry.info().await.is_empty());
        assert!(predicted.is_empty());
        assert!(candidates.is_empty());
    }

    #[tokio::test]
    async fn probe_conflicts_predicts_live_collision() {
        let registry = FileRegistryManager::new();

        let holder_task = unique_task_run_id("holder");
        let probed_path = "/repo/src/lib.rs";

        // One session holds the file under the registry. The probe should
        // surface it under `predicted_collisions` once the prompt mentions
        // the matching path.
        let conflicts_at_register = registry
            .register(
                &[probed_path.to_string()],
                &holder_task,
                "Holder Workflow",
                None,
            )
            .await;
        assert!(
            conflicts_at_register.is_empty(),
            "first registration should be conflict-free"
        );

        let (candidates, predicted) = predict(
            &registry,
            Some("please edit /repo/src/lib.rs to add logging"),
            "/repo",
            None,
        )
        .await;

        let normalized = normalize_path(probed_path);
        assert!(
            candidates.contains(&normalized),
            "extractor should have produced {normalized:?}, got {candidates:?}"
        );
        assert_eq!(
            predicted.len(),
            1,
            "expected one predicted collision, got {predicted:?}"
        );
        assert_eq!(predicted[0].conflict.file_path, normalized);
        assert_eq!(
            predicted[0].conflict.other_holders.len(),
            1,
            "expected one other holder"
        );
        assert_eq!(
            predicted[0].conflict.other_holders[0].task_run_id,
            holder_task
        );
    }

    /// The one `recent_editors` arm, and the one that needs a server: a row
    /// recorded under the raw path comes back when the prompt names that path,
    /// through `get_sessions_for_files`'s `file_path = ANY($1)` matching the
    /// normalized candidate against the stored string.
    #[tokio::test]
    async fn probe_conflicts_surfaces_recent_editor_when_no_live_holder() {
        let registry = FileRegistryManager::new();
        let pg_db = PgDb::new_for_test().await;

        let probed_path = "/repo/src/feature_recent.rs";
        let normalized = normalize_path(probed_path);
        let prior_editor = unique_task_run_id("prior-editor");
        // A second session's row on another file: it must not be reported.
        let unrelated = unique_task_run_id("unrelated");

        // Stage a row in session_touched_files but *do not* register the
        // file in the live registry. The probe should report this under
        // `recent_editors` while `predicted_collisions` stays empty.
        pg_db
            .record_file_touched(&prior_editor, probed_path, None)
            .await
            .expect("record_file_touched");
        pg_db
            .record_file_touched(&unrelated, "/repo/src/elsewhere.rs", None)
            .await
            .expect("record_file_touched");

        let prompt = format!("please touch {probed_path} again");
        let (candidates, predicted) = predict(&registry, Some(&prompt), "", None).await;
        assert!(
            predicted.is_empty(),
            "no live holder → no predicted collisions, got {predicted:?}"
        );

        let recent_editors = pg_db
            .get_sessions_for_files(&candidates)
            .await
            .expect("get_sessions_for_files");
        assert_eq!(
            recent_editors,
            vec![(normalized, prior_editor)],
            "exactly the prior editor of the probed path"
        );
    }

    // =========================================================================
    // Phase 1 deltas: confidence scoring + hinted_files
    // =========================================================================

    #[tokio::test]
    async fn probe_conflicts_confidence_exact_match() {
        let registry = FileRegistryManager::new();
        let probed_path = "/repo/src/lib.rs";
        registry
            .register(
                &[probed_path.to_string()],
                &unique_task_run_id("conf-exact"),
                "Holder Workflow",
                None,
            )
            .await;

        // Prompt mentions the path literally — extractor should produce
        // the same normalized path the registry stores, giving 1.0.
        let (_, predicted) = predict(
            &registry,
            Some("please edit /repo/src/lib.rs"),
            "/repo",
            None,
        )
        .await;

        let row = collision_at(&predicted, probed_path);
        assert!(
            (row.confidence - 1.0).abs() < f32::EPSILON,
            "literal-match confidence should be 1.0, got {}",
            row.confidence
        );
    }

    #[tokio::test]
    async fn probe_conflicts_confidence_basename_match() {
        let registry = FileRegistryManager::new();
        let probed_path = "/repo/src/lib.rs";
        registry
            .register(
                &[probed_path.to_string()],
                &unique_task_run_id("conf-base"),
                "Holder Workflow",
                None,
            )
            .await;

        // Prompt mentions just the basename (no /repo/src/ prefix).
        // path_extraction may not pick up "lib.rs" alone — drive the
        // basename match through hinted_files instead, which goes through
        // the normalize_path pipeline but bypasses the extractor heuristic.
        let hinted = vec!["lib.rs".to_string()];
        let (_, predicted) =
            predict(&registry, Some("touch the file"), "/repo", Some(&hinted)).await;

        let row = collision_at(&predicted, probed_path);
        assert!(
            (row.confidence - 0.7).abs() < f32::EPSILON,
            "basename-match confidence should be 0.7, got {}",
            row.confidence
        );
    }

    #[tokio::test]
    async fn probe_conflicts_confidence_directory_overlap() {
        let registry = FileRegistryManager::new();
        let probed_path = "/repo/src/lib.rs";
        registry
            .register(
                &[probed_path.to_string()],
                &unique_task_run_id("conf-dir"),
                "Holder Workflow",
                None,
            )
            .await;

        // Hint a sibling file under the same parent dir. Basename
        // doesn't match (other.rs vs lib.rs) and neither path is a
        // substring of the other, but they share parent /repo/src.
        let hinted = vec!["/repo/src/other.rs".to_string()];
        let (_, predicted) =
            predict(&registry, Some("touch the sibling"), "/repo", Some(&hinted)).await;

        let row = collision_at(&predicted, probed_path);
        assert!(
            (row.confidence - 0.4).abs() < f32::EPSILON,
            "directory-overlap confidence should be 0.4, got {}",
            row.confidence
        );
    }

    /// The directory arm compares whole path components: a candidate under
    /// `/repo/src` does not collide with a holding under `/repo/src-tauri`,
    /// which a raw string prefix would call a 0.4 overlap.
    #[tokio::test]
    async fn probe_conflicts_directory_overlap_is_by_whole_components() {
        let registry = FileRegistryManager::new();
        let lookalike = "/repo/src-tauri/lib.rs";
        let sibling = "/repo/src/lib.rs";
        for path in [lookalike, sibling] {
            registry
                .register(
                    &[path.to_string()],
                    &unique_task_run_id("components"),
                    "Holder Workflow",
                    None,
                )
                .await;
        }

        let hinted = vec!["/repo/src/other.rs".to_string()];
        let (_, predicted) =
            predict(&registry, Some("touch the sibling"), "/repo", Some(&hinted)).await;

        let paths: Vec<&str> = predicted
            .iter()
            .map(|c| c.conflict.file_path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![normalize_path(sibling).as_str()],
            "only the true sibling overlaps; /repo/src-tauri is not under /repo/src"
        );
        assert!((predicted[0].confidence - 0.4).abs() < f32::EPSILON);
    }

    /// A candidate whose directory is the repo root (the probe's `cwd`) or a
    /// filesystem root says nothing about WHICH file it means. Scoring it
    /// would make every holding in the repo a collision, and the launch menu
    /// dims launch at three or more collisions whatever their confidence.
    #[tokio::test]
    async fn probe_conflicts_a_repo_root_candidate_predicts_no_collision() {
        let registry = FileRegistryManager::new();
        let held = ["/repo/src/lib.rs", "/repo/src/main.rs", "/repo/docs/x.md"];
        for path in held {
            registry
                .register(
                    &[path.to_string()],
                    &unique_task_run_id("root"),
                    "Holder Workflow",
                    None,
                )
                .await;
        }

        for hint in ["/repo/README.md", "/repo", "/Cargo.toml"] {
            let hinted = vec![hint.to_string()];
            let (_, predicted) =
                predict(&registry, Some("touch the repo"), "/repo", Some(&hinted)).await;
            assert!(
                predicted.is_empty(),
                "{hint}: a repo-wide candidate must not collide with every holding: {predicted:?}"
            );
        }

        // Nor does a directory ABOVE the cwd: probing from /repo/sub, a
        // hint at /repo/README.md says nothing about /repo/sub/x.rs.
        let nested = FileRegistryManager::new();
        nested
            .register(
                &["/repo/sub/x.rs".to_string()],
                &unique_task_run_id("ancestor"),
                "Holder Workflow",
                None,
            )
            .await;
        for hint in ["/repo/README.md", "/repo"] {
            let hinted = vec![hint.to_string()];
            let (_, predicted) = predict(
                &nested,
                Some("touch the parent"),
                "/repo/sub",
                Some(&hinted),
            )
            .await;
            assert!(
                predicted.is_empty(),
                "{hint}: an ancestor of the cwd must not collide: {predicted:?}"
            );
        }

        // The control: a candidate one level down still overlaps its own
        // directory, and only that directory.
        let hinted = vec!["/repo/src/new.rs".to_string()];
        let (_, predicted) = predict(&registry, Some("touch src"), "/repo", Some(&hinted)).await;
        let mut paths: Vec<&str> = predicted
            .iter()
            .map(|c| c.conflict.file_path.as_str())
            .collect();
        paths.sort();
        assert_eq!(paths, vec!["/repo/src/lib.rs", "/repo/src/main.rs"]);
    }

    #[tokio::test]
    async fn probe_conflicts_hinted_files_unioned() {
        let registry = FileRegistryManager::new();
        let extracted_path = "/repo/src/extracted.rs";
        let hinted_path = "/repo/src/hinted.rs";
        registry
            .register(
                &[extracted_path.to_string()],
                &unique_task_run_id("hint-extracted"),
                "Extracted Holder",
                None,
            )
            .await;
        registry
            .register(
                &[hinted_path.to_string()],
                &unique_task_run_id("hint-hinted"),
                "Hinted Holder",
                None,
            )
            .await;

        // Prompt mentions only the extracted path; hint covers the other.
        let prompt = format!("edit {extracted_path}");
        let hinted = vec![hinted_path.to_string()];
        let (candidates, predicted) =
            predict(&registry, Some(&prompt), "/repo", Some(&hinted)).await;

        // The candidate list carries both, the extracted one first.
        assert_eq!(
            candidates,
            vec![normalize_path(extracted_path), normalize_path(hinted_path)],
            "the union keeps the extracted order and appends the hint"
        );

        // predicted_collisions covers both holders, both at 1.0.
        for path in [extracted_path, hinted_path] {
            let row = collision_at(&predicted, path);
            assert!(
                (row.confidence - 1.0).abs() < f32::EPSILON,
                "{path}: confidence should be 1.0, got {}",
                row.confidence
            );
        }
    }

    /// A hint already among the extracted candidates is not listed twice.
    #[test]
    fn union_hinted_does_not_repeat_an_extracted_path() {
        let extracted = vec![normalize_path("/repo/src/a.rs")];
        let hinted = vec!["/repo/src/a.rs".to_string(), "/repo/src/b.rs".to_string()];
        let (candidates, hinted_set) = union_hinted(extracted, Some(&hinted));
        assert_eq!(
            candidates,
            vec![
                normalize_path("/repo/src/a.rs"),
                normalize_path("/repo/src/b.rs")
            ]
        );
        assert_eq!(hinted_set.len(), 2);
    }

    // =========================================================================
    // Phase 2 deltas: AI-extractor fan-in (regex ∪ AI), AiStatus telemetry,
    // union_and_dedupe.
    //
    // The AI-or-not branch lives in `run_ai_extractor(enabled, prompt, cwd)`
    // — a small async helper factored out of `probe_conflicts` so the
    // disabled-setting path doesn't require a live AI provider OR a way to
    // override the global settings singleton. Tests drive the helper
    // directly.
    // =========================================================================

    #[test]
    fn union_and_dedupe_empty_inputs() {
        // Both empty.
        let (out, ai_only) = union_and_dedupe(vec![], vec![], 50);
        assert!(out.is_empty());
        assert_eq!(ai_only, 0);

        // Regex empty, AI present.
        let (out, ai_only) = union_and_dedupe(vec![], vec!["a".into(), "b".into()], 50);
        assert_eq!(out, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(ai_only, 2);

        // AI empty, regex present.
        let (out, ai_only) = union_and_dedupe(vec!["a".into(), "b".into()], vec![], 50);
        assert_eq!(out, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(ai_only, 0);
    }

    #[test]
    fn probe_conflicts_union_dedupes_overlap() {
        // Regex returns ["a", "b"], AI returns ["b", "c"]. Expected union:
        // ["a", "b", "c"] (regex order preserved; AI-only "c" appended;
        // duplicate "b" dropped). ai_only_count == 1.
        let (out, ai_only) = union_and_dedupe(
            vec!["a".to_string(), "b".to_string()],
            vec!["b".to_string(), "c".to_string()],
            50,
        );
        assert_eq!(out, vec!["a".to_string(), "b".to_string(), "c".to_string()]);
        assert_eq!(ai_only, 1);
    }

    #[test]
    fn probe_conflicts_union_caps_at_50() {
        // Regex returns 30 distinct, AI returns 30 distinct. Cap = 50 →
        // result has exactly 50 (30 regex + first 20 AI). ai_only_count == 20.
        let regex: Vec<String> = (0..30).map(|i| format!("r{}", i)).collect();
        let ai: Vec<String> = (0..30).map(|i| format!("a{}", i)).collect();
        let (out, ai_only) = union_and_dedupe(regex.clone(), ai, 50);
        assert_eq!(out.len(), 50);
        // First 30 must be the regex paths in order.
        for (i, p) in regex.iter().enumerate() {
            assert_eq!(&out[i], p, "regex order should be preserved at index {}", i);
        }
        // Remaining 20 must be a0..a19.
        for i in 0..20 {
            assert_eq!(out[30 + i], format!("a{}", i));
        }
        assert_eq!(ai_only, 20);
    }

    #[tokio::test]
    async fn probe_conflicts_ai_disabled_setting_returns_disabled_status() {
        // Drive the AI-or-not branch directly so we don't need to mutate
        // the global settings singleton (`get_ai_settings()` reads a
        // process-wide store; tests run in parallel, so flipping it would
        // race other tests). The handler delegates the decision to
        // `run_ai_extractor(enabled, prompt, cwd)`; calling it with
        // `enabled = false` exercises the same code path the handler hits
        // when the user setting is off.
        let (paths, status) = run_ai_extractor(
            false,
            "fix the OAuth bug where tokens never expire",
            "/repo",
        )
        .await;
        assert!(paths.is_empty(), "no AI call → no AI paths");
        assert_eq!(status, AiStatus::Disabled);
    }

    #[tokio::test]
    async fn probe_conflicts_ai_status_ok_when_prompt_empty() {
        // `enabled = true` but prompt is empty after trim → the helper
        // short-circuits to `Ok` (not a failure: there was nothing to
        // extract from). ai_extracted_count would also be 0 in this case.
        let (paths, status) = run_ai_extractor(true, "", "/repo").await;
        assert!(paths.is_empty());
        assert_eq!(status, AiStatus::Ok);

        // Whitespace-only prompt is treated identically — `run_ai_extractor`
        // trims defensively (mirrors the `probe_conflicts` boundary trim),
        // so a direct caller passing whitespace doesn't burn an AI call.
        let (paths, status) = run_ai_extractor(true, "   ", "/repo").await;
        assert!(paths.is_empty());
        assert_eq!(status, AiStatus::Ok);

        // Tabs + newlines + spaces also count as whitespace.
        let (paths, status) = run_ai_extractor(true, "\t \n  \r", "/repo").await;
        assert!(paths.is_empty());
        assert_eq!(status, AiStatus::Ok);
    }

    #[tokio::test]
    async fn build_recent_git_log_handles_missing_dir() {
        // Best-effort: nonexistent cwd should not panic, just return empty.
        let log = build_recent_git_log("/this/path/definitely/does/not/exist/qontinui-test").await;
        assert!(log.is_empty());
    }

    #[tokio::test]
    async fn build_repo_tree_snippet_empty_cwd_is_empty() {
        let snippet = build_repo_tree_snippet("").await;
        assert!(snippet.is_empty());
    }

    // =========================================================================
    // Phase 1 lock-yield protocol tests
    //
    // The HTTP handlers themselves take `Arc<ApiState>`, which can't be
    // constructed in a unit test (real `tauri::AppHandle`). Following the
    // pattern documented at the top of this `mod tests` for
    // `probe_conflicts`, we drive the same composition the handlers
    // produce against a real `FileLockManager` + a standalone
    // `broadcast::Sender` — exactly the substrate the handlers depend on.
    // Any drift between handler and these tests would surface here first
    // because the handlers' core logic (info-check → release → emit) is
    // mirrored line-for-line below.
    //
    // The `event_broadcast` subscription verifies the payload shape the
    // frontend will consume (Phase 2+3 wire `useFileLockTracking.ts`
    // against this shape).
    // =========================================================================

    use crate::executor::file_registry::FileLockManager;
    use tokio::sync::broadcast;

    /// Mirror of `yield_lock`'s core logic without the `Arc<ApiState>`
    /// dependency. Identical sequence: info-check → release → conditional
    /// emit. Tests drive this directly. Any divergence from the handler's
    /// behavior should be caught by Phase 2's UI Bridge smoke (the
    /// integration is end-to-end manual at that phase per the plan).
    async fn yield_lock_core(
        manager: &FileLockManager,
        broadcaster: &broadcast::Sender<serde_json::Value>,
        file_path: &str,
        task_run_id: &str,
    ) -> (bool, String) {
        let info_before = manager.info().await;
        let normalized = normalize_path(file_path);
        let held_by_caller = info_before
            .iter()
            .any(|entry| entry.file_path == normalized && entry.holder_task_run_id == task_run_id);

        manager.release(file_path, task_run_id).await;

        if held_by_caller {
            let payload = serde_json::json!({
                "type": "file-lock-released",
                "file_path": &normalized,
                "task_run_id": task_run_id,
                "holder_name": task_run_id,
            });
            let _ = broadcaster.send(payload);
        }

        (held_by_caller, normalized)
    }

    /// Mirror of `request_yield`'s core logic without the `Arc<ApiState>`
    /// dependency. Identical payload shape — Phase 3's
    /// `useFileLockTracking.ts` listener will consume exactly this.
    fn request_yield_core(
        broadcaster: &broadcast::Sender<serde_json::Value>,
        file_path: &str,
        requester_task_run_id: &str,
        requester_name: &str,
        holder_task_run_id: &str,
    ) -> bool {
        let requested_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let payload = serde_json::json!({
            "type": "file-lock-yield-requested",
            "file_path": file_path,
            "requester_task_run_id": requester_task_run_id,
            "requester_name": requester_name,
            "holder_task_run_id": holder_task_run_id,
            "requested_at": requested_at_ms,
        });
        let _ = broadcaster.send(payload);
        true
    }

    /// Mirror of `signal_long_wait`'s core logic without the
    /// `Arc<ApiState>` dependency. Identical payload shape — Phase 3
    /// (stuck-session heartbeat) waiter listener consumes exactly this.
    fn signal_long_wait_core(
        broadcaster: &broadcast::Sender<serde_json::Value>,
        file_path: &str,
        holder_task_run_id: &str,
        holder_name: &str,
        estimated_remaining_ms: Option<u64>,
    ) -> bool {
        let signaled_at_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let payload = serde_json::json!({
            "type": "file-lock-long-wait-signaled",
            "file_path": file_path,
            "holder_task_run_id": holder_task_run_id,
            "holder_name": holder_name,
            "estimated_remaining_ms": estimated_remaining_ms,
            "signaled_at": signaled_at_ms,
        });
        let _ = broadcaster.send(payload);
        true
    }

    #[tokio::test]
    async fn yield_lock_non_owner_does_not_release() {
        let manager = FileLockManager::new();
        let (tx, mut rx) = broadcast::channel::<serde_json::Value>(16);

        manager.acquire("src/foo.rs", "task-A", "Session A").await;

        let (released, _path) = yield_lock_core(&manager, &tx, "src/foo.rs", "task-B").await;

        assert!(
            !released,
            "non-owner yield should report released=false (lock still held by task-A)"
        );

        // Lock survives.
        let info = manager.info().await;
        assert_eq!(info.len(), 1, "lock should remain in registry");
        assert_eq!(info[0].holder_task_run_id, "task-A");

        // No event emitted on a no-op yield. `try_recv` returns Empty.
        let recv_result = rx.try_recv();
        assert!(
            recv_result.is_err(),
            "expected no event on non-owner yield, got {:?}",
            recv_result
        );
    }

    #[tokio::test]
    async fn yield_lock_owner_releases_and_unblocks_waiter() {
        let manager = std::sync::Arc::new(FileLockManager::new());
        let (tx, mut rx) = broadcast::channel::<serde_json::Value>(16);

        manager.acquire("src/bar.rs", "task-A", "Session A").await;

        // task-C tries to acquire concurrently — must block on task-A's
        // lock until the yield fires `notify_waiters`. Use a clone so the
        // spawned future doesn't move the original out from under the
        // yield call.
        let manager_for_c = manager.clone();
        let acquire_handle = tokio::spawn(async move {
            manager_for_c
                .acquire("src/bar.rs", "task-C", "Session C")
                .await
        });

        // Give task-C a moment to start blocking on the lock so the
        // notify-after-release path is the one being exercised.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let (released, normalized) = yield_lock_core(&manager, &tx, "src/bar.rs", "task-A").await;

        assert!(released, "owner yield should report released=true");

        // task-C's blocked acquire should now resolve within the 5-sec
        // notify cycle. Cap our wait at 2 sec so the test fails fast if
        // `notify_waiters` was missed.
        let waited_for = tokio::time::timeout(std::time::Duration::from_secs(2), acquire_handle)
            .await
            .expect("task-C's acquire should resolve after yield")
            .expect("task-C's tokio task should not panic");

        assert_eq!(
            waited_for,
            Some("Session A".to_string()),
            "task-C should have waited for Session A"
        );

        // After yield, task-C holds the lock (acquired through the same
        // notify path the yield triggered).
        let info = manager.info().await;
        assert_eq!(info.len(), 1, "task-C should hold the lock now");
        assert_eq!(info[0].holder_task_run_id, "task-C");

        // Event emitted with the documented shape.
        let event = rx
            .try_recv()
            .expect("expected file-lock-released event on owner yield");
        assert_eq!(event["type"], "file-lock-released");
        assert_eq!(event["file_path"], serde_json::Value::String(normalized));
        assert_eq!(event["task_run_id"], "task-A");
        assert_eq!(event["holder_name"], "task-A");
    }

    #[tokio::test]
    async fn yield_lock_no_lock_present_is_noop() {
        let manager = FileLockManager::new();
        let (tx, mut rx) = broadcast::channel::<serde_json::Value>(16);

        // No prior acquire — yield against an unheld file.
        let (released, _) = yield_lock_core(&manager, &tx, "src/missing.rs", "task-A").await;

        assert!(
            !released,
            "yield against unheld file should report released=false"
        );
        assert!(
            manager.info().await.is_empty(),
            "registry should remain empty"
        );
        assert!(
            rx.try_recv().is_err(),
            "no event should fire when there was nothing to release"
        );
    }

    #[tokio::test]
    async fn request_yield_valid_payload_broadcasts_event() {
        let (tx, mut rx) = broadcast::channel::<serde_json::Value>(16);

        let requested = request_yield_core(&tx, "src/foo.rs", "task-A", "Session A", "task-B");
        assert!(requested, "yield-request should always return true");

        let event = rx
            .try_recv()
            .expect("expected file-lock-yield-requested event");
        assert_eq!(event["type"], "file-lock-yield-requested");
        assert_eq!(event["file_path"], "src/foo.rs");
        assert_eq!(event["requester_task_run_id"], "task-A");
        assert_eq!(event["requester_name"], "Session A");
        assert_eq!(event["holder_task_run_id"], "task-B");
        // requested_at is an epoch_ms u64; serde_json renders it as Number.
        // Assert it's present and non-zero (test runs on a real clock).
        let ts = event["requested_at"]
            .as_u64()
            .expect("requested_at should be a u64");
        assert!(ts > 0, "requested_at should be a real epoch_ms");
    }

    #[tokio::test]
    async fn request_yield_empty_file_path_still_broadcasts() {
        // Fire-and-forget: the holder's listener filters by
        // (holder_task_run_id, file_path), so an empty path produces a
        // no-match broadcast — not an error. Verify the endpoint still
        // returns requested:true and the event still fires (the listener
        // is the gate, not the producer).
        let (tx, mut rx) = broadcast::channel::<serde_json::Value>(16);

        let requested = request_yield_core(&tx, "", "task-A", "Session A", "task-B");
        assert!(requested);

        let event = rx
            .try_recv()
            .expect("event should fire even with empty file_path");
        assert_eq!(event["file_path"], "");
    }

    #[tokio::test]
    async fn signal_long_wait_valid_payload_broadcasts_event() {
        // Stuck-session heartbeat Phase 3: holder broadcasts that they
        // expect to be busy with `file_path` for a while. Verifies the
        // payload shape the waiter's `useFileLockTracking.ts` listener
        // consumes (snake_case keys, `null` estimated_remaining_ms when
        // not provided, real-clock signaled_at timestamp).
        let (tx, mut rx) = broadcast::channel::<serde_json::Value>(16);

        let signaled = signal_long_wait_core(&tx, "src/foo.rs", "task-B", "Session B", None);
        assert!(signaled, "signal-long-wait should always return true");

        let event = rx
            .try_recv()
            .expect("expected file-lock-long-wait-signaled event");
        assert_eq!(event["type"], "file-lock-long-wait-signaled");
        assert_eq!(event["file_path"], "src/foo.rs");
        assert_eq!(event["holder_task_run_id"], "task-B");
        assert_eq!(event["holder_name"], "Session B");
        // serde_json renders None as JSON null — the wait-side listener
        // omits the "(~Xm)" suffix when this is null/absent.
        assert!(
            event["estimated_remaining_ms"].is_null(),
            "estimated_remaining_ms should serialise as JSON null when None"
        );
        let ts = event["signaled_at"]
            .as_u64()
            .expect("signaled_at should be a u64");
        assert!(ts > 0, "signaled_at should be a real epoch_ms");
    }

    #[tokio::test]
    async fn signal_long_wait_with_estimate_serialises_as_number() {
        // When the holder supplies an estimate, the wire payload carries
        // it as a JSON number (NOT a string) — the waiter banner's
        // `formatEstimate` helper depends on the numeric shape.
        let (tx, mut rx) = broadcast::channel::<serde_json::Value>(16);

        let signaled =
            signal_long_wait_core(&tx, "src/foo.rs", "task-B", "Session B", Some(300_000));
        assert!(signaled);

        let event = rx
            .try_recv()
            .expect("expected file-lock-long-wait-signaled event");
        assert_eq!(event["estimated_remaining_ms"].as_u64(), Some(300_000));
    }

    #[tokio::test]
    async fn yield_round_trip_happy_path() {
        // Realistic end-to-end: A holds a file, B sends a yield-request,
        // A yields, B's blocked acquire unblocks. Exercises both endpoints
        // in the order Phase 3's UI flow would.
        let manager = std::sync::Arc::new(FileLockManager::new());
        let (tx, mut rx) = broadcast::channel::<serde_json::Value>(16);

        // A holds.
        manager.acquire("src/round.rs", "task-A", "Session A").await;

        // B sends yield-request (broadcast only; no state change).
        let requested = request_yield_core(&tx, "src/round.rs", "task-B", "Session B", "task-A");
        assert!(requested);
        let req_event = rx
            .try_recv()
            .expect("yield-request event should fire first");
        assert_eq!(req_event["type"], "file-lock-yield-requested");

        // B starts blocking on acquire.
        let manager_for_b = manager.clone();
        let acquire_handle = tokio::spawn(async move {
            manager_for_b
                .acquire("src/round.rs", "task-B", "Session B")
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // A (the holder) sees the request banner and clicks Yield.
        let (released, _) = yield_lock_core(&manager, &tx, "src/round.rs", "task-A").await;
        assert!(released, "A's yield should report released=true");

        let release_event = rx
            .try_recv()
            .expect("file-lock-released event should fire after yield");
        assert_eq!(release_event["type"], "file-lock-released");
        assert_eq!(release_event["task_run_id"], "task-A");

        // B unblocks within the notify cycle.
        let waited_for = tokio::time::timeout(std::time::Duration::from_secs(2), acquire_handle)
            .await
            .expect("B should unblock after A yields")
            .expect("B's tokio task should not panic");
        assert_eq!(waited_for, Some("Session A".to_string()));

        // Final state: B holds, no events left in queue.
        let info = manager.info().await;
        assert_eq!(info.len(), 1);
        assert_eq!(info[0].holder_task_run_id, "task-B");
        assert!(
            rx.try_recv().is_err(),
            "no extra events should be in the queue"
        );
    }

    #[tokio::test]
    async fn build_repo_tree_snippet_skips_dotted_and_build_dirs() {
        // Use the runner's own crate root — guaranteed to exist on every
        // dev machine and on CI (CARGO_MANIFEST_DIR is the src-tauri dir).
        let cwd = env!("CARGO_MANIFEST_DIR");
        let snippet = build_repo_tree_snippet(cwd).await;
        // Should not be empty for a real repo.
        assert!(
            !snippet.is_empty(),
            "expected non-empty snippet for {}, got empty",
            cwd
        );
        // Should not contain skipped dirs as standalone entries. The
        // skip is on the directory name itself; the substring check below
        // also catches any "target/foo" child entry that would have been
        // emitted if the parent had been recursed into.
        for forbidden in &["target/", "node_modules/", ".git/", "dist/", "build/"] {
            assert!(
                !snippet.contains(forbidden),
                "snippet should skip {}, got: {}",
                forbidden,
                snippet
            );
        }
        // Hard cap holds.
        assert!(
            snippet.len() <= 3072,
            "snippet should be ≤3KB, got {} bytes",
            snippet.len()
        );
    }
}
