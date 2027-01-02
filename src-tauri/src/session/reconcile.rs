//! Continuous, claude-process-anchored, evidence-graded session binder
//! (session-restore-redesign Phase 4 + launch-agnostic session binding).
//!
//! ## Why this exists
//!
//! The deterministic identity path — the runner pre-pins `--session-id` at spawn
//! and records authoritatively, the provider's SessionStart hook CONFIRMS it —
//! covers every session the runner launches AND every hand-typed `claude`/`clg`
//! that goes through the PATH shim. It does NOT cover the documented
//! non-deterministic edge: an **absolute-path** / shim-bypassing `claude`
//! invocation. Those launch a real provider whose session id the runner never
//! pinned and whose hook (delivered via the shim's `--settings`) never attached
//! — so the terminal hosts a live, unrecorded (or merely provisional) session.
//!
//! This pass closes that gap WITHOUT the mtime-capture race that
//! [`crate::commands::terminal::poll_and_record_session`] suffers. It runs from
//! the 45s liveness poll ([`run_reconcile_pass`] with `context = "periodic"`,
//! reusing that tick's process snapshot) and once at boot ([`run_at_boot`]), so
//! ANY session — however launched — converges on a recorded, restore-eligible
//! identity within one poll tick of writing its first transcript line.
//!
//! ## Evidence ladder (strongest first)
//!
//! 1. **Pinned / typed / hooked** — the deterministic path. A CONFIRMED record is
//!    owned by it and never re-bound here.
//! 2. **Cmdline-extracted** (rung 2): the live claude process's own argv carries
//!    `--session-id <uuid>` → that IS the identity. Bound `authoritative`,
//!    confirmed iff a transcript for that exact id already exists (else
//!    provisional until it does). No guessing. The cmdline query is TARGETED at
//!    exactly the anchor pids of unbound terminals — never a table-wide fetch —
//!    and fails open (unavailable ⇒ fall through to rung 3).
//!
//!    **Rung 2½ — provider registry** ([`provider_rung`]): Claude Code's own
//!    `<config>/sessions/<pid>.json` for the anchor pid, VALID per
//!    [`registry_row_validity`](crate::session::claude_session_registry::registry_row_validity)
//!    (live claude pid + matching `procStart`), names the id the process runs
//!    right now — including after an in-pane `/clear` / `/resume`. Bound
//!    `authoritative`, confirmed iff a transcript exists. Rung 3 runs only when
//!    there is no valid row, and a valid row's id is CLAIMED for every other
//!    pane so rung 3 cannot hand it to a sibling in the same cwd (the
//!    2026-10-20 `314176b7`/`601a25ac` mis-bind). A CONFIRMED record whose
//!    pane's valid row names another id is re-bound by the unguarded
//!    [`refresh_titles_pass`].
//! 3. **Observed** (rung 3): the claude descendant's **process start** anchors a
//!    transcript correlation — a candidate qualifies only when its FIRST event is
//!    at/after that start (minus skew). A UNIQUENESS gate is the safety: bind only
//!    when EXACTLY ONE candidate passes; >1 ⇒ skip this tick (a cross-terminal
//!    claimed-id set removes ids already bound to other live terminals, so two
//!    same-second launches converge across ticks). The transcript proves the
//!    session exists ⇒ `origin:"observed"` + confirmed ⇒ auto-resume eligible.
//!
//!    Rungs 2 and 3 both require a claude IMAGE in the pane's subtree. Accepted
//!    narrowing: a shim-bypassed claude whose image is not detected as claude
//!    (e.g. hosted under `node`) is no longer bound by this binder — such a
//!    pane is left alone, and the lifecycle poll already treats it as
//!    claude-absent. Likewise a freshly restored pane whose claude has not
//!    started yet is skipped by the boot pass and picked up by the periodic
//!    poll once its claude process appears.
//! 4. **Reconciled** (rung 4): the mtime guess AND the degraded rung-3 case
//!    where NO start anchor could be resolved (the process table yielded
//!    neither a claude nor a shell creation time). Without the anchor the
//!    post-start filter is a no-op and "unique in this cwd" is the only
//!    evidence left — which is exactly the guess this rung exists to grade
//!    down. Never auto-resumed: restore opens a plain terminal only. The
//!    grade follows the anchor, not the uniqueness gate.
//!
//! The anchor is the **claude descendant**, not the shell: anchoring on shell
//! start would admit a foreign same-cwd session started after the shell but
//! before claude. A pane with no claude image in its subtree is left alone —
//! never bound. The shell pid's start is a fallback anchor ONLY when a claude
//! image WAS found but its own start time is unknown.
//!
//! It also PRUNES the inverse: a **phantom** provisional record — an
//! authoritative-but-unconfirmed row written at spawn for a plain shell that
//! never ran a provider — with no live process AND no transcript. Pruning it
//! stops the restore classifier from ever auto-`--resume`-ing a session that
//! never existed.
//!
//! ## Demotes, does not delete
//!
//! `poll_and_record_session` (the 45s/180s mtime race) is DEMOTED to a
//! last-resort backstop — still callable, no longer the primary identity path.
//! Per the plan's "no silent cap" note, every session recovered ONLY via this
//! pass is `log()`-ed at INFO so binder-only recoveries are observable.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::process_capture::process_tree::ProcessSnapshot;
use crate::session::claude_activity::{read_provider_rows, ProviderAnchor, ProviderRowValidity};
use crate::session::claude_session_registry::RawRegistry;
use crate::session::duplicate_hosts::HandoffExclusions;
use crate::session::session_lifecycle_store::{
    SessionLifecycleStore, TerminalSessionRecord, ORIGIN_AUTHORITATIVE, ORIGIN_OBSERVED,
    ORIGIN_RECONCILED, UNZONED_ZONE_INDEX,
};
use crate::terminal::graceful_exit::PaneLook;
use qontinui_runner_lib::session_archive::discovery::config_dir_compare_key;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// The per-tick repair that writes a record's identity — its `config_dir`, and
/// its session id when the pane runs another — from its own pane's provider row
/// (D2 of plan
/// `2026-11-16-boot-reconcile-reverts-a-migrated-sessions-config-dir-so-the-next-migration-carries-a-stale-transcript`;
/// the re-key: plan `2026-11-27-coord-message-to-cross-account-pane-never-pushed`).
pub mod identity_repair;
pub mod resume_adoption;

mod provider_rung;
pub use provider_rung::{
    apply_registry_rebinds, decide_provider_rung, decide_registry_rebind, plan_registry_rebinds,
    rebind_confirmed_from_registry, valid_provider_row, valid_rows_for_ptys, RegistryRebind,
    ValidProviderRow,
};

/// One live PTY the reconcile considers, projected from
/// [`crate::terminal::manager::TerminalManager::list`].
#[derive(Debug, Clone)]
pub struct LivePty {
    /// Stable runner terminal id.
    pub terminal_id: String,
    /// The PTY child's pid (the shell, or `claude` itself for an agent pty).
    /// `None` when the manager couldn't resolve it — such a PTY can't be
    /// correlated and is skipped.
    pub pid: Option<u32>,
    /// Working directory the PTY was opened in (the transcript's project path).
    pub working_dir: String,
    /// Grid page this PTY belongs to.
    pub page_id: String,
    /// Tab title (best-effort label for a reconciled record).
    pub title: String,
    /// The claude-image descendant pid that anchors this PTY's correlation (its
    /// `--session-id` cmdline + its process start). `None` when no claude image
    /// is present in the subtree — [`run_reconcile`] then leaves the pane alone
    /// (a shell with no claude is never bound to a transcript). Callers may
    /// leave this `None`: [`run_reconcile_pass`] resolves it from that pass's
    /// process snapshot.
    pub ai_pid: Option<u32>,
    /// The anchor process's creation time (epoch seconds). `None` (or `<= 0`)
    /// with `ai_pid` resolved means the claude's own start is unknown — the
    /// correlation then degrades to the shell `pid`'s start, and failing that
    /// to the uniqueness gate alone.
    pub ai_start_unix: Option<i64>,
}

impl LivePty {
    /// Project one terminal-manager row into the reconcile's view — the ONE
    /// `TerminalInfo` → `LivePty` mapping. The claude anchor (`ai_pid` /
    /// `ai_start_unix`) is left `None`: [`run_reconcile_pass`] and
    /// [`run_at_boot`] resolve it from the snapshot they are handed.
    pub fn from_info(info: &crate::terminal::types::TerminalInfo) -> Self {
        LivePty {
            terminal_id: info.id.clone(),
            pid: info.pid,
            working_dir: info.working_dir.clone(),
            page_id: info.page_id.clone(),
            title: info.title.clone(),
            ai_pid: None,
            ai_start_unix: None,
        }
    }
}

/// A transcript candidate discovered on disk for a `(config_dir, project_path)`.
/// Mirrors the subset of [`crate::terminal::transcript::TranscriptSession`] the
/// correlation needs.
#[derive(Debug, Clone)]
pub struct TranscriptCandidate {
    pub session_id: String,
    pub config_dir: String,
    /// First-event timestamp as Unix epoch seconds (parsed from `started_at`).
    /// `None` when the transcript carried no parseable first timestamp — such a
    /// candidate can't be start-anchored and is rejected by the correlation.
    pub started_at_unix: Option<i64>,
}

/// Which origin a [`ReconcileAction::Bind`] records the session under — maps
/// directly to the store's `ORIGIN_*` consts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindOrigin {
    /// The runner KNOWS the id exactly — lifted from the anchor process's typed
    /// `--session-id` cmdline (rung 2). Auto-resume-eligible.
    Authoritative,
    /// A process-start-anchored, uniquely-correlated transcript bind (rung 3) —
    /// the transcript proves the session exists. A CONFIRMED observed row is
    /// auto-resume-eligible (unlike the conservative `reconciled` mtime guess).
    Observed,
    /// A uniquely-correlated transcript bind whose START ANCHOR WAS UNAVAILABLE
    /// (rung 4) — the process table gave us neither the claude nor the shell
    /// creation time, so the post-start filter could not run and the only
    /// evidence left is "exactly one transcript lives in this cwd". That is the
    /// mtime-guess class: it can name a foreign session, so it is graded
    /// `reconciled`, which the frontend's `classifyRestoreAction` restores
    /// `terminal-only` — a plain terminal, no resume typed for the guessed id.
    /// Auto-resume MUST follow the anchor, not the uniqueness gate alone.
    Reconciled,
}

impl BindOrigin {
    /// The store `origin` const this maps to.
    pub fn as_origin_const(self) -> &'static str {
        match self {
            BindOrigin::Authoritative => ORIGIN_AUTHORITATIVE,
            BindOrigin::Observed => ORIGIN_OBSERVED,
            BindOrigin::Reconciled => ORIGIN_RECONCILED,
        }
    }
}

/// What the reconcile decided for one live PTY / record (pure outcome, so the
/// correlation is unit-testable without a live process table or disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileAction {
    /// Correlated this live PTY to a session identity — write/refresh a record
    /// under `session_id` with `origin`. `confirmed` = the identity is proven (a
    /// transcript exists for it), so the record is written CONFIRMED. An
    /// unconfirmed Bind (a typed `--session-id` whose transcript hasn't appeared
    /// yet) is written provisional. Carries the transcript's `config_dir` only
    /// when exactly one root holds it — empty when no transcript exists yet or
    /// when several roots hold one (see `sole_candidate_root`).
    Bind {
        terminal_id: String,
        session_id: String,
        config_dir: String,
        origin: BindOrigin,
        confirmed: bool,
    },
    /// Rung 3 had MORE THAN ONE passing candidate — the observed bind can't be
    /// uniquely resolved this tick. Skip it (no write); a later tick, with a
    /// sibling claimed or a candidate aged out, may disambiguate.
    SkipAmbiguous { terminal_id: String },
    /// The PTY already has a confirmed record, OR no candidate qualified — leave
    /// it to the deterministic path / a later tick. No write.
    LeaveAlone { terminal_id: String },
    /// A phantom provisional record (authoritative-but-unconfirmed, no live
    /// process, no transcript) — PRUNE it so it never auto-resumes.
    PrunePhantom { session_id: String },
}

/// Skew tolerance (seconds) for the "transcript started AFTER the process"
/// anchor. WMI/`/proc` creation times are second-granular and a provider can
/// write its first transcript record a beat before/after its own process-start
/// is observed, so accept a transcript whose first event is within this slack
/// before the process start, not strictly after.
const START_ANCHOR_SKEW_SECS: i64 = 5;

/// Pure correlation core: decide a [`ReconcileAction`] for one live PTY, graded
/// by evidence strength.
///
/// - **Confirmed record** ⇒ `LeaveAlone` (the deterministic path owns it).
/// - **Rung 2 (cmdline):** `cmdline_session_id = Some(id)` ⇒ the anchor process
///   typed its own `--session-id`, so that IS the identity — `Bind`
///   `Authoritative`, `confirmed` iff a transcript for `id` already exists (else
///   provisional). No guessing. EXCEPT when `id`'s open record already sits on
///   ANOTHER terminal that is live in this pass (`cmdline_id_live_owner`) ⇒
///   `LeaveAlone`: see the rung-2 body.
/// - **Rung 3 (observed):** else correlate to `candidates` that are BOTH
///   post-start (`started + skew >= anchor_start_unix`) AND not already
///   `claimed_ids`. UNIQUENESS gate: exactly one passes ⇒ `Bind` `confirmed`;
///   >1 passes ⇒ `SkipAmbiguous` (retry next tick); 0 pass ⇒ `LeaveAlone`.
/// - **Rung 4 (degraded):** `anchor_start_unix <= 0` disables the start filter
///   (the uniqueness gate still applies), so the bind rests on "unique in this
///   cwd" alone. It is therefore graded `Reconciled` — restored as a plain
///   terminal (`terminal-only`), never auto-resumed. The grade tracks the
///   anchor; only an anchored bind earns
///   `Observed`.
///
/// - **Rung 2½ (provider registry):** `provider_row = Some(row)` (a VALID
///   `<config>/sessions/<pid>.json` row for the anchor pid) ⇒ `Bind`
///   `Authoritative` for that id — see [`provider_rung::decide_provider_rung`].
///   A row that DISAGREES with the argv id discards the argv id first, so the
///   `cmdline_id_live_owner` guard (which is about the argv id) does not apply
///   to it; a row whose id another live pane also runs, or a migration
///   hand-off pane, never reaches this fn ([`provider_rung::binder_exclusion`]),
///   and neither does a row whose id's open record sits on another live,
///   anchored pane not proven (by its own valid row) to run a different id —
///   rung 2½'s live-owner guard, applied by [`run_reconcile_with_provider`].
///
/// `anchor_start_unix` is the claude anchor's creation time (epoch seconds);
/// `claimed_ids` are session ids already bound to OTHER live terminals — removing
/// them lets two same-second launches converge across ticks (each terminal claims
/// one, disambiguating the other). `cmdline_id_live_owner` is the terminal of the
/// OPEN record for `cmdline_session_id`, when that terminal is live in this pass
/// AND still hosts a claude anchor (a pane whose claude exited does not count)
/// whose own argv does not name a DIFFERENT session (a pane reused for another
/// session does not count either).
pub fn decide_bind_for_live_pty(
    pty: &LivePty,
    existing: Option<&TerminalSessionRecord>,
    anchor_start_unix: i64,
    cmdline_session_id: Option<&str>,
    candidates: &[TranscriptCandidate],
    claimed_ids: &HashSet<String>,
    cmdline_id_live_owner: Option<&str>,
    provider_row: Option<&ValidProviderRow>,
) -> ReconcileAction {
    // A confirmed record (the hook fired / a prior bind confirmed it) is owned
    // by the deterministic path — never re-bind it.
    if let Some(rec) = existing {
        if rec.confirmed_at.is_some() {
            return ReconcileAction::LeaveAlone {
                terminal_id: pty.terminal_id.clone(),
            };
        }
    }

    // A VALID provider row that DISAGREES with the argv wins: the argv is the
    // id the process was LAUNCHED with, and an in-pane `/clear` or `/resume`
    // since then has moved it to the id the registry names (2026-10-23 review
    // fix 6). When they agree, rung 2 binds exactly as before.
    let cmdline_session_id = match (cmdline_session_id, provider_row) {
        (Some(id), Some(row)) if id != row.session_id => None,
        (id, _) => id,
    };

    // RUNG 2 — the id the anchor's own argv NAMES (`--session-id`, `--resume`,
    // `-r` — see `process_tree::parse_session_id_from_cmdline`) IS the identity:
    // the live process is demonstrably running under it. No correlation guess:
    // bind it authoritative. It's confirmed only if a real transcript for that
    // exact id is already on disk; otherwise it's provisional (the transcript
    // will appear a tick or two later and a hook / the next tick confirms it).
    //
    // One session cannot run in two panes, so when its open record already sits
    // on ANOTHER pane that is live in this pass, the argv is not a reason to move
    // it. That is an account migration's settle window: the old pane still runs
    // `claude --resume <id>` after the row has moved to the new pane, and
    // re-pointing the row back is the cross-pane re-point of coord finding
    // f0a0c310. This is the decision-level half of qontinui-runner#2919's
    // `RowOnLivePane` refusal at the write.
    if let Some(id) = cmdline_session_id {
        if cmdline_id_live_owner.is_some_and(|owner| owner != pty.terminal_id) {
            return ReconcileAction::LeaveAlone {
                terminal_id: pty.terminal_id.clone(),
            };
        }
        return ReconcileAction::Bind {
            terminal_id: pty.terminal_id.clone(),
            session_id: id.to_string(),
            config_dir: sole_candidate_root(candidates, id),
            origin: BindOrigin::Authoritative,
            confirmed: candidates.iter().any(|c| c.session_id == id),
        };
    }

    // RUNG 2½ — the provider's own live registry names the id this pid is
    // running under (a VALID row only — see `provider_rung`). Same grade as a
    // typed id; rung 3's guess runs only when there is no such row.
    if let Some(row) = provider_row {
        return provider_rung::decide_provider_rung(pty, row, candidates);
    }

    // RUNG 3 — observed. Keep only post-start, unclaimed candidates; the start
    // filter rejects a foreign long-running session whose transcript merely got
    // appended to in this window (its first event predates the anchor) — the
    // exact failure the mtime race makes. The uniqueness gate is the safety:
    // bind ONLY when exactly one SESSION survives.
    //
    // The gate counts sessions, not files: a migrated session leaves a copy of
    // its transcript under every root it ran in (the carry never deletes its
    // source), so one session can arrive here as several candidates with the
    // same id. Those are deduplicated by id, so a migrated session is still a
    // single candidate, and its config dir is settled by `sole_candidate_root`.
    let mut passing: Vec<&TranscriptCandidate> = Vec::new();
    for cand in candidates {
        let post_start = anchor_start_unix <= 0
            || cand
                .started_at_unix
                .map(|s| s + START_ANCHOR_SKEW_SECS >= anchor_start_unix)
                .unwrap_or(false);
        if post_start
            && !claimed_ids.contains(&cand.session_id)
            && !passing.iter().any(|p| p.session_id == cand.session_id)
        {
            passing.push(cand);
        }
    }

    // The grade follows the EVIDENCE, not the uniqueness gate. With a live
    // anchor the bind is start-filtered and earns `observed` (auto-resume). With
    // no anchor the filter above was a no-op, so "unique in this cwd" is all we
    // have — the same guess `reconciled` exists to grade down. Grading it
    // `observed` would let the weakest evidence take the strongest path.
    let correlated_origin = if anchor_start_unix > 0 {
        BindOrigin::Observed
    } else {
        BindOrigin::Reconciled
    };

    match passing.as_slice() {
        [cand] => ReconcileAction::Bind {
            terminal_id: pty.terminal_id.clone(),
            session_id: cand.session_id.clone(),
            config_dir: sole_candidate_root(candidates, &cand.session_id),
            origin: correlated_origin,
            confirmed: true,
        },
        [] => ReconcileAction::LeaveAlone {
            terminal_id: pty.terminal_id.clone(),
        },
        _ => ReconcileAction::SkipAmbiguous {
            terminal_id: pty.terminal_id.clone(),
        },
    }
}

