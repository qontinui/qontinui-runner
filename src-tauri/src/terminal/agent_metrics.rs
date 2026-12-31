//! Per-terminal session metrics: how full a pane's context is and how much of
//! its account's rate limit is left (plan
//! `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
//! Phase 6).
//!
//! | Figure | Source | Read by |
//! |---|---|---|
//! | context | `transcript`: the last main turn's prompt size, reset at a `compact_boundary` | [`context_in_batch`], fed by `transcript_watcher` |
//! | context (fallback) | `grid`: the `until auto-compact: N%` countdown | `context_watcher` |
//! | headroom | `oauth_probe`: the runner's own usage probe | [`record_probe_results`] |
//! | headroom | `cached_usage`: `cachedUsageUtilization` in the account's `.claude.json`, read only | [`cached_usage`] |
//!
//! Every figure is an `Option` and an unknown one is `null` on the wire, never
//! `0`. A figure outside its range is dropped, and only that figure. A
//! headroom reading older than [`HEADROOM_MAX_AGE_MS`], stamped in the future,
//! or whose window has already reset is UNKNOWN, not "full" and not "empty".

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::Value;

use qontinui_runner_lib::stop_context::last_main_turn;
use session_lifecycle::verdict::Verdict;

use crate::commands::ai_settings::AccountUsageInfo;
use crate::session::session_lifecycle_store::SessionLifecycleStore;
use crate::terminal::TerminalManager;

/// The Tauri event and WS channel a change is published on.
const EVENT_NAME: &str = "terminal-agent-metrics";

/// Inside the five-hour window, so one reading never describes two windows.
const HEADROOM_MAX_AGE_MS: u64 = 4 * 60 * 60 * 1000;
/// A stamp further ahead of the clock than this is a wrong clock.
const FUTURE_SKEW_MS: u64 = 300_000;
/// The longest window is seven days; a reset further out is not one.
const RESETS_AT_MAX_AHEAD_MS: u64 = 8 * 24 * 60 * 60 * 1000;

const MAX_CONTEXT_TOKENS: u64 = 10_000_000;
const WINDOW_200K: u64 = 200_000;
const WINDOW_1M: u64 = 1_000_000;

/// How often a pane's account and an account's `.claude.json` are looked at.
const RECHECK: Duration = Duration::from_secs(30);
const MAX_CLAUDE_JSON_BYTES: u64 = 32 * 1024 * 1024;

/// Five-hour samples kept per account for the burn-rate projection.
const MAX_HISTORY: usize = 64;

pub(super) fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

fn pct_in_range(p: f64) -> Option<f64> {
    // One decimal is what is shown; more would publish float noise.
    (0.0..=100.0)
        .contains(&p)
        .then(|| (p * 10.0).round() / 10.0)
}

fn rfc3339_ms(s: &str) -> Option<u64> {
    let at = chrono::DateTime::parse_from_rfc3339(s.trim()).ok()?;
    u64::try_from(at.timestamp_millis()).ok()
}

