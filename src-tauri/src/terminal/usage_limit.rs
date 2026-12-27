//! Usage-limit detection over the rendered terminal grid.
//!
//! A periodic poller ([`scan_grids_once`] / [`spawn_grid_scan_loop`]) reads each
//! live AI session's *rendered* VT grid (not its raw byte stream) and watches
//! for the usage-limit phrases its CLI's profile declares
//! (`CliProfile::usage_limit_phrases` — for Claude "usage limit reached",
//! "5-hour limit reached ∙ resets …", …), keyed by the provider the terminal's
//! lifecycle record names. When one appears it REPORTS a (debounced)
//! `FailureSignal::GridPhrase` to `session::failure_recovery`, and does nothing
//! else: the recovery table decides what a `quota_exhausted` hint means (today
//! the confirm-then-migrate path in
//! [`super::account_migration::handle_usage_limit_hint`]). This scanner holds
//! no phrase list of its own and takes no action of its own (plan
//! `2026-09-20-ai-session-handling-is-claude-shaped-provider-manifest-and-failure-taxonomy`,
//! Phase 7), so a limit is never handled twice.
//!
//! A terminal with no lifecycle record, or whose recorded provider has no
//! profile, is not scanned: it has no declared phrases, and the migration path
//! could not act on it anyway (it needs the record's transcript binding).
//!
//! ## Why scan the grid, not the byte stream
//!
//! This watcher used to be an [`super::interceptor::OutputHook`] over a small
//! raw-byte rolling window. That misses messages painted by a full-screen TUI:
//! Claude Code's Ink renderer emits whole-frame *synchronized output* updates
//! (DEC `?2026h … ?2026l`), so the limit phrase can be batched and trimmed out
//! of a small byte window before a substring scan ever sees it. The VT-parsed
//! grid is the resolved on-screen text, immune to that batching — the same fix
//! the fleet auto-response matcher uses (`terminal::auto_response`).
//!
//! ## Why a HINT, not a verdict
//!
//! Conversation text can echo these phrases (a diff of this very file, a quoted
//! error in a log review…), and a TUI repaint after `claude --resume` can
//! re-render a *historical* limit message. The downstream handler re-probes the
//! account's real usage and only acts when the probe confirms exhaustion. This
//! module only has to be cheap, tolerant, and debounced.
//!
//! ## Firing policy
//!
//! Two filters per terminal: a pass scans a screen only when its grid generation
//! has advanced ([`super::scan_gate`]), and a match fires only when the debounce
//! ([`HINT_DEBOUNCE`], 300s) has passed since that terminal's last hint. A match the
//! debounce suppresses keeps the screen due for a scan, so a limit message that
//! paints inside the window and then freezes still fires once the window ends.
//!
//! A pane that keeps repainting a limit message therefore re-fires at most every
//! 300s, while a message frozen on an idle screen, such as the limit menu, fires
//! once: if that hint found the probe unconfirmed or no migration target, nothing
//! retries until the pane's grid changes again. A session the handler PARKED
//! (a limit stop it could not continue or migrate yet) is handed back at its
//! due time by [`super::limit_reentry`] after each pass, with no screen needed.
//!
//! ## A migration-respawned pane replays its banner
//!
//! A pane the account migration respawned (`claude --resume`) re-renders the
//! old transcript, limit banner included, so its first matches are the replay,
//! not news. Until that pane has produced one new turn ([`screen_shows_turn`])
//! or [`super::migration_handoff::REPLAY_SUPPRESSION_WINDOW`] has passed, a
//! match on it fires no hint (plan
//! `2026-10-21-account-migration-strands-subagent-transcripts-and-forks-live-sessions`
//! Phase 2b). The suppression lifts from the scan AFTER the one that first
//! sees the turn, and from then on only a banner in the pane's bottom rows
//! ([`bottom_rows_text`]) counts — the replayed one may still sit higher up.
//! A window that runs out on a static screen is noticed even though the grid
//! gate would skip it (2026-10-23 review fixes 3 and 4): a suppressed pane is
//! the one exception to the scan-only-on-a-changed-grid filter above.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use regex::Regex;
use tracing::{debug, info, warn};

use super::output_scan::normalize;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

/// Minimum gap between two hint firings for the same terminal. A limit message
/// that stays painted (full-screen TUI) must not hammer the probe path.
const HINT_DEBOUNCE: Duration = Duration::from_secs(300);

// ── Pattern matching ────────────────────────────────────────────────────────

/// Label returned for the bare-"Stop" `/rate-limit-options` menu (plan
/// 2026-11-14-a-rate-limit-menu-whose-first-option-is-a-bare-stop-is-never-read-as-a-usage-limit).
/// Not among a profile's `usage_limit_phrases`: it is a structural match, not a
/// substring.
const LIMIT_MENU_STOP_LABEL: &str = "rate-limit menu: stop";

/// The menu's full first option, as the Claude profile declares it. A profile
/// that declares this phrase is one whose CLI draws the menu, so only its
/// screens are also read for the bare-"Stop" form ([`limit_menu_stop`]).
const LIMIT_MENU_FULL_STOP_OPTION: &str = "stop and wait for limit to reset";

/// Whether `profile`'s CLI draws the `/rate-limit-options` menu.
fn draws_limit_menu(phrases: &[String]) -> bool {
    phrases.iter().any(|p| p == LIMIT_MENU_FULL_STOP_OPTION)
}

/// Whether `label` is what the scanner reports for `profile`'s bare-"Stop"
/// limit menu. The classifier asks: the label is not a usage-limit phrase, so
/// without this a detected menu would read as an unknown failure.
pub(crate) fn is_limit_menu_label(
    profile: &qontinui_types::cli_session::CliProfile,
    label: &str,
) -> bool {
    label == LIMIT_MENU_STOP_LABEL && draws_limit_menu(&profile.usage_limit_phrases)
}

/// The menu's first option as a whole option: `1. stop` and then either the
/// numbered second row (capture 1 = `2. `) or the key hint (`enter to confirm`),
/// optionally after one selection glyph (`❯` when the cursor is on row 2).
/// "1. stop hook" fails because "hook" follows. Runs on NORMALIZED text, where
/// row breaks are already single spaces.
static LIMIT_MENU_STOP_OPTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9a-z])1\.\s*stop\s+(?:[^\sa-z0-9]\s*)?(2\. |enter to confirm)")
        .expect("valid regex")
});

/// The menu's question, tolerant of the dropped characters the renderer
/// produces ("what do you wan to do?").
static LIMIT_MENU_QUESTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"wh?at do you \w{0,6} ?to do").expect("valid regex"));

/// The menu's key hint.
static LIMIT_MENU_HINT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"enter to confirm\s*\S?\s*esc to cancel").expect("valid regex"));

/// How far before the option the question may sit, and how far after it the
/// key hint may sit, in bytes of normalized text.
const LIMIT_MENU_QUESTION_SPAN: usize = 200;
const LIMIT_MENU_HINT_SPAN: usize = 600;