/// The config dir a [`ReconcileAction::Bind`] for `session_id` may carry: the
/// root of the transcript candidates holding that id when exactly ONE distinct
/// root does, else the empty string.
///
/// The empty string means "no config-dir evidence": `record_open` normalizes it
/// to `None`, and its sticky `config_dir` rule then keeps whatever the record
/// already holds. A guess can therefore never overwrite a known value.
///
/// The bind used to take the FIRST candidate holding the id. Candidates arrive
/// in `find_transcript_config_dirs()` order, and the transcript carry never deletes
/// its source, so after an account migration both roots hold the transcript and
/// the first one in the roster won: on device 4b426e2b (2026-11-15) a boot
/// reconcile re-wrote a session migrated to `.claude-erik` back to `~/.claude`
/// (roster index 0), and the next migration carried that root's stale copy.
/// Which root a live session runs under is pid-exact evidence, the pane's
/// provider row, which [`identity_repair`] applies from the next tick on (a
/// record this tick wrote is past that tick's pre-evidence snapshot).
///
/// Spellings of one root (separators, a trailing slash, Windows case) are one
/// root: [`config_dir_compare_key`] is the comparison.
fn sole_candidate_root(candidates: &[TranscriptCandidate], session_id: &str) -> String {
    let mut roots = candidates
        .iter()
        .filter(|c| c.session_id == session_id)
        .map(|c| c.config_dir.as_str())
        .filter(|root| !root.trim().is_empty());
    let Some(first) = roots.next() else {
        return String::new();
    };
    let first_key = config_dir_compare_key(first);
    if roots.all(|root| config_dir_compare_key(root) == first_key) {
        first.to_string()
    } else {
        String::new()
    }
}

/// Pure phantom detector: is `rec` a phantom provisional record that should be
/// pruned? True iff the record is authoritative-but-unconfirmed AND there is no
/// live PTY hosting it AND no transcript exists for it on disk.
///
/// `live_terminal_ids` is the set of currently-live PTY terminal ids;
/// `has_transcript` reports whether a transcript file exists for the record's
/// session id (injected so the check is testable without disk).
pub fn is_phantom_record(
    rec: &TerminalSessionRecord,
    live_terminal_ids: &HashSet<String>,
    has_transcript: bool,
) -> bool {
    // Only authoritative-but-PROVISIONAL rows are phantom candidates. A
    // confirmed row had a real hook; a reconciled/observed row was already
    // start-anchored to a transcript; neither is a phantom.
    let authoritative = rec
        .origin
        .as_deref()
        .map(|o| o == ORIGIN_AUTHORITATIVE)
        .unwrap_or(false);
    if !authoritative || rec.confirmed_at.is_some() {
        return false;
    }
    // A live PTY hosting it (by terminal id) means the session may still
    // confirm via a late hook — not a phantom yet.
    if live_terminal_ids.contains(&rec.terminal_id) {
        return false;
    }
    // The decisive signal: no transcript on disk ⇒ the pinned `--session-id`
    // was never used by a real provider ⇒ phantom shell.
    !has_transcript
}

/// Build the open record to write for a [`ReconcileAction::Bind`], stamped with
/// `origin` (`authoritative` for a rung-2 cmdline bind, `observed` for a rung-3
/// unique correlation) and, when `confirmed`, with `confirmed_at` ALREADY SET.
///
/// The confirmation is stamped HERE (rather than via a follow-up
/// [`SessionLifecycleStore::confirm_session`]) on purpose: `record_open`'s
/// single-tenant-terminal supersede fires for an AUTHORITATIVE **or CONFIRMED**
/// incoming bind, so an `observed` bind only retires the identity seam's
/// unconfirmed sibling if it arrives at `record_open` ALREADY confirmed. A
/// separate post-hoc `confirm_session` would flip the flag after the supersede
/// scan had already declined to run — leaving the orphan open (the exact class
/// this closes).
///
/// `zone_index` is passed IN rather than defaulted here. This module binds an
/// IDENTITY; it has no view of the grid, so it knows nothing about layout — and
/// [`SessionLifecycleStore::record_open`] takes `zone_index` unconditionally
/// (it is also the frontend zone-move backstop's write path, which must be able
/// to move a session to any zone INCLUDING [`UNZONED_ZONE_INDEX`], so the store
/// cannot tell an assertion from an omission). Writing the sentinel here on
/// every poll therefore ERASED the real zone: the backstop had already
/// corrected the record, saw no further change against its own ledger, and
/// never re-emitted — so `placement.zoneIndex` read `-1` for every session in
/// the store and the session-info dropdown could not report where a session
/// lives. The caller passes the zone the terminal's existing open record
/// already carries, so an unknown never overwrites a known value.
fn bind_record(
    pty: &LivePty,
    session_id: &str,
    config_dir: &str,
    origin: &str,
    confirmed: bool,
    zone_index: i32,
) -> TerminalSessionRecord {
    TerminalSessionRecord::bound_to_pane(
        session_id,
        config_dir,
        origin,
        confirmed.then(|| chrono::Utc::now().timestamp_millis()),
        crate::session::session_lifecycle_store::PaneBinding {
            terminal_id: pty.terminal_id.clone(),
            working_dir: Some(pty.working_dir.clone()),
            page_id: pty.page_id.clone(),
            zone_index,
            title: Some(pty.title.clone()),
            // Claude Code by name, not a default: every bind rests on Claude
            // Code's own evidence (its transcripts, its session registry, or
            // the argv of an anchor `anchor_live_ptys` proved is not another
            // CLI's).
            provider: qontinui_runner_lib::cli_profile::claude::ID.to_string(),
        },
    )
}

/// Lazily-evaluated transcript discovery for a `(working_dir)` — finds the
/// candidate transcripts the correlation ranks. Injected into [`run_reconcile`]
/// so the drivers can wire the real disk scan while tests inject fixtures.
pub trait TranscriptIndex {
    /// Candidate transcripts for the given project working dir (across every
    /// known config dir). Empty when nothing on disk matches.
    fn candidates_for(&self, working_dir: &str) -> Vec<TranscriptCandidate>;
    /// Whether ANY transcript exists for `session_id` (used by the phantom
    /// detector). Cheap existence probe.
    fn transcript_exists(&self, session_id: &str, working_dir: Option<&str>) -> bool;
}

/// Run the reconcile/bind pass against the store. Pure orchestration over the
/// injected live-PTY set + process snapshot + transcript index + per-anchor-pid
/// cmdline ids, so the whole flow is unit-testable; [`run_reconcile_pass`] wires
/// the real sources.
///
/// `cmdline_ids` maps an anchor pid ([`LivePty::ai_pid`]) to the `--session-id`
/// UUID parsed from that process's argv — the rung-2 evidence. An empty map (the
/// cmdline query failed, or found nothing) simply degrades every terminal to the
/// rung-3 transcript correlation: fail-open by construction.
///
/// Returns the actions taken (for logging/tests). Side effects: each `Bind`
/// writes a record (CONFIRMED when the bind is confirmed); each `PrunePhantom`
/// removes the row. `LeaveAlone` / `SkipAmbiguous` are no-ops.
pub fn run_reconcile<I: TranscriptIndex>(
    store: &SessionLifecycleStore,
    live: &[LivePty],
    snapshot: &ProcessSnapshot,
    index: &I,
    cmdline_ids: &HashMap<u32, String>,
) -> Vec<ReconcileAction> {
    run_reconcile_with_provider(
        store,
        live,
        snapshot,
        index,
        cmdline_ids,
        &HashMap::new(),
        &HandoffExclusions::default(),
    )
}

/// [`run_reconcile`] with the provider-registry rung armed: `provider_rows`
/// maps an anchor pid to its VALID provider row
/// ([`valid_rows_for_ptys`]). Every row's id is pre-claimed so rung 3 never
/// binds a session the provider says another live pane is running. A pane
/// [`provider_rung::binder_exclusion`] names — its row's id is forked across
/// panes, or it is one side of a migration hand-off (`exclusions`) — is left
/// alone at every rung.
pub fn run_reconcile_with_provider<I: TranscriptIndex>(
    store: &SessionLifecycleStore,
    live: &[LivePty],
    snapshot: &ProcessSnapshot,
    index: &I,
    cmdline_ids: &HashMap<u32, String>,
    provider_rows: &HashMap<u32, ValidProviderRow>,
    exclusions: &HandoffExclusions,
) -> Vec<ReconcileAction> {
    let forked = provider_rung::forked_session_ids(live.iter(), provider_rows);
    let live_terminal_ids: HashSet<String> = live.iter().map(|p| p.terminal_id.clone()).collect();
    // Live panes that still host a claude anchor this pass. Only such a pane
    // can be the live OWNER the rung-2 guard defers to: a pane whose claude
    // exited (its shell lives on) no longer runs the session, so a real
    // `--resume` elsewhere must still be able to take the row.
    //
    // Keyed to the anchor pid so the guard can also read the owner's OWN argv:
    // a live, anchored owner whose claude now names a DIFFERENT session (the
    // pane was reused for another `claude --resume`) no longer runs this one,
    // and must not hold its row hostage. An owner whose argv names nothing
    // (no typed id, or the cmdline query missed it) still counts as live —
    // absence of evidence is not evidence of a switch, and the f0a0c310
    // re-point is the costlier error.
    let anchored_terminal_pids: HashMap<&str, u32> = live
        .iter()
        .filter_map(|p| p.ai_pid.map(|pid| (p.terminal_id.as_str(), pid)))
        .collect();
    // Session ids already owned by a CONFIRMED open row can't be re-bound to a
    // different live terminal — seed the claim set so the uniqueness gate sees
    // them, and grow it as this pass binds more (two same-second launches then
    // converge: each terminal claims one, disambiguating the other).
    let mut claimed_ids: HashSet<String> = store
        .open_records()
        .into_iter()
        .filter(|r| r.confirmed_at.is_some())
        .map(|r| r.claude_session_id)
        .collect();
    // The provider says these ids are running in specific live pids right now:
    // no OTHER pane's rung-3 guess may take one.
    claimed_ids.extend(provider_rows.values().map(|r| r.session_id.clone()));
    let mut actions = Vec::new();

    // 1) Bind live PTYs lacking a confirmed record.
    for pty in live {
        let existing = store.find_open_by_terminal(&pty.terminal_id);
        // Steady state: a CONFIRMED terminal is owned by the deterministic path
        // — short-circuit BEFORE the disk scan, so a fully-bound fleet does zero
        // transcript work per tick.
        if existing
            .as_ref()
            .map(|r| r.confirmed_at.is_some())
            .unwrap_or(false)
        {
            actions.push(ReconcileAction::LeaveAlone {
                terminal_id: pty.terminal_id.clone(),
            });
            continue;
        }

        // A pane with NO claude image in its subtree is never bound. Without
        // this, the shell's start time became the anchor and ANY same-cwd
        // transcript started after the shell qualified — a bare shell pane got
        // a confirmed `observed` row for an unrelated session (2026-09-30:
        // shell d8d6a412 bound to 01bcee5d), and the next restore typed
        // `claude --resume` into a fresh pane. A claude that is present but
        // not detected by image name is confirmed by its pinned id + the
        // SessionStart hook instead.
        if pty.ai_pid.is_none() {
            actions.push(ReconcileAction::LeaveAlone {
                terminal_id: pty.terminal_id.clone(),
            });
            continue;
        }

        // Anchor on the CLAUDE descendant's start when resolved. The shell
        // pid's start is a fallback ONLY for a present claude whose own start
        // is unknown — dropping it would downgrade a real session from
        // `Observed` (auto-resume) to `Reconciled`.
        let anchor_start = pty.ai_start_unix.filter(|s| *s > 0).unwrap_or_else(|| {
            pty.pid
                .and_then(|pid| snapshot.creation_times.get(&pid).copied())
                .unwrap_or(0)
        });
        let cmdline_sid: Option<&str> = pty
            .ai_pid
            .and_then(|pid| cmdline_ids.get(&pid))
            .map(|s| s.as_str());
        let provider_row = pty.ai_pid.and_then(|pid| provider_rows.get(&pid));
        if let Some(why) =
            provider_rung::binder_exclusion(&pty.terminal_id, provider_row, &forked, exclusions)
        {
            tracing::debug!(
                terminal_id = %pty.terminal_id,
                why,
                "session binder: pane left alone this pass"
            );
            actions.push(ReconcileAction::LeaveAlone {
                terminal_id: pty.terminal_id.clone(),
            });
            continue;
        }
        let candidates = index.candidates_for(&pty.working_dir);
        // Read per terminal, not once per pass: a bind earlier in this pass may
        // already have moved the row.
        //
        // The owner's own VALID provider row outranks its argv here as it does
        // for binding (fix 6): an owner whose row names this session runs it
        // whatever its launch argv says, and one whose row names another does
        // not. Without the first half, a record rung 2½ had moved onto a pane
        // launched as `--resume P` was moved straight back by the next pane's
        // stale argv (2026-12 review A7).
        let cmdline_id_live_owner: Option<String> = cmdline_sid
            .and_then(|sid| store.get(sid))
            .filter(|r| {
                r.state == "open"
                    && anchored_terminal_pids
                        .get(r.terminal_id.as_str())
                        .is_some_and(|owner_pid| match provider_rows.get(owner_pid) {
                            Some(owner_row) => Some(owner_row.session_id.as_str()) == cmdline_sid,
                            None => cmdline_ids
                                .get(owner_pid)
                                .is_none_or(|owner_sid| Some(owner_sid.as_str()) == cmdline_sid),
                        })
            })
            .map(|r| r.terminal_id);
        let via_provider =
            provider_row.is_some_and(|row| cmdline_sid.is_none_or(|id| id != row.session_id));
        // Rung 2½'s live-owner guard (A7), the twin of rung 2's: a row's id
        // whose open record sits on ANOTHER live, anchored pane is not moved
        // here unless that pane is PROVEN to run a different id — its own
        // valid row names one. Its argv does not prove it (the argv is exactly
        // what a valid row outranks), and an owner with no valid row may still
        // run the session: moving the record would hand the next pass's rung 2
        // a reason to move it back, every tick.
        if via_provider {
            if let Some(owner) = provider_row
                .and_then(|row| store.get(&row.session_id))
                .filter(|r| {
                    r.state == "open"
                        && r.terminal_id != pty.terminal_id
                        && anchored_terminal_pids
                            .get(r.terminal_id.as_str())
                            .is_some_and(|owner_pid| {
                                provider_rows.get(owner_pid).is_none_or(|owner_row| {
                                    owner_row.session_id == r.claude_session_id
                                })
                            })
                })
                .map(|r| r.terminal_id)
            {
                tracing::debug!(
                    terminal_id = %pty.terminal_id,
                    owner_terminal = %owner,
                    "session binder: provider-row bind withheld — the session's record sits on another live pane not proven to run a different id"
                );
                actions.push(ReconcileAction::LeaveAlone {
                    terminal_id: pty.terminal_id.clone(),
                });
                continue;
            }
        }
        let action = decide_bind_for_live_pty(
            pty,
            existing.as_ref(),
            anchor_start,
            cmdline_sid,
            &candidates,
            &claimed_ids,
            cmdline_id_live_owner.as_deref(),
            provider_row,
        );
        match &action {
            ReconcileAction::Bind {
                session_id,
                config_dir,
                origin,
                confirmed,
                ..
            } => {
                // Carry the zone the terminal's existing open record already
                // holds. `existing` is keyed on the TERMINAL, which is the
                // right key: the zone is a property of where the PTY sits in
                // the grid, not of the session id that happens to own it — so
                // this survives a bind that supersedes a differently-keyed
                // sibling row on the same terminal. No record yet ⇒ genuinely
                // unknown ⇒ the sentinel, which is honest rather than lossy.
                let zone_index = existing
                    .as_ref()
                    .map(|r| r.zone_index)
                    .unwrap_or(UNZONED_ZONE_INDEX);
                // A confirmed bind is written CONFIRMED (see `bind_record`) so
                // `record_open`'s supersede retires the identity seam's
                // unconfirmed sibling on this terminal in the same write.
                store.record_open(bind_record(
                    pty,
                    session_id,
                    config_dir,
                    origin.as_origin_const(),
                    *confirmed,
                    zone_index,
                ));
                if *confirmed {
                    // Claim the id so no other live terminal in this pass binds
                    // it too.
                    claimed_ids.insert(session_id.clone());
                }
                match origin {
                    BindOrigin::Observed => {
                        // "No silent cap": a session recovered ONLY via the
                        // observed correlation is observable (the shim-bypass
                        // edge).
                        tracing::info!(
                            terminal_id = %pty.terminal_id,
                            claude_session = %session_id,
                            working_dir = %pty.working_dir,
                            confirmed = *confirmed,
                            "session binder: bound a launch-agnostic session via process-start-anchored transcript correlation"
                        );
                    }
                    BindOrigin::Authoritative if via_provider => {
                        tracing::info!(
                            terminal_id = %pty.terminal_id,
                            claude_session = %session_id,
                            pid = ?pty.ai_pid,
                            confirmed = *confirmed,
                            "session binder: bound a session from the provider's live registry"
                        );
                    }
                    BindOrigin::Authoritative => {
                        tracing::debug!(
                            terminal_id = %pty.terminal_id,
                            claude_session = %session_id,
                            confirmed = *confirmed,
                            "session binder: bound authoritative session from the session-id flag on its command line"
                        );
                    }
                    BindOrigin::Reconciled => {
                        // Degraded rung 4: no start anchor was resolvable, so the
                        // bind rests on the uniqueness gate alone and is written
                        // `reconciled`, which restore opens as a plain terminal
                        // (terminal-only, never auto-resumed). Logged at info
                        // (not debug) because a
                        // recurring one means the process table is failing to
                        // yield creation times — the anchor, not the bind, is the
                        // thing to fix.
                        tracing::info!(
                            terminal_id = %pty.terminal_id,
                            claude_session = %session_id,
                            working_dir = %pty.working_dir,
                            "session binder: no start anchor available — bound the unique cwd transcript as RECONCILED (restores as a plain terminal, never auto-resumed)"
                        );
                    }
                }
            }
            ReconcileAction::SkipAmbiguous { terminal_id } => {
                tracing::debug!(
                    terminal_id = %terminal_id,
                    working_dir = %pty.working_dir,
                    "session binder: >1 candidate transcript — skipping ambiguous bind this pass"
                );
            }
            ReconcileAction::LeaveAlone { .. } => {}
            ReconcileAction::PrunePhantom { .. } => {}
        }
        actions.push(action);
    }

    // 2) Prune phantom provisional records (no live PTY, no transcript).
    for rec in store.open_records() {
        let has_transcript =
            index.transcript_exists(&rec.claude_session_id, rec.working_dir.as_deref());
        if is_phantom_record(&rec, &live_terminal_ids, has_transcript) {
            store.remove_session(&rec.claude_session_id);
            tracing::info!(
                claude_session = %rec.claude_session_id,
                terminal_id = %rec.terminal_id,
                "session reconcile: pruned phantom provisional record (authoritative-but-unconfirmed, no live process, no transcript)"
            );
            actions.push(ReconcileAction::PrunePhantom {
                session_id: rec.claude_session_id,
            });
        }
    }

    actions
}

// ---------------------------------------------------------------------------
// Drivers — wire the real live-PTY set, process snapshot, cmdline query, and
// disk scan.
// ---------------------------------------------------------------------------

/// Real [`TranscriptIndex`] backed by [`crate::terminal::transcript`] — scans
/// every known Claude config dir for transcripts of a project path.
#[derive(Debug)]
pub struct DiskTranscriptIndex {
    config_dirs: Vec<PathBuf>,
}

