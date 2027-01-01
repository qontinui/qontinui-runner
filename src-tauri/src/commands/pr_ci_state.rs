//! `coord_pr_ci_states(prs)` — a batched read of PR CI state from coord's PR
//! twin, keyed by `(repo, number)`, for the Session Manager's hover card (plan
//! `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
//! D5 and its 2026-10-13 vet correction).
//!
//! ## Why coord
//!
//! The runner's own PR ledger (`project.session_prs`) carries only
//! open / closed / merged — no CI. Coord's `coord_pr_status` card is where CI
//! lives: every observed check for the head, and its own `confidence`. The
//! runner reaches it the way the coord outside observer reaches coord's tool
//! surface: a device-authed JSON-RPC `tools/call` against
//! [`resolve_coord_mcp_door`]'s `/mcp` URL — one call per PR.
//!
//! ## Bounded for the whole process, not per command call
//!
//! The Session Manager asks again on every listing: each 30 s, on every change
//! of the session set, and from every window. So the bounds live in ONE
//! process-wide [`PrCiReader`]: one concurrency limit, one read in flight per
//! PR however many callers want it, and an answer that is reusable the moment
//! it arrives. A failed read is kept like any other, and a coord that keeps
//! failing is left alone for a growing pause. Before this each command call
//! had its own limit and published only when its whole batch ended, so a slow
//! coord got overlapping batches of the same reads: the slower it was, the
//! more it was asked (coord finding `251246bf-e704-42a4-a782-58227b0f5a84`).
//!
//! ## Never a guessed green
//!
//! Each PR reads one of `green` | `pending` | `red` | `landed` | `closed` |
//! `unknown`. Anything coord could not establish — no CI check observed, a card
//! whose `confidence` is not `fresh`, a required check coord names as having no
//! check run, an explicit "required-check status unknown" blocker, required
//! checks coord reads as not all satisfied, coord unreachable, a refused call —
//! is `unknown` with a reason, and the hover card shows both. None of the three
//! about required checks hides a check run that failed (`red`) or still runs
//! (`pending`). A required commit status that failed has no check run, so it
//! reads `unknown`. Coord compares the required checks with the head only where
//! it can: a field it leaves `null` was not compared, and adds nothing here.
//! `red` is not "code error" either: attribution (`finished-criteria`
//! `a-red-check-is-not-automatically-a-code-error`) is not established here.
//!
//! Whether a finished session can close is not judged from this: that is
//! [`crate::session::closing`], which asks coord about the heads it waits for.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::time::Instant;

use crate::auth::TenantScope;
use qontinui_runner_lib::coord_doctor::resolve_coord_mcp_door;
use qontinui_runner_lib::tenant_pin::TenantPin;

/// coord tool calls in flight at once, across every caller in the process.
pub const PR_CI_CONCURRENCY: usize = 4;
/// Per-call bound, enforced off the tokio runtime (`off_runtime::deadline`).
pub const PR_CI_CALL_TIMEOUT: Duration = Duration::from_secs(8);
/// How long a read is reused, counted from when it arrived. Failed reads too.
pub const PR_CI_CACHE_TTL: Duration = Duration::from_secs(60);
/// How long a landed PR is reused. Landing is final; a closed PR can be
/// reopened, so it gets the ordinary time.
pub const PR_CI_LANDED_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// Failed calls in a row after which coord is left alone for a while.
pub const PR_CI_PAUSE_AFTER: u32 = 4;
/// The first pause. It doubles each time coord still fails after one.
pub const PR_CI_PAUSE_MIN: Duration = Duration::from_secs(30);
/// The longest pause.
pub const PR_CI_PAUSE_MAX: Duration = Duration::from_secs(5 * 60);
/// PRs read per command call; the rest are `unknown` (`request_cap`).
pub const PR_CI_MAX_PER_CALL: usize = 100;

const TOOL: &str = "coord_pr_status";

/// A PR the caller asks about.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrRef {
    /// `owner/name` or a bare name — coord resolves both.
    pub repo: String,
    pub number: i64,
}

/// One PR's CI state as the hover card shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrCiRead {
    pub repo: String,
    pub number: i64,
    /// `green` | `pending` | `red` | `landed` | `closed` | `unknown`.
    pub state: String,
    /// Why `state` is `unknown`, or what made it `red` / `pending`.
    pub reason: Option<String>,
    /// The card's own `confidence` (`fresh` | `stale` | `unknown`), when read.
    pub confidence: Option<String>,
    /// Unix millis this answer was read from coord.
    pub observed_at: i64,
}