/// Structural recognition of the `/rate-limit-options` menu when its first
/// option is drawn as a bare "Stop" (usage-billed accounts, `credits_required`
/// rejections). Reads only the fixed skeleton: `1. stop` as a whole option,
/// anchored by the question or a numbered second row, then the key hint within
/// [`LIMIT_MENU_HINT_SPAN`] with no other "enter to confirm" between. Options 2
/// and 3 are never read: their wording on this variant is unmeasured.
pub(crate) fn limit_menu_stop(normalized: &str) -> Option<&'static str> {
    for caps in LIMIT_MENU_STOP_OPTION.captures_iter(normalized) {
        let (Some(whole), Some(tail)) = (caps.get(0), caps.get(1)) else {
            continue;
        };
        let option_at = whole.start();

        let numbered_row = tail.as_str() == "2. ";
        let question = {
            let mut from = option_at.saturating_sub(LIMIT_MENU_QUESTION_SPAN);
            while !normalized.is_char_boundary(from) {
                from += 1;
            }
            normalized
                .get(from..option_at)
                .is_some_and(|before| LIMIT_MENU_QUESTION.is_match(before))
        };
        if !(numbered_row || question) {
            continue;
        }

        let Some(rest) = normalized.get(tail.start()..) else {
            continue;
        };
        let Some(first_hint) = rest.find("enter to confirm") else {
            continue;
        };
        if first_hint > LIMIT_MENU_HINT_SPAN {
            continue;
        }
        // The nearest "enter to confirm" must be the full hint; an older menu
        // above a later dialog has its own hint in between.
        let hint_at_nearest = rest
            .get(first_hint..)
            .and_then(|from_hint| LIMIT_MENU_HINT.find(from_hint))
            .is_some_and(|m| m.start() == 0);
        if hint_at_nearest {
            return Some(LIMIT_MENU_STOP_LABEL);
        }
    }
    None
}

/// First of `phrases` (a profile's `usage_limit_phrases`, already lowercase,
/// in the profile's order — specific phrasings first, so they win the label)
/// found in ALREADY-normalized screen text.
///
/// The match is generous on purpose: a false hint costs one probe-confirmed
/// no-op downstream, while a missed hint strands a session on a dead account.
fn normalized_indicates_usage_limit<'a>(
    normalized: &str,
    phrases: &'a [String],
) -> Option<&'a str> {
    phrases
        .iter()
        .map(String::as_str)
        .find(|p| normalized.contains(p))
        .or_else(|| {
            draws_limit_menu(phrases)
                .then(|| limit_menu_stop(normalized))
                .flatten()
        })
}

/// [`normalized_indicates_usage_limit`] over a raw (un-normalized) screen — the
/// matcher [`scan_grids_once`] runs (through [`scan_pane`], on the bottom rows
/// alone for a lifted respawned pane) on every due terminal's rendered screen,
/// and the seam the unit tests enter through.
pub fn window_indicates_usage_limit<'a>(window: &str, phrases: &'a [String]) -> Option<&'a str> {
    normalized_indicates_usage_limit(&normalize(window), phrases)
}

/// Painted by the Claude CLI's spinner row while a turn is in progress.
const TURN_MARKER: &str = super::account_migration::BUSY_MARKER;

/// How many non-blank rows from the bottom of the screen count as "what the
/// CLI is showing NOW": the spinner, the limit-wait banner and any dialog sit
/// just above (or in) the input box, so conversation text higher up that
/// merely QUOTES a marker or a banner is not read as live state.
pub(crate) const BOTTOM_ROWS: usize = 8;

/// The bottom [`BOTTOM_ROWS`] non-blank rows of a rendered screen, in screen
/// order, joined with `\n` — the ONE "live state" window every screen rule in
/// the account migration reads ([`screen_shows_turn`], the replay-suppressed
/// pane's matches here, the follow-up's limit-wait gate, the idle watcher's
/// busy rule), so they never disagree about what "on screen" means.
pub(crate) fn bottom_rows_text(screen: &str) -> String {
    let mut rows: Vec<&str> = screen
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(BOTTOM_ROWS)
        .collect();
    rows.reverse();
    rows.join("\n")
}

/// Whether the rendered screen shows a turn in progress — the spinner's
/// `esc to interrupt` within [`bottom_rows_text`].
pub fn screen_shows_turn(screen: &str) -> bool {
    normalize(&bottom_rows_text(screen)).contains(TURN_MARKER)
}

/// Pure: the usage-limit match one scan of a pane yields under its replay
/// verdict. A pane the migration respawned never matches while suppressed,
/// and afterwards matches only a banner in [`bottom_rows_text`] — the replayed
/// one can still sit higher up the screen (2026-10-23 review fix 3).
fn match_for_verdict<'a>(
    screen: &str,
    verdict: super::migration_handoff::ReplayVerdict,
    phrases: &'a [String],
) -> Option<&'a str> {
    use super::migration_handoff::ReplayVerdict;
    match verdict {
        // The same matcher the unit tests enter through, so every fixture
        // there is a statement about this scan's matcher.
        ReplayVerdict::NotRespawned => window_indicates_usage_limit(screen, phrases),
        ReplayVerdict::Suppressed => None,
        ReplayVerdict::BottomRowsOnly => {
            window_indicates_usage_limit(&bottom_rows_text(screen), phrases)
        }
    }
}

/// One pane's scan: `None` when it is skipped (its grid has not changed and it
/// has no replay suppression to release), else the match. A pane whose
/// suppression is due to end is scanned even on an unchanged grid, so a
/// banner frozen on a static screen fires once the window has passed
/// (2026-10-23 review fix 4).
fn scan_pane<'a>(
    terminal_id: &str,
    grid_changed: bool,
    read_screen: impl FnOnce() -> String,
    phrases: &'a [String],
    now: Instant,
) -> Option<Option<&'a str>> {
    let releasing = super::migration_handoff::replay_release_due(terminal_id, now);
    if !grid_changed && !releasing {
        return None;
    }
    let text = read_screen();
    let verdict = super::migration_handoff::usage_limit_replay_verdict(
        terminal_id,
        screen_shows_turn(&text),
        now,
    );
    let matched = match_for_verdict(&text, verdict, phrases);
    if verdict == super::migration_handoff::ReplayVerdict::Suppressed {
        if let Some(pattern) = normalized_indicates_usage_limit(&normalize(&text), phrases) {
            debug!(
                terminal_id = %terminal_id,
                pattern,
                "usage-limit match on a migration-respawned pane before its first new turn — treated as the replayed banner, no hint"
            );
        }
    }
    Some(matched)
}

// ── Firing policy (per-terminal debounce) ─────────────────────────────────────

/// Per-terminal last-hint-fired instant (`None` = never fired). The outer
/// `Option` makes the static const-initializable (mirrors the auto-response
/// edge map).
static FIRE_STATE: Mutex<Option<HashMap<String, Option<Instant>>>> = Mutex::new(None);

/// Per-terminal grid-generation watermarks so a tick skips sessions whose rendered
/// screen cannot have changed since the previous pass (see
/// [`super::scan_gate`]). This scanner keeps its OWN gate — sharing one with
/// `auto_response` would let whichever tick ran first consume the change on the
/// other's behalf.
static SCAN_GATE: Mutex<Option<super::scan_gate::ScanGate>> = Mutex::new(None);

/// Pure firing decision: given the matched pattern (if any), the terminal's
/// last-fired time, and `now`, return the pattern iff a hint should fire and
/// update `last_fired`. Debounce-gated level trigger. The unit-test seam.
fn should_fire<'a>(
    matched: Option<&'a str>,
    last_fired: &mut Option<Instant>,
    now: Instant,
    debounce: Duration,
) -> Option<&'a str> {
    let pattern = matched?;
    if let Some(prev) = *last_fired {
        if now.duration_since(prev) < debounce {
            return None;
        }
    }
    *last_fired = Some(now);
    Some(pattern)
}