impl DiskTranscriptIndex {
    pub fn discover() -> Self {
        Self {
            config_dirs: crate::terminal::transcript::find_transcript_config_dirs(
                &qontinui_runner_lib::cli_profile::claude::PROFILE,
            ),
        }
    }

    /// An index over exactly `config_dirs` — for a caller (and a test) that
    /// names the dirs instead of discovering them.
    pub fn with_config_dirs(config_dirs: Vec<PathBuf>) -> Self {
        Self { config_dirs }
    }

    /// Every top-level session transcript under every known config dir:
    /// `<config_dir>/projects/<encoded project>/<session id>.jsonl`, with the
    /// stat a cache keys on. Subagent transcripts (nested one level deeper)
    /// are not sessions and are not listed. An unreadable directory or file is
    /// skipped — the caller reports how many it listed, never "none exist".
    pub fn transcript_files(&self) -> Vec<TranscriptFile> {
        let mut out = Vec::new();
        for config_dir in &self.config_dirs {
            let Ok(projects) = std::fs::read_dir(config_dir.join("projects")) else {
                continue;
            };
            for project in projects.flatten() {
                let Ok(files) = std::fs::read_dir(project.path()) else {
                    continue;
                };
                for file in files.flatten() {
                    let path = file.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                        continue;
                    }
                    let Some(session_id) = path.file_stem().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    let Ok(meta) = file.metadata() else { continue };
                    if !meta.is_file() {
                        continue;
                    }
                    let mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(0);
                    out.push(TranscriptFile {
                        session_id: session_id.to_string(),
                        config_dir: config_dir.clone(),
                        path: path.clone(),
                        mtime_ms,
                        size: meta.len(),
                    });
                }
            }
        }
        out
    }
}

/// One transcript on disk, as [`DiskTranscriptIndex::transcript_files`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptFile {
    pub session_id: String,
    pub config_dir: PathBuf,
    pub path: PathBuf,
    /// Modification time, Unix millis (0 when the platform could not say).
    pub mtime_ms: i64,
    pub size: u64,
}

impl TranscriptIndex for DiskTranscriptIndex {
    fn candidates_for(&self, working_dir: &str) -> Vec<TranscriptCandidate> {
        let mut out = Vec::new();
        for dir in &self.config_dirs {
            let sessions = match crate::terminal::transcript::list_sessions(dir, working_dir) {
                Ok(s) => s,
                Err(_) => continue,
            };
            for s in sessions {
                out.push(TranscriptCandidate {
                    session_id: s.session_id,
                    config_dir: s.config_dir,
                    started_at_unix: s.started_at.as_deref().and_then(parse_iso_to_unix_secs),
                });
            }
        }
        out
    }

    fn transcript_exists(&self, session_id: &str, working_dir: Option<&str>) -> bool {
        !self
            .transcript_config_dirs(session_id, working_dir)
            .is_empty()
    }
}

impl DiskTranscriptIndex {
    /// Every config dir whose transcript for `session_id` exists. Empty for a
    /// missing `working_dir` — the same bare answer `transcript_exists` gives,
    /// which the store's guarded entry points map to UNKNOWN.
    pub fn transcript_config_dirs(
        &self,
        session_id: &str,
        working_dir: Option<&str>,
    ) -> Vec<PathBuf> {
        let Some(working_dir) = working_dir else {
            return Vec::new();
        };
        self.config_dirs
            .iter()
            .filter(|dir| {
                crate::terminal::transcript::session_transcript_path(dir, working_dir, session_id)
                    .exists()
            })
            .cloned()
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Off-runtime prescan (2026-08-23 wedge, stage 3)
// ---------------------------------------------------------------------------

/// A one-shot SNAPSHOT of the transcript disk state, built ONCE on the blocking
/// pool and then answered purely from memory.
///
/// ## Why this exists
///
/// [`DiskTranscriptIndex`] is lazy: `candidates_for` walks a project directory
/// the moment the correlation asks for it. `run_reconcile` is a synchronous
/// function called INLINE from `run_reconcile_pass`, which is `async` — so
/// every one of those walks ran on a tokio worker, and each walk parked that
/// worker on the process-global `SESSION_CACHE` mutex for its whole duration
/// (see `terminal::transcript`). This box has 8 logical CPUs and therefore 8
/// workers; the 45s reconcile tick plus the 30s transcript polls only had to
/// line up a handful of times before every worker was parked and axum stopped
/// answering while the kernel still accepted connections.
///
/// The walk is unavoidable. Doing it on a worker is not: parking a *blocking*
/// thread degrades throughput, parking a *worker* stops the runtime.
///
/// ## Answering from a snapshot
///
/// The inputs are all knowable before the pass runs — the unbound live PTYs'
/// working dirs, and the `(session_id, working_dir)` pairs the phantom prune
/// will probe — so one prescan covers the whole pass.
///
/// **Missing evidence is UNKNOWN, never "no".** A `transcript_exists` probe
/// for a pair the prescan did not cover answers `true`, because the only
/// consumer is the phantom-record PRUNE: answering `false` on absent evidence
/// would delete a real session's record. Absent candidates answer "empty",
/// which binds nothing — the same fail-open the lazy index had.
#[derive(Debug, Default)]
pub struct PrescannedTranscriptIndex {
    candidates: HashMap<String, Vec<TranscriptCandidate>>,
    /// Pairs the prescan actually probed.
    probed: HashSet<(String, String)>,
    /// The probed pairs that DO have a transcript on disk.
    exists: HashSet<(String, String)>,
}

impl PrescannedTranscriptIndex {
    /// Build the snapshot on the blocking pool.
    ///
    /// `working_dirs` — the project dirs whose candidates the pass may ask for
    /// (i.e. the UNBOUND live PTYs; a confirmed terminal must still cost zero
    /// disk work). `probes` — the `(session_id, working_dir)` pairs the phantom
    /// prune will ask about.
    ///
    /// Returns an empty (fail-open) snapshot when there is nothing to scan or
    /// when the blocking task could not be joined.
    pub async fn scan_off_runtime(
        working_dirs: Vec<String>,
        probes: Vec<(String, Option<String>)>,
    ) -> Self {
        if working_dirs.is_empty() && probes.is_empty() {
            // Steady state: nothing unbound, nothing open. No disk work at all.
            return Self::default();
        }
        Self::spawn_scan(move || Self::scan_blocking(working_dirs, probes)).await
    }

    /// Upper bound on one prescan.
    ///
    /// Generous: a cold walk of a large workspace legitimately takes seconds.
    /// It exists to stop an *indefinite* wait, not to police latency.
    const PRESCAN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

    /// Run `scan` on the BLOCKING pool and await it, **under a bound measured
    /// off the tokio runtime**.
    ///
    /// The one line that matters for stage 3, factored out so a test can hand
    /// it a scan that never returns and assert that tokio workers keep
    /// servicing other tasks anyway. Calling `scan()` inline here is exactly
    /// the regression.
    ///
    /// Iteration 14 left this await **unbounded**, on the reasoning that a
    /// `spawn_blocking` always eventually resolves. It does not when the
    /// blocking pool is exhausted — the stage-1 condition — and the obvious
    /// repair (`tokio::time::timeout`) is inert here for the same reason it was
    /// inert on the transcript scan: the timer wheel stops turning when the
    /// runtime is the thing that is sick. The bound is therefore
    /// [`crate::off_runtime::deadline`], measured by the OS scheduler.
    ///
    /// Degrading is safe by contract: an empty snapshot binds nothing and
    /// prunes nothing, because a pair the prescan never probed answers
    /// `transcript_exists = true` (missing evidence is UNKNOWN, never "no").
    async fn spawn_scan<F>(scan: F) -> Self
    where
        F: FnOnce() -> Self + Send + 'static,
    {
        Self::spawn_scan_bounded(scan, Self::PRESCAN_TIMEOUT).await
    }

    /// [`Self::spawn_scan`] with the bound injected, so a test drives the REAL
    /// code path without waiting out the production 30s.
    async fn spawn_scan_bounded<F>(scan: F, timeout: std::time::Duration) -> Self
    where
        F: FnOnce() -> Self + Send + 'static,
    {
        let bound = crate::off_runtime::deadline(timeout);
        let task = spawn_blocking_tracked(scan);
        tokio::select! {
            joined = task => match joined {
                Ok(idx) => idx,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "session reconcile: transcript prescan task failed — this pass binds and prunes nothing"
                    );
                    Self::default()
                }
            },
            _ = bound => {
                tracing::warn!(
                    timeout_secs = timeout.as_secs(),
                    "session reconcile: the transcript prescan did not finish within its bound \
                     (blocking pool exhausted?) — this pass binds and prunes nothing. The bound \
                     is measured on a dedicated OS thread, so it fires even when every tokio \
                     worker is parked."
                );
                Self::default()
            }
        }
    }

    /// The blocking half. Never call this from async code.
    fn scan_blocking(working_dirs: Vec<String>, probes: Vec<(String, Option<String>)>) -> Self {
        let disk = DiskTranscriptIndex::discover();
        let mut candidates: HashMap<String, Vec<TranscriptCandidate>> = HashMap::new();
        for wd in working_dirs {
            if candidates.contains_key(&wd) {
                continue;
            }
            let found = disk.candidates_for(&wd);
            candidates.insert(wd, found);
        }

        let mut probed: HashSet<(String, String)> = HashSet::new();
        let mut exists: HashSet<(String, String)> = HashSet::new();
        for (session_id, working_dir) in probes {
            // A record with no working dir is answered `false` by contract —
            // no probe needed, and recording it would be misleading.
            let Some(working_dir) = working_dir else {
                continue;
            };
            let key = (session_id.clone(), working_dir.clone());
            if !probed.insert(key.clone()) {
                continue;
            }
            if TranscriptIndex::transcript_exists(&disk, &session_id, Some(&working_dir)) {
                exists.insert(key);
            }
        }

        Self {
            candidates,
            probed,
            exists,
        }
    }
}

impl TranscriptIndex for PrescannedTranscriptIndex {
    fn candidates_for(&self, working_dir: &str) -> Vec<TranscriptCandidate> {
        self.candidates
            .get(working_dir)
            .cloned()
            .unwrap_or_default()
    }

    fn transcript_exists(&self, session_id: &str, working_dir: Option<&str>) -> bool {
        let Some(working_dir) = working_dir else {
            return false;
        };
        let key = (session_id.to_string(), working_dir.to_string());
        if self.probed.contains(&key) {
            self.exists.contains(&key)
        } else {
            // UNKNOWN. The only consumer is the phantom PRUNE, so the safe
            // answer is "assume it exists" — never delete on absent evidence.
            true
        }
    }
}

/// The same on-disk existence stat, exposed to the snapshot history's write-time
/// restorability stamp. One implementation, one answer: the field a recovery
/// line carries means exactly what the phantom PRUNE above means.
impl crate::session::snapshot_history::TranscriptProbe for DiskTranscriptIndex {
    fn transcript_exists(&self, session_id: &str, working_dir: Option<&str>) -> bool {
        TranscriptIndex::transcript_exists(self, session_id, working_dir)
    }

    fn transcript_config_dirs(
        &self,
        session_id: &str,
        working_dir: Option<&str>,
    ) -> Option<Vec<PathBuf>> {
        Some(DiskTranscriptIndex::transcript_config_dirs(
            self,
            session_id,
            working_dir,
        ))
    }
}

// ---------------------------------------------------------------------------
// Provider session index — the in-provider session NAME (`/rename`) + its id,
// keyed by the live claude process's pid.
// ---------------------------------------------------------------------------

/// What the provider itself says about one live session: the id it is actually
/// running under, and the name the operator sees in the TUI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderSessionMeta {
    /// The provider's own session id for this process — the cross-check that
    /// stops a stale/pid-reused file from retitling the wrong session.
    pub session_id: String,
    /// The in-provider session name (`/rename`), when set.
    pub name: Option<String>,
    /// `procStart` verbatim — the input to
    /// [`registry_row_validity`](crate::session::claude_session_registry::registry_row_validity).
    pub proc_start: Option<String>,
    /// `pidDomain` verbatim (`win32:<host>`).
    pub pid_domain: Option<String>,
    /// The config dir the file was found under.
    pub config_dir: Option<String>,
}

/// Lookup of [`ProviderSessionMeta`] by the live claude process's pid. Injected
/// so the title correlation is unit-testable without disk.
pub trait ProviderSessionIndex {
    fn meta_for_pid(&self, pid: u32) -> Option<ProviderSessionMeta>;
    /// EVERY file naming `pid` across config dirs. A reused pid can have a
    /// stale file in one account beside its own in another, so a caller that
    /// needs the VALID row must see them all. Defaults to
    /// [`Self::meta_for_pid`].
    fn metas_for_pid(&self, pid: u32) -> Vec<ProviderSessionMeta> {
        self.meta_for_pid(pid).into_iter().collect()
    }
}

/// Real [`ProviderSessionIndex`], backed by the provider's OWN live-session
/// index at `<config_dir>/sessions/<pid>.json`.
///
/// ## Why this file and not the transcript
///
/// An in-Claude `/rename` sets the session's name. The OSC-0/2 title a current
/// CLI emits has been observed to carry its current ACTIVITY (e.g. the last
/// subagent's description) rather than that name — and whatever a title escape
/// carries, since plan
/// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
/// D3 it lands on `TerminalSession::activity_title` and never reaches the record.
/// So the record's rename sink
/// ([`SessionLifecycleStore::update_title_by_terminal`]) has no writer for the
/// name but [`refresh_titles`] — without it the registry would keep the
/// spawn-time title forever. The obvious alternative source, a `summary` record
/// in the transcript JSONL, **does not exist**: a sweep of every transcript
/// under every config root found zero `{"type":"summary"}` records, and
/// `TranscriptSession::display_name` is *derived* from the first user message,
/// not from the rename. It would restate the spawn-time guess, not the operator's
/// intent.
///
/// The provider instead maintains this small JSON file per live session —
/// `{pid, sessionId, cwd, startedAt, name, status, …}` — whose `name` IS the
/// in-TUI name and whose `pid` is the `claude` the binder already anchors on
/// ([`PaneLook::claude_anchor`](crate::terminal::graceful_exit::PaneLook::claude_anchor)).
/// It is read-only to us and best-effort: an absent/unparseable file, or a
/// provider version that stops writing it, degrades to "no refresh this tick"
/// and the title simply stays as it is.
///
/// Built from the poll tick's ONE registry read
/// ([`crate::session::claude_session_registry::read_raw_registry`], on the
/// blocking pool), which the duplicate-host detector shares — so neither the
/// bind pass, the title pass nor the re-bind touches the disk for it
/// (2026-10-23 review fix 8).
#[derive(Debug, Default)]
pub struct RegistryProviderIndex {
    /// `<pid>.json` → one entry per PARSEABLE file naming that pid, in
    /// config-dir order; `None` for a file with no usable `sessionId`.
    by_pid: HashMap<u32, Vec<Option<ProviderSessionMeta>>>,
}

impl RegistryProviderIndex {
    pub fn from_raw(raw: &RawRegistry) -> Self {
        let mut by_pid: HashMap<u32, Vec<Option<ProviderSessionMeta>>> = HashMap::new();
        for file in &raw.files {
            let (Some(pid), Ok(text)) = (file.file_pid, file.content.as_ref()) else {
                continue;
            };
            let Ok(parsed) = serde_json::from_str::<ProviderSessionFile>(text) else {
                continue;
            };
            let dir = file.config_dir.to_string_lossy().into_owned();
            by_pid.entry(pid).or_default().push(
                parsed
                    .session_id
                    .filter(|s| !s.trim().is_empty())
                    .map(|session_id| ProviderSessionMeta {
                        session_id,
                        name: parsed.name.filter(|n| !n.trim().is_empty()),
                        proc_start: parsed.proc_start,
                        pid_domain: parsed.pid_domain,
                        config_dir: Some(dir),
                    }),
            );
        }
        Self { by_pid }
    }
}

/// Wire shape of `<config_dir>/sessions/<pid>.json`. Every field is optional to
/// us: this is a foreign file we neither own nor version, so an added/removed
/// key must never fail the parse.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderSessionFile {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    /// Lenient (a number or a string reads as text; any other type as
    /// `None`): a `procStart` written as a NUMBER must not fail the parse and
    /// cost the file its title refresh.
    #[serde(
        default,
        deserialize_with = "crate::session::claude_session_registry::lenient_string"
    )]
    proc_start: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::session::claude_session_registry::lenient_string"
    )]
    pid_domain: Option<String>,
}

impl ProviderSessionIndex for RegistryProviderIndex {
    /// The FIRST parseable file for `pid`, in config-dir order, that carries a
    /// usable `sessionId`; a file with none is skipped, not a terminal `None`.
    fn meta_for_pid(&self, pid: u32) -> Option<ProviderSessionMeta> {
        // An empty id in one dir's file must not end the search of the
        // remaining dirs (a stale file would mask the live one).
        self.by_pid.get(&pid)?.iter().flatten().next().cloned()
    }

    fn metas_for_pid(&self, pid: u32) -> Vec<ProviderSessionMeta> {
        self.by_pid
            .get(&pid)
            .map(|v| v.iter().flatten().cloned().collect())
            .unwrap_or_default()
    }
}

/// Pure: should this record's title be refreshed to the provider's session name,
/// and to what? `None` = leave it alone.
///
/// Guards, each closing a way this could rename the WRONG session:
/// - **id match** — the file is keyed by pid, and pids are reused. A file whose
///   `sessionId` is not this record's is either stale or describes a different
///   session; adopting its name would mislabel a live tab.
/// - **non-empty name** — an absent/blank name is "the operator never renamed
///   it", which must not erase the spawn-time title.
/// - **already current** — keeps the caller's write a no-op (the sink also
///   guards, but not re-entering it keeps the reconcile tick allocation-free in
///   the steady state).
pub fn decide_title_refresh(
    rec: &TerminalSessionRecord,
    meta: Option<&ProviderSessionMeta>,
) -> Option<String> {
    let meta = meta?;
    if meta.session_id != rec.claude_session_id {
        note_title_refresh_mismatch(&rec.terminal_id, &meta.session_id, &rec.claude_session_id);
        return None;
    }
    let name = meta.name.as_deref()?.trim();
    if name.is_empty() || rec.title.as_deref() == Some(name) {
        return None;
    }
    Some(name.to_string())
}

/// Log, at `info!` and ONCE per (terminal, provider id), that the provider's
/// live file names a different session than the lifecycle record. It was a
/// silent drop; it is the observation that the pane's claude now runs another
/// id, which the coord re-key (`provider_registry`) acts on.
fn note_title_refresh_mismatch(terminal_id: &str, provider_id: &str, record_id: &str) {
    static SEEN: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    > = std::sync::OnceLock::new();
    let seen = SEEN.get_or_init(Default::default);
    let first = seen
        .lock()
        .map(|mut set| set.insert((terminal_id.to_string(), provider_id.to_string())))
        .unwrap_or(false);
    if first {
        tracing::info!(
            terminal_id = %terminal_id,
            provider_session = %provider_id,
            record_session = %record_id,
            "session reconcile: the provider's live session id differs from the lifecycle record's — title not refreshed"
        );
    }
}

/// One title the pass refreshed — returned for logging/tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleRefresh {
    pub terminal_id: String,
    pub title: String,
}