impl PrCiRead {
    fn unknown(pr: &PrRef, reason: impl Into<String>) -> Self {
        Self {
            repo: pr.repo.clone(),
            number: pr.number,
            state: "unknown".to_string(),
            reason: Some(reason.into()),
            confidence: None,
            observed_at: chrono::Utc::now().timestamp_millis(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrCiStatesResponse {
    /// In request order, one per distinct requested PR.
    pub prs: Vec<PrCiRead>,
}

const FAILING: &[&str] = &[
    "failure",
    "timed_out",
    "cancelled",
    "action_required",
    "startup_failure",
    "stale",
];
const PASSING: &[&str] = &["success", "neutral", "skipped"];

/// Classify one `coord_pr_status` card. Pure.
pub fn classify_card(pr: &PrRef, card: &Value, observed_at: i64) -> PrCiRead {
    let s = |k: &str| card.get(k).and_then(Value::as_str).map(str::to_string);
    let confidence = s("confidence");
    let read = |state: &str, reason: Option<String>| PrCiRead {
        repo: pr.repo.clone(),
        number: pr.number,
        state: state.to_string(),
        reason,
        confidence: confidence.clone(),
        observed_at,
    };
    match s("pr_state").as_deref() {
        Some("merged") => return read("landed", None),
        Some("closed") => return read("closed", None),
        Some("open") | Some("draft") => {}
        other => {
            return read(
                "unknown",
                Some(format!("pr_state {}", other.unwrap_or("absent"))),
            )
        }
    }
    if confidence.as_deref() != Some("fresh") {
        return read(
            "unknown",
            Some(format!(
                "card confidence {}",
                confidence.as_deref().unwrap_or("absent")
            )),
        );
    }
    let Some(checks) = card.get("checks").and_then(Value::as_array) else {
        return read("unknown", Some("card carried no checks".to_string()));
    };
    // Coord's own merge-gate row is advice about the PR, not a CI result.
    let checks: Vec<&Value> = checks
        .iter()
        .filter(|c| c.get("source").and_then(Value::as_str) != Some("coord_gate"))
        .collect();
    if checks.is_empty() {
        return read("unknown", Some("no checks observed".to_string()));
    }
    let mut failing = Vec::new();
    let mut running = Vec::new();
    let mut odd = Vec::new();
    for c in checks {
        let name = c
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let status = c.get("status").and_then(Value::as_str).unwrap_or("");
        let conclusion = c.get("conclusion").and_then(Value::as_str);
        match conclusion {
            Some(cl) if FAILING.contains(&cl) => failing.push(name),
            Some(cl) if PASSING.contains(&cl) && status == "completed" => {}
            None if status != "completed" => running.push(name),
            _ => odd.push(name),
        }
    }
    if !failing.is_empty() {
        return read("red", Some(format!("failing: {}", failing.join(", "))));
    }
    if !running.is_empty() {
        return read("pending", Some(format!("running: {}", running.join(", "))));
    }
    // `checks` holds check runs only. From here on every one of them may have
    // passed while a required context has none, so ask the card's own fields.
    // A missing or `null` field says nothing; one of another type is unreadable.
    let unreadable = |field: &str| read("unknown", Some(format!("unreadable {field}")));
    let absent: Vec<&str> = match card.get("required_checks_absent") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(a)) => a.iter().map(|c| c.as_str().unwrap_or("?")).collect(),
        Some(_) => return unreadable("required_checks_absent"),
    };
    if !absent.is_empty() {
        // Not `red`: a passed legacy commit status is listed here too.
        return read(
            "unknown",
            Some(format!(
                "required checks without a check run: {}",
                absent.join(", ")
            )),
        );
    }
    let required_status_unknown = match card.get("blockers") {
        None | Some(Value::Null) => false,
        Some(Value::Array(b)) if b.iter().all(Value::is_string) => b
            .iter()
            .filter_map(Value::as_str)
            .any(|t| t.contains("required-check status unknown")),
        Some(_) => return unreadable("blockers"),
    };
    if required_status_unknown {
        return read("unknown", Some("required-check status unknown".to_string()));
    }
    match card.get("required_checks_satisfied") {
        None | Some(Value::Null | Value::Bool(true)) => {}
        // Not `red`: `false` also covers a context that is still pending.
        Some(Value::Bool(false)) => {
            return read(
                "unknown",
                Some("coord reads the required checks as not all satisfied".to_string()),
            )
        }
        Some(_) => return unreadable("required_checks_satisfied"),
    }
    if !odd.is_empty() {
        return read(
            "unknown",
            Some(format!("unclassified checks: {}", odd.join(", "))),
        );
    }
    read("green", None)
}

/// The tool result's JSON body, or why there is none. Pure.
pub fn unwrap_tool_result(rpc: &Value) -> Result<Value, String> {
    if let Some(err) = rpc.get("error").filter(|v| !v.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("(no message)");
        return Err(format!("coord JSON-RPC error: {msg}"));
    }
    let result = rpc
        .get("result")
        .ok_or("coord response carried no result")?;
    let text = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
        .ok_or("coord result carried no content text")?;
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(format!(
            "coord refused {TOOL}: {}",
            text.chars().take(200).collect::<String>()
        ));
    }
    serde_json::from_str(text).map_err(|e| format!("coord {TOOL} text is not JSON: {e}"))
}

/// The tenant scope a coord `/mcp` call from this runner presents — the same
/// mapping the coord outside observer uses.
fn scope_for(pin: TenantPin) -> TenantScope {
    match pin {
        TenantPin::Pinned(t) => TenantScope::Owned(t),
        TenantPin::Unpinned => TenantScope::Device,
        TenantPin::Unresolvable => TenantScope::Unresolved,
    }
}

/// One call's outcome.
struct Fetched {
    read: PrCiRead,
    /// coord answered the call. A refusal is an answer; a transport error, a
    /// non-2xx status or a timeout is not, and counts towards a pause.
    answered: bool,
}

async fn fetch_card(client: &reqwest::Client, url: &str, pin: TenantPin, pr: &PrRef) -> Fetched {
    fetch_card_within(client, url, pin, pr, PR_CI_CALL_TIMEOUT).await
}

/// [`fetch_card`] under an explicit bound — the tested core.
async fn fetch_card_within(
    client: &reqwest::Client,
    url: &str,
    pin: TenantPin,
    pr: &PrRef,
    bound: Duration,
) -> Fetched {
    let no_answer = |reason: String| Fetched {
        read: PrCiRead::unknown(pr, reason),
        answered: false,
    };
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": TOOL, "arguments": { "repo": pr.repo, "number": pr.number } },
    });
    let rb = crate::auth::attach_device_auth_for(client.post(url).json(&body), scope_for(pin));
    // Bounded by `off_runtime::deadline`, like the sibling commands — never a
    // tokio-timer-driven bound (reqwest `.timeout()` included), which goes
    // inert when every worker is parked. Covers the send AND the body read.
    let call = async {
        let resp = rb
            .send()
            .await
            .map_err(|e| format!("coord unreachable: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("coord /mcp HTTP {status}"));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| format!("coord body unreadable: {e}"))
    };
    let rpc: Value = tokio::select! {
        r = call => match r {
            Ok(v) => v,
            Err(reason) => return no_answer(reason),
        },
        _ = crate::off_runtime::deadline(bound) => {
            return no_answer(format!("coord call timed out after {} ms", bound.as_millis()));
        }
    };
    let read = match unwrap_tool_result(&rpc) {
        Ok(card) => classify_card(pr, &card, chrono::Utc::now().timestamp_millis()),
        Err(reason) => PrCiRead::unknown(pr, reason),
    };
    Fetched {
        read,
        answered: true,
    }
}

/// How long `read` is reused. Pure.
fn ttl_of(read: &PrCiRead) -> Duration {
    match read.state.as_str() {
        "landed" => PR_CI_LANDED_TTL,
        _ => PR_CI_CACHE_TTL,
    }
}

/// Whether coord is being left alone after failing repeatedly.
#[derive(Debug, Default)]
struct DoorPause {
    failures_in_a_row: u32,
    /// The last pause's length; `None` once coord has answered since.
    length: Option<Duration>,
    until: Option<Instant>,
    /// What the failure that began the last pause said.
    reason: String,
}

impl DoorPause {
    /// Time left in the running pause, if one is running.
    fn remaining(&self, now: Instant) -> Option<Duration> {
        self.until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|left| !left.is_zero())
    }

    fn record(&mut self, fetched: &Fetched, now: Instant) {
        if fetched.answered {
            *self = Self::default();
            return;
        }
        // Calls already in flight when the pause began say nothing new.
        if self.remaining(now).is_some() {
            return;
        }
        self.failures_in_a_row = self.failures_in_a_row.saturating_add(1);
        if self.failures_in_a_row < PR_CI_PAUSE_AFTER {
            return;
        }
        let length = self
            .length
            .map_or(PR_CI_PAUSE_MIN, |last| (last * 2).min(PR_CI_PAUSE_MAX));
        self.length = Some(length);
        self.until = Some(now + length);
        self.reason = fetched.read.reason.clone().unwrap_or_default();
    }
}

