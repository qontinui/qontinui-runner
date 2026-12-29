//! `coord_pr_ci_states(prs)` — a batched read of PR CI state from coord's PR
//! twin, keyed by `(repo, number)`, for the Session Manager's `is:closable`
//! (plan
//! `2026-10-13-session-manager-chrome-style-tab-organization-and-operator-search`,
//! D5 and its 2026-10-13 vet correction).
//!
//! ## Why coord
//!
//! The runner's own PR ledger (`project.session_prs`) carries only
//! open / closed / merged — no CI. Served policy `finished-criteria`
//! `session-finished-at-green-not-at-merged` makes "initially green" the bar,
//! and coord's `coord_pr_status` card is where CI lives: every observed check
//! for the head, its own `confidence`, and `rebase_block_disposition`. The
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
//! A command call is bounded too: it answers within
//! [`PR_CI_OVERALL_DEADLINE`], with `unknown` (`deadline`) for the PRs not read
//! by then. Reads already queued carry on behind the same limits, so a later
//! listing finds them while they are fresh.
//!
//! ## Never a guessed green
//!
//! Each PR reads one of `green` | `pending` | `red` | `landed` | `closed` |
//! `unknown`. Anything coord could not establish — no checks observed, a card
//! whose `confidence` is not `fresh`, an explicit "required-check status
//! unknown" blocker, coord unreachable, a refused call — is `unknown` with a
//! reason, which the query engine evaluates as UNKNOWN (the row lands in the
//! "Unknown for this filter" tail) rather than as closable or not. `red` is
//! not "code error" either: attribution (`finished-criteria`
//! `a-red-check-is-not-automatically-a-code-error`) is not established here,
//! so `is:closable` treats red as UNKNOWN too. `authorActs` is
//! `rebase_block_disposition == author_acts` — owed work, so not closable
//! (`finished-criteria` `a-textual-conflict-is-owed-not-watched`).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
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
/// How long one command call waits for its reads. Under the caller's 30 s poll,
/// which discards an answer that arrives after the next one was asked for.
pub const PR_CI_OVERALL_DEADLINE: Duration = Duration::from_secs(20);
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