/// Refresh each live PTY's registry title from the provider's own session name,
/// routing through the record's rename sink
/// ([`SessionLifecycleStore::update_title_by_terminal`]) rather than adding a
/// parallel title writer — so an in-Claude `/rename` converges on the registry
/// within one reconcile tick.
///
/// Only terminals with a bound open record are considered: the title belongs to
/// a record, and an unbound PTY has none to update.
///
/// Precedence note: this is the record title's ONLY writer. The OSC-0/2 title (xterm.js `onTitleChange` →
/// `terminal_set_title` → `TerminalManager::set_title`) does NOT write here.
/// An earlier note assumed a provider session "emits no OSC-0 title", so the
/// two writers would not fight. That premise is false: current Claude Code CLIs
/// emit their current activity (e.g. the description of the last subagent
/// launched, "Fix Phase 5b round 11") as the OSC title, and mirroring it into
/// the record erased the conversation's name. Since plan
/// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
/// D3 the OSC title lives on `TerminalSession::activity_title` and is never
/// persisted, so the record's `title` names the conversation and this refresh
/// is the authority on it.
pub fn refresh_titles<N: ProviderSessionIndex>(
    store: &SessionLifecycleStore,
    live: &[LivePty],
    index: &N,
) -> Vec<TitleRefresh> {
    let mut out = Vec::new();
    for pty in live {
        let Some(ai_pid) = pty.ai_pid else { continue };
        let Some(rec) = store.find_open_by_terminal(&pty.terminal_id) else {
            continue;
        };
        // Every file naming the pid: a stale file in one account must not hide
        // the record's own row in another. An id MISMATCH is no longer this
        // fn's to drop silently — `rebind_confirmed_from_registry` acts on it.
        let metas = index.metas_for_pid(ai_pid);
        let meta = metas
            .iter()
            .find(|m| m.session_id == rec.claude_session_id)
            .or(metas.first());
        let Some(title) = decide_title_refresh(&rec, meta) else {
            continue;
        };
        store.update_title_by_terminal(&pty.terminal_id, &title);
        tracing::info!(
            terminal_id = %pty.terminal_id,
            claude_session = %rec.claude_session_id,
            title = %title,
            "session reconcile: adopted the provider's in-session name as the registry title"
        );
        out.push(TitleRefresh {
            terminal_id: pty.terminal_id.clone(),
            title,
        });
    }
    out
}

/// Title-refresh driver: resolve each live PTY's claude anchor from an
/// ALREADY-TAKEN process snapshot, then converge registry titles on the
/// provider's own session names. Returns the refreshes made (for logging/tests).
///
/// ## Why this is its OWN pass, not part of [`run_reconcile_pass`]
///
/// The bind pass is guarded by a steady-state check ("some live PTY lacks a
/// CONFIRMED record") so a fully-bound fleet does zero disk work per tick. A
/// rename, however, happens on a session that is bound, confirmed, and healthy —
/// i.e. EXACTLY when that guard is false. Folding the title refresh into the
/// bind pass would therefore mean it never runs for the case it exists to serve.
///
/// It reads nothing from disk for the registry: `registry` is the tick's ONE
/// read, shared with the bind pass and the duplicate-host detector (only a
/// re-bind's transcript existence probe stats a file). Fail-open: a
/// missing/unreadable provider index refreshes nothing.
///
/// It also carries the provider-registry RE-BIND of a confirmed record
/// ([`rebind_confirmed_from_registry`], plan
/// `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`
/// Phase 4): for the same reason — a confirmed fleet never enters the bind
/// pass — an in-pane `/clear` / `/resume` or a rung-3 mis-bind is only
/// correctable here. The re-bind runs first so the title refresh then sees the
/// corrected record. It is the ONE owner of a confirmed record whose pane now
/// runs another id: [`identity_repair`] re-keys only unconfirmed records (see
/// `provider_rung`'s module doc), and only when something is planned does it
/// read the anchors' argv, for the re-key's argv guard.
///
/// `read_live_terminals` returns the live terminal ids
/// (`TerminalManager::rebind_live_terminal_ids`)
/// (`None` when unknown). The re-bind's plan calls it after its own store read,
/// and evicts a successor id's open record only when it sits on a terminal the
/// set positively omits — a prior-boot record on a gone pane
/// ([`plan_registry_rebinds`]).
pub async fn refresh_titles_pass(
    store: &SessionLifecycleStore,
    live: &[LivePty],
    look: &PaneLook,
    registry: &RawRegistry,
    read_live_terminals: impl FnOnce() -> Option<HashSet<String>>,
) -> TitlesPassOutcome {
    let snapshot = look.snapshot();
    let live = anchor_live_ptys(live, look);
    let index = RegistryProviderIndex::from_raw(registry);
    let rebinds = if snapshot.is_unknown() {
        Vec::new() // unknown table: no row can be validated this tick
    } else {
        let exclusions = HandoffExclusions::current(store, chrono::Utc::now().timestamp_millis());
        let planned = plan_registry_rebinds(
            store,
            &live,
            &index,
            snapshot,
            &exclusions,
            read_live_terminals,
        );
        if planned.is_empty() {
            Vec::new()
        } else {
            // The transcript probe resolves the project dir (a directory scan)
            // and stats a file: on the blocking pool, never on this async
            // poll task — it repeats every tick while a re-bind is deferred.
            let keys: Vec<(String, String, String)> = planned
                .iter()
                .map(|p| {
                    (
                        p.rebind.config_dir.clone(),
                        p.pty.working_dir.clone(),
                        p.rebind.to_session_id.clone(),
                    )
                })
                .collect();
            let n = keys.len();
            let found = spawn_blocking_tracked(move || {
                keys.iter()
                    .map(|(cfg, wd, sid)| rebind_transcript_exists(cfg, wd, sid))
                    .collect::<Vec<bool>>()
            })
            .await
            .unwrap_or_else(|e| {
                tracing::debug!(error = %e, "session binder: re-bind transcript probe did not complete — deferring");
                vec![false; n]
            });
            // The identity repair's argv guard: every live anchor's argv, in
            // one targeted query, read only when something is planned.
            let argv = identity_repair::AnchorArgvIds::read_anchors(
                live.iter()
                    .filter_map(|p| Some((p.terminal_id.clone(), p.ai_pid?)))
                    .collect(),
            )
            .await;
            // Re-checked against the store as it is AFTER the awaits.
            apply_registry_rebinds(
                store,
                planned.into_iter().zip(found).collect(),
                &argv,
                chrono::Utc::now().timestamp_millis(),
            )
        }
    };
    TitlesPassOutcome {
        titles: refresh_titles(store, &live, &index),
        rebinds,
    }
}

/// Whether a transcript for `sid` exists under account `cfg` — the re-bind's
/// gate. Looked up at the project dir of the PTY's working dir `wd` first,
/// then by session id across every `projects/<dir>/` of the SAME account
/// ([`session_transcript_in`](crate::terminal::transcript::session_transcript_in)):
/// a `claude` started in a subdirectory of the pane's cwd (`cd sub && claude`)
/// writes under the subdirectory's project dir, and a probe of `wd`'s alone
/// would defer that re-bind forever (round-20 review A3). Session ids are
/// unique, and only `cfg`'s own dirs are read, so another account's frozen
/// copy of a migrated session never satisfies it. Blocking (it resolves the
/// project dir, and lists `projects/` when the exact path misses). A failed
/// stat is not proof of a transcript, so the re-bind is deferred exactly as
/// for an absent one, but logged as what it is, not read as absence.
fn rebind_transcript_exists(cfg: &str, wd: &str, sid: &str) -> bool {
    if cfg.is_empty() {
        return false;
    }
    let path = crate::terminal::transcript::session_transcript_in(Path::new(cfg), wd, sid);
    path.try_exists().unwrap_or_else(|e| {
        tracing::debug!(
            provider_session = %sid,
            path = %path.display(),
            error = %e,
            "session binder: re-bind transcript probe failed — deferring"
        );
        false
    })
}

/// What one [`refresh_titles_pass`] tick did.
#[derive(Debug, Default)]
pub struct TitlesPassOutcome {
    pub titles: Vec<TitleRefresh>,
    /// `Bind` actions for re-bound confirmed records — feed them to the same
    /// `session-bound` emitter the bind pass uses.
    pub rebinds: Vec<ReconcileAction>,
}

/// The valid provider-registry rows of ONE tick, keyed by terminal id: the
/// STRICT [`provider_row_validity`](crate::session::claude_activity::provider_row_validity)
/// verdict for each live PTY's claude anchor pid. Computed once per tick (off
/// the async executor) and handed to the coord re-key and to
/// [`identity_repair`], so those two read the same verdicts.
///
/// The bind pass's rung 2½, the confirmed-record re-bind and the duplicate-host
/// detector read a DIFFERENT input — the tick's raw registry read, validated by
/// [`registry_row_validity`](crate::session::claude_session_registry::registry_row_validity)
/// ([`valid_rows_for_ptys`]) — so the two sets can still differ where the two
/// READS do: a file written or deleted between them, a config dir one read
/// listed and the other did not, a pid with several valid files. What can no
/// longer differ is the VERDICT on one row: both functions reduce to one clock
/// rule,
/// [`proc_start_validity`](crate::session::claude_session_registry::proc_start_validity)
/// (2026-12 review A8). The ownership split between the identity repair's
/// re-key and the confirmed re-bind (unconfirmed vs confirmed records) keeps a
/// difference between the reads from making them act on one record twice.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProviderRows {
    by_terminal: HashMap<String, ProviderEntry>,
}

/// One terminal's verdict with the anchor it was read for (pid + creation
/// time), so a caller can tell "the same process, read again" from "a new one".
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProviderEntry {
    anchor: (u32, Option<i64>),
    verdict: ProviderRowValidity,
}

impl ProviderRows {
    /// Rows with no anchor information (pid 0, creation unknown).
    #[cfg(test)]
    pub fn from_pairs(pairs: impl IntoIterator<Item = (String, ProviderRowValidity)>) -> Self {
        Self::from_entries(pairs.into_iter().map(|(t, v)| (t, (0, None), v)))
    }

    pub fn from_entries(
        entries: impl IntoIterator<Item = (String, (u32, Option<i64>), ProviderRowValidity)>,
    ) -> Self {
        Self {
            by_terminal: entries
                .into_iter()
                .map(|(t, anchor, verdict)| (t, ProviderEntry { anchor, verdict }))
                .collect(),
        }
    }

    /// The session id this terminal's anchor provably runs, if any.
    #[cfg(test)]
    pub fn valid_id(&self, terminal_id: &str) -> Option<&str> {
        match &self.by_terminal.get(terminal_id)?.verdict {
            ProviderRowValidity::Valid { session_id, .. } => Some(session_id),
            _ => None,
        }
    }

    /// Every `(terminal id, valid session id, config dir the row was read
    /// from)`, in no particular order.
    pub fn valid(&self) -> impl Iterator<Item = (&str, &str, &Path)> {
        self.by_terminal
            .iter()
            .filter_map(|(t, e)| match &e.verdict {
                ProviderRowValidity::Valid {
                    session_id,
                    config_dir,
                } => Some((t.as_str(), session_id.as_str(), config_dir.as_path())),
                _ => None,
            })
    }

    /// The anchor (pid + creation time) this tick read this terminal's
    /// provider files for, whatever the verdict. `None` when this tick read
    /// none for it.
    pub fn anchor(&self, terminal_id: &str) -> Option<(u32, Option<i64>)> {
        self.by_terminal.get(terminal_id).map(|e| e.anchor)
    }

    /// Every `(terminal id, anchor, verdict)` read this tick.
    pub fn entries(
        &self,
    ) -> impl Iterator<Item = (&str, (u32, Option<i64>), &ProviderRowValidity)> {
        self.by_terminal
            .iter()
            .map(|(t, e)| (t.as_str(), e.anchor, &e.verdict))
    }
}

/// Blocking: resolve anchors from `look` and read every config dir's file
/// for each anchor pid. An unknown snapshot anchors nothing. `config_dirs` is
/// only called when at least one anchor exists, so a tick with no claude pane
/// does no directory discovery.
pub fn compute_provider_rows_blocking(
    live: &[LivePty],
    look: &PaneLook,
    config_dirs: impl FnOnce() -> Vec<PathBuf>,
) -> ProviderRows {
    let snapshot = look.snapshot();
    let anchored = anchor_live_ptys(live, look);
    let anchors: Vec<ProviderAnchor> = anchored
        .iter()
        .filter_map(|p| {
            let pid = p.ai_pid?;
            Some(ProviderAnchor {
                pid,
                creation_secs: snapshot.creation_times.get(&pid).copied(),
                creation_filetime: snapshot.creation_filetimes.get(&pid).copied(),
            })
        })
        .collect();
    if anchors.is_empty() {
        return ProviderRows::default();
    }
    let verdicts = read_provider_rows(&config_dirs(), &anchors);
    ProviderRows::from_entries(anchored.iter().filter_map(|p| {
        let pid = p.ai_pid?;
        let verdict = verdicts.get(&pid)?.clone();
        let creation = snapshot
            .creation_times
            .get(&pid)
            .copied()
            .filter(|&s| s > 0);
        Some((p.terminal_id.clone(), (pid, creation), verdict))
    }))
}

/// [`compute_provider_rows_blocking`] on the blocking pool. A join failure
/// reads as "no valid rows": rung 2 stays the fallback and nothing is re-keyed
/// from the registry.
pub async fn compute_provider_rows(live: &[LivePty], look: &PaneLook) -> ProviderRows {
    let (live, look) = (live.to_vec(), look.clone());
    spawn_blocking_tracked(move || {
        compute_provider_rows_blocking(&live, &look, || {
            crate::terminal::transcript::find_transcript_config_dirs(
                &qontinui_runner_lib::cli_profile::claude::PROFILE,
            )
        })
    })
    .await
    .unwrap_or_default()
}

/// Parse an ISO-8601 timestamp into Unix epoch seconds (best-effort).
fn parse_iso_to_unix_secs(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.timestamp())
}

/// Resolve each live PTY's CLAUDE anchor — the oldest live `claude` in its
/// subtree ([`PaneLook::claude_anchor`]: an image-proven `claude`, or a pid
/// Claude Code's session registry names, so an npm-installed one anchors too)
/// + its process start — from an ALREADY-TAKEN look (no extra sweep). The
/// correlation must anchor on when CLAUDE started, not on when its shell did (a
/// foreign same-cwd session started after the shell but before claude would
/// otherwise qualify); the shell pid's start is only a fallback for a found
/// claude whose own start is unknown. A PTY whose subtree hosts no claude image
/// keeps `ai_pid: None`, and [`run_reconcile`] never binds it. So does one
/// whose anchor is UNDECIDED (a `node`/`bun` the registry could not settle may
/// be the older `claude`): an unresolved anchor binds nothing.
///
/// The look counts every profiled AI CLI, so a pid in the subtree can be another
/// CLI's (Codex). Neither it nor anything it launched is an anchor
/// ([`PaneLook::claude_anchor`]), and a pane with nothing else keeps `ai_pid: None`:
/// everything read through this anchor is Claude Code's own evidence, and a
/// transcript of a `claude` in the same directory says nothing about a Codex
/// pane.
///
/// An UNKNOWN snapshot ([`ProcessSnapshot::is_unknown`]: a failed read, or the
/// last good table served `stale`) anchors NOTHING: its processes may have
/// exited minutes ago, and an anchor resolved from one could bind a pane to a
/// session it no longer hosts — whose `--resume` the next restore would type.
/// Every unresolved `ai_pid` stays `None`, so no pane is bound this pass;
/// pruning and the rest of the pass still run.
fn anchor_live_ptys(live: &[LivePty], look: &PaneLook) -> Vec<LivePty> {
    let mut out = live.to_vec();
    if look.snapshot().is_unknown() {
        return out;
    }
    for pty in out.iter_mut() {
        if pty.ai_pid.is_some() {
            continue; // the caller already resolved it
        }
        let Some(root) = pty.pid else { continue };
        if let Ok(Some((ai_pid, ai_start))) = look.claude_anchor(root) {
            pty.ai_pid = Some(ai_pid);
            // An unknown (0) creation time is NOT an anchor — leave it None so
            // the shell-start fallback applies.
            pty.ai_start_unix = (ai_start > 0).then_some(ai_start);
        }
    }
    out
}

/// Claude anchor pid -> terminal id for every live PTY in `live` whose anchor
/// resolves from `look` ([`anchor_live_ptys`], the resolution the provider-row
/// read uses). The session census's pid-exact "is this claude one of our
/// panes?" probe.
pub fn claude_anchor_terminals(live: &[LivePty], look: &PaneLook) -> HashMap<u32, String> {
    anchor_live_ptys(live, look)
        .into_iter()
        .filter_map(|p| Some((p.ai_pid?, p.terminal_id)))
        .collect()
}

/// Run ONE reconcile/bind pass against an ALREADY-TAKEN process snapshot: resolve
/// the claude anchors, issue the TARGETED cmdline query for the unbound
/// terminals' anchor pids only, build the disk transcript index, run the graded
/// correlation, prune phantoms, and log the counts.
///
/// This is the SINGLE continuous entrypoint — shared by the boot driver
/// ([`run_at_boot`]) and the recurring 45s session-lifecycle poll (which passes
/// its own per-tick snapshot + live list, so the binder adds NO extra process
/// sweep). A post-boot capture-miss is therefore recovered within one poll
/// interval — while the PTY is still live — instead of only at the next boot.
///
/// Steady-state cheap: a terminal with a CONFIRMED record is skipped before any
/// disk work, and the cmdline query is skipped entirely when no unbound terminal
/// has a claude anchor (an empty pid list spawns no subprocess).
///
/// `context` tags the INFO log ("boot" / "periodic") so a binder-only recovery is
/// attributable to the pass that made it (the "no silent cap" observability
/// requirement). Fail-open throughout: a snapshot / cmdline / scan failure
/// degrades to "bound nothing this pass", never worse than today's behavior and
/// never a panic in the poll loop.
///
/// Returns the actions taken so the caller can propagate binds to the frontend
/// (`session-bound` tab-stamp events — see [`session_bound_payloads`]); the
/// registry writes have already happened by the time this returns.
pub async fn run_reconcile_pass(
    store: &SessionLifecycleStore,
    live: &[LivePty],
    look: &PaneLook,
    registry: &RawRegistry,
    context: &str,
) -> Vec<ReconcileAction> {
    let snapshot = look.snapshot();
    let live = anchor_live_ptys(live, look);

    // Rung 2 — ONE targeted cmdline query, for exactly the anchor pids of the
    // terminals that still need binding. Never a table-wide fetch; an empty list
    // means no query at all. Fail-open: an unavailable cmdline just leaves the
    // map empty and every terminal falls through to the rung-3 transcript anchor.
    //
    // The unbound set is computed once and reused: it drives BOTH the cmdline
    // query below and the transcript prescan further down, so a fully-bound
    // fleet still does zero of either.
    let unbound: Vec<&LivePty> = live
        .iter()
        .filter(|pty| {
            !store
                .find_open_by_terminal(&pty.terminal_id)
                .map(|r| r.confirmed_at.is_some())
                .unwrap_or(false)
        })
        .collect();
    let anchor_pids: Vec<u32> = unbound.iter().filter_map(|pty| pty.ai_pid).collect();
    let cmdline_ids: HashMap<u32, String> = if anchor_pids.is_empty() {
        HashMap::new()
    } else {
        // An UNKNOWN read (`None`) is treated as an empty map here, and only
        // here because it is safe: rung 2 is positive evidence only, so no
        // cmdline id just sends every terminal to the rung-3 transcript anchor,
        // exactly as a read that found no ids does. Nothing is bound BECAUSE an
        // id is absent.
        crate::process_capture::process_tree::command_lines_for_pids(&anchor_pids)
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(|(pid, cl)| {
                crate::process_capture::process_tree::parse_session_id_from_cmdline(cl)
                    .map(|sid| (*pid, sid))
            })
            .collect()
    };

    // Stage-3 of the 2026-08-23 wedge fix: the transcript directory walk used
    // to happen INSIDE `run_reconcile` — a synchronous call from this async
    // function, i.e. on a tokio worker, holding the process-global
    // `SESSION_CACHE` mutex for the length of the walk. Prescan it on the
    // blocking pool instead and hand `run_reconcile` a pure in-memory index,
    // so this pass can no longer park a worker no matter how slow the disk is.
    let scan_dirs: Vec<String> = unbound.iter().map(|pty| pty.working_dir.clone()).collect();
    let probes: Vec<(String, Option<String>)> = store
        .open_records()
        .into_iter()
        .map(|r| (r.claude_session_id, r.working_dir))
        .collect();
    let index = PrescannedTranscriptIndex::scan_off_runtime(scan_dirs, probes).await;
    // Rung 2½ — the provider's own registry (the tick's one read, `registry`),
    // for EVERY live anchor: a forked id is only visible across panes.
    // Validity needs the table, so an UNKNOWN one (unreadable or stale) yields
    // no rows and every pane falls through to rung 3 as before.
    let provider_rows = if snapshot.is_unknown() || unbound.is_empty() {
        HashMap::new()
    } else {
        valid_rows_for_ptys(
            live.iter(),
            &RegistryProviderIndex::from_raw(registry),
            snapshot,
        )
    };
    // The hand-off exclusions are read AFTER the prescan await above, so a
    // migration that completed while it ran is seen (2026-10-23 review fix 1).
    let exclusions = HandoffExclusions::current(store, chrono::Utc::now().timestamp_millis());
    let actions = run_reconcile_with_provider(
        store,
        &live,
        snapshot,
        &index,
        &cmdline_ids,
        &provider_rows,
        &exclusions,
    );

    let bound = actions
        .iter()
        .filter(|a| matches!(a, ReconcileAction::Bind { .. }))
        .count();
    let observed = actions
        .iter()
        .filter(|a| {
            matches!(
                a,
                ReconcileAction::Bind {
                    origin: BindOrigin::Observed,
                    ..
                }
            )
        })
        .count();
    let ambiguous = actions
        .iter()
        .filter(|a| matches!(a, ReconcileAction::SkipAmbiguous { .. }))
        .count();
    let pruned = actions
        .iter()
        .filter(|a| matches!(a, ReconcileAction::PrunePhantom { .. }))
        .count();
    if bound > 0 || pruned > 0 || ambiguous > 0 {
        tracing::info!(
            bound,
            observed,
            ambiguous,
            pruned,
            live = live.len(),
            context,
            "session reconcile: pass complete"
        );
    }
    actions
}

