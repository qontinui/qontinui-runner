//! Usage-limit detection over the rendered terminal grid.
//!
//! A periodic poller ([`scan_grids_once`] / [`spawn_grid_scan_loop`]) reads each
//! live terminal's *rendered* VT grid (not its raw byte stream) and watches for
//! the Claude CLI's token-exhaustion messages ("Claude usage limit reached",
//! "5-hour limit reached ∙ resets …", "You've hit your weekly limit · resets …",
//! …). When one appears it hands a (debounced) hint to
//! [`super::account_migration::handle_usage_limit_hint`].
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

/// Lowercased substrings that indicate the Claude CLI hit a usage limit.
///
/// Matched against a lowercased, whitespace-collapsed snapshot of the rendered
/// screen (the VT grid is already ANSI-resolved). Generous on purpose — a false
/// hint costs one
/// (rate-limited) usage probe downstream, while a missed hint strands a session
/// on a dead account.
const USAGE_LIMIT_PATTERNS: &[&str] = &[
    "usage limit reached",
    "5-hour limit reached",
    "weekly limit reached",
    "hit your usage limit",
    // CLI 2.1.x banner: "You've hit your weekly limit · resets Oct 17, 10pm".
    // None of the "… limit reached" spellings match it (2026-10-16 and
    // 2026-10-20: sessions stranded on it with a healthy migration target
    // idle). The leading "You've" is omitted — apostrophe style varies.
    "hit your weekly limit",
    "hit your 5-hour limit",
    "hit your session limit",
    "out of extra usage",
    "session limit reached",
    "hit your opus limit",
    "hit your sonnet limit",
    "hit your fable limit",
    // A per-model cap's other spelling: "You've reached your Fable limit. Run
    // /usage-credits to continue or switch models".
    "reached your fable limit",
    "hit your limit",
    // An org/account monthly SPEND cap: "You've hit your org's monthly spend
    // limit". No "… limit reached" / "hit your limit" spelling matches it
    // (plan 2026-11-13-devops-scheduled-remote-agent-relaunches-into-an-exhausted-account,
    // Evidence 3). The usage probe cannot see a spend cap, so this banner is
    // the only signal there is. The headless classifier (`ai_provider::limit_hit`)
    // treats it as a catch-all that only a stated reset confirms.
    "spend limit",
    // Generic catch-alls LAST (specific patterns above win the label). The
    // CLI's phrasing shifts across releases ("Opus weekly limit reached",
    // "limit reached ∙ resets 3am", "You're out of usage until…") — a missed
    // hint strands a session on a dead account, while a false hint costs one
    // probe-confirmed no-op.
    "limit reached",
    "out of usage",
    // Menu-only signal, after the catch-alls; any banner keeps the label (plan
    // 2026-11-12-a-limit-hit-by-a-background-subagent-shows-only-the-rate-limit-menu-so-the-pane-is-never-migrated).
    // When a BACKGROUND subagent hits the limit, the pane paints only the
    // /rate-limit-options menu ("What do you want to do? 1. Stop and wait for
    // limit to reset …") under "Waiting for 1 background agent to finish" —
    // no "hit your …" banner, so none of the entries above matched and the
    // pane sat unmigrated for 14 h. The menu's stop option is matched, not
    // its question, because "What do you want to do?" titles unrelated Claude
    // Code menus too; claude-config's `LIMIT_MENU` (close-finished-sessions.py)
    // reads this menu by the same option text. The label is conditional in
    // the CLI (2.1.323): it is just "Stop" for a usage-billed account, and for
    // a `credits_required` overage rejection on any account, and this entry
    // is read by `limit_menu_stop` instead (plan follow-up d5c89e8e). A weekly or
    // 5-hour limit on a subscription account, the measured case, draws the
    // full text.
    "stop and wait for limit to reset",
];

/// Minimum gap between two hint firings for the same terminal. A limit message
/// that stays painted (full-screen TUI) must not hammer the probe path.
const HINT_DEBOUNCE: Duration = Duration::from_secs(300);

// ── Pattern matching ────────────────────────────────────────────────────────

/// Label returned for the bare-"Stop" `/rate-limit-options` menu (plan
/// 2026-11-14-a-rate-limit-menu-whose-first-option-is-a-bare-stop-is-never-read-as-a-usage-limit).
/// Not in [`USAGE_LIMIT_PATTERNS`]: it is a structural match, not a substring.
const LIMIT_MENU_STOP_LABEL: &str = "rate-limit menu: stop";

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

/// First matching usage-limit pattern in ALREADY-normalized screen text, if any.
fn normalized_indicates_usage_limit(normalized: &str) -> Option<&'static str> {
    USAGE_LIMIT_PATTERNS
        .iter()
        .find(|p| normalized.contains(*p))
        .copied()
        .or_else(|| limit_menu_stop(normalized))
}

/// First matching usage-limit pattern in a raw (un-normalized) screen/window.
/// Normalizes then delegates — the matcher [`scan_grids_once`] runs (through
/// [`scan_pane`], on the bottom rows alone for a lifted respawned pane) on every
/// due terminal's rendered screen, and the seam the unit tests enter through.
pub fn window_indicates_usage_limit(window: &str) -> Option<&'static str> {
    normalized_indicates_usage_limit(&normalize(window))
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
fn match_for_verdict(
    screen: &str,
    verdict: super::migration_handoff::ReplayVerdict,
) -> Option<&'static str> {
    use super::migration_handoff::ReplayVerdict;
    match verdict {
        // The same matcher the unit tests enter through, so every fixture
        // there is a statement about this scan's matcher.
        ReplayVerdict::NotRespawned => window_indicates_usage_limit(screen),
        ReplayVerdict::Suppressed => None,
        ReplayVerdict::BottomRowsOnly => window_indicates_usage_limit(&bottom_rows_text(screen)),
    }
}