// ---------------------------------------------------------------------------
// Context
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSource {
    Transcript,
    Grid,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextReading {
    tokens: Option<u64>,
    window: Option<u64>,
    used_pct: Option<f64>,
    source: ContextSource,
    observed_at_ms: u64,
}

impl ContextReading {
    /// `left_pct` of the way to the auto-compact point is left. That point,
    /// not the full window, is what the countdown measures.
    pub fn from_countdown(left_pct: u32, observed_at_ms: u64) -> Option<Self> {
        Some(Self {
            tokens: None,
            window: None,
            used_pct: Some(pct_in_range(100.0 - f64::from(left_pct))?),
            source: ContextSource::Grid,
            observed_at_ms,
        })
    }

    fn from_turn(tokens: u64, observed_at_ms: u64) -> Option<Self> {
        if tokens > MAX_CONTEXT_TOKENS {
            return None;
        }
        // A transcript names the model but not whether its 1M window is on, so
        // the window is known only once a turn no 200k window could hold.
        let window = (tokens > WINDOW_200K).then_some(WINDOW_1M);
        Some(Self {
            tokens: Some(tokens),
            window,
            used_pct: window.and_then(|w| pct_in_range(tokens as f64 * 100.0 / w as f64)),
            source: ContextSource::Transcript,
            observed_at_ms,
        })
    }
}

/// What a batch of appended transcript lines says about the context: `None`
/// when nothing, `Some(None)` when the context was compacted and no turn has
/// measured it since.
pub fn context_in_batch(batch: &str) -> Option<Option<ContextReading>> {
    let is_boundary = |line: &str| {
        line.contains("compact_boundary")
            && serde_json::from_str::<Value>(line)
                .is_ok_and(|v| v["type"] == "system" && v["subtype"] == "compact_boundary")
    };
    let mut since_compaction = batch;
    let mut compacted = false;
    let mut end = 0;
    for line in batch.split_inclusive('\n') {
        end += line.len();
        if is_boundary(line) {
            compacted = true;
            since_compaction = batch.get(end..).unwrap_or_default();
        }
    }
    let turn = since_compaction
        .contains("\"usage\"")
        .then(|| last_main_turn(since_compaction))
        .flatten()
        .and_then(|(tokens, at)| ContextReading::from_turn(tokens, rfc3339_ms(&at)?));
    (turn.is_some() || compacted).then_some(turn)
}

// ---------------------------------------------------------------------------
// Headroom
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HeadroomSource {
    OauthProbe,
    CachedUsage,
}

/// How much of one rate-limit window is used, and when it resets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limit {
    pub pct: f64,
    /// Absent only for an unused window.
    pub resets_at_ms: Option<u64>,
}

