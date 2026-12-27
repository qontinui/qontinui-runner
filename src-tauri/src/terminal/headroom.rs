//! Which sessions should leave their account before its limit stops them (plan
//! `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
//! Phase 8).
//!
//! The reactive path ([`super::usage_limit`]) waits for the limit. This is the
//! trigger that does not: an account at [`THRESHOLD_PCT`] of a window, or one
//! whose burn rate empties its five-hour window before that resets.
//!
//! A reading only raises the question. The cached figures come from a file
//! anything local can write, so the runner's own usage probe answers it
//! ([`probe_confirms`]). And a hint is acted on at a turn boundary an event
//! reported, never in the middle of a turn.
//!
//! `QONTINUI_PROACTIVE_MIGRATION=off|observe|on`, default `off`. `observe` logs
//! what would migrate. `on` does the same and says so: a move this trigger
//! starts has to be deferrable by a device drain, which needs a spawn origin
//! coord knows, and there is none yet.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, Once};

use session_lifecycle::verdict::{AgentState, Confidence, Verdict};
use tracing::{info, warn};

use super::agent_metrics::{self, FiveHourSample, HeadroomReading, HeadroomSource};
use crate::mcp::continuation_verdict::Mode;

const FLAG_ENV: &str = "QONTINUI_PROACTIVE_MIGRATION";
const THRESHOLD_PCT: f64 = 95.0;

/// A projected exhaustion further out than this is not acted on yet.
const HORIZON_MS: u64 = 30 * 60 * 1000;
/// Per terminal, between two hints: the fleet usage loop's own cadence.
const HINT_COOLDOWN_MS: u64 = 10 * 60 * 1000;

const FIVE_HOURS_MS: u64 = 5 * 60 * 60 * 1000;
/// The provider's reset stamp jitters between reads of one window.
const SAME_WINDOW_MS: u64 = 5 * 60 * 1000;
/// Two samples closer than this say nothing about a rate.
const MIN_SPAN_MS: u64 = 60_000;

/// When the current five-hour window runs dry at the observed burn rate, if
/// that is before it resets.
fn projected_exhaustion_at(samples: &[FiveHourSample]) -> Option<u64> {
    let last = samples.iter().max_by_key(|s| s.at_ms)?;
    let window_start = last.resets_at_ms.saturating_sub(FIVE_HOURS_MS);
    let first = samples
        .iter()
        .filter(|s| {
            s.resets_at_ms.abs_diff(last.resets_at_ms) <= SAME_WINDOW_MS && s.at_ms >= window_start
        })
        .min_by_key(|s| s.at_ms)?;
    let span = last.at_ms - first.at_ms;
    let burned = last.pct - first.pct;
    if span < MIN_SPAN_MS || burned <= 0.0 {
        return None;
    }
    let ms_left = (100.0 - last.pct) / burned * span as f64;
    let at = last.at_ms.saturating_add(ms_left as u64);
    (at < last.resets_at_ms).then_some(at)
}

/// Why this account should be left, or `None`.
fn trigger(reading: &HeadroomReading, samples: &[FiveHourSample], now_ms: u64) -> Option<String> {
    for (window, limit) in [
        ("five_hour", reading.five_hour),
        ("seven_day", reading.seven_day),
    ] {
        if let Some(l) = limit.filter(|l| l.pct >= THRESHOLD_PCT) {
            return Some(format!("{window} at {:.0}%", l.pct));
        }
    }
    let left = projected_exhaustion_at(samples)?.saturating_sub(now_ms);
    (left <= HORIZON_MS).then(|| format!("five_hour empties in {}m", left / 60_000))
}

/// Does the usage probe itself say so? The same rule, over what only the probe
/// measured.
fn probe_confirms(
    probe: Option<&HeadroomReading>,
    probe_samples: &[FiveHourSample],
    now_ms: u64,
) -> bool {
    probe
        .filter(|r| r.source == HeadroomSource::OauthProbe)
        .is_some_and(|r| trigger(r, probe_samples, now_ms).is_some())
}

/// Did an event say the turn is over? Anything less (a screen that looks idle,
/// a question on it, no evidence) waits for the next turn to end.
fn at_turn_boundary(verdict: &Verdict) -> bool {
    verdict.state == AgentState::TurnEnded && verdict.confidence == Some(Confidence::Authoritative)
}

/// When each terminal last raised a hint.
static HINTED: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Claim this terminal's hint for the cooldown.
fn claim_hint(terminal_id: &str, now_ms: u64) -> bool {
    let mut guard = HINTED.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let cooling = map
        .get(terminal_id)
        .is_some_and(|at| now_ms.saturating_sub(*at) < HINT_COOLDOWN_MS);
    if !cooling {
        map.insert(terminal_id.to_string(), now_ms);
    }
    !cooling
}

pub fn retain_live(live: &HashSet<&str>) {
    let mut guard = HINTED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.retain(|id, _| live.contains(id.as_str()));
    }
}

/// One pane's turn in the sweep.
pub fn on_tick(
    terminal_id: &str,
    account: &str,
    reading: &HeadroomReading,
    verdict: &Verdict,
    now_ms: u64,
) {
    let mode = Mode::from_flag(std::env::var(FLAG_ENV).ok().as_deref());
    if mode == Mode::Off || !at_turn_boundary(verdict) {
        return;
    }
    let Some(why) = trigger(reading, &agent_metrics::five_hour_history(account), now_ms) else {
        return;
    };
    if !claim_hint(terminal_id, now_ms) {
        return;
    }
    static ON_IS_OBSERVE: Once = Once::new();
    if mode == Mode::On {
        ON_IS_OBSERVE.call_once(|| {
            warn!(
                "{FLAG_ENV}=on behaves as observe: coord has no spawn origin for a headroom \
                 migration, so a device drain could not defer one"
            );
        });
    }
    tauri::async_runtime::spawn(observe_hint(
        terminal_id.to_string(),
        account.to_string(),
        why,
    ));
}

/// Ask the probe, and log what it answers.
async fn observe_hint(terminal_id: String, account: String, why: String) {
    let usage = crate::commands::ai_settings::refresh_account_usage_snapshot().await;
    let now = agent_metrics::now_ms();
    let probe = usage
        .iter()
        .find(|row| row.config_dir == account)
        .and_then(|row| HeadroomReading::from_probe(row, now));
    let samples = agent_metrics::probe_five_hour_history(&account);
    info!(
        terminal_id,
        account,
        why,
        confirmed = probe_confirms(probe.as_ref(), &samples, now),
        "headroom: this session would migrate if the probe confirms (observe)"
    );
}

#[cfg(test)]
mod tests;