/// Boot entrypoint: take a fresh process snapshot, project the live PTY set, and
/// run the reconcile against the store. Fail-open — any failure to snapshot or
/// scan degrades to "did nothing", never worse than today's behavior.
///
/// Returns the pass's actions (empty on the nothing-to-do fast path) so the boot
/// driver can emit `session-bound` tab-stamp events like the periodic poll does.
pub async fn run_at_boot(
    store: &SessionLifecycleStore,
    live: Vec<LivePty>,
) -> Vec<ReconcileAction> {
    // One-time P4 registry-corruption repair (plan
    // `2026-07-19-runner-session-restore-mass-strand-and-git-popup`, Phase 3):
    // collapse any `open` rows already sharing a `terminal_id` down to the single
    // live tenant, so a terminal-reuse pileup (sequential `claude` runs on one
    // long-lived PTY whose prior exit-closes never fired) is cleaned in the
    // durable store. This is DURABLE HYGIENE, not the race-critical guard: this
    // pass is spawned with a delay and can run AFTER the frontend's on-mount
    // restore read, so the read itself is made collision-immune independently by
    // the one-live-session-per-terminal dedupe inside
    // `SessionLifecycleStore::restorable_records` (both rank the same contenders
    // — unfinished open rows bound to a terminal — by `open_authority_key`, so they agree on
    // which row to keep; a row held for an account choice is unbound, so it is a
    // contender in neither). Idempotent — a healthy registry closes
    // nothing. Runs before the nothing-to-do fast path so a registry that holds
    // ONLY stale collided rows (no live PTYs) is still repaired.
    let repaired = store.repair_terminal_id_collisions();
    if repaired > 0 {
        tracing::info!(
            closed = repaired,
            "session reconcile: boot repair collapsed terminal_id collisions to the live tenant (P4 registry corruption)"
        );
    }
    if live.is_empty() && store.open_records().is_empty() {
        return Vec::new(); // nothing to do
    }
    let roots: Vec<u32> = live.iter().filter_map(|pty| pty.pid).collect();
    let look = PaneLook::take(&roots).await;
    let registry = read_registry_off_runtime().await;
    run_reconcile_pass(store, &live, &look, &registry, "boot").await
}

/// Read every account's `sessions/*.json` ONCE on the blocking pool — the
/// poll tick's single registry read, shared by the bind pass, the title /
/// re-bind pass and the duplicate-host detector (2026-10-23 review fix 8). A
/// read that did not complete yields the default [`RawRegistry`], whose
/// `complete == false` every consumer reads as "no evidence".
pub async fn read_registry_off_runtime() -> RawRegistry {
    spawn_blocking_tracked(|| {
        crate::session::claude_session_registry::read_raw_registry(
            &crate::terminal::transcript::find_transcript_config_dirs(&qontinui_runner_lib::cli_profile::claude::PROFILE),
        )
    })
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, "session registry read did not complete — no evidence this tick");
        RawRegistry::default()
    })
}

/// Wire payload for the `session-bound` Tauri event — the binder→frontend
/// channel that stamps a bound `claudeSessionId` onto the hosting tab.
///
/// Why this exists: the tab durability marker (`sessionDurability.ts` — the
/// "ephemeral" tag) classifies from the FRONTEND tab object, which only learns
/// a session id on the launch-menu / resume / mtime-capture paths. A session
/// bound by this module (a hand-typed or absolute-path launch) was durable in
/// the REGISTRY but invisible to the tab — so the tag dishonestly read
/// "ephemeral" for a session that restores fine. Emitting one event per Bind
/// lets the frontend stamp the tab within the same poll tick.
///
/// camelCase field names are the wire contract with
/// `src/components/terminal/sessionBoundEvent.ts` — keep them in sync.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionBoundPayload {
    pub terminal_id: String,
    pub session_id: String,
    /// The CLI profile id on the session's lifecycle record, which the tab
    /// carries as its `sessionProvider`. Read back from what was recorded, or,
    /// for a CLI that names its session itself, the adapter's provider the
    /// capture recorded it under. An emitter never picks one of its own: the
    /// tab's provider decides which CLI's resume line it is later offered.
    pub provider: String,
    /// Empty string when the bind didn't resolve a config dir (rung-2 cmdline
    /// bind whose transcript hasn't appeared yet, or a migrated session whose
    /// transcript sits under more than one root) — the frontend treats empty
    /// as "unknown", never as a path.
    pub config_dir: String,
    /// The evidence grade (`authoritative` / `observed` / `reconciled`) — the
    /// store normalizes on write; this mirrors what was written.
    pub origin: String,
    pub confirmed: bool,
    /// Did the PROVIDER report this id about itself, or did the runner infer it?
    ///
    /// `origin` alone cannot answer that, and the difference decides whether a
    /// bind may CORRECT an id a tab already holds. A rung-2 reconcile bind is
    /// graded [`BindOrigin::Authoritative`] because the id was lifted from the
    /// anchor process's typed `--session-id` — but that is precisely the id the
    /// runner PREDICTED and passed in, so it is worth nothing as a correction:
    /// letting it overwrite would clobber a true id with the guess.
    ///
    /// Three writers set this `true`: `POST /control/session-open` — the provider's
    /// own SessionStart hook, reporting the id it actually adopted — the identity
    /// repair's re-key ([`identity_repair`], for a re-key only), and the
    /// resume adoption ([`resume_adoption`]); the last two read the id from the
    /// provider's own `<config>/sessions/<pid>.json` for the pane's claude
    /// process, i.e. what the provider says that process runs NOW (after an
    /// in-pane `/resume`, which the runner never typed and so never predicted).
    /// Everything else this module produces is an inference and leaves it
    /// `false` — including the rung-2 bind and a config-dir-only repair.
    pub provider_reported: bool,
}

/// Event name for the binder→frontend tab-stamp channel.
pub const SESSION_BOUND_EVENT: &str = "session-bound";