impl Limit {
    /// `None` when the figures describe no current window.
    fn checked(self, now_ms: u64) -> Option<Self> {
        let pct = pct_in_range(self.pct)?;
        let current = match self.resets_at_ms {
            Some(at) => at > now_ms && at <= now_ms.saturating_add(RESETS_AT_MAX_AHEAD_MS),
            None => pct == 0.0,
        };
        current.then_some(Self { pct, ..self })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeadroomReading {
    pub five_hour: Option<Limit>,
    pub seven_day: Option<Limit>,
    pub source: HeadroomSource,
    pub observed_at_ms: u64,
}

impl HeadroomReading {
    /// This reading as it stands at `now_ms`, or `None` when it says nothing
    /// about now. Applied at every read, so a stored reading ages out.
    fn current(&self, now_ms: u64) -> Option<Self> {
        let fresh = self.observed_at_ms <= now_ms.saturating_add(FUTURE_SKEW_MS)
            && now_ms.saturating_sub(self.observed_at_ms) <= HEADROOM_MAX_AGE_MS;
        let check = |l: Option<Limit>| l.and_then(|l| l.checked(now_ms));
        let seen = Self {
            five_hour: check(self.five_hour),
            seven_day: check(self.seven_day),
            ..*self
        };
        (fresh && (seen.five_hour.is_some() || seen.seven_day.is_some())).then_some(seen)
    }

    /// A failed probe reads as full usage in `info`; it measured nothing.
    pub fn from_probe(info: &AccountUsageInfo, observed_at_ms: u64) -> Option<Self> {
        if info.error.is_some() {
            return None;
        }
        let ms = |secs: Option<u64>| secs.map(|s| s.saturating_mul(1000));
        Some(Self {
            five_hour: info.session_utilization.map(|u| Limit {
                pct: u * 100.0,
                resets_at_ms: ms(info.session_resets_at),
            }),
            // An absent weekly window reads as 0.0 here, so it counts only
            // with its reset time.
            seven_day: info.resets_at.map(|_| Limit {
                pct: info.utilization * 100.0,
                resets_at_ms: ms(info.resets_at),
            }),
            source: HeadroomSource::OauthProbe,
            observed_at_ms,
        })
    }

    /// `cachedUsageUtilization` of a `.claude.json`.
    fn from_claude_json(doc: &Value) -> Option<Self> {
        let cached = doc.get("cachedUsageUtilization")?;
        let limit = |key: &str| {
            let l = cached.get("utilization")?.get(key)?;
            Some(Limit {
                pct: l.get("utilization")?.as_f64()?,
                resets_at_ms: l
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(rfc3339_ms),
            })
        };
        Some(Self {
            five_hour: limit("five_hour"),
            seven_day: limit("seven_day"),
            source: HeadroomSource::CachedUsage,
            observed_at_ms: cached.get("fetchedAtMs")?.as_u64()?,
        })
    }
}

/// One five-hour figure, for the burn-rate projection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FiveHourSample {
    pub at_ms: u64,
    pub pct: f64,
    pub resets_at_ms: u64,
}

/// Samples of one account, oldest first.
#[derive(Debug, Default)]
struct History(Vec<FiveHourSample>);

impl History {
    fn push(&mut self, r: &HeadroomReading) {
        let Some(Limit {
            pct,
            resets_at_ms: Some(resets_at_ms),
        }) = r.five_hour
        else {
            return;
        };
        let at_ms = r.observed_at_ms;
        let i = self.0.partition_point(|s| s.at_ms < at_ms);
        if self.0.get(i).is_some_and(|s| s.at_ms == at_ms) {
            return;
        }
        self.0.insert(
            i,
            FiveHourSample {
                at_ms,
                pct,
                resets_at_ms,
            },
        );
        if self.0.len() > MAX_HISTORY {
            self.0.remove(0);
        }
    }
}

#[derive(Debug, Default)]
struct Account {
    probe: Option<HeadroomReading>,
    history: History,
    /// The probe's figures alone. `.claude.json` is a user file anything local
    /// can write, so nothing that decides reads its samples.
    probe_history: History,
    cached: Option<CachedFile>,
    /// The newest reading handed to the account picker.
    fed_at_ms: u64,
}

#[derive(Debug)]
struct CachedFile {
    checked: Instant,
    mtime: Option<SystemTime>,
    reading: Option<HeadroomReading>,
}

/// Keyed by config dir in the roster's spelling, as the usage snapshot is.
static ACCOUNTS: Mutex<Option<HashMap<String, Account>>> = Mutex::new(None);

fn with_account<T>(config_dir: &str, f: impl FnOnce(&mut Account) -> T) -> T {
    let mut guard = ACCOUNTS.lock().unwrap_or_else(|e| e.into_inner());
    f(guard
        .get_or_insert_with(HashMap::new)
        .entry(config_dir.to_string())
        .or_default())
}

/// The runner's own usage probe answered.
pub fn record_probe_results(results: &[AccountUsageInfo]) {
    let now = now_ms();
    for info in results {
        let Some(reading) = HeadroomReading::from_probe(info, now) else {
            continue;
        };
        with_account(&info.config_dir, |a| {
            if let Some(seen) = reading.current(now) {
                a.history.push(&seen);
                a.probe_history.push(&seen);
            }
            a.fed_at_ms = a.fed_at_ms.max(now);
            a.probe = Some(reading);
        });
    }
}

pub fn five_hour_history(config_dir: &str) -> Vec<FiveHourSample> {
    with_account(config_dir, |a| a.history.0.clone())
}

pub fn probe_five_hour_history(config_dir: &str) -> Vec<FiveHourSample> {
    with_account(config_dir, |a| a.probe_history.0.clone())
}

/// The account's `.claude.json`: inside its config dir, or beside the default
/// `~/.claude`.
fn claude_json(config_dir: &str) -> Option<PathBuf> {
    let dir = PathBuf::from(config_dir);
    let beside = dirs::home_dir()
        .filter(|home| dir == home.join(".claude"))
        .map(|home| home.join(".claude.json"));
    [Some(dir.join(".claude.json")), beside]
        .into_iter()
        .flatten()
        .find(|p| p.is_file())
}

fn read_claude_json(path: &Path, len: u64) -> Option<HeadroomReading> {
    if len > MAX_CLAUDE_JSON_BYTES {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    HeadroomReading::from_claude_json(&serde_json::from_str(&text).ok()?)
}

/// The account's cached usage figures, re-read only when the file changed.
fn cached_usage(config_dir: &str) -> Option<HeadroomReading> {
    let known = with_account(config_dir, |a| {
        a.cached
            .as_ref()
            .map(|c| (c.checked.elapsed() < RECHECK, c.mtime, c.reading))
    });
    if let Some((true, _, reading)) = known {
        return reading;
    }
    let path = claude_json(config_dir);
    let meta = path.as_ref().and_then(|p| std::fs::metadata(p).ok());
    let mtime = meta.as_ref().and_then(|m| m.modified().ok());
    let reading = match (known, path, meta) {
        (Some((_, seen, reading)), Some(_), _) if mtime.is_some() && seen == mtime => reading,
        (_, Some(path), Some(meta)) => read_claude_json(&path, meta.len()),
        _ => None,
    };
    with_account(config_dir, |a| {
        a.cached = Some(CachedFile {
            checked: Instant::now(),
            mtime,
            reading,
        });
    });
    reading
}

/// The freshest current reading of an account, from either source. A cached
/// one newer than the last probe also refines the account picker's pace
/// figures; it never moves the picker's `exhausted` verdict.
fn account_headroom(config_dir: &str, now: u64) -> Option<HeadroomReading> {
    let cached = cached_usage(config_dir).and_then(|r| r.current(now));
    let (best, feed) = with_account(config_dir, |a| {
        let probe = a.probe.and_then(|r| r.current(now));
        let best = [probe, cached]
            .into_iter()
            .flatten()
            .max_by_key(|r| r.observed_at_ms)?;
        a.history.push(&best);
        let feed = best.observed_at_ms > a.fed_at_ms;
        a.fed_at_ms = a.fed_at_ms.max(best.observed_at_ms);
        Some((best, feed))
    })?;
    if let (true, Some(week)) = (feed, best.seven_day) {
        if let Some(resets) = week.resets_at_ms {
            const WEEK_MS: f64 = 7.0 * 24.0 * 3_600_000.0;
            let left = resets.saturating_sub(now) as f64 / WEEK_MS;
            crate::ai_provider::refine_account_usage(
                config_dir,
                week.pct / 100.0,
                (1.0 - left).clamp(0.0, 1.0),
            );
        }
    }
    Some(best)
}

// ---------------------------------------------------------------------------
// Per terminal
// ---------------------------------------------------------------------------

/// One pane's metrics as the frontend reads them.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMetrics {
    context_used_pct: Option<f64>,
    context_tokens: Option<u64>,
    context_window: Option<u64>,
    context_source: Option<ContextSource>,
    context_observed_at_ms: Option<u64>,
    five_hour_pct: Option<f64>,
    /// RFC 3339.
    five_hour_resets_at: Option<String>,
    seven_day_pct: Option<f64>,
    headroom_source: Option<HeadroomSource>,
    headroom_observed_at_ms: Option<u64>,
}

impl SessionMetrics {
    fn of(context: Option<ContextReading>, headroom: Option<HeadroomReading>) -> Self {
        let five = headroom.and_then(|h| h.five_hour);
        Self {
            context_used_pct: context.and_then(|c| c.used_pct),
            context_tokens: context.and_then(|c| c.tokens),
            context_window: context.and_then(|c| c.window),
            context_source: context.map(|c| c.source),
            context_observed_at_ms: context.map(|c| c.observed_at_ms),
            five_hour_pct: five.map(|l| l.pct),
            five_hour_resets_at: five
                .and_then(|l| i64::try_from(l.resets_at_ms?).ok())
                .and_then(chrono::DateTime::from_timestamp_millis)
                .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            seven_day_pct: headroom.and_then(|h| h.seven_day).map(|l| l.pct),
            headroom_source: headroom.map(|h| h.source),
            headroom_observed_at_ms: headroom.map(|h| h.observed_at_ms),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalAgentMetrics {
    terminal_id: String,
    metrics: SessionMetrics,
}

#[derive(Debug, Default)]
struct Pane {
    transcript: Option<ContextReading>,
    grid: Option<ContextReading>,
    account: Option<(Instant, Option<String>)>,
    metrics: SessionMetrics,
}

impl Pane {
    /// A percentage beats a bare token count, and the transcript the screen.
    fn context(&self) -> Option<ContextReading> {
        self.transcript
            .filter(|r| r.used_pct.is_some())
            .or(self.grid)
            .or(self.transcript)
    }
}

static PANES: Mutex<Option<HashMap<String, Pane>>> = Mutex::new(None);

fn panes() -> MutexGuard<'static, Option<HashMap<String, Pane>>> {
    PANES.lock().unwrap_or_else(|e| e.into_inner())
}

fn with_pane<T>(terminal_id: &str, f: impl FnOnce(&mut Pane) -> T) -> T {
    f(panes()
        .get_or_insert_with(HashMap::new)
        .entry(terminal_id.to_string())
        .or_default())
}

/// The transcript of Claude session `session_id` measured its context. A
/// session no pane runs (a subagent's, a structured one's) has nowhere to
/// show it.
pub fn record_transcript_context(session_id: &str, reading: Option<ContextReading>) {
    use tauri::Manager;
    let record = crate::tauri_app_handle::current()
        .and_then(|app| {
            app.try_state::<Arc<SessionLifecycleStore>>()
                .map(|s| s.inner().clone())
        })
        .and_then(|store| {
            let terminal = store.get(session_id)?.terminal_id;
            store.find_open_by_terminal(&terminal)
        })
        .filter(|r| r.claude_session_id == session_id);
    if let Some(record) = record {
        with_pane(&record.terminal_id, |p| p.transcript = reading);
    }
}

/// The pane runs another conversation now.
pub fn forget_context(terminal_id: &str) {
    with_pane(terminal_id, |p| {
        p.transcript = None;
        p.grid = None;
    });
}

pub fn record_grid_context(terminal_id: &str, reading: Option<ContextReading>) {
    with_pane(terminal_id, |p| p.grid = reading);
}

/// How much context the transcript says is left, when its window is known.
pub fn transcript_remaining_pct(terminal_id: &str) -> Option<f64> {
    let used = panes().as_ref()?.get(terminal_id)?.transcript?.used_pct?;
    Some(100.0 - used)
}

/// The account `terminal_id`'s session runs under. `None` without a session.
pub(super) fn pane_account(terminal_id: &str) -> Option<String> {
    use tauri::Manager;
    let known = with_pane(terminal_id, |p| {
        p.account
            .as_ref()
            .filter(|(at, _)| at.elapsed() < RECHECK)
            .map(|(_, dir)| dir.clone())
    });
    if let Some(dir) = known {
        return dir;
    }
    let dir = crate::tauri_app_handle::current()
        .and_then(|app| {
            app.try_state::<Arc<SessionLifecycleStore>>()
                .and_then(|store| store.find_open_by_terminal(terminal_id))
        })
        .and_then(|record| super::account_migration::record_source_account(&record));
    with_pane(terminal_id, |p| {
        p.account = Some((Instant::now(), dir.clone()));
    });
    dir
}

/// One pane's turn in the agent-state sweep: publish its metrics if they
/// changed, and offer its headroom to the proactive trigger. Blocking.
pub fn sweep_pane(terminal_id: &str, verdict: Option<Verdict>) {
    let now = now_ms();
    let account = pane_account(terminal_id);
    let headroom = account.as_deref().and_then(|a| account_headroom(a, now));
    let changed = with_pane(terminal_id, |p| {
        let metrics = SessionMetrics::of(p.context(), headroom);
        (p.metrics != metrics).then(|| {
            p.metrics = metrics.clone();
            metrics
        })
    });
    if let Some(metrics) = changed {
        publish(TerminalAgentMetrics {
            terminal_id: terminal_id.to_string(),
            metrics,
        });
    }
    if let (Some(account), Some(reading), Some(verdict)) = (account, headroom, verdict) {
        super::headroom::on_tick(terminal_id, &account, &reading, &verdict, now);
    }
}

fn publish(row: TerminalAgentMetrics) {
    use tauri::Emitter;
    let (Some(app), Ok(payload)) = (
        crate::tauri_app_handle::current(),
        serde_json::to_value(&row),
    ) else {
        return;
    };
    let _ = app.emit(EVENT_NAME, &payload);
    crate::event_system::broadcast_ws_notification(&app, EVENT_NAME, &payload);
}

/// Forget panes that are gone.
pub fn retain_live(live: &HashSet<&str>) {
    if let Some(map) = panes().as_mut() {
        map.retain(|id, _| live.contains(id.as_str()));
    }
}

/// Every live pane's metrics as last computed.
pub fn read_all(tm: &TerminalManager) -> Vec<TerminalAgentMetrics> {
    tm.sessions_snapshot()
        .into_iter()
        .map(|(terminal_id, _)| {
            let metrics = with_pane(&terminal_id, |p| p.metrics.clone());
            TerminalAgentMetrics {
                terminal_id,
                metrics,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests;