/// One pane's scan: `None` when it is skipped (its grid has not changed and it
/// has no replay suppression to release), else the match. A pane whose
/// suppression is due to end is scanned even on an unchanged grid, so a
/// banner frozen on a static screen fires once the window has passed
/// (2026-10-23 review fix 4).
fn scan_pane(
    terminal_id: &str,
    grid_changed: bool,
    read_screen: impl FnOnce() -> String,
    now: Instant,
) -> Option<Option<&'static str>> {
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
    let matched = match_for_verdict(&text, verdict);
    if verdict == super::migration_handoff::ReplayVerdict::Suppressed {
        if let Some(pattern) = normalized_indicates_usage_limit(&normalize(&text)) {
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
/// update `last_fired`. The unit-test seam.
fn should_fire(
    matched: Option<&'static str>,
    last_fired: &mut Option<Instant>,
    now: Instant,
    debounce: Duration,
) -> Option<&'static str> {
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
fn fire_or_keep_due(
    terminal_id: &str,
    matched: Option<&'static str>,
    last_fired: &mut Option<Instant>,
    gate: &mut super::scan_gate::ScanGate,
    now: Instant,
    debounce: Duration,
) -> Option<&'static str> {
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

/// One scan pass over every live terminal: read its rendered screen, and for
/// any terminal showing a usage-limit message (debounce-permitting) spawn the
/// account-migration hint. Cheap: one `text_snapshot` + substring scan per
/// terminal the scan gate reports as due, per tick.
pub fn scan_grids_once() {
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
    let sessions = tm.sessions_snapshot();

    // Decide under the fire-state lock, then dispatch with NO lock held (the
    // hint handler is async + re-locks its own state).
    let mut to_fire: Vec<(String, &'static str)> = Vec::new();
    {
        let mut state = FIRE_STATE.lock().unwrap_or_else(|e| e.into_inner());
        let map = state.get_or_insert_with(HashMap::new);
        let mut gate_guard = SCAN_GATE.lock().unwrap_or_else(|e| e.into_inner());
        let gate = gate_guard.get_or_insert_with(super::scan_gate::ScanGate::new);
        let now = Instant::now();
        for (tid, session) in &sessions {
            // Skip sessions whose grid has not been mutated since the last
            // pass — the rendered screen is byte-identical, so a limit message
            // frozen on an idle terminal is not re-detected once it has fired. One atomic load
            // instead of a grid lock + full screen render. The exception is a
            // migration-respawned pane whose replay suppression is due to end
            // (`scan_pane`). The gate is always consulted, so its watermark
            // stays current.
            let grid_changed = gate.should_scan(tid, session.grid_generation());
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
                to_fire.push((tid.clone(), pattern));
            }
        }
        // Drop state for terminals that have gone away.
        let live: HashSet<&String> = sessions.iter().map(|(t, _)| t).collect();
        map.retain(|tid, _| live.contains(tid));
        gate.retain_live(&live);
        super::migration_handoff::retain_live_panes(&live, scan_started);
    } // fire-state + scan-gate locks released

    for (tid, pattern) in to_fire {
        info!(
            terminal_id = %tid,
            pattern, "usage-limit message detected on terminal screen"
        );
        tauri::async_runtime::spawn(super::account_migration::handle_usage_limit_hint(
            tid, pattern,
        ));
    }

    // Parked limit stops whose time has come, and the first-sight transcript
    // check: neither needs the screen (plan 2026-11-05 Phase 3).
    let live: Vec<String> = sessions.into_iter().map(|(tid, _)| tid).collect();
    super::limit_reentry::after_screen_pass(&live);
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
        for (j, later) in USAGE_LIMIT_PATTERNS.iter().enumerate() {
            for earlier in &USAGE_LIMIT_PATTERNS[..j] {
                assert!(
                    !later.contains(earlier),
                    "pattern {later:?} is shadowed by earlier pattern {earlier:?}"
                );
            }
            assert_eq!(window_indicates_usage_limit(later), Some(*later));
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
        assert!(!USAGE_LIMIT_PATTERNS.contains(&LIMIT_MENU_STOP_LABEL));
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
            match_for_verdict(&banner_high(), ReplayVerdict::BottomRowsOnly),
            None
        );
        assert!(match_for_verdict(&banner_low(), ReplayVerdict::BottomRowsOnly).is_some());
        assert!(match_for_verdict(&banner_high(), ReplayVerdict::NotRespawned).is_some());
        assert_eq!(
            match_for_verdict(&banner_low(), ReplayVerdict::Suppressed),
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
            scan_pane(tid, true, || turning.clone(), t0 + Duration::from_secs(3)),
            Some(None)
        );
        assert!(
            scan_pane(tid, true, banner_low, t0 + Duration::from_secs(6))
                .is_some_and(|m| m.is_some())
        );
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
            scan_pane(tid, true, banner_low, t0 + Duration::from_secs(2)),
            Some(None),
            "suppressed"
        );
        assert_eq!(
            scan_pane(tid, false, banner_low, t0 + Duration::from_secs(300)),
            None,
            "unchanged and nothing to release: skipped"
        );
        let past = t0
            + super::super::migration_handoff::REPLAY_SUPPRESSION_WINDOW
            + Duration::from_secs(1);
        assert!(scan_pane(tid, false, banner_low, past).is_some_and(|m| m.is_some()));
        assert_eq!(
            scan_pane(tid, false, banner_low, past + Duration::from_secs(2)),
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
}