/// Project the [`ReconcileAction::Bind`]s of a pass into `session-bound` wire
/// payloads, each with the provider `store` holds for the bound session. The
/// caller (main.rs poll / boot driver) does the actual Tauri emit, so this is
/// unit-testable without an AppHandle.
///
/// A bind whose record is gone by now emits nothing: the record was re-keyed
/// or evicted after the bind (the boot driver emits after its identity
/// repairs), so the id is no longer the pane's, and the pass that moved it
/// emits its own payload.
pub fn session_bound_payloads(
    store: &SessionLifecycleStore,
    actions: &[ReconcileAction],
) -> Vec<SessionBoundPayload> {
    actions
        .iter()
        .filter_map(|a| match a {
            ReconcileAction::Bind {
                terminal_id,
                session_id,
                config_dir,
                origin,
                confirmed,
            } => Some(SessionBoundPayload {
                terminal_id: terminal_id.clone(),
                session_id: session_id.clone(),
                provider: store.get(session_id)?.provider,
                config_dir: config_dir.clone(),
                origin: origin.as_origin_const().to_string(),
                confirmed: *confirmed,
                // Everything this module binds is inferred by the runner, never
                // self-reported by the provider — including the rung-2
                // `authoritative` bind, whose id IS the runner's prediction.
                provider_reported: false,
            }),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::session_lifecycle_store::DEFAULT_PROVIDER;
    use tempfile::tempdir;

    // ── Item 3b: the transcript walk must not run on a tokio worker ──────

    /// One worker thread, one scan that never returns. If the prescan runs on
    /// the worker (the pre-2026-08-23 shape — `run_reconcile` called inline
    /// from an async fn), that single worker is parked and NOTHING else on the
    /// runtime can be serviced, which is precisely how the runner stopped
    /// answering while its socket still accepted. Off the worker, an unrelated
    /// task still completes.
    ///
    /// Neuter check: replace `spawn_blocking(scan)` in `spawn_scan` with a
    /// direct `scan()` call and this test fails on the `unrelated task` timeout.
    #[test]
    fn the_transcript_prescan_does_not_park_a_tokio_worker() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();

        rt.block_on(async move {
            let scan = tokio::spawn(async move {
                PrescannedTranscriptIndex::spawn_scan(move || {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv(); // a walk that never returns
                    PrescannedTranscriptIndex::default()
                })
                .await
            });

            // Wait (off the worker) until the scan is genuinely running.
            spawn_blocking_tracked(move || entered_rx.recv())
                .await
                .expect("join")
                .expect("scan entered");

            // The load-bearing assertion: the runtime is still alive.
            //
            // Measured with a std channel, NOT `tokio::time::timeout`: the
            // time driver runs on the very worker under test, so on the
            // regressed (parked) runtime the timer would never fire and this
            // test would HANG instead of failing. A blocking recv on the
            // block_on thread is outside the runtime and always reports.
            let (done_tx, done_rx) = std::sync::mpsc::channel::<u8>();
            tokio::spawn(async move {
                let _ = done_tx.send(42);
            });
            let got = done_rx.recv_timeout(std::time::Duration::from_secs(5));
            assert_eq!(
                got.ok(),
                Some(42),
                "a tokio worker was parked by the transcript walk — the scan is back on the runtime"
            );

            let _ = release_tx.send(());
            let _ = scan.await;
        });
    }

    /// Item 3: a prescan that never returns must be ABANDONED, not awaited
    /// forever. Iteration 14 left this await unbounded.
    ///
    /// **Measured from outside the runtime** (a std `recv_timeout` on the
    /// `block_on` thread): the bound under test is
    /// `off_runtime::deadline`, and asserting it with `tokio::time::timeout`
    /// would hang instead of failing whenever the regressed shape is present.
    ///
    /// Neuter check: replace the `tokio::select!` in `spawn_scan_bounded` with
    /// a bare `task.await` (iteration 14's shape) and this test fails on the
    /// `never gave up` assertion.
    #[test]
    fn a_prescan_that_never_returns_is_abandoned_by_the_bound() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");

        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (gave_up_tx, gave_up_rx) = std::sync::mpsc::channel::<usize>();

        rt.spawn(async move {
            let idx = PrescannedTranscriptIndex::spawn_scan_bounded(
                move || {
                    let _ = release_rx.recv(); // a walk that never returns
                    PrescannedTranscriptIndex::default()
                },
                std::time::Duration::from_millis(300),
            )
            .await;
            let _ = gave_up_tx.send(idx.probed.len());
        });

        let got = gave_up_rx.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(
            got.ok(),
            Some(0),
            "the prescan never gave up — the await is unbounded again, so an exhausted blocking \
             pool holds this pass open forever"
        );

        // And the degraded snapshot must still fail OPEN: an unprobed pair
        // reads UNKNOWN, so nothing is pruned on absent evidence.
        let empty = PrescannedTranscriptIndex::default();
        assert!(
            empty.transcript_exists("anything", Some("C:/wd")),
            "a degraded prescan must not report sessions as missing"
        );

        let _ = release_tx.send(());
    }

    /// Absent evidence must read as UNKNOWN, not as "no transcript" — the
    /// phantom prune deletes records on a `false`, so a pair the prescan never
    /// probed must answer `true`.
    #[test]
    fn an_unprobed_pair_is_unknown_not_missing() {
        let mut idx = PrescannedTranscriptIndex::default();
        idx.probed
            .insert(("known-gone".to_string(), "C:/wd".to_string()));

        assert!(
            !idx.transcript_exists("known-gone", Some("C:/wd")),
            "a probed pair with no transcript must answer false"
        );
        assert!(
            idx.transcript_exists("never-probed", Some("C:/wd")),
            "an unprobed pair must NOT be reported as missing"
        );
        assert!(
            !idx.transcript_exists("anything", None),
            "a record with no working dir keeps the existing false contract"
        );
    }

    /// `session_bound_payloads` projects exactly the Bind actions — camelCase
    /// wire shape, origin as its registry string, non-Bind actions dropped.
    #[test]
    fn session_bound_payloads_projects_binds_only() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("sessions.json")).unwrap();
        for (session, terminal, provider) in [
            ("sess-1", "term-1", DEFAULT_PROVIDER),
            ("sess-4", "term-4", "codex"),
        ] {
            let mut rec = bind_record(&pty(terminal, None, "/w"), session, "", "observed", true, 0);
            rec.provider = provider.to_string();
            store.record_open(rec);
        }
        let actions = vec![
            ReconcileAction::Bind {
                terminal_id: "term-1".to_string(),
                session_id: "sess-1".to_string(),
                config_dir: "C:/cfg".to_string(),
                origin: BindOrigin::Observed,
                confirmed: true,
            },
            // Re-keyed away before the emit: no record, so no payload.
            ReconcileAction::Bind {
                terminal_id: "term-5".to_string(),
                session_id: "sess-gone".to_string(),
                config_dir: String::new(),
                origin: BindOrigin::Authoritative,
                confirmed: false,
            },
            ReconcileAction::LeaveAlone {
                terminal_id: "term-2".to_string(),
            },
            ReconcileAction::SkipAmbiguous {
                terminal_id: "term-3".to_string(),
            },
            ReconcileAction::PrunePhantom {
                session_id: "sess-x".to_string(),
            },
            ReconcileAction::Bind {
                terminal_id: "term-4".to_string(),
                session_id: "sess-4".to_string(),
                config_dir: String::new(),
                origin: BindOrigin::Authoritative,
                confirmed: false,
            },
        ];
        let payloads = session_bound_payloads(&store, &actions);
        assert_eq!(payloads.len(), 2, "only recorded Bind actions project");
        // The provider is the record's, whatever CLI it names.
        assert_eq!(payloads[0].provider, DEFAULT_PROVIDER);
        assert_eq!(payloads[1].provider, "codex");
        assert_eq!(payloads[0].terminal_id, "term-1");
        assert_eq!(payloads[0].origin, "observed");
        assert!(payloads[0].confirmed);
        assert_eq!(payloads[1].origin, "authoritative");
        assert!(!payloads[1].confirmed);
        // The wire contract with sessionBoundEvent.ts is camelCase.
        let wire = serde_json::to_value(&payloads[0]).unwrap();
        assert!(wire.get("terminalId").is_some(), "camelCase terminalId");
        assert!(wire.get("sessionId").is_some(), "camelCase sessionId");
        assert!(wire.get("configDir").is_some(), "camelCase configDir");
        assert_eq!(wire["provider"], DEFAULT_PROVIDER);
    }

    pub(super) fn pty(id: &str, pid: Option<u32>, wd: &str) -> LivePty {
        LivePty {
            terminal_id: id.to_string(),
            pid,
            working_dir: wd.to_string(),
            page_id: "default".to_string(),
            title: "T".to_string(),
            ai_pid: None,
            ai_start_unix: None,
        }
    }

    /// A PTY whose claude anchor is already resolved (anchor pid + its start).
    pub(super) fn pty_anchored(id: &str, ai_pid: u32, ai_start: i64, wd: &str) -> LivePty {
        LivePty {
            ai_pid: Some(ai_pid),
            ai_start_unix: Some(ai_start),
            ..pty(id, Some(1), wd)
        }
    }

    /// An empty claim set (the common test case).
    pub(super) fn no_claims() -> HashSet<String> {
        HashSet::new()
    }

    /// No cmdline evidence (the common test case — rung 3 only).
    pub(super) fn no_cmdlines() -> HashMap<u32, String> {
        HashMap::new()
    }

    pub(super) fn cand(id: &str, cfg: &str, started: Option<i64>) -> TranscriptCandidate {
        TranscriptCandidate {
            session_id: id.to_string(),
            config_dir: cfg.to_string(),
            started_at_unix: started,
        }
    }

    /// A fake transcript index over in-memory fixtures.
    pub(super) struct FakeIndex {
        pub(super) by_wd: HashMap<String, Vec<TranscriptCandidate>>,
        pub(super) existing_ids: HashSet<String>,
    }
    impl TranscriptIndex for FakeIndex {
        fn candidates_for(&self, working_dir: &str) -> Vec<TranscriptCandidate> {
            self.by_wd.get(working_dir).cloned().unwrap_or_default()
        }
        fn transcript_exists(&self, session_id: &str, _wd: Option<&str>) -> bool {
            self.existing_ids.contains(session_id)
        }
    }

    /// A registry record fixture — `id` on `terminal`, titled `title`.
    pub(super) fn title_rec(
        id: &str,
        terminal: &str,
        title: Option<&str>,
    ) -> TerminalSessionRecord {
        TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: id.to_string(),
            config_dir: None,
            working_dir: Some("C:/repo".to_string()),
            page_id: "default".to_string(),
            zone_index: -1,
            title: title.map(str::to_string),
            terminal_id: terminal.to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: DEFAULT_PROVIDER.to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: Some(1),
            handle: None,
            account_label: None,
            account_wrapper: None,
            session_name: None,
            name_source: None,
            tenant_id: None,
            task_run_id: None,
            bypass_permissions: None,
            restored_from_boot_at: None,
            restore_tier: None,
            finished_at: None,
            wind_down_outcome: None,
            wind_down_at: None,
            wind_down_arm: None,
            finish_reason: None,
            finish_synced: false,
            finish_coord_session_id: None,
            finish_coord_readdressed: false,
            spawn_device_default: None,
            adopted_from: None,
            last_session_start_at: None,
            gate_id: None,
            gate_consuming_device_id: None,
            gate_bound_boot_ms: None,
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        }
    }

    fn meta(session_id: &str, name: Option<&str>) -> ProviderSessionMeta {
        ProviderSessionMeta {
            session_id: session_id.to_string(),
            name: name.map(str::to_string),
            ..Default::default()
        }
    }

    /// A fake provider-session index over in-memory fixtures.
    struct FakeProviderIndex(HashMap<u32, ProviderSessionMeta>);
    impl ProviderSessionIndex for FakeProviderIndex {
        fn meta_for_pid(&self, pid: u32) -> Option<ProviderSessionMeta> {
            self.0.get(&pid).cloned()
        }
    }

    /// B6: an in-Claude `/rename` reaches the registry — the provider's own
    /// session name replaces the stale spawn-time title.
    #[test]
    fn decide_title_refresh_adopts_the_provider_session_name() {
        let rec = title_rec("sess-1", "term-1", Some("qontinui"));
        assert_eq!(
            decide_title_refresh(&rec, Some(&meta("sess-1", Some("runner-test")))),
            Some("runner-test".to_string()),
            "the operator's in-session name wins over the spawn-time title"
        );
        // A record that never had a title still adopts one.
        let untitled = title_rec("sess-1", "term-1", None);
        assert_eq!(
            decide_title_refresh(&untitled, Some(&meta("sess-1", Some("runner-test")))),
            Some("runner-test".to_string())
        );
    }

    /// B6 guards: every way a refresh could mislabel the WRONG session is
    /// refused. The id cross-check is the load-bearing one — the provider file
    /// is keyed by PID, and pids are reused.
    #[test]
    fn decide_title_refresh_guards() {
        let rec = title_rec("sess-1", "term-1", Some("qontinui"));
        // (a) The file describes a DIFFERENT session (stale file / pid reuse).
        assert_eq!(
            decide_title_refresh(&rec, Some(&meta("other-sess", Some("someone-elses-name")))),
            None,
            "a pid-reused file must never retitle this session"
        );
        // (b) No provider file at all.
        assert_eq!(decide_title_refresh(&rec, None), None);
        // (c) Never renamed → must not erase the existing title.
        assert_eq!(
            decide_title_refresh(&rec, Some(&meta("sess-1", None))),
            None
        );
        // (d) Blank/whitespace name is not a name.
        assert_eq!(
            decide_title_refresh(&rec, Some(&meta("sess-1", Some("   ")))),
            None
        );
        // (e) Already current → no write.
        assert_eq!(
            decide_title_refresh(&rec, Some(&meta("sess-1", Some("qontinui")))),
            None
        );
    }

    /// The provider file carrying the new keys (`pid`, `procStart`,
    /// `pidDomain`) still feeds the title refresh: the name is adopted.
    #[test]
    fn title_refresh_still_adopts_a_name_from_a_file_with_the_new_keys() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        std::fs::write(
            dir.path().join("sessions").join("4242.json"),
            r#"{"pid":"4242","sessionId":"sess-1","name":"renamed","procStart":134372341332109841,"pidDomain":"win32:134372341332109841","status":"idle"}"#,
        )
        .unwrap();
        // An empty-id file in an EARLIER dir must not end the search.
        let early = tempdir().unwrap();
        std::fs::create_dir_all(early.path().join("sessions")).unwrap();
        std::fs::write(
            early.path().join("sessions").join("4242.json"),
            r#"{"pid":4242,"sessionId":""}"#,
        )
        .unwrap();
        let store_dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(store_dir.path().join("s.json")).unwrap();
        store.record_open(title_rec("sess-1", "term-1", Some("qontinui")));
        let raw = crate::session::claude_session_registry::read_raw_registry(&[
            early.path().to_path_buf(),
            dir.path().to_path_buf(),
        ]);
        let index = RegistryProviderIndex::from_raw(&raw);
        let refreshed = refresh_titles(
            &store,
            &[pty_anchored("term-1", 4242, 1_000, "C:/repo")],
            &index,
        );
        assert_eq!(refreshed.len(), 1, "{refreshed:?}");
        assert_eq!(refreshed[0].title, "renamed");
    }

    fn rows_fixture(created: i64, file_created: i64) -> (tempfile::TempDir, ProviderRows) {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
        let ft = ((file_created + 11_644_473_600) as u64) * 10_000_000;
        std::fs::write(
            dir.path().join("sessions").join("31524.json"),
            format!(
                r#"{{"pid":31524,"sessionId":"44348633-0000-4000-8000-000000000002","procStart":"{ft}","pidDomain":"win32:{ft}","status":"idle"}}"#
            ),
        )
        .unwrap();
        let snap = ProcessSnapshot {
            stale: false,
            parent_map: HashMap::from([(1, vec![31524])]),
            creation_times: HashMap::from([(31524, created)]),
            // The anchor's exact FILETIME: a win32 row is compared with it
            // and nothing coarser (the one validity rule, review A8).
            creation_filetimes: HashMap::from([(
                31524,
                ((created + 11_644_473_600) as u64) * 10_000_000,
            )]),
            ..Default::default()
        };
        let rows = compute_provider_rows_blocking(
            &[pty_anchored("term-1", 31524, created, "C:/repo")],
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
            || vec![dir.path().to_path_buf()],
        );
        (dir, rows)
    }

    /// The disk read: a win32 row matching the anchor's creation time is valid;
    /// the same file read against a pid reused after it is not.
    #[test]
    fn provider_rows_are_read_per_anchor_and_a_reused_pid_is_rejected() {
        let (d, rows) = rows_fixture(1_790_000_000, 1_790_000_000);
        assert_eq!(
            rows.valid_id("term-1"),
            Some("44348633-0000-4000-8000-000000000002")
        );
        // The config dir the valid row was read from rides along with it.
        let valid: Vec<_> = rows.valid().collect();
        assert_eq!(
            valid,
            vec![("term-1", "44348633-0000-4000-8000-000000000002", d.path())]
        );
        // The anchor the row was read for is looked up by terminal.
        assert_eq!(rows.anchor("term-1"), Some((31524, Some(1_790_000_000))));
        assert_eq!(rows.anchor("term-absent"), None);
        let (_d, rows) = rows_fixture(1_790_000_000, 1_790_000_000 - 7200);
        assert_eq!(rows.valid_id("term-1"), None);
        assert_eq!(rows.valid().count(), 0);
        // A non-Valid verdict still carries its anchor: the suppression memory
        // is keyed on it.
        assert_eq!(rows.anchor("term-1"), Some((31524, Some(1_790_000_000))));
    }

    /// B6 end-to-end over the store: `refresh_titles` routes the provider name
    /// through the EXISTING `update_title_by_terminal` sink, so one reconcile
    /// tick converges the registry title. An unbound PTY is skipped.
    #[test]
    fn refresh_titles_persists_the_rename_through_the_existing_sink() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(title_rec("sess-1", "term-1", Some("qontinui")));

        let live = vec![
            pty_anchored("term-1", 4242, 1_000, "C:/repo"),
            // A live PTY with no record — nothing to title.
            pty_anchored("unbound-term", 5150, 1_000, "C:/repo"),
        ];
        let index = FakeProviderIndex(
            [
                (4242, meta("sess-1", Some("runner-test"))),
                (5150, meta("ghost", Some("ignored"))),
            ]
            .into_iter()
            .collect(),
        );

        let refreshed = refresh_titles(&store, &live, &index);
        assert_eq!(
            refreshed,
            vec![TitleRefresh {
                terminal_id: "term-1".to_string(),
                title: "runner-test".to_string(),
            }],
            "only the bound terminal is retitled"
        );
        assert_eq!(
            store
                .find_open_by_terminal("term-1")
                .unwrap()
                .title
                .as_deref(),
            Some("runner-test"),
            "the rename is DURABLE in the registry, not just in the TUI"
        );

        // Idempotent: a second tick with the same name writes nothing.
        assert!(
            refresh_titles(&store, &live, &index).is_empty(),
            "a converged title does not re-write every tick"
        );
    }

    /// Review W8: the poll tick builds its rows with `LivePty::from_info` (the
    /// one `TerminalInfo` projection), leaves the claude anchor to the
    /// snapshot, and `refresh_titles` still adopts a provider rename on them.
    #[test]
    fn refresh_titles_adopts_a_rename_on_rows_projected_by_from_info() {
        let info = crate::terminal::types::TerminalInfo {
            id: "term-1".into(),
            title: "Terminal 1".into(),
            pid: Some(4241),
            cols: 80,
            rows: 24,
            working_dir: "C:/repo".into(),
            is_alive: true,
            exit_code: None,
            created_at: 0,
            total_bytes_produced: 0,
            page_id: "page-1".into(),
        };
        let pty = LivePty::from_info(&info);
        assert_eq!(pty.terminal_id, "term-1");
        assert_eq!(pty.pid, Some(4241));
        assert_eq!(pty.working_dir, "C:/repo");
        assert_eq!(pty.page_id, "page-1");
        assert_eq!(pty.title, "Terminal 1");
        assert_eq!((pty.ai_pid, pty.ai_start_unix), (None, None));

        // A fresh read: `ProcessSnapshot::default()` is `stale` (UNKNOWN),
        // and an unknown snapshot anchors nothing.
        let mut snap = ProcessSnapshot {
            stale: false,
            ..Default::default()
        };
        snap.parent_map.insert(4241, vec![4242]);
        snap.names.insert(4241, "pwsh.exe".into());
        snap.names.insert(4242, "claude.exe".into());
        snap.creation_times.insert(4241, 1_000);
        snap.creation_times.insert(4242, 1_001);
        let anchored = anchor_live_ptys(
            &[pty],
            &crate::terminal::graceful_exit::PaneLook::image_only(&snap),
        );
        assert_eq!(anchored[0].ai_pid, Some(4242));

        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(title_rec("sess-1", "term-1", Some("maxim")));
        let index = FakeProviderIndex(
            [(4242, meta("sess-1", Some("maxim renamed")))]
                .into_iter()
                .collect(),
        );
        assert_eq!(
            refresh_titles(&store, &anchored, &index),
            vec![TitleRefresh {
                terminal_id: "term-1".into(),
                title: "maxim renamed".into(),
            }]
        );
    }

    /// The real provider index parses the provider's own live-session file
    /// (`<config_dir>/sessions/<pid>.json`) — camelCase `sessionId`, and tolerant
    /// of the unknown keys a foreign file carries — from the tick's ONE raw
    /// registry read.
    #[test]
    fn registry_provider_index_parses_the_provider_session_file() {
        let dir = tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("31520.json"),
            r#"{"pid":31520,"sessionId":"ef07e29d-ed7d-4bb3-a85c-d6e3fe92c2f3","cwd":"D:\\qontinui-root","startedAt":1784135767563,"version":"2.1.210","kind":"interactive","name":"coord-push-to-branch-mcp","status":"idle"}"#,
        )
        .unwrap();
        // A file with no name yet (never renamed).
        std::fs::write(
            sessions.join("42.json"),
            r#"{"pid":42,"sessionId":"abc","status":"idle"}"#,
        )
        .unwrap();
        // The real file shape carries procStart/pidDomain (2026-10-21), which
        // the validity rule reads.
        std::fs::write(
            sessions.join("46416.json"),
            r#"{"pid":46416,"sessionId":"0c4e3025","procStart":"134369923919058648","pidDomain":"win32:spaceship","kind":"interactive"}"#,
        )
        .unwrap();
        // Garbage.
        std::fs::write(sessions.join("43.json"), "not json").unwrap();

        let raw =
            crate::session::claude_session_registry::read_raw_registry(&[dir.path().to_path_buf()]);
        let index = RegistryProviderIndex::from_raw(&raw);
        let cfg = Some(dir.path().to_string_lossy().into_owned());
        assert_eq!(
            index.meta_for_pid(31520),
            Some(ProviderSessionMeta {
                config_dir: cfg.clone(),
                ..meta(
                    "ef07e29d-ed7d-4bb3-a85c-d6e3fe92c2f3",
                    Some("coord-push-to-branch-mcp")
                )
            })
        );
        // An absent pid is a clean None, never an error.
        assert_eq!(index.meta_for_pid(9999), None);
        assert_eq!(
            index.meta_for_pid(42),
            Some(ProviderSessionMeta {
                config_dir: cfg.clone(),
                ..meta("abc", None)
            })
        );
        let got = index.metas_for_pid(46416);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].proc_start.as_deref(), Some("134369923919058648"));
        assert_eq!(got[0].pid_domain.as_deref(), Some("win32:spaceship"));
        // Garbage never panics or poisons the pass.
        assert_eq!(index.meta_for_pid(43), None);
        // A registry that was never read indexes nothing.
        assert_eq!(
            RegistryProviderIndex::from_raw(&RawRegistry::default()).meta_for_pid(42),
            None
        );
    }

    /// RUNG 2: a typed `--session-id` IS the identity — bind authoritative.
    /// Confirmed iff a transcript for that exact id is already on disk; else
    /// provisional (empty config, unconfirmed).
    #[test]
    fn decide_cmdline_binds_authoritative_confirmed_iff_transcript() {
        let p = pty("term-1", Some(100), "C:/repo");
        // Transcript present for the typed id → confirmed, config carried over.
        let candidates = vec![cand("typed-id", "C:/cfg", Some(1_500))];
        let action = decide_bind_for_live_pty(
            &p,
            None,
            1_000,
            Some("typed-id"),
            &candidates,
            &no_claims(),
            None,
            None,
        );
        assert_eq!(
            action,
            ReconcileAction::Bind {
                terminal_id: "term-1".to_string(),
                session_id: "typed-id".to_string(),
                config_dir: "C:/cfg".to_string(),
                origin: BindOrigin::Authoritative,
                confirmed: true,
            }
        );
        // No transcript yet → provisional (unconfirmed, empty config).
        let action2 = decide_bind_for_live_pty(
            &p,
            None,
            1_000,
            Some("typed-id"),
            &[],
            &no_claims(),
            None,
            None,
        );
        assert_eq!(
            action2,
            ReconcileAction::Bind {
                terminal_id: "term-1".to_string(),
                session_id: "typed-id".to_string(),
                config_dir: String::new(),
                origin: BindOrigin::Authoritative,
                confirmed: false,
            },
            "typed --session-id with no transcript yet binds provisional"
        );
    }

    /// RUNG 3: exactly ONE post-start, unclaimed candidate ⇒ observed bind; a
    /// pre-start foreign transcript is rejected by the start filter.
    #[test]
    fn decide_observed_binds_unique_post_start_and_rejects_pre_start() {
        let p = pty("term-1", Some(100), "C:/repo");
        let candidates = vec![
            // Foreign: started BEFORE the anchor — rejected.
            cand("foreign", "C:/cfg", Some(500)),
            // Ours: started just after the anchor — the unique survivor.
            cand("ours", "C:/cfg", Some(1_010)),
        ];
        let action =
            decide_bind_for_live_pty(&p, None, 1_000, None, &candidates, &no_claims(), None, None);
        assert_eq!(
            action,
            ReconcileAction::Bind {
                terminal_id: "term-1".to_string(),
                session_id: "ours".to_string(),
                config_dir: "C:/cfg".to_string(),
                origin: BindOrigin::Observed,
                confirmed: true,
            }
        );
    }

    /// RUNG 3: MORE THAN ONE passing candidate ⇒ SkipAmbiguous (no guess).
    #[test]
    fn decide_observed_two_passing_is_ambiguous() {
        let p = pty("term-1", Some(100), "C:/repo");
        let candidates = vec![
            cand("a", "C:/cfg", Some(1_010)),
            cand("b", "C:/cfg", Some(2_000)),
        ];
        let action =
            decide_bind_for_live_pty(&p, None, 1_000, None, &candidates, &no_claims(), None, None);
        assert_eq!(
            action,
            ReconcileAction::SkipAmbiguous {
                terminal_id: "term-1".to_string()
            },
            "two post-start candidates can't be uniquely resolved this tick"
        );
    }

    /// RUNG 3: a `claimed_ids` entry removes a sibling, so the 2nd candidate
    /// becomes the unique survivor (two same-second launches converge).
    #[test]
    fn decide_observed_claimed_ids_disambiguates() {
        let p = pty("term-1", Some(100), "C:/repo");
        let candidates = vec![
            cand("a", "C:/cfg", Some(1_010)),
            cand("b", "C:/cfg", Some(2_000)),
        ];
        let claimed: HashSet<String> = ["a".to_string()].into_iter().collect();
        let action =
            decide_bind_for_live_pty(&p, None, 1_000, None, &candidates, &claimed, None, None);
        assert_eq!(
            action,
            ReconcileAction::Bind {
                terminal_id: "term-1".to_string(),
                session_id: "b".to_string(),
                config_dir: "C:/cfg".to_string(),
                origin: BindOrigin::Observed,
                confirmed: true,
            },
            "claiming the sibling makes the other candidate unique"
        );
    }

    /// RUNG 3: no post-start candidate ⇒ LeaveAlone (don't bind a foreign one).
    #[test]
    fn decide_leaves_alone_when_only_pre_start_candidates() {
        let p = pty("term-1", Some(100), "C:/repo");
        let candidates = vec![cand("foreign", "C:/cfg", Some(500))];
        let action =
            decide_bind_for_live_pty(&p, None, 1_000, None, &candidates, &no_claims(), None, None);
        assert_eq!(
            action,
            ReconcileAction::LeaveAlone {
                terminal_id: "term-1".to_string()
            }
        );
    }

    /// A confirmed record is owned by the deterministic path — never re-bound
    /// (even when a typed cmdline id would otherwise bind rung 2).
    #[test]
    fn decide_leaves_confirmed_record_alone() {
        let p = pty("term-1", Some(100), "C:/repo");
        let mut rec = bind_record(
            &p,
            "already",
            "C:/cfg",
            ORIGIN_OBSERVED,
            false,
            UNZONED_ZONE_INDEX,
        );
        rec.confirmed_at = Some(123);
        let candidates = vec![cand("ours", "C:/cfg", Some(2_000))];
        let action = decide_bind_for_live_pty(
            &p,
            Some(&rec),
            1_000,
            Some("typed-id"),
            &candidates,
            &no_claims(),
            None,
            None,
        );
        assert_eq!(
            action,
            ReconcileAction::LeaveAlone {
                terminal_id: "term-1".to_string()
            },
            "a confirmed record is never re-bound"
        );
    }

    /// Unknown anchor start (0) disables the start filter, but the uniqueness
    /// gate still applies: one candidate binds, two are ambiguous.
    #[test]
    fn decide_anchor_unknown_binds_reconciled_not_observed() {
        let p = pty("term-1", None, "C:/repo");
        // Single candidate, anchor unknown → the start filter could not run, so
        // the only evidence is "unique in this cwd" — the mtime-guess class.
        // It binds, but graded `reconciled`, so restore opens it as a plain
        // terminal (terminal-only) and never types a resume for it.
        // Grading it `observed` here would auto-resume a possibly-foreign
        // session on the weakest evidence in the ladder.
        let one = vec![cand("a", "C:/cfg", Some(500))];
        let action = decide_bind_for_live_pty(&p, None, 0, None, &one, &no_claims(), None, None);
        assert_eq!(
            action,
            ReconcileAction::Bind {
                terminal_id: "term-1".to_string(),
                session_id: "a".to_string(),
                config_dir: "C:/cfg".to_string(),
                origin: BindOrigin::Reconciled,
                confirmed: true,
            }
        );
        // Two candidates, anchor unknown → still ambiguous (uniqueness holds).
        let two = vec![
            cand("a", "C:/cfg", Some(500)),
            cand("b", "C:/cfg", Some(900)),
        ];
        let action2 = decide_bind_for_live_pty(&p, None, 0, None, &two, &no_claims(), None, None);
        assert_eq!(
            action2,
            ReconcileAction::SkipAmbiguous {
                terminal_id: "term-1".to_string()
            }
        );
    }

    /// Phantom detector: authoritative + unconfirmed + no live PTY + no
    /// transcript ⇒ phantom.
    #[test]
    fn is_phantom_true_only_for_authoritative_provisional_orphan() {
        let p = pty("dead-term", None, "C:/repo");
        let mut rec = bind_record(
            &p,
            "phantom",
            "C:/cfg",
            ORIGIN_OBSERVED,
            false,
            UNZONED_ZONE_INDEX,
        );
        rec.origin = Some(ORIGIN_AUTHORITATIVE.to_string());
        rec.confirmed_at = None;
        let no_live: HashSet<String> = HashSet::new();

        // No live PTY, no transcript ⇒ phantom.
        assert!(is_phantom_record(&rec, &no_live, false));
        // Transcript exists ⇒ NOT a phantom (real session).
        assert!(!is_phantom_record(&rec, &no_live, true));
        // Live PTY hosting it ⇒ NOT a phantom (may confirm via late hook).
        let live: HashSet<String> = [rec.terminal_id.clone()].into_iter().collect();
        assert!(!is_phantom_record(&rec, &live, false));
        // Confirmed ⇒ NOT a phantom.
        let mut confirmed = rec.clone();
        confirmed.confirmed_at = Some(1);
        assert!(!is_phantom_record(&confirmed, &no_live, false));
        // Reconciled origin ⇒ NOT a phantom (already start-anchored).
        let mut reconciled = rec.clone();
        reconciled.origin = Some(ORIGIN_RECONCILED.to_string());
        assert!(!is_phantom_record(&reconciled, &no_live, false));
    }

    /// End-to-end against a real store: a live shim-bypassed PTY gets an
    /// `observed`+confirmed record (process-anchored unique bind); a phantom
    /// provisional row is pruned.
    #[test]
    fn run_reconcile_recovers_live_and_prunes_phantom() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // A phantom provisional record (spawn-time pin for a plain shell that
        // never ran a provider): authoritative, unconfirmed, terminal long gone.
        let phantom = TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: "phantom".to_string(),
            config_dir: None,
            working_dir: Some("C:/repo".to_string()),
            page_id: "default".to_string(),
            zone_index: -1,
            title: Some("shell".to_string()),
            terminal_id: "gone-term".to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: DEFAULT_PROVIDER.to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: None,
            handle: None,
            account_label: None,
            account_wrapper: None,
            session_name: None,
            name_source: None,
            tenant_id: None,
            task_run_id: None,
            bypass_permissions: None,
            restored_from_boot_at: None,
            restore_tier: None,
            finished_at: None,
            wind_down_outcome: None,
            wind_down_at: None,
            wind_down_arm: None,
            finish_reason: None,
            finish_synced: false,
            finish_coord_session_id: None,
            finish_coord_readdressed: false,
            spawn_device_default: None,
            adopted_from: None,
            last_session_start_at: None,
            gate_id: None,
            gate_consuming_device_id: None,
            gate_bound_boot_ms: None,
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        };
        store.record_open(phantom);

        // One live PTY with no record — a shim-bypassed claude, anchored on
        // its claude descendant (pid 4242, start = 1000); a post-start
        // transcript exists.
        let live = vec![pty_anchored("live-term", 4242, 1_000, "C:/repo")];
        let snapshot = ProcessSnapshot::default();

        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("real-sess", "C:/cfg", Some(1_500))],
        );
        // The phantom has NO transcript; the bound one does.
        let existing_ids: HashSet<String> = ["real-sess".to_string()].into_iter().collect();
        let index = FakeIndex {
            by_wd,
            existing_ids,
        };

        let actions = run_reconcile(&store, &live, &snapshot, &index, &no_cmdlines());

        // The live PTY was bound as observed (process-anchored unique).
        assert!(actions.iter().any(|a| matches!(
            a,
            ReconcileAction::Bind { session_id, origin, .. }
                if session_id == "real-sess" && *origin == BindOrigin::Observed
        )));
        let recovered = store.get("real-sess").expect("observed record written");
        assert_eq!(
            recovered.origin.as_deref(),
            Some(ORIGIN_OBSERVED),
            "a process-anchored unique bind is recorded as observed"
        );
        assert!(
            recovered.confirmed_at.is_some(),
            "an observed record with a real transcript is confirmed"
        );
        assert_eq!(recovered.terminal_id, "live-term");

        // The phantom was pruned.
        assert!(
            actions.iter().any(|a| matches!(
                a,
                ReconcileAction::PrunePhantom { session_id } if session_id == "phantom"
            )),
            "phantom pruned"
        );
        assert!(store.get("phantom").is_none(), "phantom removed from store");
    }

    /// A pass that finds the SAME transcript again is idempotent (the confirmed
    /// row is left alone the second time).
    #[test]
    fn run_reconcile_is_idempotent_on_second_pass() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let live = vec![pty_anchored("live-term", 4242, 1_000, "C:/repo")];
        let snapshot = ProcessSnapshot::default();
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("real-sess", "C:/cfg", Some(1_500))],
        );
        let existing_ids: HashSet<String> = ["real-sess".to_string()].into_iter().collect();
        let index = FakeIndex {
            by_wd,
            existing_ids,
        };

        run_reconcile(&store, &live, &snapshot, &index, &no_cmdlines());
        // The bound record now carries the LIVE terminal id, so the 2nd pass
        // finds it confirmed-by-terminal and leaves it alone.
        let second = run_reconcile(&store, &live, &snapshot, &index, &no_cmdlines());
        assert!(
            second.iter().any(|a| matches!(
                a,
                ReconcileAction::LeaveAlone { terminal_id } if terminal_id == "live-term"
            )),
            "second pass leaves the now-confirmed record alone"
        );
        // Still exactly one row for the session.
        assert!(store.get("real-sess").is_some());
    }

    /// RUNG 2 end-to-end: the cmdline map is keyed by the PTY's CLAUDE ANCHOR
    /// pid — a typed `--session-id` on that pid binds AUTHORITATIVE (not
    /// observed), even though a rung-3 transcript correlation was also possible.
    #[test]
    fn run_reconcile_cmdline_anchor_binds_authoritative() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // The PTY's claude anchor is pid 777, started at 1000.
        let live = vec![pty_anchored("live-term", 777, 1_000, "C:/repo")];
        let snapshot = ProcessSnapshot::default();

        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("typed-id", "C:/cfg", Some(1_500))],
        );
        let index = FakeIndex {
            by_wd,
            existing_ids: ["typed-id".to_string()].into_iter().collect(),
        };
        let cmdlines: HashMap<u32, String> =
            [(777u32, "typed-id".to_string())].into_iter().collect();

        run_reconcile(&store, &live, &snapshot, &index, &cmdlines);

        let rec = store.get("typed-id").expect("cmdline bind written");
        assert_eq!(
            rec.origin.as_deref(),
            Some(ORIGIN_AUTHORITATIVE),
            "a typed --session-id IS the identity — authoritative, not observed"
        );
        assert!(rec.confirmed_at.is_some(), "transcript on disk ⇒ confirmed");
    }

    /// PHASE 4 seam, end-to-end: a CONFIRMED `observed` bind reaches
    /// `record_open` ALREADY confirmed, so the store's single-tenant-terminal
    /// supersede retires the identity seam's unconfirmed authoritative sibling on
    /// the SAME terminal while that terminal is still alive. (A post-hoc
    /// `confirm_session` would flip the flag only AFTER the supersede scan had
    /// declined to run — the orphan class this closes.)
    #[test]
    fn run_reconcile_observed_bind_supersedes_seam_sibling() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // The identity seam's spawn-time pin on the LIVE terminal: authoritative,
        // never confirmed (the absolute-path claude bypassed the shim + hook).
        store.record_open(TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: "seam-pin".to_string(),
            config_dir: None,
            working_dir: Some("C:/repo".to_string()),
            page_id: "default".to_string(),
            zone_index: -1,
            title: Some("shell".to_string()),
            terminal_id: "live-term".to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: DEFAULT_PROVIDER.to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: None,
            handle: None,
            account_label: None,
            account_wrapper: None,
            session_name: None,
            name_source: None,
            tenant_id: None,
            task_run_id: None,
            bypass_permissions: None,
            restored_from_boot_at: None,
            restore_tier: None,
            finished_at: None,
            wind_down_outcome: None,
            wind_down_at: None,
            wind_down_arm: None,
            finish_reason: None,
            finish_synced: false,
            finish_coord_session_id: None,
            finish_coord_readdressed: false,
            spawn_device_default: None,
            adopted_from: None,
            last_session_start_at: None,
            gate_id: None,
            gate_consuming_device_id: None,
            gate_bound_boot_ms: None,
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        });

        let live = vec![pty_anchored("live-term", 4242, 1_000, "C:/repo")];
        let snapshot = ProcessSnapshot::default();
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("real-sess", "C:/cfg", Some(1_500))],
        );
        let index = FakeIndex {
            by_wd,
            // BOTH ids have "transcripts", so the phantom prune cannot be what
            // retires the seam row — only the supersede can.
            existing_ids: ["real-sess".to_string(), "seam-pin".to_string()]
                .into_iter()
                .collect(),
        };

        run_reconcile(&store, &live, &snapshot, &index, &no_cmdlines());

        let seam = store.get("seam-pin").expect("seam row still present");
        assert_eq!(
            seam.state, "closed",
            "the confirmed observed bind superseded the seam's unconfirmed sibling"
        );
        assert_eq!(seam.close_reason.as_deref(), Some("superseded"));
        assert_eq!(
            store.get("real-sess").unwrap().state,
            "open",
            "the observed bind owns the terminal"
        );
    }

    /// A bind must not erase the zone the terminal is KNOWN to sit in.
    ///
    /// This module has no view of the grid, so it once wrote
    /// [`UNZONED_ZONE_INDEX`] on every bind — and `record_open` takes
    /// `zone_index` unconditionally (it is also the frontend zone-move
    /// backstop's write path). The poll therefore overwrote the corrected zone
    /// on every tick, while the backstop — comparing against its own ledger of
    /// what it last WROTE — saw no change and never re-emitted. That is the
    /// self-perpetuating `-1` that made `placement.zoneIndex` read `-1` for
    /// every session in the store.
    ///
    /// The zone is carried from the record found by TERMINAL, so it survives a
    /// bind that supersedes a differently-keyed sibling row — which is exactly
    /// what happens here (`seam-pin` is retired, `real-sess` takes the zone).
    #[test]
    fn run_reconcile_bind_carries_the_terminals_known_zone_forward() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // The seam's spawn-time row, already resolved into a real zone by the
        // frontend backstop.
        store.record_open(TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: "seam-pin".to_string(),
            config_dir: None,
            working_dir: Some("C:/repo".to_string()),
            page_id: "real-page".to_string(),
            zone_index: 3,
            title: Some("shell".to_string()),
            terminal_id: "live-term".to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: DEFAULT_PROVIDER.to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: Some(ORIGIN_AUTHORITATIVE.to_string()),
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: None,
            handle: None,
            account_label: None,
            account_wrapper: None,
            session_name: None,
            name_source: None,
            tenant_id: None,
            task_run_id: None,
            bypass_permissions: None,
            restored_from_boot_at: None,
            restore_tier: None,
            finished_at: None,
            wind_down_outcome: None,
            wind_down_at: None,
            wind_down_arm: None,
            finish_reason: None,
            finish_synced: false,
            finish_coord_session_id: None,
            finish_coord_readdressed: false,
            spawn_device_default: None,
            adopted_from: None,
            last_session_start_at: None,
            gate_id: None,
            gate_consuming_device_id: None,
            gate_bound_boot_ms: None,
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        });

        let live = vec![pty_anchored("live-term", 4242, 1_000, "C:/repo")];
        let snapshot = ProcessSnapshot::default();
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("real-sess", "C:/cfg", Some(1_500))],
        );
        let index = FakeIndex {
            by_wd,
            existing_ids: ["real-sess".to_string()].into_iter().collect(),
        };

        run_reconcile(&store, &live, &snapshot, &index, &no_cmdlines());

        let bound = store.get("real-sess").expect("observed bind written");
        assert_eq!(
            bound.zone_index, 3,
            "the bind inherited the terminal's zone instead of erasing it"
        );
        // The two layout fields are sourced DIFFERENTLY, on purpose. The live
        // PTY genuinely knows its page (`LivePty::page_id`), so the bind takes
        // it from there and the record's stale `"real-page"` is correctly
        // overwritten. It genuinely does NOT know its zone — hence the carry.
        // Pinning both here keeps a future "make them consistent" refactor from
        // silently making the page a carry too.
        assert_eq!(
            bound.page_id, "default",
            "page comes from the live PTY, which is the authority on it"
        );
        assert_eq!(
            store.get("seam-pin").unwrap().state,
            "closed",
            "the superseded sibling is still retired — carrying its zone is not keeping it alive"
        );
    }

    /// The complement: with NO prior record for the terminal, the zone is
    /// genuinely unknown and the sentinel is the honest value. Carrying a zone
    /// forward must never become inventing one.
    #[test]
    fn run_reconcile_bind_writes_the_sentinel_when_no_zone_is_known() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        let live = vec![pty_anchored("live-term", 4242, 1_000, "C:/repo")];
        let snapshot = ProcessSnapshot::default();
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("real-sess", "C:/cfg", Some(1_500))],
        );
        let index = FakeIndex {
            by_wd,
            existing_ids: ["real-sess".to_string()].into_iter().collect(),
        };

        run_reconcile(&store, &live, &snapshot, &index, &no_cmdlines());

        assert_eq!(
            store
                .get("real-sess")
                .expect("observed bind written")
                .zone_index,
            UNZONED_ZONE_INDEX,
            "nothing known about the grid ⇒ the sentinel, not a fabricated zone 0"
        );
    }

    /// A pane with a shell and NO claude (`ai_pid: None`) is never bound, even
    /// when exactly one same-cwd transcript started after the shell did. The
    /// shell-start fallback once turned that into a confirmed `observed` row
    /// (2026-09-30: bare shell d8d6a412 bound to unrelated session 01bcee5d),
    /// which a restore then auto-resumed into a fresh pane.
    #[test]
    fn run_reconcile_never_binds_a_shell_with_no_claude() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // Shell pid 4242 started at 1000; no claude image resolved.
        let live = vec![pty("shell-term", Some(4242), "C:/repo")];
        let mut snapshot = ProcessSnapshot::default();
        snapshot.creation_times.insert(4242, 1_000);
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("foreign-sess", "C:/cfg", Some(1_500))],
        );
        let index = FakeIndex {
            by_wd,
            existing_ids: ["foreign-sess".to_string()].into_iter().collect(),
        };

        let actions = run_reconcile(&store, &live, &snapshot, &index, &no_cmdlines());

        assert!(
            actions.iter().any(|a| matches!(
                a,
                ReconcileAction::LeaveAlone { terminal_id } if terminal_id == "shell-term"
            )),
            "a shell with no claude is left alone, got {actions:?}"
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, ReconcileAction::Bind { .. })),
            "no bind for a shell with no claude, got {actions:?}"
        );
        assert!(
            store.get("foreign-sess").is_none(),
            "no row written for the unrelated transcript"
        );
        assert!(
            store.find_open_by_terminal("shell-term").is_none(),
            "no row written for the shell pane"
        );
    }

    /// B1: a STALE table that still has rows anchors nothing, so nothing is
    /// bound from it. The same table read fresh anchors the claude under the
    /// pane and binds — the refusal is the `stale` flag, not the data.
    #[test]
    fn reconcile_a_stale_table_anchors_nothing_and_binds_nothing() {
        // Shell 4242 -> claude 5151 (started 1_000); one same-cwd transcript
        // that started after claude did.
        let table = |stale: bool| {
            let mut s = ProcessSnapshot::default();
            s.parent_map.insert(4242, vec![5151]);
            s.creation_times.insert(4242, 900);
            s.creation_times.insert(5151, 1_000);
            s.names.insert(4242, "bash".to_string());
            s.names.insert(5151, "claude".to_string());
            s.stale = stale;
            s
        };
        let index = || {
            let mut by_wd = HashMap::new();
            by_wd.insert(
                "C:/repo".to_string(),
                vec![cand("real-sess", "C:/cfg", Some(1_500))],
            );
            FakeIndex {
                by_wd,
                existing_ids: ["real-sess".to_string()].into_iter().collect(),
            }
        };
        let live = vec![pty("claude-term", Some(4242), "C:/repo")];

        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let stale = table(true);
        let anchored = anchor_live_ptys(
            &live,
            &crate::terminal::graceful_exit::PaneLook::image_only(&stale),
        );
        assert_eq!(anchored[0].ai_pid, None, "a stale table anchors nothing");
        let actions = run_reconcile(&store, &anchored, &stale, &index(), &no_cmdlines());
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, ReconcileAction::Bind { .. })),
            "no bind from a stale table, got {actions:?}"
        );
        assert!(store.get("real-sess").is_none(), "no row written");

        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let fresh = table(false);
        let anchored = anchor_live_ptys(
            &live,
            &crate::terminal::graceful_exit::PaneLook::image_only(&fresh),
        );
        assert_eq!(
            anchored[0].ai_pid,
            Some(5151),
            "a fresh table anchors claude"
        );
        let actions = run_reconcile(&store, &anchored, &fresh, &index(), &no_cmdlines());
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ReconcileAction::Bind { session_id, .. } if session_id == "real-sess")),
            "the fresh table binds, got {actions:?}"
        );
    }

    /// A Codex pane is never bound to a Claude transcript in the same
    /// directory, though the look anchors on every profiled CLI. The same
    /// table with a `claude` image binds, and stamps the record Claude's; so
    /// does an npm-installed `claude` (image `node`) only the registry names.
    #[test]
    fn reconcile_binds_a_claude_anchor_and_leaves_a_codex_pane_alone() {
        use crate::terminal::graceful_exit::{PaneLook, RegistryWitness};
        let run = |image: &str, witness: RegistryWitness| {
            let mut snapshot = ProcessSnapshot {
                stale: false,
                ..Default::default()
            };
            snapshot.parent_map.insert(1, vec![4242]);
            snapshot.parent_map.insert(4242, vec![5151]);
            for (pid, name, started) in [(4242, "bash", 900), (5151, image, 1_000)] {
                snapshot.names.insert(pid, name.to_string());
                snapshot.creation_times.insert(pid, started);
            }
            let index = FakeIndex {
                by_wd: HashMap::from([(
                    "C:/repo".to_string(),
                    vec![cand("claude-sess", "C:/cfg", Some(1_500))],
                )]),
                existing_ids: HashSet::from(["claude-sess".to_string()]),
            };
            let dir = tempdir().unwrap();
            let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
            let live = vec![pty("term", Some(4242), "C:/repo")];
            let look = PaneLook::over_whole_table(snapshot.clone(), witness);
            let anchored = anchor_live_ptys(&live, &look);
            run_reconcile(&store, &anchored, &snapshot, &index, &no_cmdlines());
            store
                .find_open_by_terminal("term")
                .map(|r| (r.claude_session_id, r.provider))
        };
        let bound = Some(("claude-sess".to_string(), "claude".to_string()));
        assert_eq!(run("codex", RegistryWitness::naming(&[])), None);
        assert_eq!(run("codex.exe", RegistryWitness::naming(&[])), None);
        assert_eq!(run("claude", RegistryWitness::naming(&[])), bound);
        assert_eq!(run("node", RegistryWitness::naming(&[5151])), bound);
    }

    /// An older Codex in the pane does not hide a `claude` started beside it
    /// (Codex suspended, then `claude` in the same shell), and a `claude` the
    /// Codex itself launched is never taken for the pane's session.
    #[test]
    fn a_claude_beside_an_older_codex_anchors_and_one_under_it_does_not() {
        use crate::terminal::graceful_exit::{PaneLook, RegistryWitness};
        let anchor = |claude_parent: u32| {
            let mut snapshot = ProcessSnapshot {
                stale: false,
                ..Default::default()
            };
            snapshot.parent_map.insert(1, vec![4242]);
            snapshot.parent_map.insert(4242, vec![5151]);
            snapshot
                .parent_map
                .entry(claude_parent)
                .or_default()
                .push(6161);
            for (pid, name, started) in [
                (4242, "bash", 900),
                (5151, "codex", 1_000),
                (6161, "claude", 2_000),
            ] {
                snapshot.names.insert(pid, name.to_string());
                snapshot.creation_times.insert(pid, started);
            }
            let look = PaneLook::over_whole_table(snapshot, RegistryWitness::naming(&[]));
            let anchored = anchor_live_ptys(&[pty("term", Some(4242), "C:/repo")], &look);
            (anchored[0].ai_pid, anchored[0].ai_start_unix)
        };
        assert_eq!(anchor(4242), (Some(6161), Some(2_000)));
        assert_eq!(anchor(5151), (None, None));
    }

    /// The KEPT fallback: a claude image WAS found (`ai_pid: Some`) but its own
    /// start time is unknown (`ai_start_unix: None`). The shell pid's creation
    /// time then anchors the correlation, so a unique same-cwd transcript that
    /// started after the shell binds `Observed` (auto-resume eligible). Removing
    /// the fallback would leave the anchor at 0 and downgrade this real session
    /// to `Reconciled`.
    #[test]
    fn run_reconcile_claude_with_unknown_start_falls_back_to_shell_start() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();

        // Shell pid 4242 started at 1000; claude 5151 found, start unknown.
        let live = vec![LivePty {
            ai_pid: Some(5151),
            ai_start_unix: None,
            ..pty("claude-term", Some(4242), "C:/repo")
        }];
        let mut snapshot = ProcessSnapshot::default();
        snapshot.creation_times.insert(4242, 1_000);
        let mut by_wd = HashMap::new();
        by_wd.insert(
            "C:/repo".to_string(),
            vec![cand("real-sess", "C:/cfg", Some(1_500))],
        );
        let index = FakeIndex {
            by_wd,
            existing_ids: ["real-sess".to_string()].into_iter().collect(),
        };

        let actions = run_reconcile(&store, &live, &snapshot, &index, &no_cmdlines());

        assert!(
            actions.contains(&ReconcileAction::Bind {
                terminal_id: "claude-term".to_string(),
                session_id: "real-sess".to_string(),
                config_dir: "C:/cfg".to_string(),
                origin: BindOrigin::Observed,
                confirmed: true,
            }),
            "shell-start fallback anchors the bind ⇒ Observed, got {actions:?}"
        );
        assert_eq!(
            store
                .get("real-sess")
                .expect("observed bind written")
                .origin
                .as_deref(),
            Some(ORIGIN_OBSERVED)
        );
    }

    /// Shell 5 → `node` 50 (an npm-installed `claude`, `node … cli.js`).
    fn npm_pane_table() -> crate::process_capture::process_tree::ProcessSnapshot {
        let mut snap = crate::process_capture::process_tree::ProcessSnapshot {
            stale: false,
            ..Default::default()
        };
        snap.parent_map.insert(1, vec![5]);
        snap.parent_map.insert(5, vec![50]);
        for (pid, name, started) in [(5, "bash", 1_000), (50, "node", 1_050)] {
            snap.names.insert(pid, name.to_string());
            snap.creation_times.insert(pid, started);
        }
        snap
    }

    fn npm_look(
        witness: crate::terminal::graceful_exit::RegistryWitness,
    ) -> crate::terminal::graceful_exit::PaneLook {
        crate::terminal::graceful_exit::PaneLook::over_whole_table(npm_pane_table(), witness)
    }

    /// The reconcile anchor: an npm `claude` the registry names anchors the
    /// pane. Partner: drop the witness and nothing anchors (the pane is never
    /// bound). Unsettled, the anchor is unresolved: no bind.
    #[test]
    fn an_npm_claude_anchors_the_pane_and_an_unsettled_one_binds_nothing() {
        use crate::terminal::graceful_exit::RegistryWitness;
        let live = vec![pty("npm-term", Some(5), "/repo")];
        let anchor = |w| {
            let p = &anchor_live_ptys(&live, &npm_look(w))[0];
            (p.ai_pid, p.ai_start_unix)
        };
        assert_eq!(
            anchor(RegistryWitness::naming(&[50])),
            (Some(50), Some(1_050))
        );
        assert_eq!(anchor(RegistryWitness::naming(&[])), (None, None));
        assert_eq!(anchor(RegistryWitness::unreadable("test")), (None, None));
    }

    // ── A bind never writes a roster-order config dir (plan
    //    2026-11-16-boot-reconcile-reverts-…, D1 rules 2-3) ──────────────

    /// Two account roots in `find_transcript_config_dirs()` order, with the default
    /// home first. That order is device-specific: `discover_account_homes` puts
    /// `~/.claude` LAST unless `CLAUDE_CONFIG_DIR` or the settings roster names
    /// it, and on device 4b426e2b the roster listed it at index 0.
    const ROOT_A: &str = "/home/u/.claude";
    const ROOT_B: &str = "/home/u/.claude-erik";

    /// A migrated session: the carry never deletes its source, so the
    /// transcript sits under both roots, in roster order.
    fn two_root_index(sid: &str) -> FakeIndex {
        FakeIndex {
            by_wd: HashMap::from([(
                "/repo".to_string(),
                vec![
                    cand(sid, ROOT_A, Some(1_500)),
                    cand(sid, ROOT_B, Some(1_500)),
                ],
            )]),
            existing_ids: [sid.to_string()].into_iter().collect(),
        }
    }

    /// An open record for `sid` on `terminal`, under `dir`.
    fn rec_under(sid: &str, terminal: &str, dir: &str, confirmed: bool) -> TerminalSessionRecord {
        TerminalSessionRecord {
            config_dir: Some(dir.to_string()),
            working_dir: Some("/repo".to_string()),
            confirmed_at: confirmed.then_some(1),
            ..title_rec(sid, terminal, Some("T"))
        }
    }

    /// (a) The bind shape of the 16:56:39Z periodic pass: fresh rung-2
    /// evidence from the session's own pane, the transcript under [A, B]. On
    /// device 4b426e2b the record already read `~/.claude` by then (the BOOT
    /// pass wrote it at 16:56:08Z); this fixture's record still holds the
    /// migrated B, so the assertion is the rule itself: the bind must not
    /// write A because A sorts first. It carries no config dir and the record
    /// keeps B.
    #[test]
    fn a_rung2_bind_of_a_session_under_two_roots_keeps_the_migrated_config_dir() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec_under("d1-a", "term-new", ROOT_B, false));
        let cmdlines: HashMap<u32, String> = HashMap::from([(777, "d1-a".to_string())]);

        let actions = run_reconcile(
            &store,
            &[pty_anchored("term-new", 777, 1_000, "/repo")],
            &ProcessSnapshot::default(),
            &two_root_index("d1-a"),
            &cmdlines,
        );

        assert_eq!(
            actions,
            vec![ReconcileAction::Bind {
                terminal_id: "term-new".to_string(),
                session_id: "d1-a".to_string(),
                config_dir: String::new(),
                origin: BindOrigin::Authoritative,
                confirmed: true,
            }]
        );
        let rec = store.get("d1-a").unwrap();
        assert_eq!(rec.config_dir.as_deref(), Some(ROOT_B));
        assert!(
            rec.confirmed_at.is_some(),
            "a transcript exists ⇒ confirmed"
        );
    }

    /// (a, rung 3) The uniqueness gate counts SESSIONS: one migrated session
    /// under two roots is one candidate, not an ambiguity. It binds, with no
    /// config dir, and the record keeps B.
    #[test]
    fn a_rung3_bind_counts_one_session_under_two_roots_as_one_candidate() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec_under("d1-a3", "term-new", ROOT_B, false));

        let actions = run_reconcile(
            &store,
            &[pty_anchored("term-new", 777, 1_000, "/repo")],
            &ProcessSnapshot::default(),
            &two_root_index("d1-a3"),
            &no_cmdlines(),
        );

        assert_eq!(
            actions,
            vec![ReconcileAction::Bind {
                terminal_id: "term-new".to_string(),
                session_id: "d1-a3".to_string(),
                config_dir: String::new(),
                origin: BindOrigin::Observed,
                confirmed: true,
            }]
        );
        assert_eq!(
            store.get("d1-a3").unwrap().config_dir.as_deref(),
            Some(ROOT_B)
        );
    }

    /// (b) A session held under ONE root still binds that root, on both rungs,
    /// so a shim-bypassed first bind does not regress to an unknown account.
    #[test]
    fn a_bind_of_a_session_under_one_root_still_writes_that_root() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let index = FakeIndex {
            by_wd: HashMap::from([
                (
                    "/repo".to_string(),
                    vec![cand("d1-b-typed", ROOT_B, Some(1_500))],
                ),
                (
                    "/repo2".to_string(),
                    vec![cand("d1-b-observed", ROOT_B, Some(1_500))],
                ),
            ]),
            existing_ids: ["d1-b-typed".to_string(), "d1-b-observed".to_string()]
                .into_iter()
                .collect(),
        };
        let cmdlines: HashMap<u32, String> = HashMap::from([(777, "d1-b-typed".to_string())]);

        run_reconcile(
            &store,
            &[
                pty_anchored("term-typed", 777, 1_000, "/repo"),
                pty_anchored("term-observed", 888, 1_000, "/repo2"),
            ],
            &ProcessSnapshot::default(),
            &index,
            &cmdlines,
        );

        for sid in ["d1-b-typed", "d1-b-observed"] {
            assert_eq!(
                store.get(sid).unwrap().config_dir.as_deref(),
                Some(ROOT_B),
                "{sid}"
            );
        }
    }

    /// (c) The migration settle window: the row is open (and confirmed) on the
    /// live NEW pane, and the live OLD pane still runs `claude --resume <sid>`
    /// under A, while the new pane's provider row is not valid yet. The old
    /// pane's rung-2 evidence is left alone: the row stays on the new pane with
    /// B, and neither this tick's repair nor the next one writes A.
    #[test]
    fn a_settle_window_bind_from_the_old_pane_leaves_the_row_and_its_config_dir() {
        use super::identity_repair::{repair_identities, AnchorArgvIds, PreEvidenceSnapshot};
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec_under("d1-c", "term-new", ROOT_B, true));
        let cmdlines: HashMap<u32, String> =
            HashMap::from([(111, "d1-c".to_string()), (222, "d1-c".to_string())]);
        // Only the old pane's claude has a valid provider row so far.
        let rows = ProviderRows::from_pairs([(
            "term-old".to_string(),
            ProviderRowValidity::Valid {
                session_id: "d1-c".to_string(),
                config_dir: PathBuf::from(ROOT_A),
            },
        )]);

        let snapshot = PreEvidenceSnapshot::take(&store);
        let actions = run_reconcile(
            &store,
            &[
                pty_anchored("term-new", 222, 1_000, "/repo"),
                pty_anchored("term-old", 111, 1_000, "/repo"),
            ],
            &ProcessSnapshot::default(),
            &two_root_index("d1-c"),
            &cmdlines,
        );
        assert_eq!(
            actions,
            vec![
                ReconcileAction::LeaveAlone {
                    terminal_id: "term-new".to_string()
                },
                ReconcileAction::LeaveAlone {
                    terminal_id: "term-old".to_string()
                },
            ]
        );
        assert!(repair_identities(&store, &snapshot, &rows, &AnchorArgvIds::none()).is_empty());
        // The next tick's repair, from a fresh snapshot.
        assert!(repair_identities(
            &store,
            &PreEvidenceSnapshot::take(&store),
            &rows,
            &AnchorArgvIds::none()
        )
        .is_empty());

        let rec = store.get("d1-c").unwrap();
        assert_eq!(
            (rec.terminal_id.as_str(), rec.config_dir.as_deref()),
            ("term-new", Some(ROOT_B))
        );
    }

    /// A row left open on a pane whose claude exited (its shell lives on, so
    /// the PTY is live but has no claude anchor) does not block a real
    /// `claude --resume <sid>` in another pane: the owner is not counted as
    /// live, so the rung-2 bind moves the row to the resuming pane.
    #[test]
    fn a_row_on_a_pane_whose_claude_exited_does_not_block_a_resume_elsewhere() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec_under("d1-x", "term-shell", ROOT_B, false));
        let cmdlines: HashMap<u32, String> = HashMap::from([(333, "d1-x".to_string())]);

        run_reconcile(
            &store,
            &[
                pty("term-shell", Some(1), "/repo"),
                pty_anchored("term-resume", 333, 1_000, "/repo"),
            ],
            &ProcessSnapshot::default(),
            &two_root_index("d1-x"),
            &cmdlines,
        );

        assert_eq!(store.get("d1-x").unwrap().terminal_id, "term-resume");
    }

    /// A row left open on a live, anchored pane whose claude now runs a
    /// DIFFERENT session (its argv names another id) does not block a real
    /// `claude --resume <sid>` in another pane: that owner no longer runs
    /// `sid`, so the rung-2 bind moves the row to the resuming pane.
    #[test]
    fn a_row_on_a_pane_now_running_another_session_does_not_block_a_resume_elsewhere() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec_under("d1-y", "term-reused", ROOT_B, false));
        let cmdlines: HashMap<u32, String> =
            HashMap::from([(444, "d1-other".to_string()), (555, "d1-y".to_string())]);

        run_reconcile(
            &store,
            // The resuming pane first: in the other order the reused pane's own
            // rung-2 bind of `d1-other` supersedes the unconfirmed `d1-y` row
            // before the guard is ever consulted, and the test would not reach
            // the owner-argv check.
            &[
                pty_anchored("term-resume", 555, 1_000, "/repo"),
                pty_anchored("term-reused", 444, 1_000, "/repo"),
            ],
            &ProcessSnapshot::default(),
            &two_root_index("d1-y"),
            &cmdlines,
        );

        assert_eq!(store.get("d1-y").unwrap().terminal_id, "term-resume");
    }

    /// An anchored owner whose argv names NO id (a bare `claude`, or a cmdline
    /// the query missed) still counts as live: absence is not a switch, so a
    /// rung-2 bind elsewhere leaves the row where it is. (The owner pane is
    /// processed first and re-binds `d1-z` at rung 3 in the same pass; the
    /// guard is what then refuses `term-other`, and the test fails if the guard
    /// treats a missing owner argv as a switch.)
    #[test]
    fn an_anchored_owner_with_no_argv_id_still_holds_its_row() {
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        store.record_open(rec_under("d1-z", "term-owner", ROOT_B, false));
        let cmdlines: HashMap<u32, String> = HashMap::from([(777, "d1-z".to_string())]);

        let actions = run_reconcile(
            &store,
            &[
                pty_anchored("term-owner", 666, 1_000, "/repo"),
                pty_anchored("term-other", 777, 1_000, "/repo"),
            ],
            &ProcessSnapshot::default(),
            &two_root_index("d1-z"),
            &cmdlines,
        );

        assert!(
            actions.contains(&ReconcileAction::LeaveAlone {
                terminal_id: "term-other".to_string()
            }),
            "{actions:?}"
        );
        assert_eq!(store.get("d1-z").unwrap().terminal_id, "term-owner");
    }

    /// The boot replay up to the repair: the boot driver's snapshot holds
    /// `pre` for the session on its old pane, and it lists only the old pane
    /// (the new one did not exist yet). The migration then moves the row to
    /// the new pane under B. The boot bind from the old pane's argv moves the
    /// row back (its owner is not live in this pass), carrying no config dir,
    /// so B is kept. Returns the snapshot.
    fn boot_replay(
        store: &SessionLifecycleStore,
        sid: &str,
        pre: TerminalSessionRecord,
    ) -> super::identity_repair::PreEvidenceSnapshot {
        store.record_open(pre);
        let snapshot = super::identity_repair::PreEvidenceSnapshot::take(store);

        // The migration, after the snapshot: the row moves to the new pane.
        store.record_open(rec_under(sid, "term-new", ROOT_B, true));

        let cmdlines: HashMap<u32, String> = HashMap::from([(111, sid.to_string())]);
        let actions = run_reconcile(
            store,
            &[pty_anchored("term-old", 111, 1_000, "/repo")],
            &ProcessSnapshot::default(),
            &two_root_index(sid),
            &cmdlines,
        );
        assert!(
            matches!(&actions[..], [ReconcileAction::Bind { terminal_id, .. }] if terminal_id == "term-old"),
            "{actions:?}"
        );
        let rec = store.get(sid).unwrap();
        assert_eq!(
            (rec.terminal_id.as_str(), rec.config_dir.as_deref()),
            ("term-old", Some(ROOT_B)),
            "the bind re-terminals the row and carries no config dir"
        );
        snapshot
    }

    /// The old pane's valid provider row, under A.
    fn old_pane_row_a(sid: &str) -> (String, ProviderRowValidity) {
        (
            "term-old".to_string(),
            ProviderRowValidity::Valid {
                session_id: sid.to_string(),
                config_dir: PathBuf::from(ROOT_A),
            },
        )
    }

    /// The boot replay where ONLY the compare-and-set stands between the
    /// repair and the old account. The snapshot's record sat on the old pane
    /// with no config dir (a rung-2 bind writes none), so the old pane's row,
    /// A, disagrees with the snapshot and no-op-on-agreement does not skip it;
    /// the record now holds B, so the compare-and-set does.
    #[test]
    fn a_boot_bind_that_moves_a_migrated_row_does_not_let_the_repair_write_the_old_account() {
        use super::identity_repair::{repair_identities, AnchorArgvIds};
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let pre = TerminalSessionRecord {
            config_dir: None,
            ..rec_under("d1-boot", "term-old", ROOT_A, true)
        };
        let snapshot = boot_replay(&store, "d1-boot", pre);

        let rows = ProviderRows::from_pairs([old_pane_row_a("d1-boot")]);
        assert!(repair_identities(&store, &snapshot, &rows, &AnchorArgvIds::none()).is_empty());
        assert_eq!(
            store.get("d1-boot").unwrap().config_dir.as_deref(),
            Some(ROOT_B)
        );
    }

    /// The boot replay, then the NEXT periodic tick. Its snapshot reads
    /// (term-old, B), which the record still holds, so the compare-and-set
    /// passes. The old pane's valid row reads A, and the new pane's row is not
    /// valid yet, so the overlap guard is silent. Only the new pane's argv
    /// (`claude --resume <sid>`) says the session has moved, and the argv
    /// guard keeps B.
    #[test]
    fn the_tick_after_a_boot_replay_does_not_write_the_old_account() {
        use super::identity_repair::{repair_identities, AnchorArgvIds, PreEvidenceSnapshot};
        let dir = tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        let boot_snapshot = boot_replay(
            &store,
            "d1-tick",
            rec_under("d1-tick", "term-old", ROOT_A, true),
        );
        let boot_rows = ProviderRows::from_pairs([old_pane_row_a("d1-tick")]);
        let boot_argv = AnchorArgvIds::from_pairs([("term-old", "d1-tick")]);
        assert!(repair_identities(&store, &boot_snapshot, &boot_rows, &boot_argv).is_empty());

        // The next tick: both panes are live and anchored.
        let rows = ProviderRows::from_pairs([
            old_pane_row_a("d1-tick"),
            ("term-new".to_string(), ProviderRowValidity::Unknown),
        ]);
        let argv = AnchorArgvIds::from_pairs([("term-old", "d1-tick"), ("term-new", "d1-tick")]);
        let snapshot = PreEvidenceSnapshot::take(&store);
        assert!(repair_identities(&store, &snapshot, &rows, &argv).is_empty());
        assert_eq!(
            store.get("d1-tick").unwrap().config_dir.as_deref(),
            Some(ROOT_B)
        );
    }

    /// Spellings of one root are one root: a session whose candidates name the
    /// same root with and without a trailing slash still binds that root.
    #[test]
    fn a_session_under_two_spellings_of_one_root_binds_that_root() {
        let p = pty("term-1", Some(100), "/repo");
        let candidates = vec![
            cand("d1-spell", "/home/u/.claude-erik/", Some(1_500)),
            cand("d1-spell", ROOT_B, Some(1_500)),
        ];
        let action = decide_bind_for_live_pty(
            &p,
            None,
            1_000,
            Some("d1-spell"),
            &candidates,
            &no_claims(),
            None,
            None,
        );
        assert_eq!(
            action,
            ReconcileAction::Bind {
                terminal_id: "term-1".to_string(),
                session_id: "d1-spell".to_string(),
                config_dir: "/home/u/.claude-erik/".to_string(),
                origin: BindOrigin::Authoritative,
                confirmed: true,
            }
        );
    }
}