/// One PR's CI state as `is:closable` reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrCiRead {
    pub repo: String,
    pub number: i64,
    /// `green` | `pending` | `red` | `landed` | `closed` | `unknown`.
    pub state: String,
    /// `rebase_block_disposition == author_acts`; `None` when coord served no
    /// disposition (UNKNOWN, not "coord retries").
    pub author_acts: Option<bool>,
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
            author_acts: None,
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
    let author_acts = s("rebase_block_disposition").map(|d| d == "author_acts");
    let read = |state: &str, reason: Option<String>| PrCiRead {
        repo: pr.repo.clone(),
        number: pr.number,
        state: state.to_string(),
        author_acts,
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
    let blocker_unknown = card
        .get("blockers")
        .and_then(Value::as_array)
        .is_some_and(|b| {
            b.iter()
                .filter_map(Value::as_str)
                .any(|t| t.contains("required-check status unknown"))
        });
    if blocker_unknown {
        return read("unknown", Some("required-check status unknown".to_string()));
    }
    let Some(checks) = card.get("checks").and_then(Value::as_array) else {
        return read("unknown", Some("card carried no checks".to_string()));
    };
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

/// Every coord PR-CI read of this process goes through one of these.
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

    /// One read per PR, in order, answered no later than `deadline`.
    ///
    /// Each read is its own task, and `deadline` ends the answer, not the reads:
    /// they go on behind the same permits and gates, so they add no load, and
    /// what they find is there for the next call. Cancelling them would leave the
    /// PRs at the end of the list unread for as long as coord stays slow.
    async fn read_all<F, Fut>(
        self: &Arc<Self>,
        prs: &[PrRef],
        fetch: F,
        deadline: impl Future<Output = ()>,
    ) -> Vec<PrCiRead>
    where
        F: Fn(PrRef) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Fetched> + Send + 'static,
    {
        let fetch = Arc::new(fetch);
        let mut out: Vec<Option<PrCiRead>> = prs.iter().map(|pr| self.cached(pr)).collect();
        let mut reading: FuturesUnordered<_> = prs
            .iter()
            .enumerate()
            .filter(|(i, _)| out[*i].is_none())
            .map(|(i, pr)| {
                let (reader, fetch, pr) = (Arc::clone(self), Arc::clone(&fetch), pr.clone());
                let task = tokio::spawn(async move {
                    let read = reader.read_one(&pr, &*fetch).await;
                    reader.tidy();
                    read
                });
                async move { (i, task.await) }
            })
            .collect();
        tokio::pin!(deadline);
        while !reading.is_empty() {
            tokio::select! {
                biased;
                Some((i, joined)) = reading.next() => {
                    out[i] = Some(joined.unwrap_or_else(|e| {
                        PrCiRead::unknown(&prs[i], format!("read failed: {e}"))
                    }));
                }
                _ = &mut deadline => break,
            }
        }
        self.tidy();
        out.into_iter()
            .zip(prs)
            .map(|(read, pr)| read.unwrap_or_else(|| PrCiRead::unknown(pr, "deadline")))
            .collect()
    }

    /// Drop what nothing can use any more.
    fn tidy(&self) {
        locked(&self.reads).retain(|_, (at, read)| at.elapsed() < ttl_of(read));
        // A gate only the map still holds has no reader.
        locked(&self.gates).retain(|_, gate| Arc::strong_count(gate) > 1);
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

fn reader() -> &'static Arc<PrCiReader> {
    static READER: OnceLock<Arc<PrCiReader>> = OnceLock::new();
    READER.get_or_init(|| Arc::new(PrCiReader::new()))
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
/// the reason, and a slow one answers what it could within
/// [`PR_CI_OVERALL_DEADLINE`].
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
            let url: Arc<str> = Arc::from(door.url.as_str());
            let pin = door.pin;
            reader()
                .read_all(
                    &keep,
                    move |pr| {
                        let url = Arc::clone(&url);
                        async move { fetch_card(client, &url, pin, &pr).await }
                    },
                    crate::off_runtime::deadline(PR_CI_OVERALL_DEADLINE),
                )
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
            "rebase_block_disposition": "coord_retries",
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
        assert_eq!(r.author_acts, Some(false));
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
    fn author_acts_is_carried_and_absent_is_unknown() {
        let mut card = open_card(vec![check("b", "completed", Some("success"))]);
        card["rebase_block_disposition"] = json!("author_acts");
        assert_eq!(classify_card(&pr(), &card, 1).author_acts, Some(true));
        card.as_object_mut()
            .unwrap()
            .remove("rebase_block_disposition");
        assert_eq!(classify_card(&pr(), &card, 1).author_acts, None);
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

    /// A call with no deadline.
    async fn ask(reader: &Arc<PrCiReader>, coord: &Arc<FakeCoord>, prs: &[PrRef]) -> Vec<PrCiRead> {
        ask_until(reader, coord, prs, std::future::pending()).await
    }

    async fn ask_until(
        reader: &Arc<PrCiReader>,
        coord: &Arc<FakeCoord>,
        prs: &[PrRef],
        deadline: impl Future<Output = ()>,
    ) -> Vec<PrCiRead> {
        let coord = Arc::clone(coord);
        let fetch = move |pr| {
            let coord = Arc::clone(&coord);
            async move { coord.fetch(pr).await }
        };
        reader.read_all(prs, fetch, deadline).await
    }

    /// 12 PRs, 4 at a time, 8 s each: at 20 s two rounds have answered. The third
    /// finishes on its own, and the next call finds it without asking again.
    #[tokio::test(start_paused = true)]
    async fn a_slow_coord_is_answered_at_the_deadline_and_its_reads_go_on() {
        let reader = Arc::new(PrCiReader::new());
        let coord = Arc::new(FakeCoord::new(Duration::from_secs(8), "green", true));
        let wanted = prs(12);
        let started = Instant::now();
        let deadline = tokio::time::sleep(PR_CI_OVERALL_DEADLINE);
        let got = ask_until(&reader, &coord, &wanted, deadline).await;
        assert_eq!(started.elapsed(), PR_CI_OVERALL_DEADLINE);
        assert!(got.iter().zip(&wanted).all(|(r, pr)| r.number == pr.number));
        assert!(got[..8].iter().all(|r| r.state == "green"), "{got:?}");
        assert!(got[8..]
            .iter()
            .all(|r| r.state == "unknown" && r.reason.as_deref() == Some("deadline")));
        assert_eq!(
            locked(&reader.gates).len(),
            4,
            "only running reads hold one"
        );

        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(locked(&reader.gates).is_empty(), "dropped with no new call");
        let again = ask_until(&reader, &coord, &wanted, std::future::ready(())).await;
        assert!(again.iter().all(|r| r.state == "green"), "{again:?}");
        assert_eq!(coord.calls(), 12);
        assert_eq!(coord.most_in_flight.load(SeqCst), PR_CI_CONCURRENCY);
    }

    /// The flood of finding 251246bf: a batch slower than the poll interval
    /// was asked again in full by every poll that overlapped it.
    #[tokio::test(start_paused = true)]
    async fn overlapping_polls_of_a_slow_coord_ask_once_per_pr() {
        let reader = Arc::new(PrCiReader::new());
        let coord = Arc::new(FakeCoord::new(Duration::from_secs(2), "green", true));
        let wanted = prs(40);
        // 40 PRs, 4 at a time, 2 s each: 20 s per batch, polled every 5 s.
        futures::future::join_all((0..4u64).map(|n| {
            let (reader, coord, wanted) = (&reader, &coord, &wanted);
            async move {
                tokio::time::sleep(Duration::from_secs(5 * n)).await;
                let got = ask(reader, coord, wanted).await;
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
        let reader = Arc::new(PrCiReader::new());
        let coord = Arc::new(FakeCoord::new(
            PR_CI_CACHE_TTL + Duration::from_secs(5),
            "green",
            true,
        ));
        let one = prs(1);
        ask(&reader, &coord, &one).await;
        tokio::time::advance(PR_CI_CACHE_TTL - Duration::from_secs(1)).await;
        ask(&reader, &coord, &one).await;
        assert_eq!(coord.calls(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        ask(&reader, &coord, &one).await;
        assert_eq!(coord.calls(), 2);
    }

    /// Asks for one PR just before and just after `ttl`, and expects only the
    /// second to reach coord.
    async fn assert_reused_for(ttl: Duration, state: &'static str, answered: bool) {
        let reader = Arc::new(PrCiReader::new());
        let coord = Arc::new(FakeCoord::new(Duration::ZERO, state, answered));
        let one = prs(1);
        ask(&reader, &coord, &one).await;
        tokio::time::advance(ttl - Duration::from_secs(1)).await;
        ask(&reader, &coord, &one).await;
        assert_eq!(coord.calls(), 1, "{state}");
        tokio::time::advance(Duration::from_secs(2)).await;
        ask(&reader, &coord, &one).await;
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
        let reader = Arc::new(PrCiReader::new());
        let coord = Arc::new(FakeCoord::new(Duration::from_millis(100), "unknown", false));
        let many = prs(100);
        let first = ask(&reader, &coord, &many).await;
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
            ask(&reader, &coord, &many).await;
            assert_eq!(coord.calls(), before, "asked during a {pause:?} pause");
            tokio::time::advance(Duration::from_secs(1)).await;
            ask(&reader, &coord, &many).await;
            let asked = coord.calls() - before;
            assert!((1..=PR_CI_CONCURRENCY).contains(&asked), "asked {asked}");
            pause = (pause * 2).min(PR_CI_PAUSE_MAX);
        }

        coord.answered.store(true, SeqCst);
        tokio::time::advance(PR_CI_PAUSE_MAX).await;
        let before = coord.calls();
        ask(&reader, &coord, &many).await;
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