/// Every PR-CI read for the hover card goes through one of these, whichever
/// window asks. [`crate::session::closing`] reads the pull requests it waits
/// for by itself.
struct PrCiReader {
    /// Reads by PR, with when each arrived.
    reads: Mutex<HashMap<PrRef, (Instant, PrCiRead)>>,
    /// One gate per PR being read. The first caller fetches while it holds the
    /// gate; the others wait on it and then find the read.
    gates: Mutex<HashMap<PrRef, Arc<tokio::sync::Mutex<()>>>>,
    permits: tokio::sync::Semaphore,
    pause: Mutex<DoorPause>,
}

/// These maps stay coherent across a panic, so a poisoned lock is still usable.
fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PrCiReader {
    fn new() -> Self {
        Self {
            reads: Mutex::new(HashMap::new()),
            gates: Mutex::new(HashMap::new()),
            permits: tokio::sync::Semaphore::new(PR_CI_CONCURRENCY),
            pause: Mutex::new(DoorPause::default()),
        }
    }

    fn cached(&self, pr: &PrRef) -> Option<PrCiRead> {
        locked(&self.reads)
            .get(pr)
            .filter(|(at, read)| at.elapsed() < ttl_of(read))
            .map(|(_, read)| read.clone())
    }

    /// One read per PR, in order.
    async fn read_all<F, Fut>(&self, prs: &[PrRef], fetch: F) -> Vec<PrCiRead>
    where
        F: Fn(PrRef) -> Fut,
        Fut: Future<Output = Fetched>,
    {
        let fetch = &fetch;
        let out = futures::future::join_all(prs.iter().map(|pr| self.read_one(pr, fetch))).await;
        locked(&self.reads).retain(|_, (at, read)| at.elapsed() < ttl_of(read));
        // A gate only the map still holds has no reader.
        locked(&self.gates).retain(|_, gate| Arc::strong_count(gate) > 1);
        out
    }

    async fn read_one<F, Fut>(&self, pr: &PrRef, fetch: &F) -> PrCiRead
    where
        F: Fn(PrRef) -> Fut,
        Fut: Future<Output = Fetched>,
    {
        if let Some(read) = self.cached(pr) {
            return read;
        }
        let gate = locked(&self.gates).entry(pr.clone()).or_default().clone();
        let _reading = gate.lock().await;
        // Another caller may have read it while this one waited.
        if let Some(read) = self.cached(pr) {
            return read;
        }
        // A permit is only ever held across the fetch, so its holder never
        // waits on a gate. The semaphore is never closed.
        let _permit = self.permits.acquire().await;
        let paused = {
            let pause = locked(&self.pause);
            pause
                .remaining(Instant::now())
                .map(|left| (left, pause.reason.clone()))
        };
        if let Some((left, reason)) = paused {
            return PrCiRead::unknown(
                pr,
                format!(
                    "coord kept failing ({reason}); not asked again for {} s",
                    left.as_secs().max(1)
                ),
            );
        }
        let fetched = fetch(pr.clone()).await;
        let now = Instant::now();
        locked(&self.pause).record(&fetched, now);
        let read = fetched.read;
        locked(&self.reads).insert(pr.clone(), (now, read.clone()));
        read
    }
}