/// [`should_fire`], plus what a suppressed match owes the scan gate. The gate has
/// already recorded this screen as seen, so a limit message the debounce swallows
/// and that then freezes (a menu painted just after an earlier hint) would never
/// be scanned again. Forgetting the watermark keeps it due until the debounce
/// lets it fire.
fn fire_or_keep_due<'a>(
    terminal_id: &str,
    matched: Option<&'a str>,
    last_fired: &mut Option<Instant>,
    gate: &mut super::scan_gate::ScanGate,
    now: Instant,
    debounce: Duration,
) -> Option<&'a str> {
    let fired = should_fire(matched, last_fired, now, debounce);
    if matched.is_some() && fired.is_none() {
        gate.forget(terminal_id);
    }
    fired
}

/// Make `terminal_id` due for a scan on the scanner's next tick, whatever its
/// grid generation reads, and clear its debounce stamp so the match that scan
/// finds is re-sent at once. For a mover that held the session while a hint
/// fired and was refused (`handle_usage_limit_hint` stands down on an
/// in-flight session): a limit screen frozen meanwhile would otherwise never
/// be scanned again, and the refused firing already stamped
/// [`HINT_DEBOUNCE`], so even a rescan would wait up to that long (round-21
/// review R3). The account migration's follow-up calls it once its claim is
/// released, so the next scan re-sends the hint.
///
/// Locks `FIRE_STATE` then `SCAN_GATE` — the order [`scan_grids_once`]
/// takes them in.
pub(crate) fn mark_due(terminal_id: &str) {
    let mut state = FIRE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = state.as_mut() {
        if let Some(last_fired) = map.get_mut(terminal_id) {
            *last_fired = None;
        }
    }
    let mut gate = SCAN_GATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(gate) = gate.as_mut() {
        gate.forget(terminal_id);
    }
}

// ── Grid scanner ─────────────────────────────────────────────────────────────

/// What terminal `tid`'s open row lets a limit screen on it mean, and the
/// profile whose phrases the screen is scanned for. `None` — nothing to look
/// for — when no row is open on it or its provider has no profile.
///
/// A CONFIRMED session's limit screen is that session's failure. The
/// spawn-time identity seam also writes a PROVISIONAL row for every pane,
/// plain shells included, so an unconfirmed row's match names no failure
/// (`SessionLifecycleStore::find_confirmed_open_by_terminal`). It is still
/// scanned: a CLI whose SessionStart hook never reported, or has not yet, sits
/// on a real limit screen the same way, and the usage-limit path proves which
/// session the pane runs before it moves anything.
fn scan_target(
    store: &crate::session::session_lifecycle_store::SessionLifecycleStore,
    tid: &str,
) -> Option<(ScanTarget, &'static qontinui_types::cli_session::CliProfile)> {
    let (target, provider) = match store.find_confirmed_open_by_terminal(tid) {
        Some(record) => {
            let provider = record.provider.clone();
            (ScanTarget::Session(Box::new(record)), provider)
        }
        None => (
            ScanTarget::Unconfirmed,
            store.find_open_by_terminal(tid)?.provider,
        ),
    };
    let profile = qontinui_runner_lib::cli_profile::profile_for(&provider)?;
    Some((target, profile))
}

/// Whose limit screen a match is — see [`scan_target`].
#[derive(Debug)]
enum ScanTarget {
    /// A confirmed session's: reported as its failure.
    Session(Box<crate::session::session_lifecycle_store::TerminalSessionRecord>),
    /// An unconfirmed row's: handed to the usage-limit path, no failure
    /// recorded.
    Unconfirmed,
}

/// One scan pass over every live terminal: read its rendered screen, and for
/// any AI session showing one of its profile's usage-limit phrases
/// (debounce-permitting) report a grid-phrase failure signal — or, for a pane
/// whose session is unconfirmed, run the usage-limit path alone. Cheap: one
/// `text_snapshot` + substring scan per changed AI-session terminal per tick.
pub fn scan_grids_once() {
    use crate::session::failure::FailureSignal;
    use crate::session::failure_recovery::{self, RecoveryTarget};
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    let Some(app) = crate::tauri_app_handle::current() else {
        return;
    };
    let Some(tm) = app.try_state::<Arc<crate::terminal::TerminalManager>>() else {
        return;
    };
    // Taken BEFORE the terminal list: a pane respawned after this instant may
    // be missing from `sessions`, and the replay guard's retain keeps it.
    let scan_started = Instant::now();
    let Some(store) = app.try_state::<Arc<SessionLifecycleStore>>() else {
        return;
    };
    let sessions = tm.sessions_snapshot();

    // Decide under the fire-state lock, then report with NO lock held (the
    // recovery path re-locks its own state).
    let mut to_fire: Vec<(String, ScanTarget, &'static str)> = Vec::new();
    {
        let mut state = FIRE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let map = state.get_or_insert_with(HashMap::new);
        let mut gate_guard = SCAN_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let gate = gate_guard.get_or_insert_with(super::scan_gate::ScanGate::new);
        let now = Instant::now();
        for (tid, session) in &sessions {
            // An event reported this stop and its hint went out
            // ([`on_rate_limit_stop`]); the banner is the same stop.
            if map.get(tid).is_some_and(Option::is_some)
                && session.with_agent_state(|s| s.stopped_at_limit(super::agent_state::now()))
                    == Some(true)
            {
                continue;
            }
            // Skip sessions whose grid has not been mutated since the last
            // pass — the rendered screen is byte-identical, so a limit message
            // frozen on an idle terminal is not re-detected once it has fired. One atomic load
            // instead of a grid lock + full screen render. The exception is a
            // migration-respawned pane whose replay suppression is due to end
            // (`scan_pane`). The gate is always consulted, so its watermark
            // stays current.
            let grid_changed = gate.should_scan(tid, session.grid_generation());
            // Cheap pre-check, so the session lookup below runs only for a pane
            // `scan_pane` would read.
            if !grid_changed && !super::migration_handoff::replay_release_due(tid, now) {
                continue;
            }
            let Some((target, profile)) = scan_target(&store, tid) else {
                // Not read, so not seen: the watermark must not record this
                // screen, or a row opened over a frozen limit screen would
                // never be scanned.
                gate.forget(tid);
                continue;
            };
            // Read the *rendered* screen text (rows joined by `\n`). The grid is
            // the VT-parsed cell buffer, so this sees text inside a full-screen
            // TUI that synchronized-output batching hides from a byte scan. A
            // migration-respawned pane replays the old banner: its matches are
            // ignored until it has produced a turn (or the window passed), and
            // count only in the bottom rows afterwards.
            let Some(matched) = scan_pane(
                tid,
                grid_changed,
                || {
                    let grid = session.grid();
                    let guard = grid.lock().unwrap_or_else(|e| e.into_inner());
                    guard.text_snapshot().text
                },
                &profile.usage_limit_phrases,
                now,
            ) else {
                continue;
            };
            // `entry` defaults to "never fired" → the first appearance fires
            // immediately; thereafter the debounce gates re-fires.
            let last_fired = map.entry(tid.clone()).or_insert(None);
            if let Some(pattern) =
                fire_or_keep_due(tid, matched, last_fired, gate, now, HINT_DEBOUNCE)
            {
                to_fire.push((tid.clone(), target, pattern));
            }
        }
        // Drop state for terminals that have gone away.
        let live: HashSet<&String> = sessions.iter().map(|(t, _)| t).collect();
        map.retain(|tid, _| live.contains(tid));
        gate.retain_live(&live);
        super::migration_handoff::retain_live_panes(&live, scan_started);
    } // fire-state + scan-gate locks released

    // A failure recorded against a terminal that has gone away described a
    // session that is gone too. Outside the locks: it announces the clears.
    failure_recovery::retain_live_terminals(&sessions.iter().map(|(t, _)| t).collect());
    // Likewise a structured session the SessionManager no longer holds.
    if let Some(sm) = app.try_state::<Arc<crate::claude_session::manager::SessionManager>>() {
        let live: Vec<String> = sm
            .list_all_with_state()
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        failure_recovery::retain_live_structured(&live.iter().collect());
    }

    for (terminal_id, target, pattern) in to_fire {
        let record = match target {
            ScanTarget::Session(record) => record,
            ScanTarget::Unconfirmed => {
                info!(
                    terminal_id,
                    pattern, "usage-limit message detected on a pane with no confirmed session"
                );
                tauri::async_runtime::spawn(failure_recovery::run_usage_limit_hint(
                    terminal_id,
                    pattern.to_string(),
                ));
                continue;
            }
        };
        info!(
            terminal_id = %record.terminal_id,
            provider = %record.provider,
            pattern, "usage-limit message detected on terminal screen"
        );
        let provider = record.provider.clone();
        let account = record.config_dir.clone();
        failure_recovery::report(
            RecoveryTarget::Pty {
                terminal_id: record.terminal_id.clone(),
                record: Some(record),
            },
            &provider,
            account,
            FailureSignal::GridPhrase {
                provider: provider.clone(),
                phrase: pattern.to_string(),
            },
        );
    }

    // Parked limit stops whose time has come, and the first-sight transcript
    // check: neither needs the screen (plan 2026-11-05 Phase 3).
    let live: Vec<String> = sessions.into_iter().map(|(tid, _)| tid).collect();
    super::limit_reentry::after_screen_pass(&live);
}

/// `StopFailure{rate_limit}` from `terminal_id`'s own CLI. The hook does not
/// say whether the account's window is spent, so the usage probe does: only an
/// account it reads as usable is merely throttled. Anything else takes the
/// path a banner takes, which settles it against its own probe and the
/// transcript. Shares the scanner's debounce, so one stop raises one hint; a
/// stop inside the debounce waits it out and is raised if the pane still sits
/// on it, because the scanner leaves such a pane to this path.
pub async fn on_rate_limit_stop(terminal_id: String) {
    use crate::session::failure::FailureSignal;
    use crate::session::failure_recovery::{self, RecoveryTarget};
    use crate::session::session_lifecycle_store::SessionLifecycleStore;
    use tauri::Manager;

    let target_of = |tid: &str| {
        crate::tauri_app_handle::current()
            .and_then(|app| {
                app.try_state::<Arc<SessionLifecycleStore>>()
                    .and_then(|store| scan_target(&store, tid))
            })
            .map(|(target, _)| target)
    };
    // Nothing to report on: the debounce stays unclaimed for the scanner.
    if target_of(&terminal_id).is_none() {
        return;
    }
    if let Some(left) = claim_hint(&terminal_id, Instant::now()) {
        tokio::time::sleep(left).await;
        let still = crate::tauri_app_handle::current()
            .and_then(|app| {
                app.try_state::<Arc<crate::terminal::TerminalManager>>()
                    .and_then(|tm| tm.get(&terminal_id))
            })
            .and_then(|s| s.with_agent_state(|a| a.stopped_at_limit(super::agent_state::now())));
        // Several stops may have waited: the first to wake raises the hint.
        if still != Some(true) || claim_hint(&terminal_id, Instant::now()).is_some() {
            return;
        }
    }
    let Some(target) = target_of(&terminal_id) else {
        return;
    };
    let account = super::agent_metrics::pane_account(&terminal_id);
    let usage = crate::commands::ai_settings::refresh_account_usage_snapshot().await;
    let exhausted = !account_reads_usable(account.as_deref(), &usage);
    info!(
        terminal_id,
        exhausted, "an event reported a rate-limit stop"
    );
    match target {
        ScanTarget::Session(record) => {
            let provider = record.provider.clone();
            failure_recovery::report(
                RecoveryTarget::Pty {
                    terminal_id,
                    record: Some(record),
                },
                &provider,
                account,
                FailureSignal::LimitStop { exhausted },
            );
        }
        ScanTarget::Unconfirmed if exhausted => {
            failure_recovery::run_usage_limit_hint(terminal_id, "StopFailure: rate_limit".into())
                .await;
        }
        ScanTarget::Unconfirmed => {}
    }
}

/// Claim `terminal_id`'s next hint, or say how much of the debounce is left.
fn claim_hint(terminal_id: &str, now: Instant) -> Option<Duration> {
    let mut state = FIRE_STATE.lock().unwrap_or_else(|e| e.into_inner());
    let last_fired = state
        .get_or_insert_with(HashMap::new)
        .entry(terminal_id.to_string())
        .or_insert(None);
    let since = last_fired.map(|t| now.saturating_duration_since(t));
    let fired = should_fire(Some("StopFailure"), last_fired, now, HINT_DEBOUNCE).is_some();
    (!fired).then(|| HINT_DEBOUNCE.saturating_sub(since.unwrap_or_default()))
}

/// Did the probe measure `account` and find capacity on it?
fn account_reads_usable(
    account: Option<&str>,
    usage: &[crate::commands::ai_settings::AccountUsageInfo],
) -> bool {
    usage
        .iter()
        .find(|row| Some(row.config_dir.as_str()) == account)
        .is_some_and(|row| !crate::commands::ai_settings::probe_result_exhausted(row))
}

/// Grid-scan interval. Resolved from `QONTINUI_USAGE_LIMIT_SCAN_INTERVAL_MS`
/// (the higher-precedence escape hatch), else
/// `settings.performance.grid_scan_interval_ms`, else the historical 1500 ms —
/// that setting's default. Floored at 200 ms either way. 1.5s is far under the
/// 300s debounce, so a freshly-painted limit message is caught promptly while
/// costing a trivial substring pass per due terminal per tick. See
/// `terminal::scan_interval` for the precedence rules.
fn scan_interval() -> Duration {
    crate::terminal::scan_interval::scan_interval_from_env("QONTINUI_USAGE_LIMIT_SCAN_INTERVAL_MS")
}

/// Spawn the periodic usage-limit grid scanner for the process lifetime.
/// Detached; each tick is best-effort and the loop never exits.
pub fn spawn_grid_scan_loop() {
    // Supervised on Tauri's runtime (plan 2026-09-03-…-supervisor Phase 4).
    crate::worker_supervisor::spawn_supervised_on_tauri_with_heartbeat(
        "terminal.usage_limit.grid_scan",
        move |hb| async move {
            let mut ticker = tokio::time::interval(scan_interval());
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            debug!("usage_limit: grid-scan loop started");
            loop {
                ticker.tick().await;
                hb.tick();
                // Locking each due session's grid and rendering a full screen is CPU
                // + lock work, not I/O — keep it off the runtime's worker pool
                // (same shape as `build_drift::run_periodic`). A panicked sweep is
                // logged and the loop keeps ticking.
                if let Err(e) = spawn_blocking_tracked(scan_grids_once).await {
                    warn!(error = %e, "usage_limit: grid-scan task panicked");
                }
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C1: only a CONFIRMED session's limit screen is that session's failure;
    /// the provisional spawn-time row every pane carries is not a session. It
    /// is scanned all the same, for the usage-limit path to judge.
    /// Only a clean probe row with capacity says "throttled"; no row, or a
    /// failed probe, leaves the question to the usage-limit path.
    #[test]
    fn only_a_measured_account_with_capacity_reads_usable() {
        use crate::commands::ai_settings::AccountUsageInfo;
        let row = |utilization, error: Option<&str>| AccountUsageInfo {
            config_dir: "a".into(),
            utilization,
            error: error.map(str::to_string),
            ..Default::default()
        };
        assert!(account_reads_usable(Some("a"), &[row(0.3, None)]));
        assert!(!account_reads_usable(Some("a"), &[row(1.0, None)]));
        assert!(!account_reads_usable(Some("a"), &[row(0.3, Some("429"))]));
        assert!(!account_reads_usable(Some("b"), &[row(0.3, None)]));
        assert!(!account_reads_usable(None, &[row(0.3, None)]));
    }

    #[test]
    fn only_a_confirmed_session_can_fail() {
        use crate::session::session_lifecycle_store::SessionLifecycleStore;
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("s.json")).unwrap();
        crate::commands::terminal::record_pinned_session_open(
            &store,
            "minted".to_string(),
            "pane-1".to_string(),
            None,
            "/w".to_string(),
            "t".to_string(),
            "default".to_string(),
            0,
            qontinui_runner_lib::cli_profile::claude::ID.to_string(),
            None,
        );
        assert!(
            scan_target(&store, "no-row").is_none(),
            "no row: nothing to scan"
        );
        let (target, profile) = scan_target(&store, "pane-1").expect("provisional: scanned");
        assert!(matches!(target, ScanTarget::Unconfirmed), "{target:?}");
        assert_eq!(profile.id, qontinui_runner_lib::cli_profile::claude::ID);
        store.confirm_session("minted");
        let (target, profile) = scan_target(&store, "pane-1").expect("confirmed: scanned");
        let ScanTarget::Session(record) = target else {
            panic!("a confirmed row is a session: {target:?}");
        };
        assert_eq!(record.claude_session_id, "minted");
        assert_eq!(profile.id, qontinui_runner_lib::cli_profile::claude::ID);
    }

    /// Every label the scanner can report for a Claude screen classifies as
    /// the account's quota being gone — the one kind whose policy runs the
    /// usage-limit path. The bare-"Stop" menu's label is in no phrase list.
    #[test]
    fn every_label_the_scanner_reports_classifies_as_a_spent_quota() {
        use crate::session::failure::{classify, FailureSignal};
        use qontinui_types::cli_session::{FailureKind, RecoveryPolicy};
        let claude = qontinui_runner_lib::cli_profile::profile_for(
            qontinui_runner_lib::cli_profile::claude::ID,
        )
        .unwrap();
        let labels = phrases()
            .iter()
            .map(String::as_str)
            .chain([LIMIT_MENU_STOP_LABEL]);
        for label in labels {
            let f = classify(
                &FailureSignal::GridPhrase {
                    provider: claude.id.clone(),
                    phrase: label.to_string(),
                },
                claude,
            )
            .unwrap_or_else(|| panic!("{label:?} is no failure"));
            assert_eq!(f.kind, FailureKind::QuotaExhausted, "{label:?}");
            assert_eq!(
                f.recovery_policy,
                RecoveryPolicy::MigrateAccount,
                "{label:?}"
            );
        }
        let codex = qontinui_runner_lib::cli_profile::profile_for(
            qontinui_runner_lib::cli_profile::codex::ID,
        )
        .unwrap();
        assert!(!is_limit_menu_label(codex, LIMIT_MENU_STOP_LABEL));
    }

    /// The Claude profile's declared phrases — the list a Claude session's
    /// grid is scanned for.
    fn phrases() -> &'static [String] {
        &qontinui_runner_lib::cli_profile::profile_for(qontinui_runner_lib::cli_profile::claude::ID)
            .unwrap()
            .usage_limit_phrases
    }

    fn window_indicates_usage_limit(window: &str) -> Option<&'static str> {
        super::window_indicates_usage_limit(window, phrases())
    }

    /// A provider that declares no phrases is never matched: the scanner has
    /// no list of its own to fall back to.
    #[test]
    fn a_profile_with_no_phrases_matches_nothing() {
        assert_eq!(
            super::window_indicates_usage_limit("Claude usage limit reached", &[]),
            None
        );
    }

    /// The bare-"Stop" menu reader is keyed on the profile declaring the
    /// menu's full first option, so the Claude profile must keep declaring it.
    #[test]
    fn the_claude_profile_declares_the_limit_menus_full_stop_option() {
        assert!(phrases().iter().any(|p| p == LIMIT_MENU_FULL_STOP_OPTION));
    }

    #[test]
    fn plain_limit_message_matches() {
        assert_eq!(
            window_indicates_usage_limit(
                "Claude usage limit reached. Your limit will reset at 3am."
            ),
            Some("usage limit reached")
        );
        assert_eq!(
            window_indicates_usage_limit("5-hour limit reached ∙ resets 3am"),
            Some("5-hour limit reached")
        );
        assert_eq!(
            window_indicates_usage_limit("Weekly limit reached — resets Thursday"),
            Some("weekly limit reached")
        );
        assert_eq!(
            window_indicates_usage_limit(
                "  ⎿  You've hit your weekly limit · resets Oct 21, 10pm (Europe/Berlin)"
            ),
            Some("hit your weekly limit")
        );
        assert_eq!(
            window_indicates_usage_limit("You've hit your limit · resets 3am"),
            Some("hit your limit")
        );
    }

    #[test]
    fn hit_your_limit_phrasing_matches() {
        // Verbatim from a stranded session transcript, 2026-10-16.
        assert_eq!(
            window_indicates_usage_limit(
                "You've hit your weekly limit \u{b7} resets Oct 17, 10pm (Europe/Berlin)"
            ),
            Some("hit your weekly limit")
        );
        assert_eq!(
            window_indicates_usage_limit("You\u{2019}ve hit your 5-hour limit \u{b7} resets 3am"),
            Some("hit your 5-hour limit")
        );
    }

    #[test]
    fn every_pattern_is_reachable() {
        // `find` returns the FIRST match, so a pattern that repeats an earlier
        // one, or contains an earlier one as a substring, can never be the
        // label returned. Two parallel fixes once left five such dead entries.
        let patterns = phrases();
        for (j, later) in patterns.iter().enumerate() {
            for earlier in &patterns[..j] {
                assert!(
                    !later.contains(earlier.as_str()),
                    "pattern {later:?} is shadowed by earlier pattern {earlier:?}"
                );
            }
            assert_eq!(window_indicates_usage_limit(later), Some(later.as_str()));
        }
    }

    #[test]
    fn hit_your_banners_keep_their_label_beside_other_phrases() {
        // Priority order, not just reachability: these labels are what the
        // migration reads, so a co-painted generic phrase must not take over.
        // The last block pins the menu-only entry below every banner AND both
        // catch-alls (the plan names this test as that entry's priority test).
        assert_eq!(
            window_indicates_usage_limit("out of extra usage\nYou've hit your weekly limit"),
            Some("hit your weekly limit")
        );
        assert_eq!(
            window_indicates_usage_limit("session limit reached · You've hit your session limit"),
            Some("hit your session limit")
        );
        assert_eq!(
            window_indicates_usage_limit("limit reached · You've hit your limit · out of usage"),
            Some("hit your limit")
        );
        // A banner painted beside the limit menu keeps the banner's label: the
        // menu entry sits after the catch-alls.
        assert_eq!(
            window_indicates_usage_limit(&format!(
                "{LIMIT_MENU_ONLY_TAIL}\nYou've hit your weekly limit"
            )),
            Some("hit your weekly limit")
        );
        assert_eq!(
            window_indicates_usage_limit(&format!(
                "{LIMIT_MENU_ONLY_TAIL}\nlimit reached · resets 3am"
            )),
            Some("limit reached")
        );
        // ...and it sits after BOTH catch-alls, not between them.
        assert_eq!(
            window_indicates_usage_limit(&format!("{LIMIT_MENU_ONLY_TAIL}\nYou're out of usage")),
            Some("out of usage")
        );
    }

    /// The bottom of the rendered screen of a pane whose usage limit was hit by
    /// a BACKGROUND subagent: the spinner, panel note, menu and bottom border
    /// are reconstructed from the tail measured on 2026-11-12 (merytshost,
    /// pane db0a8eb9; PTY bytes, ANSI-stripped) and laid out as the rendered
    /// grid would show them, not copied byte for byte; the footer row
    /// after the border is illustrative, not measured. No "hit your …" banner
    /// anywhere (plan
    /// 2026-11-12-a-limit-hit-by-a-background-subagent-shows-only-the-rate-limit-menu-so-the-pane-is-never-migrated).
    const LIMIT_MENU_ONLY_TAIL: &str = "\
✻ Waiting for 1 background agent to finish

 Background task update waiting while this panel is open

 What do you want to do?

 ❯ 1. Stop and wait for limit to reset
   2. Wait here, then continue automatically at Nov 18, 9pm
   3. Switch to usage credits

 Enter to confirm · Esc to cancel
▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔
  ⏵⏵ bypass permissions on (shift+tab to cycle)
";

    #[test]
    fn limit_menu_without_a_banner_matches() {
        assert_eq!(
            window_indicates_usage_limit(LIMIT_MENU_ONLY_TAIL),
            Some("stop and wait for limit to reset")
        );
    }

    #[test]
    fn an_unrelated_menu_question_does_not_match() {
        // "What do you want to do?" opens other Claude Code menus too.
        assert_eq!(
            window_indicates_usage_limit("What do you want to do?\n 1. Yes\n 2. No"),
            None
        );
    }

    #[test]
    fn the_short_stop_label_without_a_hint_is_not_matched() {
        // The short "Stop" label (a usage-billed account, or a
        // credits_required overage rejection) is read structurally by
        // `limit_menu_stop`, which needs the key hint; without it, no match.
        assert_eq!(
            window_indicates_usage_limit(
                "What do you want to do?\n ❯ 1. Stop\n   2. Switch to usage credits"
            ),
            None
        );
    }

    // SYNTHETIC fixtures: the bare-"Stop" menu's layout is unmeasured. Option 1
    // is `1. Stop`; options 2 and 3 are invented and never read by the matcher.
    const STOP_MENU: &str = "\
✻ Waiting for 1 background agent to finish

 What do you want to do?

 ❯ 1. Stop
   2. Add funds to continue with extra usage
   3. Wait for limit to reset

 Enter to confirm · Esc to cancel
";

    #[test]
    fn bare_stop_menu_fires() {
        assert_eq!(
            window_indicates_usage_limit(STOP_MENU),
            Some("rate-limit menu: stop")
        );
    }

    #[test]
    fn bare_stop_menu_with_damaged_or_dropped_question_fires() {
        let damaged = STOP_MENU.replace("What do you want to do?", "What do you wan to do?");
        assert_eq!(
            window_indicates_usage_limit(&damaged),
            Some("rate-limit menu: stop")
        );
        let dropped = STOP_MENU.replace("What do you want to do?", "");
        assert_eq!(
            window_indicates_usage_limit(&dropped),
            Some("rate-limit menu: stop")
        );
    }

    #[test]
    fn bare_stop_menu_with_the_cursor_on_row_two_fires() {
        let cursor_on_two = STOP_MENU
            .replace(" ❯ 1. Stop", "   1. Stop")
            .replace("   2. Add funds", " ❯ 2. Add funds");
        assert!(cursor_on_two.contains(" ❯ 2. Add funds") && !cursor_on_two.contains("❯ 1."));
        assert_eq!(
            window_indicates_usage_limit(&cursor_on_two),
            Some("rate-limit menu: stop")
        );
        // Same, with the question dropped: only the numbered-row arm can fire.
        let dropped = cursor_on_two.replace("What do you want to do?", "");
        assert_eq!(
            window_indicates_usage_limit(&dropped),
            Some("rate-limit menu: stop")
        );
    }

    #[test]
    fn question_span_start_inside_a_multibyte_char_still_reads_the_question() {
        // `❯` is 3 bytes. The question sits inside the 200-byte span, and the
        // span's start lands inside the `❯` run: at byte 34 + pad, so pads 0..3
        // hit byte offsets 1, 2 and 0 of a char. Without the boundary walk the
        // `.get()` returns None, the question is not seen, and this fails.
        for pad in 0..3 {
            let screen = format!(
                "{}{} What do you want to do? 1. Stop Enter to confirm · Esc to cancel",
                "❯".repeat(70),
                "a".repeat(pad)
            );
            assert_eq!(
                window_indicates_usage_limit(&screen),
                Some("rate-limit menu: stop"),
                "pad {pad}"
            );
        }
    }

    #[test]
    fn bare_stop_menu_with_damaged_question_and_one_option_fires() {
        assert_eq!(
            window_indicates_usage_limit(
                "What do you wan to do?\n 1. Stop\n Enter to confirm · Esc to cancel"
            ),
            Some("rate-limit menu: stop")
        );
    }

    #[test]
    fn bare_stop_menu_with_only_one_option_fires_via_question() {
        assert_eq!(
            window_indicates_usage_limit(
                "What do you want to do?\n ❯ 1. Stop\n\n Enter to confirm · Esc to cancel"
            ),
            Some("rate-limit menu: stop")
        );
    }

    #[test]
    fn banners_beside_the_bare_stop_menu_keep_their_label() {
        assert_eq!(
            window_indicates_usage_limit(&format!("{STOP_MENU}\nYou've hit your weekly limit")),
            Some("hit your weekly limit")
        );
        assert_eq!(
            window_indicates_usage_limit(&format!("{STOP_MENU}\nlimit reached · resets 3am")),
            Some("limit reached")
        );
    }

    #[test]
    fn bare_stop_menu_negatives_return_none() {
        let hint = "Enter to confirm · Esc to cancel";
        let cases = [
            // "1. Stop hook" is not the whole option.
            format!("What do you want to do?\n 1. Stop hook\n 2. No\n {hint}"),
            // Other options.
            format!("What do you want to do?\n 1. Yes\n 2. No\n {hint}"),
            // No hint.
            "What do you want to do?\n ❯ 1. Stop\n   2. Add funds".to_string(),
            // A hint with no `1. Stop`.
            format!("What do you want to do?\n {hint}"),
            // An older menu with no hint of its own, then a later dialog whose
            // nearest "enter to confirm" is not this menu's full hint.
            "What do you want to do?\n 1. Stop\n 2. Wait\n\nTrust this folder? Press Enter to confirm".to_string(),
            // Hint farther than the span after the option.
            format!(
                "What do you want to do?\n 1. Stop\n 2. Wait\n{}\n {hint}",
                "x".repeat(700)
            ),
            // `1. Stop` as a list item with no menu anchor.
            "Steps:\n 1. Stop the server\n Enter to confirm · Esc to cancel".to_string(),
            // No anchor at all: no question, and the option is followed by the hint.
            "1. Stop Enter to confirm · Esc to cancel".to_string(),
            // "2." that is a number, not a row.
            format!("1. Stop 2.5s elapsed {hint}"),
            // Question farther than the span before the option.
            format!("What do you want to do?{} 1. Stop Enter to confirm · Esc to cancel", "z".repeat(300)),
            format!("11. Stop\n 2. Wait\n {hint}"),
        ];
        for (i, screen) in cases.iter().enumerate() {
            assert_eq!(
                window_indicates_usage_limit(screen),
                None,
                "case {i} must not fire: {screen:?}"
            );
        }
    }

    #[test]
    fn no_list_pattern_equals_the_structural_label() {
        assert!(!phrases().iter().any(|p| p == LIMIT_MENU_STOP_LABEL));
    }

    #[test]
    fn reached_your_model_limit_matches() {
        // Verbatim from the fleet's provider-limit tooling
        // (qontinui-claude-config scripts/rate-limit-reset-test.sh).
        assert_eq!(
            window_indicates_usage_limit(
                "You've reached your Fable limit. Run /usage-credits to continue or switch models"
            ),
            Some("reached your fable limit")
        );
        // The CLI's "You've hit your ${limit}" banner template (read from the 2.1.304
        // binary) with its "Fable limit" cap name; the reset text is illustrative.
        assert_eq!(
            window_indicates_usage_limit("You've hit your Fable limit \u{b7} resets Oct 21, 10pm"),
            Some("hit your fable limit")
        );
        assert_eq!(
            window_indicates_usage_limit("You've used 82% of your Fable limit"),
            None
        );
    }

    #[test]
    fn spend_limit_banner_matches() {
        // Plan `2026-11-13-devops-scheduled-remote-agent-relaunches-into-an-exhausted-account`
        // test (f): the monthly spend-cap banner matched none of the patterns.
        assert_eq!(
            window_indicates_usage_limit(
                "You've hit your org's monthly spend limit \u{b7} resets Dec 1, 12am (UTC)"
            ),
            Some("spend limit")
        );
    }

    #[test]
    fn case_and_whitespace_tolerant() {
        assert_eq!(
            window_indicates_usage_limit("USAGE   LIMIT\n REACHED"),
            Some("usage limit reached")
        );
    }

    #[test]
    fn ordinary_output_does_not_match() {
        assert_eq!(
            window_indicates_usage_limit("cargo build finished in 12s"),
            None
        );
        assert_eq!(
            window_indicates_usage_limit("approaching usage limit"),
            None
        );
    }

    #[test]
    fn matches_across_wrapped_grid_rows() {
        // The grid is already VT-resolved (no escape codes), but a message can
        // be split across rows joined by `\n` and padded — normalize collapses
        // that whitespace so the phrase still matches.
        assert_eq!(
            window_indicates_usage_limit(
                "…banner…\n  Claude usage   limit\n  reached ∙ resets 3am"
            ),
            Some("usage limit reached")
        );
    }

    #[test]
    fn a_suppressed_match_that_freezes_still_fires_when_the_debounce_ends() {
        let debounce = Duration::from_secs(300);
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut gate = crate::terminal::scan_gate::ScanGate::new();
        let mut last = None;
        let hit = Some("hit your weekly limit");

        // An earlier hint fires and opens the debounce window.
        assert!(gate.should_scan("t", 1));
        assert_eq!(
            fire_or_keep_due("t", hit, &mut last, &mut gate, at(0), debounce),
            hit
        );

        // The limit menu paints inside the window, then the screen freezes on
        // generation 2: suppressed, but still due for a scan on every later tick.
        assert!(gate.should_scan("t", 2));
        assert_eq!(
            fire_or_keep_due("t", hit, &mut last, &mut gate, at(10), debounce),
            None
        );
        assert!(gate.should_scan("t", 2));
        assert_eq!(
            fire_or_keep_due("t", hit, &mut last, &mut gate, at(299), debounce),
            None
        );

        // The window ends: it fires once, and the frozen screen then rests.
        assert!(gate.should_scan("t", 2));
        assert_eq!(
            fire_or_keep_due("t", hit, &mut last, &mut gate, at(300), debounce),
            hit
        );
        assert!(!gate.should_scan("t", 2));
    }

    #[test]
    fn a_screen_with_no_match_is_not_kept_due() {
        let t0 = Instant::now();
        let mut gate = crate::terminal::scan_gate::ScanGate::new();
        let mut last = Some(t0);
        assert!(gate.should_scan("t", 1));
        assert_eq!(
            fire_or_keep_due(
                "t",
                None,
                &mut last,
                &mut gate,
                t0,
                Duration::from_secs(300)
            ),
            None
        );
        assert!(!gate.should_scan("t", 1));
    }

    #[test]
    fn first_appearance_fires_immediately() {
        let now = Instant::now();
        let mut last = None;
        assert_eq!(
            should_fire(
                Some("usage limit reached"),
                &mut last,
                now,
                Duration::from_secs(300)
            ),
            Some("usage limit reached")
        );
        assert_eq!(last, Some(now));
    }

    #[test]
    fn no_match_never_fires() {
        let now = Instant::now();
        let mut last = None;
        assert_eq!(
            should_fire(None, &mut last, now, Duration::from_secs(300)),
            None
        );
        assert_eq!(last, None);
    }

    #[test]
    fn debounce_suppresses_repeat_within_window() {
        let t0 = Instant::now();
        let mut last = None;
        assert!(should_fire(
            Some("usage limit reached"),
            &mut last,
            t0,
            Duration::from_secs(300)
        )
        .is_some());
        // Same message still painted 100s later — within the 300s window.
        let t1 = t0 + Duration::from_secs(100);
        assert_eq!(
            should_fire(
                Some("usage limit reached"),
                &mut last,
                t1,
                Duration::from_secs(300)
            ),
            None
        );
        // Last-fired must NOT advance on a suppressed hint.
        assert_eq!(last, Some(t0));
    }

    #[test]
    fn debounce_refires_after_window() {
        let t0 = Instant::now();
        let mut last = None;
        assert!(should_fire(
            Some("usage limit reached"),
            &mut last,
            t0,
            Duration::from_secs(300)
        )
        .is_some());
        let t1 = t0 + Duration::from_secs(301);
        assert_eq!(
            should_fire(
                Some("usage limit reached"),
                &mut last,
                t1,
                Duration::from_secs(300)
            ),
            Some("usage limit reached")
        );
        assert_eq!(last, Some(t1));
    }

    // ---- Phase 2b: what counts as a new turn --------------------------------

    /// Mutation check: reading the whole screen instead of the bottom rows
    /// fails the quoted-marker arm; dropping the marker check fails the
    /// spinner arm.
    #[test]
    fn a_turn_is_the_spinner_near_the_bottom_not_a_quote_above_it() {
        let rule = "─".repeat(40);
        let working = format!(
            "● earlier answer

✻ Compiling… (esc to interrupt)
{rule}
❯ 
{rule}
  ⏵⏵ bypass permissions on
"
        );
        assert!(screen_shows_turn(&working));

        let idle = format!(
            "● done
{rule}
❯ 
{rule}
  ⏵⏵ bypass permissions on
"
        );
        assert!(!screen_shows_turn(&idle));

        // The replayed limit-wait banner is not a turn.
        let banner = format!(
            "Usage limit reached · continuing automatically at 6pm · esc to cancel
{rule}
❯ 
{rule}
"
        );
        assert!(!screen_shows_turn(&banner));

        // The marker quoted high up in the conversation is not a turn either.
        let mut quoted = String::from(
            "● the spinner reads `esc to interrupt` while busy
",
        );
        for i in 0..12 {
            quoted.push_str(&format!(
                "line {i}
"
            ));
        }
        quoted.push_str(&idle);
        assert!(!screen_shows_turn(&quoted));
    }

    // ---- 2026-10-23 review fixes: replay scans ------------------------------

    fn idle_prompt_rows() -> String {
        let rule = "─".repeat(40);
        format!("{rule}\n❯ \n{rule}\n  ⏵⏵ bypass permissions on\n")
    }

    /// A screen whose limit banner is HIGH up: the replay, with more than
    /// `BOTTOM_ROWS` rows of new output below it.
    fn banner_high() -> String {
        let mut s = String::from("Usage limit reached · resets 6pm\n");
        for i in 0..BOTTOM_ROWS {
            s.push_str(&format!("● new output line {i}\n"));
        }
        s.push_str(&idle_prompt_rows());
        s
    }

    fn banner_low() -> String {
        format!(
            "● earlier\nUsage limit reached · resets 6pm\n{}",
            idle_prompt_rows()
        )
    }

    /// Fix 3: once lifted, a respawned pane matches only a banner in its
    /// bottom rows; an ordinary pane matches anywhere; a suppressed one never.
    ///
    /// Mutation check: matching the whole screen for `BottomRowsOnly` fails
    /// the high-banner assertion.
    #[test]
    fn a_lifted_respawned_pane_matches_only_a_bottom_row_banner() {
        use super::super::migration_handoff::ReplayVerdict;
        assert_eq!(
            match_for_verdict(&banner_high(), ReplayVerdict::BottomRowsOnly, phrases()),
            None
        );
        assert!(
            match_for_verdict(&banner_low(), ReplayVerdict::BottomRowsOnly, phrases()).is_some()
        );
        assert!(
            match_for_verdict(&banner_high(), ReplayVerdict::NotRespawned, phrases()).is_some()
        );
        assert_eq!(
            match_for_verdict(&banner_low(), ReplayVerdict::Suppressed, phrases()),
            None
        );
        assert_eq!(
            bottom_rows_text("a\n\nb\n  \nc\n"),
            "a\nb\nc",
            "blank rows are skipped, order kept"
        );
    }

    /// Fix 3 end to end through `scan_pane`: the scan that first sees the
    /// turn fires nothing; the next scan of a bottom-row banner does.
    #[test]
    fn the_turns_own_scan_does_not_fire_but_the_next_does() {
        let t0 = Instant::now();
        let tid = "usage-limit-scan-turn";
        super::super::migration_handoff::note_respawned_pane(tid, t0);
        let turning = format!(
            "Usage limit reached · resets 6pm\n✻ Working… (esc to interrupt)\n{}",
            idle_prompt_rows()
        );
        assert_eq!(
            scan_pane(
                tid,
                true,
                || turning.clone(),
                phrases(),
                t0 + Duration::from_secs(3)
            ),
            Some(None)
        );
        assert!(scan_pane(
            tid,
            true,
            banner_low,
            phrases(),
            t0 + Duration::from_secs(6)
        )
        .is_some_and(|m| m.is_some()));
    }

    /// Fix 4: a static (unchanged-grid) screen still showing the replayed
    /// banner is skipped while suppressed, and scanned — and fires — once the
    /// window has run out, though the grid never changed.
    ///
    /// Mutation check: dropping `releasing` from the skip test in `scan_pane`
    /// makes the past-window scan `None`.
    #[test]
    fn a_static_screen_past_the_window_fires() {
        let t0 = Instant::now();
        let tid = "usage-limit-scan-static";
        super::super::migration_handoff::note_respawned_pane(tid, t0);
        assert_eq!(
            scan_pane(
                tid,
                true,
                banner_low,
                phrases(),
                t0 + Duration::from_secs(2)
            ),
            Some(None),
            "suppressed"
        );
        assert_eq!(
            scan_pane(
                tid,
                false,
                banner_low,
                phrases(),
                t0 + Duration::from_secs(300)
            ),
            None,
            "unchanged and nothing to release: skipped"
        );
        let past = t0
            + super::super::migration_handoff::REPLAY_SUPPRESSION_WINDOW
            + Duration::from_secs(1);
        assert!(scan_pane(tid, false, banner_low, phrases(), past).is_some_and(|m| m.is_some()));
        assert_eq!(
            scan_pane(
                tid,
                false,
                banner_low,
                phrases(),
                past + Duration::from_secs(2)
            ),
            None,
            "released once; back behind the grid gate"
        );
    }

    /// Round-20 A1: `mark_due` makes a pane whose screen the scanner has
    /// already seen (a limit menu frozen while a mover held the session, its
    /// one hint refused) due again on an UNCHANGED grid — and only that pane.
    ///
    /// Mutation check: a `mark_due` that does not forget the watermark leaves
    /// the second `should_scan` false.
    #[test]
    fn mark_due_rescans_an_unchanged_screen() {
        let tid = "usage-limit-mark-due";
        let other = "usage-limit-mark-due-other";
        {
            let mut guard = SCAN_GATE.lock().unwrap_or_else(|e| e.into_inner());
            let gate = guard.get_or_insert_with(super::super::scan_gate::ScanGate::new);
            assert!(gate.should_scan(tid, 7), "first sighting");
            assert!(gate.should_scan(other, 7), "first sighting");
            assert!(!gate.should_scan(tid, 7), "frozen: skipped");
        }
        mark_due(tid);
        let mut guard = SCAN_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let gate = guard.as_mut().expect("primed above");
        assert!(gate.should_scan(tid, 7), "due again on the same generation");
        assert!(!gate.should_scan(other, 7), "no other pane is touched");
    }

    /// Round-21 R3: the refused hint already stamped the pane's debounce, so a
    /// rescan alone would find the match and suppress it for up to
    /// [`HINT_DEBOUNCE`]. `mark_due` clears that stamp too — for that pane
    /// only — so the next scan re-sends the hint.
    ///
    /// Mutation check: a `mark_due` that forgets only the scan-gate watermark
    /// leaves the stamp, and the first `should_fire` returns `None`.
    #[test]
    fn mark_due_clears_the_debounce_so_the_rescan_fires() {
        let tid = "usage-limit-mark-due-debounce";
        let other = "usage-limit-mark-due-debounce-other";
        let now = Instant::now();
        {
            let mut state = FIRE_STATE.lock().unwrap_or_else(|e| e.into_inner());
            let map = state.get_or_insert_with(HashMap::new);
            // Both just fired (the refused hint's firing stamped them).
            map.insert(tid.to_string(), Some(now));
            map.insert(other.to_string(), Some(now));
        }
        mark_due(tid);
        let mut state = FIRE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let map = state.as_mut().expect("primed above");
        let stamp = map.get_mut(tid).expect("the pane's entry is kept");
        assert_eq!(
            should_fire(Some("limit reached"), stamp, now, HINT_DEBOUNCE),
            Some("limit reached"),
            "the post-mark_due match fires at once, inside the debounce window"
        );
        let other_stamp = map.get_mut(other).expect("primed above");
        assert_eq!(
            should_fire(Some("limit reached"), other_stamp, now, HINT_DEBOUNCE),
            None,
            "no other pane's debounce is touched"
        );
    }

    /// A stop inside the debounce is told how long to wait, not dropped, and
    /// claims the hint once that has passed.
    #[test]
    fn claim_hint_reports_what_is_left_of_the_debounce() {
        let tid = "usage-limit-claim-hint";
        let now = Instant::now();
        assert_eq!(claim_hint(tid, now), None);
        let later = now + Duration::from_secs(100);
        let left = claim_hint(tid, later).expect("inside the debounce");
        assert_eq!(left, HINT_DEBOUNCE - Duration::from_secs(100));
        assert_eq!(claim_hint(tid, later + left), None);
        assert!(claim_hint(tid, later + left).is_some(), "claimed by one");
    }
}