fn reader() -> &'static PrCiReader {
    static READER: OnceLock<PrCiReader> = OnceLock::new();
    READER.get_or_init(PrCiReader::new)
}

/// Dedupe `prs` (keeping request order) and split off the request cap.
pub fn plan_request(prs: Vec<PrRef>) -> (Vec<PrRef>, Vec<PrRef>) {
    let mut seen = std::collections::HashSet::new();
    let distinct: Vec<PrRef> = prs
        .into_iter()
        .filter(|p| !p.repo.trim().is_empty() && p.number > 0)
        .filter(|p| seen.insert(p.clone()))
        .collect();
    let cut = distinct.len().min(PR_CI_MAX_PER_CALL);
    let (keep, over) = distinct.split_at(cut);
    (keep.to_vec(), over.to_vec())
}

/// `coord_pr_ci_states(prs)` — CI state per `(repo, number)`, from coord's PR
/// twin. Never `Err`: an unreachable coord answers every PR `unknown` with
/// the reason.
#[tauri::command]
pub async fn coord_pr_ci_states(prs: Vec<PrRef>) -> Result<PrCiStatesResponse, String> {
    let (keep, over) = plan_request(prs);
    let mut out = match crate::coord_http::coord_client() {
        None => keep
            .iter()
            .map(|pr| PrCiRead::unknown(pr, "no coord http client"))
            .collect(),
        Some(client) => {
            let door = resolve_coord_mcp_door();
            let url = door.url.as_str();
            let pin = door.pin;
            reader()
                .read_all(&keep, |pr| async move {
                    fetch_card(client, url, pin, &pr).await
                })
                .await
        }
    };
    out.extend(over.iter().map(|pr| PrCiRead::unknown(pr, "request_cap")));
    Ok(PrCiStatesResponse { prs: out })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    fn pr() -> PrRef {
        PrRef {
            repo: "qontinui/qontinui-runner".into(),
            number: 7,
        }
    }

    fn check(name: &str, status: &str, conclusion: Option<&str>) -> Value {
        json!({ "name": name, "status": status, "conclusion": conclusion })
    }

    fn open_card(checks: Vec<Value>) -> Value {
        json!({
            "pr_state": "open",
            "confidence": "fresh",
            "blockers": [],
            "checks": checks,
        })
    }

    #[test]
    fn all_passing_checks_are_green() {
        let r = classify_card(
            &pr(),
            &open_card(vec![
                check("build", "completed", Some("success")),
                check("lint", "completed", Some("skipped")),
            ]),
            1,
        );
        assert_eq!(r.state, "green");
    }

    #[test]
    fn a_failing_check_is_red_even_beside_a_running_one() {
        let r = classify_card(
            &pr(),
            &open_card(vec![
                check("build", "completed", Some("failure")),
                check("test", "in_progress", None),
            ]),
            1,
        );
        assert_eq!(r.state, "red");
        assert_eq!(r.reason.as_deref(), Some("failing: build"));
    }

    #[test]
    fn a_running_check_is_pending() {
        let r = classify_card(&pr(), &open_card(vec![check("test", "queued", None)]), 1);
        assert_eq!(r.state, "pending");
    }

    #[test]
    fn no_checks_or_a_non_fresh_card_is_unknown_not_green() {
        assert_eq!(classify_card(&pr(), &open_card(vec![]), 1).state, "unknown");
        let mut stale = open_card(vec![check("b", "completed", Some("success"))]);
        stale["confidence"] = json!("stale");
        let r = classify_card(&pr(), &stale, 1);
        assert_eq!(r.state, "unknown");
        assert_eq!(r.confidence.as_deref(), Some("stale"));
        let mut blind = open_card(vec![check("b", "completed", Some("success"))]);
        blind["blockers"] = json!(["required-check status unknown for this head"]);
        assert_eq!(classify_card(&pr(), &blind, 1).state, "unknown");
    }

    #[test]
    fn coords_own_gate_row_is_not_an_observed_check() {
        let mut gate = check("Qontinui merge gate", "completed", Some("neutral"));
        gate["source"] = json!("coord_gate");
        let r = classify_card(&pr(), &open_card(vec![gate.clone()]), 1);
        assert_eq!(r.state, "unknown");
        assert_eq!(r.reason.as_deref(), Some("no checks observed"));
        let ci = check("build", "completed", Some("success"));
        let r = classify_card(&pr(), &open_card(vec![gate, ci]), 1);
        assert_eq!(r.state, "green");
    }

    /// A card whose blockers say the required-check status is unknown.
    fn unknown_status_card(checks: Vec<Value>) -> Value {
        let mut card = open_card(checks);
        card["blockers"] = json!(["required-check status unknown for this head"]);
        card
    }

    #[test]
    fn an_unknown_required_status_does_not_hide_a_failing_check() {
        let card = unknown_status_card(vec![
            check("build", "completed", Some("success")),
            check("test", "completed", Some("failure")),
        ]);
        let r = classify_card(&pr(), &card, 1);
        assert_eq!(r.state, "red");
        assert_eq!(r.reason.as_deref(), Some("failing: test"));
    }

    #[test]
    fn an_unknown_required_status_does_not_hide_a_running_check() {
        let card = unknown_status_card(vec![
            check("build", "completed", Some("success")),
            check("test", "in_progress", None),
        ]);
        assert_eq!(classify_card(&pr(), &card, 1).state, "pending");
    }

    #[test]
    fn an_unknown_required_status_over_passed_checks_is_unknown() {
        let card = unknown_status_card(vec![check("build", "completed", Some("success"))]);
        let r = classify_card(&pr(), &card, 1);
        assert_eq!(r.state, "unknown");
        assert_eq!(r.reason.as_deref(), Some("required-check status unknown"));
    }

    #[test]
    fn an_absent_required_context_is_unknown_and_named() {
        let mut card = open_card(vec![check("build", "completed", Some("success"))]);
        card["required_checks_absent"] = json!(["ci/gate"]);
        card["required_checks_satisfied"] = json!(false);
        let r = classify_card(&pr(), &card, 1);
        assert_eq!(r.state, "unknown");
        let reason = r.reason.unwrap();
        assert!(reason.contains("ci/gate"), "{reason}");

        card["checks"] = json!([check("build", "completed", Some("failure"))]);
        assert_eq!(classify_card(&pr(), &card, 1).state, "red");
    }

    #[test]
    fn required_checks_read_as_not_satisfied_are_unknown_not_green() {
        let mut card = open_card(vec![check("build", "completed", Some("success"))]);
        card["required_checks_satisfied"] = json!(false);
        card["required_checks_absent"] = Value::Null;
        let r = classify_card(&pr(), &card, 1);
        assert_eq!(r.state, "unknown");
        let reason = r.reason.unwrap();
        assert!(reason.contains("not all satisfied"), "{reason}");
    }

    #[test]
    fn a_running_check_is_pending_beside_unmet_required_checks() {
        for absent in [json!(["ci/gate"]), Value::Null] {
            let mut card = open_card(vec![check("test", "in_progress", None)]);
            card["required_checks_absent"] = absent;
            card["required_checks_satisfied"] = json!(false);
            assert_eq!(classify_card(&pr(), &card, 1).state, "pending", "{card}");
        }
    }

    #[test]
    fn a_field_of_another_type_is_unknown_not_green() {
        for field in [
            "blockers",
            "required_checks_absent",
            "required_checks_satisfied",
        ] {
            let mut card = open_card(vec![check("build", "completed", Some("success"))]);
            card[field] = json!("no");
            let r = classify_card(&pr(), &card, 1);
            assert_eq!(r.state, "unknown", "{card}");
            assert_eq!(r.reason, Some(format!("unreadable {field}")));
        }
        let mut card = open_card(vec![check("build", "completed", Some("success"))]);
        card["blockers"] = json!([{ "text": "required-check status unknown" }]);
        let r = classify_card(&pr(), &card, 1);
        assert_eq!(r.reason.as_deref(), Some("unreadable blockers"));
    }

    #[test]
    fn required_fields_that_say_nothing_leave_passed_checks_green() {
        let card = open_card(vec![check("build", "completed", Some("success"))]);
        assert_eq!(classify_card(&pr(), &card, 1).state, "green");
        for absent in [json!([]), Value::Null] {
            for satisfied in [json!(true), Value::Null] {
                let mut card = card.clone();
                card["required_checks_absent"] = absent.clone();
                card["required_checks_satisfied"] = satisfied;
                assert_eq!(classify_card(&pr(), &card, 1).state, "green", "{card}");
            }
        }
    }

    #[test]
    fn merged_and_closed_are_terminal() {
        assert_eq!(
            classify_card(&pr(), &json!({"pr_state": "merged"}), 1).state,
            "landed"
        );
        assert_eq!(
            classify_card(&pr(), &json!({"pr_state": "closed"}), 1).state,
            "closed"
        );
        assert_eq!(classify_card(&pr(), &json!({}), 1).state, "unknown");
    }

    #[test]
    fn the_tool_envelope_unwraps_and_a_refusal_is_an_error() {
        let ok =
            json!({"result": {"content": [{"type": "text", "text": "{\"pr_state\":\"open\"}"}]}});
        assert_eq!(unwrap_tool_result(&ok).unwrap()["pr_state"], json!("open"));
        let refused = json!({"result": {"isError": true, "content": [{"text": "no such PR"}]}});
        assert!(unwrap_tool_result(&refused)
            .unwrap_err()
            .contains("no such PR"));
        let rpc_err = json!({"error": {"code": -32601, "message": "masked"}});
        assert!(unwrap_tool_result(&rpc_err).unwrap_err().contains("masked"));
    }

    #[test]
    fn a_request_is_deduped_validated_and_capped() {
        let mut prs = vec![
            pr(),
            pr(),
            PrRef {
                repo: " ".into(),
                number: 1,
            },
        ];
        prs.extend((1..=PR_CI_MAX_PER_CALL as i64 + 2).map(|n| PrRef {
            repo: "r".into(),
            number: n,
        }));
        let (keep, over) = plan_request(prs);
        assert_eq!(keep.len(), PR_CI_MAX_PER_CALL);
        assert_eq!(keep[0], pr());
        assert_eq!(over.len(), 3);
    }

    /// A coord that accepts the connection and never answers is bounded by
    /// the off-runtime deadline and reads `unknown` with the reason — never
    /// a hang and never a guessed state.
    #[tokio::test]
    async fn pr_ci_state_a_silent_coord_is_unknown_after_the_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hold = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock); // accept, never respond
            }
        });
        let client = reqwest::Client::new();
        let started = Instant::now();
        let Fetched { read, answered } = fetch_card_within(
            &client,
            &format!("http://{addr}/mcp"),
            TenantPin::Unpinned,
            &pr(),
            Duration::from_millis(200),
        )
        .await;
        assert!(!answered, "a timeout is not an answer");
        assert_eq!(read.state, "unknown");
        assert!(
            read.reason.as_deref().unwrap_or("").contains("timed out"),
            "{read:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        hold.abort();
    }

    /// What the hover card's read returns when coord answers with `card`.
    async fn read_from_a_coord_that_answers(card: Value) -> PrCiRead {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let rpc = json!({"result": {"content": [{"type": "text", "text": card.to_string()}]}});
        let body = rpc.to_string();
        let coord = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            // The request body is one JSON object and ends the request.
            while serde_json::from_slice::<Value>(
                request
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map_or(&[][..], |i| &request[i + 4..]),
            )
            .is_err()
            {
                assert_ne!(sock.read_buf(&mut request).await.unwrap(), 0);
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            sock.write_all(body.as_bytes()).await.unwrap();
        });
        let client = crate::coord_http::coord_client().expect("coord http client");
        let url = format!("http://{addr}/mcp");
        let Fetched { read, answered } = fetch_card(client, &url, TenantPin::Unpinned, &pr()).await;
        assert!(answered, "{read:?}");
        coord.await.unwrap();
        read
    }

    #[tokio::test]
    async fn pr_ci_state_an_answered_card_with_an_absent_required_check_is_not_green() {
        let mut card = open_card(vec![check("build", "completed", Some("success"))]);
        card["required_checks_absent"] = json!(["ci/gate"]);
        let read = read_from_a_coord_that_answers(card).await;
        assert_eq!(read.state, "unknown", "{read:?}");
        let reason = read.reason.as_deref().unwrap_or("");
        assert!(reason.contains("ci/gate"), "{read:?}");
    }

    fn prs(n: i64) -> Vec<PrRef> {
        (1..=n)
            .map(|number| PrRef {
                repo: "r".into(),
                number,
            })
            .collect()
    }

    /// A coord that takes `takes` per call, and counts calls and their overlap.
    struct FakeCoord {
        takes: Duration,
        state: &'static str,
        answered: std::sync::atomic::AtomicBool,
        calls: AtomicUsize,
        in_flight: AtomicUsize,
        most_in_flight: AtomicUsize,
    }

    impl FakeCoord {
        fn new(takes: Duration, state: &'static str, answered: bool) -> Self {
            Self {
                takes,
                state,
                answered: answered.into(),
                calls: AtomicUsize::new(0),
                in_flight: AtomicUsize::new(0),
                most_in_flight: AtomicUsize::new(0),
            }
        }

        async fn fetch(&self, pr: PrRef) -> Fetched {
            self.calls.fetch_add(1, SeqCst);
            let now = self.in_flight.fetch_add(1, SeqCst) + 1;
            self.most_in_flight.fetch_max(now, SeqCst);
            tokio::time::sleep(self.takes).await;
            self.in_flight.fetch_sub(1, SeqCst);
            let mut read = PrCiRead::unknown(&pr, "fake");
            read.state = self.state.to_string();
            Fetched {
                read,
                answered: self.answered.load(SeqCst),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(SeqCst)
        }
    }

    /// The flood of finding 251246bf: a batch slower than the poll interval
    /// was asked again in full by every poll that overlapped it.
    #[tokio::test(start_paused = true)]
    async fn overlapping_polls_of_a_slow_coord_ask_once_per_pr() {
        let reader = PrCiReader::new();
        let coord = FakeCoord::new(Duration::from_secs(2), "green", true);
        let wanted = prs(40);
        // 40 PRs, 4 at a time, 2 s each: 20 s per batch, polled every 5 s.
        futures::future::join_all((0..4u64).map(|n| {
            let (reader, coord, wanted) = (&reader, &coord, &wanted);
            async move {
                tokio::time::sleep(Duration::from_secs(5 * n)).await;
                let got = reader.read_all(wanted, |pr| coord.fetch(pr)).await;
                assert_eq!(got.len(), 40);
                assert!(got.iter().zip(wanted).all(|(r, pr)| r.number == pr.number));
            }
        }))
        .await;
        assert_eq!(coord.calls(), 40);
        assert_eq!(coord.most_in_flight.load(SeqCst), PR_CI_CONCURRENCY);
        assert!(locked(&reader.gates).is_empty(), "gates are dropped");
    }

    /// A read is reusable for its full time from when it arrived, however long
    /// its batch took.
    #[tokio::test(start_paused = true)]
    async fn a_read_is_aged_from_its_arrival() {
        let reader = PrCiReader::new();
        let coord = FakeCoord::new(PR_CI_CACHE_TTL + Duration::from_secs(5), "green", true);
        let one = prs(1);
        reader.read_all(&one, |pr| coord.fetch(pr)).await;
        tokio::time::advance(PR_CI_CACHE_TTL - Duration::from_secs(1)).await;
        reader.read_all(&one, |pr| coord.fetch(pr)).await;
        assert_eq!(coord.calls(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        reader.read_all(&one, |pr| coord.fetch(pr)).await;
        assert_eq!(coord.calls(), 2);
    }

    /// Asks for one PR just before and just after `ttl`, and expects only the
    /// second to reach coord.
    async fn assert_reused_for(ttl: Duration, state: &'static str, answered: bool) {
        let reader = PrCiReader::new();
        let coord = FakeCoord::new(Duration::ZERO, state, answered);
        let one = prs(1);
        reader.read_all(&one, |pr| coord.fetch(pr)).await;
        tokio::time::advance(ttl - Duration::from_secs(1)).await;
        reader.read_all(&one, |pr| coord.fetch(pr)).await;
        assert_eq!(coord.calls(), 1, "{state}");
        tokio::time::advance(Duration::from_secs(2)).await;
        reader.read_all(&one, |pr| coord.fetch(pr)).await;
        assert_eq!(coord.calls(), 2, "{state}");
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_landed_pr_is_reused_for_long() {
        assert_reused_for(PR_CI_LANDED_TTL, "landed", true).await;
        assert_reused_for(PR_CI_CACHE_TTL, "closed", true).await;
    }

    /// One failure, so no pause: what holds the second ask back is the read.
    #[tokio::test(start_paused = true)]
    async fn a_failed_read_is_kept_like_any_other() {
        assert_reused_for(PR_CI_CACHE_TTL, "unknown", false).await;
    }

    /// Four failures in a row stop the batch; each pause that ends in another
    /// failure is twice as long, up to the cap; an answer ends it.
    #[tokio::test(start_paused = true)]
    async fn a_failing_coord_is_left_alone_for_growing_pauses() {
        let reader = PrCiReader::new();
        let coord = FakeCoord::new(Duration::from_millis(100), "unknown", false);
        let many = prs(100);
        let first = reader.read_all(&many, |pr| coord.fetch(pr)).await;
        // The four, plus the few that took over a permit before the fourth failed.
        assert!(coord.calls() < 2 * PR_CI_CONCURRENCY, "{}", coord.calls());
        assert_eq!(first.len(), 100);
        assert!(first.iter().all(|r| r.state == "unknown"));
        let reason = first[99].reason.as_deref().unwrap();
        assert!(
            reason.contains("not asked") && reason.contains("(fake)"),
            "{reason}"
        );

        let mut pause = PR_CI_PAUSE_MIN;
        for _ in 0..5 {
            let before = coord.calls();
            tokio::time::advance(pause - Duration::from_secs(1)).await;
            reader.read_all(&many, |pr| coord.fetch(pr)).await;
            assert_eq!(coord.calls(), before, "asked during a {pause:?} pause");
            tokio::time::advance(Duration::from_secs(1)).await;
            reader.read_all(&many, |pr| coord.fetch(pr)).await;
            let asked = coord.calls() - before;
            assert!((1..=PR_CI_CONCURRENCY).contains(&asked), "asked {asked}");
            pause = (pause * 2).min(PR_CI_PAUSE_MAX);
        }

        coord.answered.store(true, SeqCst);
        tokio::time::advance(PR_CI_PAUSE_MAX).await;
        let before = coord.calls();
        reader.read_all(&many, |pr| coord.fetch(pr)).await;
        assert_eq!(coord.calls() - before, 100);
    }

    /// One lost call does not stop the others.
    #[test]
    fn a_pause_needs_failures_in_a_row() {
        let now = Instant::now();
        let call = |answered| Fetched {
            read: PrCiRead::unknown(&pr(), "HTTP 502"),
            answered,
        };
        let mut pause = DoorPause::default();
        for _ in 0..3 {
            for _ in 1..PR_CI_PAUSE_AFTER {
                pause.record(&call(false), now);
            }
            assert_eq!(pause.remaining(now), None);
            pause.record(&call(true), now);
        }
        for _ in 0..PR_CI_PAUSE_AFTER {
            pause.record(&call(false), now);
        }
        assert_eq!(pause.remaining(now), Some(PR_CI_PAUSE_MIN));
    }
}
