//! Cross-machine **respawn** — re-launch an ALREADY-CLOSED session on this
//! device under a chosen Claude account.
//!
//! Plan `2026-08-26-sessions-console-consolidation` §6 Phase 5, runner half.
//! The coord half (`POST /sessions/:id/respawn`,
//! `GET /sessions/respawn-requests`) shipped first and is the wire contract
//! this module consumes; it is not re-derived here.
//!
//! ## Transport — the SAME socket the handoff receiver already holds
//!
//! Coord dual-publishes the request on
//! `qontinui.sessions.<tenant>.<target-device>.respawn_request`, i.e. the
//! subject family [`super::handoff`] already receives through the
//! `?subscribe=sessions` lane, which coord resolves from the upgrade credential
//! to `qontinui.sessions.<tenant>.<self-device>.*` (see
//! `qontinui_runner_lib::coord_ws::Subscription::Sessions`). So this module
//! adds **no second socket, no second poll loop and no new pattern** —
//! [`super::handoff::connect_and_pump`] forwards every frame here as well, and
//! [`super::handoff::run_catchup`] runs the respawn catch-up alongside the
//! handoff one.
//!
//! ⚠️ The two arms are disambiguated ONLY by the channel's trailing segment.
//! The shipped [`super::handoff::parse_handoff_push`] filters on
//! `.{device_id}.handoff_request`, so it already ignores `respawn_request`
//! frames (there is no double-materialization to fix); this module's
//! [`parse_respawn_push`] is its exact twin on `.{device_id}.respawn_request`
//! and ignores `handoff_request`. Both directions are asserted in the tests.
//!
//! ## Offline catch-up is a SEPARATE route, on purpose
//!
//! `GET /sessions/respawn-requests?device_id=` — not the handoff one. Coord's
//! handoff read filters `s.state <> 'closed'`, which is fatal for a respawn
//! (whose source is closed BY CONSTRUCTION), and its `PendingHandoff` shape
//! carries neither the account pin nor the Claude session id a respawn is made
//! of.
//!
//! ## Receiver flow (one respawn)
//!
//! 1. **The Claude session id.** An explicit `null` is **UNKNOWN**, never a nil
//!    UUID and never "no transcript" — the respawn fails rather than
//!    `--resume`-ing something invented.
//! 2. **The account pin, resolved through the shipped seam** —
//!    [`crate::agent_runtime::resolve_spawn_account`] →
//!    [`crate::ai_provider::resolve_requested_account`]. **NOT**
//!    `pick_best_account`, which is the runner's own rotation (what it
//!    returns is a pick, never a pin, and it publishes nothing in `Manual`
//!    mode). 🔒 An unresolvable pin **FAILS the
//!    respawn**; it never degrades to rotation and never lands the session on
//!    a different account, because a pinned account silently ignored is
//!    indistinguishable from one honoured
//!    (`agent_runtime.rs` `LaunchPayload::account`, :54-57). Nor is the pin
//!    resolved through a `switch_claude_account` mutation, which would leak
//!    this one respawn's choice into every later spawn on this runner.
//! 3. **The per-session migration cap** ([`crate::terminal::account_migration`]
//!    `MIGRATION_CAP` = 3 / 24h) — a respawn is another account hop for the
//!    same Claude session, so it counts against the same budget rather than
//!    opening a bypass around it.
//! 4. **The source bundle** — `GET /sessions/:id/handoff-state`, the same read
//!    the handoff receiver does. It is `FleetPrincipal`-gated (a device JWT
//!    reads it) and carries no `state <> 'closed'` filter, so a closed source
//!    still resolves. cwd, intent and held claims come from here.
//! 5. **The transcript, into the TARGET account's project dir**
//!    (`<config-dir>/projects/<slug>/<sid>.jsonl`, plus its `<sid>/` directory of
//!    subagent transcripts, best-effort). Local copy first — reusing
//!    [`crate::terminal::session_carry::carry_for_respawn`] — then
//!    coord's `?stream=transcript` archive joined with its warm rows for the
//!    cross-machine case.
//!    Neither yielding bytes is a hard failure: `--resume` against a
//!    non-existent transcript would start an EMPTY conversation wearing the
//!    old session's id, which is exactly the fabricated-half this plan forbids.
//! 6. **The resume**, through the shared
//!    [`crate::terminal::account_migration::spawn_resumed_pane`] seam — the
//!    same `claude --permission-mode bypassPermissions --resume <sid>` in a
//!    fresh PTY, pinned via `capture_hint.config_dir` (which threads
//!    `CLAUDE_CONFIG_DIR` into the PTY **and** keeps the durable restore record
//!    consistent).
//!    The resumed CLI is then PROVEN alive (running and painting,
//!    [`crate::terminal::respawn_liveness`]); a pane that dies is retried, and
//!    when every attempt dies the respawn fails here — before step 7 — so a
//!    dead respawn never re-acquires claims under this device.
//! 7. **Claims re-acquired** under this device and **`parent_session_id`
//!    stamped**, exactly as [`super::handoff`] does, so the respawn is one link
//!    in the lineage chain rather than an orphan.
//! 8. **The source session is NOT closed.** This is the one place the respawn
//!    arm genuinely diverges from handoff's step 6: the source is *already*
//!    closed — that is the premise of the feature — and coord's `post_respawn`
//!    issues no `UPDATE` against `coord.sessions` either. There is no
//!    `DELETE /sessions/:id` anywhere in this module, and no
//!    `POST /sessions/:id/handoff/complete` (handoff's step-6 close door)
//!    either; [`tests::respawn_module_never_closes_the_source`] asserts both.

use std::sync::Arc;

use base64::Engine;
use serde::Deserialize;
use uuid::Uuid;

use super::handoff::HandoffError;
use super::session_lifecycle_store::SessionLifecycleStore;
use super::SessionRegistry;

/// Warm-tier chunk cap for the transcript read. Matches the handoff-state
/// read cap coord documents on `GET /sessions/:id/output`.
const TRANSCRIPT_WARM_LIMIT: i64 = 4096;

// ---------------------------------------------------------------------------
// Wire types — mirror coord's `sessions::PendingRespawn` (commit f4a138b4).
// ---------------------------------------------------------------------------

/// One pending respawn, as returned by `GET /sessions/respawn-requests` and as
/// carried in the `respawn_request` push payload.
///
/// Every optional field is an **explicit `null` on the wire when coord has no
/// value** — coord serializes them rather than skipping them, precisely so the
/// receiver can tell "coord says there is none" from "this coord is too old to
/// have said". Nothing here is defaulted: a `null` stays `None` and the caller
/// decides, instead of a nil UUID / empty string / stand-in account leaking
/// downstream as if it were real.
#[derive(Debug, Clone, Deserialize)]
pub struct PendingRespawn {
    pub source_session_id: Uuid,
    pub target_device_id: Uuid,
    /// Informational — the tenant coord scoped the request under. Read as an
    /// `Option` so a partial payload is UNKNOWN rather than `Uuid::nil()`
    /// (which `get_handoff_requests`' payload read does default to, and which
    /// this deliberately does not repeat).
    #[serde(default)]
    pub tenant_id: Option<Uuid>,
    /// Informational. The AUTHORITATIVE kind for the child intent comes from
    /// the `handoff-state` bundle's own `session_kind`, not from here.
    #[serde(default)]
    pub session_kind: Option<String>,
    #[serde(default)]
    pub source_device_id: Option<Uuid>,
    #[serde(default)]
    pub source_state: Option<String>,
    /// The Claude session UUID to `--resume`. Explicit `null` = UNKNOWN —
    /// either the session never carried one, or coord's DB predates the bridge
    /// column. **Never** "no transcript", and never substitutable.
    #[serde(default)]
    pub claude_code_session_id: Option<Uuid>,
    /// The account LABEL to pin. `null` = no pin (this runner's own rotation
    /// default applies). A pin that cannot be resolved here FAILS the respawn.
    #[serde(default)]
    pub account: Option<String>,
    /// Prompt to deliver once the resumed CLI paints its idle prompt. `null` =
    /// resume and say nothing.
    #[serde(default)]
    pub initial_prompt: Option<String>,
}

/// Envelope coord returns from `GET /sessions/respawn-requests`.
#[derive(Debug, Clone, Deserialize)]
struct RespawnListResponse {
    #[serde(default)]
    respawns: Vec<PendingRespawn>,
}

/// Errors raised by the respawn receiver. Each is reported (WARN) rather than
/// swallowed — a respawn that did not happen must not look like one that did.
#[derive(Debug, thiserror::Error)]
pub enum RespawnError {
    /// 🔒 The fail-loud pin. NEVER recovered from by rotating.
    #[error("account pin refused: {0}")]
    AccountPin(String),
    /// No pin was given AND this runner could not resolve its own default
    /// account, so there is no config dir to materialize the transcript into.
    #[error(
        "respawn carries no account pin and this runner has no resolved Claude \
         config dir — refusing to guess one"
    )]
    NoAccount,
    #[error(
        "coord has no claude_code_session_id for source session {0} — a respawn \
         resumes a real conversation, and an absent id is UNKNOWN, not a session \
         id to invent"
    )]
    NoClaudeSession(Uuid),
    #[error(
        "no working dir for source session {0} — the transcript path is anchored \
         on it, so guessing one would resume the wrong (or an empty) conversation"
    )]
    NoWorkingDir(Uuid),
    #[error(
        "no transcript for Claude session {0} — not on this box, and coord's warm \
         and cold tiers served none. Resuming anyway would open an EMPTY \
         conversation wearing the old session's id"
    )]
    NoTranscript(String),
    #[error("migration cap ({cap} per 24h) reached for Claude session {session}")]
    CapReached { session: String, cap: usize },
    #[error("transcript materialization failed: {0}")]
    Transcript(String),
    #[error("respawn spawn failed: {0}")]
    Spawn(String),
    /// Every resumed pane exited before painting (`respawn-died: exit <code>
    /// after <n> attempts`). Nothing is left running and no claim was
    /// re-acquired. The request is NOT replayed by catch-up: every attempt
    /// registered a coord child stamped with the source as its
    /// `parent_session_id`, and coord's materialized-child filter counts a
    /// dead child like a live one, so the operator re-issues the respawn.
    #[error(
        "{0} — not retried: coord counts the dead attempts as materialized; re-issue the respawn"
    )]
    Died(String),
    /// The user closed the resumed pane before it painted. Not retried: a
    /// respawn behind the user's own close would reopen what they closed.
    #[error("the user closed the resumed pane before it painted — not retried")]
    ClosedByUser,
    /// Another mover (an account migration, the resume door) holds this
    /// Claude session right now.
    #[error("{0} is already moving this Claude session — left for retry")]
    InFlight(&'static str),
    #[error("the Tauri app handle is not available — cannot spawn a PTY")]
    NoAppHandle,
    /// Coord's device drain deferred this respawn. Not a failure: the durable
    /// coord row stays pending and the next push/catch-up retries it.
    #[error("deferred by the coord device drain: {0}")]
    DeferredByDrain(String),
    /// The unattended spawn gate deferred this respawn (the machine reads WARN
    /// or CRITICAL, or another unattended spawn holds the pace slot). Not a
    /// failure: the durable coord row stays pending and the next catch-up
    /// retries it.
    #[error("deferred by the unattended spawn gate: {0}")]
    DeferredByMachineLoad(String),
    #[error(transparent)]
    Coord(#[from] HandoffError),
}

// ---------------------------------------------------------------------------
// Push + catch-up (driven by the handoff receiver's single WS loop)
// ---------------------------------------------------------------------------

/// Pure parse+filter of a coord `/ws` envelope into a [`PendingRespawn`]
/// addressed to `device_id`. Returns `None` when the frame is not a respawn
/// for this device.
///
/// The twin of [`super::handoff::parse_handoff_push`], differing ONLY in the
/// channel's trailing segment: `.{device}.respawn_request` here,
/// `.{device}.handoff_request` there. Neither can swallow the other's frames,
/// which is what keeps one socket serving two arms without
/// double-materializing anything.
pub(super) fn parse_respawn_push(text: &str, device_id: Uuid) -> Option<PendingRespawn> {
    let envelope: serde_json::Value = serde_json::from_str(text).ok()?;
    let channel = envelope.get("channel").and_then(|c| c.as_str())?;

    let suffix = format!(".{device_id}.respawn_request");
    if !channel.starts_with("qontinui.sessions.") || !channel.ends_with(&suffix) {
        return None;
    }

    // Payload may be a JSON string (the Redis arm) or an inlined object.
    let payload_val = match envelope.get("payload") {
        Some(serde_json::Value::String(s)) => serde_json::from_str::<serde_json::Value>(s).ok()?,
        Some(other) => other.clone(),
        None => return None,
    };

    let pending: PendingRespawn = serde_json::from_value(payload_val).ok()?;

    // Defense-in-depth: the channel already filtered by device, but if the
    // payload's target disagrees, trust the address, not the body.
    if pending.target_device_id != device_id {
        return None;
    }
    Some(pending)
}

/// Fetch the durable pending-respawn list for this device — the on-(re)connect
/// catch-up, run alongside the handoff one.
///
/// A SEPARATE coord route from `/sessions/handoff-requests` on purpose: that
/// read filters `s.state <> 'closed'` (fatal here) and its row shape carries
/// neither the account pin nor the Claude session id.
pub(super) async fn fetch_pending(
    http: &reqwest::Client,
    coord_url: &str,
    device_id: Uuid,
) -> Result<Vec<PendingRespawn>, HandoffError> {
    let url = format!(
        "{}/sessions/respawn-requests?device_id={}",
        coord_url.trim_end_matches('/'),
        device_id
    );
    let resp = crate::coord_http::coord_get(http, &url)
        .send()
        .await
        .map_err(|e| HandoffError::Http(format!("GET {url}: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(HandoffError::Status(
            status.as_u16(),
            body.chars().take(300).collect(),
        ));
    }
    let parsed: RespawnListResponse = resp
        .json()
        .await
        .map_err(|e| HandoffError::Parse(format!("decode respawn list: {e}")))?;
    Ok(parsed.respawns)
}

/// The on-(re)connect respawn catch-up. Mirrors
/// [`super::handoff::run_catchup`]'s posture: best-effort, one line on a
/// 401/403 (pre-pairing window), debug otherwise — the push path stays active
/// either way and the next reconnect retries.
pub(super) async fn run_catchup(
    registry: &Arc<SessionRegistry>,
    lifecycle_store: &Arc<SessionLifecycleStore>,
    http: &reqwest::Client,
    coord_url: &str,
    device_id: Uuid,
) {
    match fetch_pending(http, coord_url, device_id).await {
        Ok(pending) => {
            replay_pending_with(running_respawns(), respawn_permits(), pending, |r| {
                materialize_task(registry, lifecycle_store, http, coord_url, r)
            });
        }
        Err(HandoffError::Status(401 | 403, _)) => {
            tracing::warn!(
                "session respawn: catch-up GET unauthorized (401/403) — retrying after device pairing/auth"
            );
        }
        Err(e) => {
            tracing::debug!(error = %e, "session respawn: catch-up GET failed (push path still active)");
        }
    }
}

/// Handle one inbound `/ws` frame on the respawn arm. A frame that is not a
/// respawn for this device is ignored silently (the handoff arm gets the same
/// text and filters it on its own suffix).
pub(super) async fn handle_push_frame(
    registry: &Arc<SessionRegistry>,
    lifecycle_store: &Arc<SessionLifecycleStore>,
    http: &reqwest::Client,
    coord_url: &str,
    device_id: Uuid,
    text: &str,
) {
    handle_push_frame_with(
        running_respawns(),
        respawn_permits(),
        device_id,
        text,
        |r| materialize_task(registry, lifecycle_store, http, coord_url, r),
    );
}

/// [`handle_push_frame`] with the materializer injected — the delivery wiring
/// itself, testable without a registry. The materialize runs on its own task
/// ([`spawn_tracked`]); this returns at once, so the `/ws` read loop that calls
/// it is never held for a liveness proof.
pub(super) fn handle_push_frame_with<M, F>(
    running: &Arc<RunningRespawns>,
    permits: &Arc<tokio::sync::Semaphore>,
    device_id: Uuid,
    text: &str,
    materialize: M,
) where
    M: FnOnce(PendingRespawn) -> F,
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let Some(respawn) = parse_respawn_push(text, device_id) else {
        return;
    };
    tracing::info!(
        source = %respawn.source_session_id,
        "session respawn: push received; materializing"
    );
    let source = respawn.source_session_id;
    spawn_tracked(running, permits, source, materialize(respawn));
}

/// The catch-up's half of [`handle_push_frame_with`]: every pending respawn
/// on its own task; returns once they are started.
pub(super) fn replay_pending_with<M, F>(
    running: &Arc<RunningRespawns>,
    permits: &Arc<tokio::sync::Semaphore>,
    pending: Vec<PendingRespawn>,
    mut materialize: M,
) where
    M: FnMut(PendingRespawn) -> F,
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if !pending.is_empty() {
        tracing::info!(
            count = pending.len(),
            "session respawn: catch-up replaying pending respawns"
        );
    }
    for respawn in pending {
        let source = respawn.source_session_id;
        spawn_tracked(running, permits, source, materialize(respawn));
    }
}

/// Respawns this process may materialize at once. Each one can take minutes
/// (the 180 s liveness proof per attempt, up to 120 s of CLI-install wait before
/// the drain check and again before each resolve, retries),
/// so a catch-up replaying many pending rows must not open every PTY at once.
const MAX_CONCURRENT_RESPAWNS: usize = 4;

/// The sources whose materialize task is running in this process right now.
/// A push and a catch-up (or two ticks) that deliver the same source while its
/// first materialize is still proving the pane alive are dropped here, quietly,
/// instead of reaching the in-flight claim and logging a refusal per tick.
#[derive(Default)]
pub(super) struct RunningRespawns(std::sync::Mutex<std::collections::HashSet<Uuid>>);

/// Held by one materialize task; releases its source on drop (completion,
/// panic, or abort).
pub(super) struct RunningRespawn {
    set: Arc<RunningRespawns>,
    source: Uuid,
}

impl RunningRespawns {
    pub(super) fn try_claim(self: &Arc<Self>, source: Uuid) -> Option<RunningRespawn> {
        let mut g = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.insert(source).then(|| RunningRespawn {
            set: Arc::clone(self),
            source,
        })
    }
}

impl Drop for RunningRespawn {
    fn drop(&mut self) {
        self.set
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.source);
    }
}

/// Run `task` for `source` on its own tokio task, bounded by `permits`, unless
/// a task for `source` is already running. Returns at once — the coord `/ws`
/// read loop that delivers pushes (and answers Pings) and the serial catch-up
/// must never wait out a respawn's liveness proof. `false` when the source was
/// already running.
pub(super) fn spawn_tracked<F>(
    running: &Arc<RunningRespawns>,
    permits: &Arc<tokio::sync::Semaphore>,
    source: Uuid,
    task: F,
) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let Some(claim) = running.try_claim(source) else {
        tracing::debug!(
            source = %source,
            "session respawn: a materialize for this source is already running — not starting a second"
        );
        return false;
    };
    let permits = Arc::clone(permits);
    tokio::spawn(async move {
        let _claim = claim;
        let Ok(_permit) = permits.acquire_owned().await else {
            return;
        };
        task.await;
    });
    true
}

fn running_respawns() -> &'static Arc<RunningRespawns> {
    static RUNNING: std::sync::LazyLock<Arc<RunningRespawns>> =
        std::sync::LazyLock::new(Default::default);
    &RUNNING
}

fn respawn_permits() -> &'static Arc<tokio::sync::Semaphore> {
    static PERMITS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_RESPAWNS)));
    &PERMITS
}

/// [`materialize_logged`] as an owned, `'static` future for [`spawn_tracked`].
fn materialize_task(
    registry: &Arc<SessionRegistry>,
    lifecycle_store: &Arc<SessionLifecycleStore>,
    http: &reqwest::Client,
    coord_url: &str,
    respawn: PendingRespawn,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    let registry = Arc::clone(registry);
    let lifecycle_store = Arc::clone(lifecycle_store);
    let http = http.clone();
    let coord_url = coord_url.to_string();
    async move {
        materialize_logged(&registry, &lifecycle_store, &http, &coord_url, &respawn).await;
    }
}

/// Materialize a respawn and log (but swallow) any error. A refusal before
/// any pane spawned leaves the durable coord row pending, so the next
/// push/catch-up retries it; a [`RespawnError::Died`] does not (see there).
///
/// Every failure is a WARN naming the reason. A refused account pin in
/// particular must be VISIBLE: the whole point of failing loud is that the
/// operator learns the respawn did not happen instead of hunting for a session
/// that quietly landed on another account.
async fn materialize_logged(
    registry: &Arc<SessionRegistry>,
    lifecycle_store: &Arc<SessionLifecycleStore>,
    http: &reqwest::Client,
    coord_url: &str,
    respawn: &PendingRespawn,
) {
    match materialize(registry, lifecycle_store, http, coord_url, respawn).await {
        Ok(terminal_id) => {
            tracing::info!(
                source = %respawn.source_session_id,
                terminal = %terminal_id,
                "session respawn: resumed session is live"
            );
        }
        Err(e @ RespawnError::Died(_)) => {
            tracing::warn!(
                source = %respawn.source_session_id,
                account = ?respawn.account,
                error = %e,
                "session respawn DIED — every resumed pane exited before painting and was \
                 closed; coord will NOT replay this request (its dead children count as \
                 materialized), so the respawn must be re-issued"
            );
        }
        // A deferral by the unattended spawn gate is not a refusal: the machine
        // is loaded (or busy) and the pending row replays on the next catch-up.
        Err(e @ RespawnError::DeferredByMachineLoad(_)) => {
            tracing::info!(
                source = %respawn.source_session_id,
                error = %e,
                "session respawn deferred by the unattended spawn gate — nothing was launched; \
                 the durable coord row replays on the next catch-up"
            );
        }
        Err(e) => {
            tracing::warn!(
                source = %respawn.source_session_id,
                account = ?respawn.account,
                error = %e,
                "session respawn REFUSED — nothing was launched; the source session was \
                 NOT closed (it already is) and the durable coord row is left for retry"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Materialization
// ---------------------------------------------------------------------------

/// The target account's config dir for this respawn.
///
/// 🔒 The fail-loud pin lives here, and it has exactly two arms:
/// - a pin present → [`crate::agent_runtime::resolve_spawn_account`] (the
///   shipped seam) resolves it or the respawn FAILS. There is no third
///   branch: no `pick_best_account`, no "nearest match", no landing on
///   another account with a warning.
/// - no pin (`null`, or blank — which names no account at all, so the shipped
///   seam reads it as absence rather than a wrong name) → this runner's own
///   rotation: a FRESH pick for this respawn, resolved through the one
///   per-spawn resolver as `AccountChoice::Picked` (so it is credential-checked
///   too). It used to read the raw shared `RESOLVED_CONFIG_DIR` — no draw, no
///   credential check, and whichever sibling picked last. When nothing
///   resolves we still refuse rather than guess a directory.
fn resolve_target_config_dir(account: Option<&str>) -> Result<String, RespawnError> {
    resolve_target_config_dir_with(account, crate::ai_provider::pick_best_account)
}

/// [`resolve_target_config_dir`] with the no-pin arm's pick injected, so a test
/// can race a sibling's draw against it. `pick` is not called for a pin.
fn resolve_target_config_dir_with(
    account: Option<&str>,
    pick: impl FnOnce() -> Option<String>,
) -> Result<String, RespawnError> {
    let pinned = crate::agent_runtime::resolve_spawn_account(account)
        .map_err(|e| RespawnError::AccountPin(format!("{e:#}")))?;
    match pinned {
        Some(acct) => {
            if let Some(secs) = acct.cooldown_remaining_secs {
                tracing::warn!(
                    account = %acct.account_name,
                    cooldown_secs = secs,
                    "session respawn: pinned account is rate-limited; respawning anyway \
                     per the explicit pin"
                );
            }
            tracing::info!(
                account = %acct.account_name,
                "session respawn: pinned to Claude account (per-PTY CLAUDE_CONFIG_DIR \
                 override — account_selection_mode does not apply, and no \
                 switch_claude_account mutation is performed)"
            );
            Ok(acct.config_dir)
        }
        None => crate::ai_provider::resolve_spawn_account_choice(
            &crate::settings::get_ai_settings().claude_cli,
            None,
            pick,
        )
        .dir
        .ok_or(RespawnError::NoAccount),
    }
}

/// The source session's working dir — the PTY cwd AND the anchor the on-disk
/// transcript path is derived from.
///
/// Local record first (it is authoritative for where the transcript actually
/// sits on THIS box when the session ran here), then the coord bundle's `repo`
/// (the same value [`super::handoff::build_child_intent`] hands the child as
/// its cwd). Neither ⇒ `None`, and the caller refuses; a guessed cwd resumes
/// the wrong conversation or an empty one.
fn resolve_working_dir(
    local: Option<&super::session_lifecycle_store::TerminalSessionRecord>,
    state_repo: Option<&str>,
) -> Option<String> {
    local
        .and_then(|rec| rec.working_dir.clone())
        .filter(|w| !w.trim().is_empty())
        .or_else(|| {
            state_repo
                .map(str::to_string)
                .filter(|r| !r.trim().is_empty())
        })
}

/// Copy the transcript out of the LOCAL account dirs that hold it into the
/// target account's project dir. Returns `Ok(true)` when the target holds it
/// afterwards (copied now, or already there), `Ok(false)` when no local dir
/// holds it.
///
/// Reuses [`crate::terminal::session_carry::carry_for_respawn`] rather than
/// re-implementing the copy: same idempotent "skip when the destination is
/// already at least as large" behaviour, same never-touch-the-source rule, and
/// the same best-effort carry of the session's `<sid>/` directory (subagent
/// transcripts). Plan
/// `2026-10-12-account-migration-leaves-subagent-transcripts-behind`.
fn materialize_transcript_locally(
    config_dir: &str,
    working_dir: &str,
    claude_session_id: &str,
) -> Result<bool, RespawnError> {
    materialize_from(
        config_dir,
        &local_config_dirs(),
        working_dir,
        claude_session_id,
    )
}

/// [`materialize_transcript_locally`] over an explicit candidate list, so the
/// policy is testable without the machine's real account dirs.
///
/// Every holding dir is visited, not just the first: a session that ran on
/// several accounts left part of its `<sid>/subagents/` on each, and the
/// per-file rules make the union safe (an existing `.jsonl` is replaced only by
/// a source it is a byte-prefix of, so a fork's own tail is never lost; an
/// in-place sidecar follows whichever side ran the session last).
///
/// A target that already held `<sid>.jsonl` KEEPS it
/// ([`RespawnCarry::KeepExisting`](crate::terminal::session_carry::RespawnCarry)),
/// as before the side-car carry existed — that copy is the one this target
/// resumes, even when a holder's is larger — but its `<sid>/` still gets the
/// carry. One holder failing never ends the walk; the call fails only when the
/// target ends up with no transcript and at least one holder failed.
fn materialize_from(
    config_dir: &str,
    candidates: &[String],
    working_dir: &str,
    claude_session_id: &str,
) -> Result<bool, RespawnError> {
    materialize_from_with(
        config_dir,
        candidates,
        working_dir,
        claude_session_id,
        |p| p.try_exists(),
    )
}

/// [`materialize_from`] with the presence probe injected, so a stat that
/// FAILS (rather than finding nothing) is testable.
///
/// `stat` answers `Ok(false)` only for a path that is provably absent
/// (`NotFound`); any other error is an error, never absence. `exists()` would
/// read a permission, sharing or unreachable-share failure on the TARGET's
/// transcript as "absent" and pick [`RespawnCarry::ExtendPrefix`](crate::terminal::session_carry::RespawnCarry)
/// instead of `KeepExisting` — rewriting the transcript this target resumes
/// from a holder's copy. So a target whose presence cannot be read fails the
/// call before anything is carried, and a holder whose transcript cannot be
/// stat'ed is skipped with its error logged and kept: like a holder whose
/// carry failed, it makes the call an error when no holder supplies the
/// transcript.
fn materialize_from_with(
    config_dir: &str,
    candidates: &[String],
    working_dir: &str,
    claude_session_id: &str,
    stat: impl Fn(&std::path::Path) -> std::io::Result<bool>,
) -> Result<bool, RespawnError> {
    let target_path = crate::terminal::transcript::session_transcript_path(
        std::path::Path::new(config_dir),
        working_dir,
        claude_session_id,
    );
    let mut found = stat(&target_path).map_err(|e| {
        RespawnError::Transcript(format!(
            "stat of the target transcript {} failed: {e}",
            target_path.display()
        ))
    })?;
    let main = if found {
        crate::terminal::session_carry::RespawnCarry::KeepExisting
    } else {
        crate::terminal::session_carry::RespawnCarry::ExtendPrefix
    };
    let mut last_error = None;
    for src in candidates {
        // The target itself, however it is spelled (case, separators, a
        // verbatim prefix), is not a holder to copy from.
        if crate::terminal::migration_identity::same_config_dir(src, config_dir) {
            continue;
        }
        let candidate = crate::terminal::transcript::session_transcript_path(
            std::path::Path::new(src),
            working_dir,
            claude_session_id,
        );
        match stat(&candidate) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!(
                    session = %claude_session_id,
                    from = %src,
                    error = %e,
                    "session respawn: could not stat a local account dir's transcript; trying the rest"
                );
                last_error = Some(format!(
                    "stat of the holder transcript {} failed: {e}",
                    candidate.display()
                ));
                continue;
            }
        }
        match crate::terminal::session_carry::carry_for_respawn(
            src,
            config_dir,
            working_dir,
            claude_session_id,
            main,
        ) {
            Ok(carried) => {
                tracing::info!(
                    session = %claude_session_id,
                    from = %src,
                    to = %config_dir,
                    main = carried.main.event_name(),
                    session_dir_copied = carried.session_dir.copied,
                    session_dir_failed = carried.session_dir.failed,
                    "session respawn: transcript carried from a local account dir"
                );
                found = true;
            }
            Err(e) => {
                tracing::warn!(
                    session = %claude_session_id,
                    from = %src,
                    error = %e,
                    "session respawn: could not carry from a local account dir; trying the rest"
                );
                last_error = Some(e);
            }
        }
    }
    match (found, last_error) {
        (false, Some(e)) => Err(RespawnError::Transcript(e)),
        (found, _) => Ok(found),
    }
}

/// Every Claude config dir this box knows about — the configured roster plus
/// whatever the transcript scanner discovers. De-duplicated, order preserved.
fn local_config_dirs() -> Vec<String> {
    let mut out: Vec<String> = crate::settings::get_claude_config_dirs();
    for d in crate::terminal::transcript::find_transcript_config_dirs(
        &qontinui_runner_lib::cli_profile::claude::PROFILE,
    ) {
        let s = d.to_string_lossy().into_owned();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Fetch the session's transcript stream from coord and write it into the
/// target account's project dir.
///
/// Both tiers are read and joined ([`join_tiers`]). Warm alone is not enough:
/// coord sweeps a closed session's warm rows once they are archived, so a
/// session that was revived afterwards has a short warm window beside a full
/// archive. Cold alone is not enough either: an open session's archive can lag
/// its warm rows, or not exist. No bytes in either tier is
/// [`RespawnError::NoTranscript`], never a silent fresh conversation. A tier
/// that could not be READ fails the respawn, because resuming from the other one
/// alone could silently drop most of the conversation; the pending row replays.
///
/// ⚠️ Coord gates `GET /sessions/:id/output` with the `TenantId` extractor
/// (an operator bearer), not `FleetPrincipal`, so on a device-JWT-only runner
/// this read can answer 403. That is reported as a failed respawn — the same
/// posture [`super::handoff`] already takes on its own `TenantId`-gated
/// `/sessions/:id/events` read — never as "there is no transcript".
async fn materialize_transcript_from_coord(
    http: &reqwest::Client,
    coord_url: &str,
    source_session_id: Uuid,
    config_dir: &str,
    working_dir: &str,
    claude_session_id: &str,
) -> Result<bool, RespawnError> {
    let (warm, cold) = tokio::join!(
        fetch_transcript_tier(http, coord_url, source_session_id, "warm"),
        fetch_transcript_tier(http, coord_url, source_session_id, "cold"),
    );
    let (warm, cold) = (warm?, cold?);
    let (warm_bytes, cold_bytes) = (warm.len(), cold.len());
    // Off the async worker: the search is linear in bodies of many MiB.
    let bytes = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        join_tiers(cold, warm)
    })
    .await
    .map_err(|e| RespawnError::Transcript(format!("transcript join did not complete: {e}")))?;
    if bytes.is_empty() {
        return Ok(false);
    }
    let target = crate::terminal::transcript::session_transcript_path(
        std::path::Path::new(config_dir),
        working_dir,
        claude_session_id,
    );
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| RespawnError::Transcript(format!("create {}: {e}", parent.display())))?;
    }
    std::fs::write(&target, &bytes)
        .map_err(|e| RespawnError::Transcript(format!("write {}: {e}", target.display())))?;
    tracing::info!(
        session = %claude_session_id,
        bytes = bytes.len(),
        warm_bytes,
        cold_bytes,
        target = %target.display(),
        "session respawn: transcript materialized from coord"
    );
    Ok(true)
}

/// How many leading warm bytes locate the warm window inside the archive. Long
/// enough that an accidental match is not a concern: transcript lines carry ids.
const TIER_ANCHOR_BYTES: usize = 64;

/// The archive followed by whatever warm holds beyond it.
///
/// The warm window is always the later one: coord drops its oldest rows first
/// and archives from it. So either one body contains the other, or the end of
/// the archive is the start of the warm window, or there is a gap between them
/// (rows evicted before they were archived, or none at all after a sweep).
fn join_tiers(cold: Vec<u8>, warm: Vec<u8>) -> Vec<u8> {
    if cold.is_empty() {
        return warm;
    }
    if warm.is_empty() {
        return cold;
    }
    // The archive starts inside the warm window: warm has all of it.
    let anchor = &cold[..cold.len().min(TIER_ANCHOR_BYTES)];
    if cold.len() <= warm.len()
        && warm
            .windows(anchor.len())
            .enumerate()
            .any(|(at, w)| w == anchor && warm[at..].starts_with(&cold))
    {
        return warm;
    }
    let anchor = &warm[..warm.len().min(TIER_ANCHOR_BYTES)];
    let overlap = cold.windows(anchor.len()).enumerate().find_map(|(at, w)| {
        let tail = &cold[at..];
        (w == anchor && (tail.starts_with(&warm) || warm.starts_with(tail))).then_some(tail.len())
    });
    // An overlap shorter than the anchor counts only as whole lines, since a few
    // bytes in the middle of a line can match by chance.
    let overlap = overlap.or_else(|| {
        (1..anchor.len()).rev().find(|&shared| {
            let at = cold.len().checked_sub(shared);
            at.is_some_and(|at| {
                (at == 0 || cold[at - 1] == b'\n') && cold[at..] == anchor[..shared]
            })
        })
    });
    let mut out = cold;
    match overlap {
        Some(shared) => out.extend_from_slice(warm.get(shared..).unwrap_or_default()),
        None => {
            // Chunks split anywhere, so warm may continue the archive's last line.
            // Only a new record after a cut line needs its own line.
            if out.last() != Some(&b'\n') && warm.first() == Some(&b'{') {
                out.push(b'\n');
            }
            out.extend_from_slice(&warm);
        }
    }
    out
}

/// One tier read of `GET /sessions/:id/output?stream=transcript&tier=<tier>`,
/// chunks concatenated oldest→newest. Empty bytes mean coord answered that the
/// tier holds nothing, or that it has no cold tier at all; a read that did not
/// answer is an error, never "nothing there".
async fn fetch_transcript_tier(
    http: &reqwest::Client,
    coord_url: &str,
    session_id: Uuid,
    tier: &str,
) -> Result<Vec<u8>, RespawnError> {
    let failed = |what: String| {
        tracing::warn!(tier, session = %session_id, "session respawn: transcript read {what}");
        RespawnError::Transcript(format!("the {tier} tier read {what}"))
    };
    let url = format!(
        "{}/sessions/{}/output?stream=transcript&tier={}&limit={}",
        coord_url.trim_end_matches('/'),
        session_id,
        tier,
        TRANSCRIPT_WARM_LIMIT
    );
    let resp = crate::coord_http::coord_get(http, &url)
        .send()
        .await
        .map_err(|e| failed(format!("failed: {e}")))?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        if tier == "cold" && body.contains("cold_tier_not_configured") {
            return Ok(Vec::new());
        }
        return Err(failed(format!("was rejected: {status}")));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| failed(format!("did not decode: {e}")))?;
    Ok(transcript_bytes_from_output_body(&body))
}

/// Pure decode of coord's `GET /sessions/:id/output` envelope into raw stream
/// bytes: every `chunks[].payload_b64`, concatenated in the order served
/// (coord serves warm chunks oldest→newest and cold as one chunk at offset 0).
/// An undecodable chunk is skipped with a warning rather than truncating the
/// rest.
fn transcript_bytes_from_output_body(body: &serde_json::Value) -> Vec<u8> {
    let Some(chunks) = body.get("chunks").and_then(|c| c.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for chunk in chunks {
        let Some(b64) = chunk.get("payload_b64").and_then(|p| p.as_str()) else {
            continue;
        };
        match base64::engine::general_purpose::STANDARD.decode(b64) {
            Ok(bytes) => out.extend_from_slice(&bytes),
            Err(e) => {
                tracing::warn!(error = %e, "session respawn: transcript chunk base64 decode failed")
            }
        }
    }
    out
}

/// Materialize one respawn end-to-end. Returns the new terminal id.
///
/// **The source session is never closed here.** Handoff's step 6
/// (`POST /sessions/:id/handoff/complete`) has nothing to act on: the source
/// is already `closed`, which is the premise of a respawn, and coord's
/// `post_respawn` issues no `UPDATE` against `coord.sessions` either. This
/// function contains no delete and no handoff completion of any kind, and
/// [`tests::respawn_module_never_closes_the_source`] asserts it stays that way.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
async fn materialize(
    registry: &Arc<SessionRegistry>,
    lifecycle_store: &Arc<SessionLifecycleStore>,
    http: &reqwest::Client,
    coord_url: &str,
    respawn: &PendingRespawn,
) -> Result<String, RespawnError> {
    // Wait out a runner-owned CLI install before step 0, so the drain check
    // below is fresh when the spawn follows; the `--resume` resolver (step 4b)
    // waits on the same flag and returns at once after this. The pending row
    // is untouched by the wait.
    crate::claude_cli_spawn::await_cli_update_quiescent().await;

    // 0. Coord's device drain (plan `2026-09-13-drained-runner-never-reaches-idle`,
    //    D3). A respawn is autonomous. Coord already withholds respawn rows from
    //    a drained device; this is defence in depth for a push that raced the
    //    drain. Checked before ANY work — no transcript fetch, no budget slot —
    //    so the pending row replays untouched once the drain lifts.
    if let crate::coord_drain_state::DrainGate::Defer { reason, .. } =
        crate::coord_drain_state::drain_gate_for_work(
            crate::coord_drain_state::SpawnOrigin::Respawn,
            &format!("respawn:{}", respawn.source_session_id),
        )
    {
        return Err(RespawnError::DeferredByDrain(reason));
    }
    //    The unattended spawn gate's load-only pre-check (plan 2026-10-28-runner-
    //    spawn-bursts-overwhelm-the-box, D1): on a loaded machine the gate below
    //    would only defer, so defer now — before the coord fetch and the transcript
    //    copy, and claiming no slot. The pending row replays on the next catch-up.
    if let Err(loaded) = crate::unattended_spawn_gate::load_precheck(
        crate::coord_drain_state::SpawnOrigin::Respawn,
        "respawned session",
        &format!("respawn:{}", respawn.source_session_id),
    ) {
        return Err(RespawnError::DeferredByMachineLoad(loaded.reason));
    }

    // 1. The id being resumed. An explicit null is UNKNOWN — refuse.
    let claude_session_id = respawn
        .claude_code_session_id
        .ok_or(RespawnError::NoClaudeSession(respawn.source_session_id))?
        .to_string();

    // 1b. One mover per Claude session (the shared in-flight registry), held
    //     through spawn, proof and claim re-acquire.
    let _in_flight =
        super::in_flight::SessionInFlight::claim(&claude_session_id, "respawn-receiver")
            .map_err(RespawnError::InFlight)?;

    // 2. 🔒 The pin. Fails loud; never degrades to rotation.
    // Blocking (settings, cooldown and credential reads, and the no-pin pick):
    // off the async worker.
    let account = respawn.account.clone();
    let config_dir = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        resolve_target_config_dir(account.as_deref())
    })
    .await
    .map_err(|e| RespawnError::AccountPin(format!("account resolution did not complete: {e}")))??;

    // 3. The source bundle — cwd, intent, held claims.
    let state = super::handoff::fetch_state(http, coord_url, respawn.source_session_id).await?;
    let child_intent = super::handoff::build_child_intent(&state, "respawned here")?;
    // Any local record for this Claude session (present when the session ran on
    // THIS box — the same-machine, different-account case). It is authoritative
    // for where the transcript actually sits, and it lets the respawn land back
    // on the tile the session used to occupy.
    let local = lifecycle_store.get(&claude_session_id);
    let working_dir = resolve_working_dir(local.as_ref(), state.repo.as_deref())
        .ok_or(RespawnError::NoWorkingDir(respawn.source_session_id))?;

    // 4. The transcript, into the TARGET account's project dir.
    // On the blocking pool: the copy can be a whole `<sid>/` tree from several
    // account dirs, which for a long fan-out is many megabytes.
    let mut have_transcript = {
        let (config_dir, working_dir, claude_session_id) = (
            config_dir.clone(),
            working_dir.clone(),
            claude_session_id.clone(),
        );
        qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
            materialize_transcript_locally(&config_dir, &working_dir, &claude_session_id)
        })
        .await
        .map_err(|e| {
            RespawnError::Transcript(format!("transcript copy task did not complete: {e}"))
        })??
    };
    if !have_transcript {
        have_transcript = materialize_transcript_from_coord(
            http,
            coord_url,
            respawn.source_session_id,
            &config_dir,
            &working_dir,
            &claude_session_id,
        )
        .await?;
    }
    if !have_transcript {
        return Err(RespawnError::NoTranscript(claude_session_id));
    }

    // 4b. A launchable ABSOLUTE `claude` must resolve (retried, never the bare
    //     name) BEFORE step 5 consumes a cap slot: a CLI that stays missing
    //     must not spend the budget on a respawn that never launches. The
    //     first spawn uses this path; each retry resolves again.
    let first_bin =
        crate::claude_cli_spawn::resolve_resume_claude_bin(&crate::claude_cli_spawn::RETRY_DELAYS)
            .await
            .map_err(RespawnError::Spawn)?;

    // 5. The per-session account-hop budget, shared with the automatic
    //    migration path — `MIGRATION_CAP` (3) per Claude session per 24h. A
    //    respawn is another account hop for the same session, so it draws on the
    //    same budget rather than opening a bypass around it.
    //
    //    Checked HERE, immediately before the spawn, and not at the top: the
    //    check is record-and-check (it consumes a slot), and the catch-up GET
    //    replays a pending respawn on every reconnect. Charging a slot for an
    //    attempt that refuses at step 1–4 would let three failed reconnects
    //    lock a legitimate respawn out for 24 hours. Only a respawn that
    //    actually launches spends the budget.
    //
    //    The unattended spawn gate (plan 2026-10-28-runner-spawn-bursts-overwhelm-
    //    the-box, D1) comes first, so a deferral spends no budget slot. This runs
    //    INLINE on the handoff receiver's `/ws` read loop, so it never HOLDS — a
    //    hold would stop the socket being read. It waits inline at most one pace
    //    slot (bounded, and what lets several pending respawns in one catch-up pass
    //    drain at one per spacing) and otherwise defers, as the drain arm above
    //    does: the pending row replays on the next catch-up tick, and the key keeps
    //    its place in the gate's queue for that retry.
    //
    //    The drain is NOT read again after the gate. A respawn carries a lineage
    //    coord already admitted (its durable respawn row), and such work runs
    //    through coord's drain (round-3 review B1): the drain arm at the top is
    //    this door's dispatch filter, and the gate waits at most one pace slot.
    let released = match crate::unattended_spawn_gate::admit_or_defer(
        crate::coord_drain_state::SpawnOrigin::Respawn,
        "respawned session",
        &format!("respawn:{}", respawn.source_session_id),
        crate::unattended_spawn_gate::UNATTENDED_SPAWN_SPACING,
    )
    .await
    {
        Ok(released) => released,
        Err(loaded) => return Err(RespawnError::DeferredByMachineLoad(loaded.reason)),
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    if !crate::terminal::account_migration::migration_cap_permits(&claude_session_id, now_ms) {
        // Refused after the gate released: give the slot back, so the next
        // unattended spawn is not paced behind a PTY that never opened.
        released.refund();
        return Err(RespawnError::CapReached {
            session: claude_session_id,
            cap: crate::terminal::account_migration::MIGRATION_CAP,
        });
    }
    // Every early return from here to the respawn gives the slot back.
    let cap_slot = crate::terminal::account_migration::CapSlot::new(&claude_session_id, now_ms);

    // 6. The resume, through the shared seam, pinned via capture_hint.config_dir
    //    — and stamping `parent_session_id` so the child is one link in the
    //    lineage chain rather than an orphan. That stamp is also what lets
    //    coord's materialized-child filter drop this request from the next
    //    catch-up, so a push + catch-up double-delivery does not respawn twice.
    //    It is stamped at SPAWN, on every attempt: coord creates the session
    //    row from the spawn's `started` outbox write (`INSERT … ON CONFLICT
    //    DO NOTHING` in `create_session`), and its respawn catch-up predicate
    //    (`RESPAWN_PENDING_SQL`) does not read the child's state — so once any
    //    attempt has spawned, a respawn whose attempts ALL die is not replayed
    //    by catch-up either. That is reported in `RespawnError::Died`. Whether
    //    coord offers any door to set a parent later is UNVERIFIED; making a
    //    dead attempt not count is a coord-side change (the predicate
    //    filtering on the child's fate).
    let app = crate::tauri_app_handle::current().ok_or(RespawnError::NoAppHandle)?;
    let (terminal_manager, session_registry) = managed_handles(&app)?;
    let title = format!(
        "{} — {}",
        child_intent.purpose,
        &claude_session_id[..8.min(claude_session_id.len())]
    );
    // The model sniff is a blocking whole-transcript read: off the worker, and
    // once for every attempt (the source transcript does not change between
    // them).
    let model = crate::terminal::account_migration::sniff_transcript_model(
        crate::terminal::transcript::session_transcript_path(
            std::path::Path::new(&config_dir),
            &working_dir,
            &claude_session_id,
        ),
    )
    .await;
    let mut effects = ReceiverRespawn {
        first_bin: Some(first_bin),
        app,
        terminal_manager,
        session_registry,
        claude_session_id: &claude_session_id,
        working_dir: &working_dir,
        config_dir: &config_dir,
        model,
        title,
        // Land back on the tile the session used to occupy when this box
        // still remembers it; otherwise the default page, zone 0 (a wrong
        // tile beats a lost session).
        page_id: local
            .as_ref()
            .map(|r| r.page_id.clone())
            .unwrap_or_else(|| "default".to_string()),
        zone_index: local.as_ref().map(|r| r.zone_index).unwrap_or(0),
        work_unit_slug: child_intent.work_unit_slug.clone(),
        correlation_topic: child_intent.correlation_topic.clone(),
        intent_repo: child_intent.repo.clone(),
        source_session_id: respawn.source_session_id,
    };
    // 6b. PROVE the resumed CLI alive before anything below treats the respawn
    //     as done — in particular before step 7 re-acquires claims under this
    //     device. There is no old pane to keep (the source ran elsewhere), so a
    //     death is retried and, when every attempt dies, the dead pane is
    //     closed and the respawn reported failed through the receiver's error
    //     path. The coord row does NOT stay pending: see step 6 and
    //     `RespawnError::Died`.
    let cap_stamp = cap_slot.launch();
    //
    // Run ledger (plan 2026-10-23-session-duration-by-work-type-and-per-device-
    // session-load, Phase 4): the instant before the first attempt's pane
    // exists. Every attempt's pane opens after it, so the stamp below lands on
    // the record the PROVEN attempt opened (it is keyed by that terminal).
    let spawn_since = crate::session::run_record_emitter::spawn_clock_ms();
    let outcome = crate::terminal::respawn_liveness::confirm_respawn(
        &mut effects,
        lifecycle_store,
        None,
        crate::terminal::respawn_liveness::MAX_RESPAWN_ATTEMPTS,
    )
    .await;
    // No pane ever opened (a seam refusal — the CRITICAL one after a
    // `hold_deadline` release among the causes): give the gate's slot back, so
    // the next unattended spawn is not paced behind it. A pane that opened and
    // died keeps the slot; its spawn happened.
    if matches!(
        outcome,
        crate::terminal::respawn_liveness::RespawnOutcome::NotSpawned(_)
    ) {
        released.refund();
    }
    let terminal_id = settle_respawn(
        respawn.source_session_id,
        &claude_session_id,
        cap_stamp,
        outcome,
    )?;

    // Run ledger: a coord respawn materialized on this device — a new run of
    // the resumed session id.
    crate::session::run_record_emitter::stamp_spawn_facts(
        // `app` moved into the effects; the proven attempt spawned with it.
        &effects.app,
        &terminal_id,
        crate::session::run_record_emitter::SpawnFacts::new(
            crate::coord_drain_state::SpawnOrigin::Respawn,
        ),
        spawn_since,
    );

    // 7. Re-acquire held claims under this device — idempotent by
    //    resource_key, best-effort, exactly as the handoff receiver does.
    let device_id = registry.machine_id();
    for claim in &state.held_claims {
        // Same derivation the handoff receiver uses: a respawned session inherits
        // the SOURCE session's tenant via `build_child_intent`, and the claims
        // re-acquired here belong to that tenant — not to this device's default
        // binding, which on a multi-bound box would be a different tenant.
        if let Err(e) = super::handoff::reacquire_claim(
            http,
            coord_url,
            claim,
            device_id,
            // GATED, exactly as the handoff receiver is: the tenant reaches the
            // `/claims/acquire` body, so it must be one this device can present.
            crate::auth::TenantScope::for_bound_session(
                child_intent.tenant_id,
                &crate::auth::device_holds_usable_binding,
            ),
        )
        .await
        {
            tracing::warn!(
                kind = %claim.kind,
                resource_key = %claim.resource_key,
                error = %e,
                "session respawn: claim re-acquire failed (best-effort)"
            );
        }
    }

    // 8. The optional prompt, delivered through the SAME bounded idle-watcher
    //    the migration nudge uses (stands down when the session is already
    //    busy, one submission max, ~3 min ceiling).
    if let Some(prompt) = respawn
        .initial_prompt
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        crate::terminal::account_migration::spawn_prompt_when_idle(
            terminal_id.clone(),
            prompt.to_string(),
            "respawn-initial-prompt",
        );
    }

    // 9. NO `close_source`. The source is already closed — see the fn docstring.

    Ok(terminal_id)
}

/// The receiver's answer to a respawn it took a cap slot for at `cap_stamp`:
/// the slot goes back when no CLI launched (plan
/// `2026-11-10-migration-holds-for-missing-claude-cli` D4 — the first spawn
/// failed after the cap was taken, or every attempt was a launch failure),
/// through the one shared refund helper; then [`proven_terminal`].
fn settle_respawn(
    source: Uuid,
    claude_session_id: &str,
    cap_stamp: i64,
    outcome: crate::terminal::respawn_liveness::RespawnOutcome,
) -> Result<String, RespawnError> {
    if crate::terminal::account_migration::refund_cap_if_never_launched(
        claude_session_id,
        cap_stamp,
        &outcome,
    ) {
        tracing::info!(
            source = %source,
            session = %claude_session_id,
            "session respawn: the resumed CLI never launched — the cap slot was given back"
        );
    }
    proven_terminal(source, outcome)
}

/// Pure: the terminal a respawn may go on with (claims, prompt), or the error
/// the receiver reports. A death is [`RespawnError::Died`] — never success —
/// so step 7 never re-acquires claims for a dead respawn.
fn proven_terminal(
    source: Uuid,
    outcome: crate::terminal::respawn_liveness::RespawnOutcome,
) -> Result<String, RespawnError> {
    use crate::terminal::respawn_liveness::RespawnOutcome;
    match outcome {
        RespawnOutcome::Alive { terminal_id, .. } => Ok(terminal_id),
        // Running but unpainted: UNKNOWN, and a process DOES hold the session —
        // reporting failure would let the catch-up spawn a second one beside
        // it. Kept, and said so.
        RespawnOutcome::Unconfirmed { terminal_id } => {
            tracing::warn!(
                source = %source,
                terminal = %terminal_id,
                "session respawn: the resumed CLI is running but never painted its prompt — kept as UNCONFIRMED"
            );
            Ok(terminal_id)
        }
        RespawnOutcome::NotSpawned(e) => Err(RespawnError::Spawn(e.to_string())),
        // An old-pane close is a migration's only (no old pane here).
        RespawnOutcome::ClosedByUser { .. } | RespawnOutcome::OldPaneClosed { .. } => {
            Err(RespawnError::ClosedByUser)
        }
        // Only a migration (which has an old pane) rolls back; never here.
        RespawnOutcome::UnconfirmedRolledBack { terminal_id } => Err(RespawnError::Spawn(format!(
            "{terminal_id} never painted and was rolled back"
        ))),
        RespawnOutcome::Died {
            exit_code,
            attempts,
            retry_spawn_error,
            ..
        } => Err(RespawnError::Died(RespawnOutcome::died_detail(
            exit_code,
            attempts,
            retry_spawn_error.as_deref(),
        ))),
    }
}

/// The receiver's side of
/// [`crate::terminal::respawn_liveness::RespawnEffects`]: one resumed pane,
/// pinned to the target account, per call.
struct ReceiverRespawn<'a> {
    /// The binary resolved before the cap slot was spent, for the first spawn.
    first_bin: Option<String>,
    app: tauri::AppHandle,
    terminal_manager: Arc<crate::terminal::TerminalManager>,
    session_registry: Arc<SessionRegistry>,
    claude_session_id: &'a str,
    working_dir: &'a str,
    config_dir: &'a str,
    /// The session's last real model, sniffed once off the async worker.
    model: Option<String>,
    title: String,
    page_id: String,
    zone_index: i32,
    work_unit_slug: Option<String>,
    correlation_topic: Option<String>,
    intent_repo: Option<String>,
    source_session_id: Uuid,
}

impl crate::terminal::respawn_liveness::RespawnEffects for ReceiverRespawn<'_> {
    fn claude_session_id(&self) -> &str {
        self.claude_session_id
    }

    async fn spawn_next(
        &mut self,
        _spawned: &[String],
    ) -> Result<
        crate::terminal::respawn_launch::SpawnedPane,
        crate::terminal::respawn_launch::SpawnNextError,
    > {
        // The async pre-step: the ABSOLUTE binary, retried, never bare — the
        // one resolved before the cap check for the first spawn.
        let claude_bin = match self.first_bin.take() {
            Some(bin) => bin,
            None => crate::claude_cli_spawn::resolve_resume_claude_bin(
                &crate::claude_cli_spawn::RETRY_DELAYS,
            )
            .await
            .map_err(crate::terminal::respawn_launch::SpawnNextError::Spawn)?,
        };
        // Whose policy body the respawn's system-prompt file carries: the
        // tenant a session in its working dir resolves to, awaited HERE because
        // the spawn seam below is synchronous (plan
        // `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
        // Design §6). Resolved per attempt: a retry spawns afresh.
        let policy_tenant = crate::mcp::policy_tenant::new_session_policy_tenant(
            std::path::Path::new(self.working_dir),
        )
        .await;
        crate::terminal::account_migration::spawn_resumed_pane(
            &self.app,
            &self.terminal_manager,
            &self.session_registry,
            crate::terminal::account_migration::ResumeSpawn {
                claude_bin,
                claude_session_id: self.claude_session_id,
                working_dir: self.working_dir,
                model: self.model.clone(),
                config_dir: self.config_dir,
                title: self.title.clone(),
                page_id: self.page_id.clone(),
                zone_index: self.zone_index,
                work_unit_slug: self.work_unit_slug.clone(),
                correlation_topic: self.correlation_topic.clone(),
                intent_repo: self.intent_repo.clone(),
                coord_lineage: Some(crate::commands::terminal::CoordSessionLineage {
                    parent_session_id: Some(self.source_session_id),
                    claude_code_session_id: Some(self.claude_session_id.to_string()),
                }),
                // NOT the migration's `true`. A respawn genuinely CREATES
                // something (its source is already closed and gone), so it must
                // respect the spawn-time resource floor like every other new
                // autonomous spawn.
                resource_override: false,
                // A cross-machine respawn's source session ran on ANOTHER
                // device, so its continuation registration — and the consuming
                // device id coord keys the outcome write on — are not this
                // box's to carry.
                gate_identity: None,
                origin: crate::coord_drain_state::SpawnOrigin::Respawn,
                policy_tenant,
            },
        )
        .map_err(crate::terminal::respawn_launch::SpawnNextError::Spawn)
    }

    async fn await_liveness(
        &mut self,
        terminal_id: &str,
    ) -> crate::terminal::respawn_liveness::LivenessVerdict {
        crate::terminal::respawn_liveness::await_resumed_cli(
            &self.terminal_manager,
            terminal_id,
            crate::terminal::respawn_liveness::RESUME_LIVENESS_DEADLINE,
        )
        .await
    }

    async fn pause_before_retry(&mut self, retry: usize) {
        tokio::time::sleep(crate::terminal::respawn_liveness::retry_delay(retry)).await;
    }

    fn panes(&self) -> std::sync::Arc<dyn crate::terminal::respawn_liveness::PaneOps> {
        std::sync::Arc::new(crate::terminal::respawn_liveness::ManagerPanes(
            std::sync::Arc::clone(&self.terminal_manager),
        ))
    }
}

/// The two Tauri-managed handles the resume seam needs.
fn managed_handles(
    app: &tauri::AppHandle,
) -> Result<(Arc<crate::terminal::TerminalManager>, Arc<SessionRegistry>), RespawnError> {
    use tauri::Manager;
    let terminal_manager = app
        .try_state::<Arc<crate::terminal::TerminalManager>>()
        .ok_or_else(|| RespawnError::Spawn("TerminalManager not managed".to_string()))?
        .inner()
        .clone();
    let session_registry = app
        .try_state::<Arc<SessionRegistry>>()
        .ok_or_else(|| RespawnError::Spawn("SessionRegistry not managed".to_string()))?
        .inner()
        .clone();
    Ok((terminal_manager, session_registry))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A minimal open lifecycle record, for the working-dir resolver test.
    fn local_record(
        claude_session_id: &str,
        working_dir: &str,
    ) -> super::super::session_lifecycle_store::TerminalSessionRecord {
        super::super::session_lifecycle_store::TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: claude_session_id.to_string(),
            config_dir: None,
            working_dir: Some(working_dir.to_string()),
            page_id: "default".to_string(),
            zone_index: 0,
            title: None,
            terminal_id: "term-x".to_string(),
            opened_at: 0,
            last_seen_at: 0,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: super::super::session_lifecycle_store::DEFAULT_PROVIDER.to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: None,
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
        }
    }

    fn ws_envelope(channel: &str, payload: serde_json::Value) -> String {
        json!({ "channel": channel, "payload": payload.to_string() }).to_string()
    }

    fn respawn_payload(
        source: Uuid,
        target: Uuid,
        tenant: Uuid,
        claude: Option<Uuid>,
        account: Option<&str>,
    ) -> serde_json::Value {
        json!({
            "event_kind": "respawn_request",
            "source_session_id": source,
            "target_device_id": target,
            "tenant_id": tenant,
            "session_kind": "terminal_claude",
            "source_device_id": Uuid::new_v4(),
            "source_state": "closed",
            // Coord serializes BOTH of these as explicit nulls when absent.
            "claude_code_session_id": claude,
            "account": account,
            "initial_prompt": serde_json::Value::Null,
        })
    }

    // -----------------------------------------------------------------------
    // Suffix disambiguation — the whole reason one socket can serve two arms
    // -----------------------------------------------------------------------

    #[test]
    fn parse_respawn_push_accepts_respawn_frame_for_this_device() {
        let device = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let source = Uuid::new_v4();
        let claude = Uuid::new_v4();
        let channel = format!("qontinui.sessions.{tenant}.{device}.respawn_request");
        let frame = ws_envelope(
            &channel,
            respawn_payload(source, device, tenant, Some(claude), Some(".claude-gmail")),
        );

        let parsed = parse_respawn_push(&frame, device).expect("respawn frame parses");
        assert_eq!(parsed.source_session_id, source);
        assert_eq!(parsed.target_device_id, device);
        assert_eq!(parsed.tenant_id, Some(tenant));
        assert_eq!(parsed.claude_code_session_id, Some(claude));
        assert_eq!(parsed.account.as_deref(), Some(".claude-gmail"));
        assert_eq!(parsed.source_state.as_deref(), Some("closed"));
    }

    /// The respawn arm must NOT swallow a `handoff_request` frame — otherwise
    /// one socket serving both arms would materialize each handoff twice.
    #[test]
    fn parse_respawn_push_ignores_handoff_frames() {
        let device = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let source = Uuid::new_v4();
        let channel = format!("qontinui.sessions.{tenant}.{device}.handoff_request");
        let frame = ws_envelope(
            &channel,
            json!({
                "event_kind": "handoff_request",
                "source_session_id": source,
                "target_device_id": device,
                "tenant_id": tenant,
                "session_kind": "agentic",
            }),
        );
        assert!(
            parse_respawn_push(&frame, device).is_none(),
            "a handoff frame must not enter the respawn arm"
        );
    }

    /// …and the converse: the SHIPPED handoff parser must keep ignoring
    /// `respawn_request`, which is what makes adding this arm safe. Asserted
    /// here (not only in `handoff`'s own tests) because it is THIS module's
    /// premise.
    #[test]
    fn shipped_handoff_parser_ignores_respawn_frames() {
        let device = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let source = Uuid::new_v4();
        let channel = format!("qontinui.sessions.{tenant}.{device}.respawn_request");
        let frame = ws_envelope(
            &channel,
            respawn_payload(source, device, tenant, Some(Uuid::new_v4()), None),
        );
        assert!(
            super::super::handoff::parse_handoff_push(&frame, device).is_none(),
            "the handoff arm must not materialize a respawn frame"
        );
    }

    #[test]
    fn parse_respawn_push_ignores_other_devices_and_kinds() {
        let device = Uuid::new_v4();
        let other = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let source = Uuid::new_v4();

        // Addressed at another device.
        let channel = format!("qontinui.sessions.{tenant}.{other}.respawn_request");
        let frame = ws_envelope(
            &channel,
            respawn_payload(source, other, tenant, Some(Uuid::new_v4()), None),
        );
        assert!(parse_respawn_push(&frame, device).is_none());

        // Right device, unrelated event kind.
        let channel = format!("qontinui.sessions.{tenant}.{device}.started");
        let frame = ws_envelope(&channel, json!({"event_kind": "started"}));
        assert!(parse_respawn_push(&frame, device).is_none());

        // Not a session subject at all.
        let frame = ws_envelope(
            &format!("events.agent.spawn_requested.{device}"),
            json!({"agent_id": Uuid::nil()}),
        );
        assert!(parse_respawn_push(&frame, device).is_none());

        // Garbage.
        assert!(parse_respawn_push("not json", device).is_none());
        assert!(parse_respawn_push("{}", device).is_none());
    }

    /// Channel says us, payload disagrees → trust the ADDRESS, drop the frame.
    #[test]
    fn parse_respawn_push_rejects_payload_target_mismatch() {
        let device = Uuid::new_v4();
        let other = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let channel = format!("qontinui.sessions.{tenant}.{device}.respawn_request");
        let frame = ws_envelope(
            &channel,
            respawn_payload(Uuid::new_v4(), other, tenant, Some(Uuid::new_v4()), None),
        );
        assert!(parse_respawn_push(&frame, device).is_none());
    }

    #[test]
    fn parse_respawn_push_accepts_inlined_payload_object() {
        let device = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let source = Uuid::new_v4();
        let channel = format!("qontinui.sessions.{tenant}.{device}.respawn_request");
        let envelope = json!({
            "channel": channel,
            "payload": respawn_payload(source, device, tenant, Some(Uuid::new_v4()), None),
        })
        .to_string();
        let parsed = parse_respawn_push(&envelope, device).expect("inlined payload parses");
        assert_eq!(parsed.source_session_id, source);
    }

    // -----------------------------------------------------------------------
    // Explicit-null payload handling — a missing half stays UNKNOWN
    // -----------------------------------------------------------------------

    /// `claude_code_session_id: null` and `account: null` are coord saying "I
    /// have no value". Neither may become a nil UUID, an empty string, or a
    /// default account.
    #[test]
    fn explicit_nulls_deserialize_as_none_never_as_defaults() {
        let device = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let source = Uuid::new_v4();
        let channel = format!("qontinui.sessions.{tenant}.{device}.respawn_request");
        let frame = ws_envelope(
            &channel,
            respawn_payload(source, device, tenant, None, None),
        );

        let parsed = parse_respawn_push(&frame, device).expect("null-bearing frame still parses");
        assert_eq!(
            parsed.claude_code_session_id, None,
            "an explicit null must stay None — never Uuid::nil()"
        );
        assert_ne!(parsed.claude_code_session_id, Some(Uuid::nil()));
        assert_eq!(
            parsed.account, None,
            "an explicit null account must stay None — never a default account"
        );
        assert_eq!(parsed.initial_prompt, None);
    }

    /// An ABSENT key reads identically to an explicit null (both UNKNOWN), and
    /// a partial payload never fabricates tenant/kind the way the handoff
    /// payload read defaults them.
    #[test]
    fn absent_optional_keys_are_none_not_defaults() {
        let device = Uuid::new_v4();
        let source = Uuid::new_v4();
        let channel = format!("qontinui.sessions.t.{device}.respawn_request");
        let frame = ws_envelope(
            &channel,
            json!({
                "source_session_id": source,
                "target_device_id": device,
            }),
        );
        let parsed = parse_respawn_push(&frame, device).expect("sparse payload parses");
        assert_eq!(parsed.tenant_id, None, "absent tenant is UNKNOWN, not nil");
        assert_eq!(parsed.session_kind, None);
        assert_eq!(parsed.source_device_id, None);
        assert_eq!(parsed.claude_code_session_id, None);
        assert_eq!(parsed.account, None);
    }

    /// A respawn with no Claude session id is REFUSED, not resumed against a
    /// fabricated id.
    #[test]
    fn missing_claude_session_id_refuses_the_respawn() {
        let pending = PendingRespawn {
            source_session_id: Uuid::new_v4(),
            target_device_id: Uuid::new_v4(),
            tenant_id: None,
            session_kind: None,
            source_device_id: None,
            source_state: Some("closed".to_string()),
            claude_code_session_id: None,
            account: None,
            initial_prompt: None,
        };
        // Reproduce step 1 of `materialize` without the managed-state world.
        let err = pending
            .claude_code_session_id
            .ok_or(RespawnError::NoClaudeSession(pending.source_session_id))
            .map(|id| id.to_string())
            .unwrap_err();
        assert!(matches!(err, RespawnError::NoClaudeSession(_)), "{err}");
        assert!(err.to_string().contains("UNKNOWN"), "{err}");
    }

    #[test]
    fn respawn_list_response_defaults_empty() {
        // Coord may return only {count: 0}; the default-empty attr keeps that
        // from being a parse error.
        let r: RespawnListResponse = serde_json::from_value(json!({ "count": 0 })).unwrap();
        assert!(r.respawns.is_empty());
    }

    #[test]
    fn respawn_list_response_parses_coord_envelope() {
        let source = Uuid::new_v4();
        let device = Uuid::new_v4();
        let r: RespawnListResponse = serde_json::from_value(json!({
            "respawns": [{
                "source_session_id": source,
                "target_device_id": device,
                "tenant_id": Uuid::new_v4(),
                "session_kind": "terminal_claude",
                "source_device_id": Uuid::new_v4(),
                "source_state": "closed",
                "claude_code_session_id": serde_json::Value::Null,
                "account": serde_json::Value::Null,
                "initial_prompt": serde_json::Value::Null,
                "requested_at": "2026-08-29T12:00:00Z",
            }],
            "count": 1,
        }))
        .unwrap();
        assert_eq!(r.respawns.len(), 1);
        assert_eq!(r.respawns[0].source_session_id, source);
        assert_eq!(r.respawns[0].claude_code_session_id, None);
        assert_eq!(r.respawns[0].account, None);
    }

    // -----------------------------------------------------------------------
    // 🔒 The fail-loud pin
    // -----------------------------------------------------------------------

    /// An unresolvable pin FAILS. It must not fall through to rotation, and
    /// the error must name the requested account so the operator can see which
    /// pin was refused.
    #[test]
    fn unresolvable_pin_fails_loud_and_never_rotates() {
        let err = crate::agent_runtime::resolve_spawn_account_with(
            Some(".claude-not-on-this-box"),
            |req| {
                Err(crate::ai_provider::AccountSelectError::NotInRoster {
                    requested: req.to_string(),
                    roster: vec!["hotmail".to_string(), "gmail".to_string()],
                })
            },
        )
        .map_err(|e| RespawnError::AccountPin(format!("{e:#}")))
        .unwrap_err();

        assert!(matches!(err, RespawnError::AccountPin(_)), "{err}");
        let msg = err.to_string();
        assert!(msg.contains(".claude-not-on-this-box"), "{msg}");
        assert!(
            msg.contains("refusing to fall back to account rotation"),
            "the refusal must say it is NOT rotating: {msg}"
        );
    }

    /// A roster account with no live credentials is the OTHER unresolvable
    /// case, and it fails the same way — not a quiet demotion to a logged-in
    /// sibling.
    #[test]
    fn logged_out_pin_fails_loud_too() {
        let err = crate::agent_runtime::resolve_spawn_account_with(Some("gmail"), |_| {
            Err(crate::ai_provider::AccountSelectError::NotLoggedIn {
                config_dir: "C:/claude/.claude-gmail".to_string(),
            })
        })
        .map_err(|e| RespawnError::AccountPin(format!("{e:#}")))
        .unwrap_err();
        assert!(matches!(err, RespawnError::AccountPin(_)), "{err}");
        assert!(err.to_string().contains("logged out"), "{err}");
    }

    /// A resolvable pin yields THAT account's config dir — the value that
    /// becomes `capture_hint.config_dir`, i.e. both the PTY's
    /// `CLAUDE_CONFIG_DIR` and the durable restore record's account.
    #[test]
    fn resolvable_pin_yields_the_pinned_config_dir() {
        let resolved = crate::agent_runtime::resolve_spawn_account_with(Some("gmail"), |_| {
            Ok(crate::ai_provider::ResolvedAccount {
                config_dir: "C:/claude/.claude-gmail".to_string(),
                account_name: "gmail".to_string(),
                cooldown_remaining_secs: None,
            })
        })
        .unwrap()
        .expect("a pin resolves to Some");
        assert_eq!(resolved.config_dir, "C:/claude/.claude-gmail");
    }

    /// No pin ⇒ `Ok(None)` ⇒ this runner's own rotation default applies,
    /// unchanged. A blank label is absence (it names no account), not a wrong
    /// name — the shipped seam's own reading, inherited verbatim.
    #[test]
    fn absent_or_blank_pin_is_absence_not_a_failure() {
        for pin in [None, Some(""), Some("   ")] {
            let resolved = crate::agent_runtime::resolve_spawn_account_with(pin, |_| {
                panic!("resolver must not be consulted for an absent pin")
            })
            .unwrap();
            assert!(resolved.is_none(), "pin {pin:?} must read as absence");
        }
    }

    /// **A respawn with no pin draws, and holds its draw.** It used to return
    /// the raw shared `RESOLVED_CONFIG_DIR` — whichever sibling picked last,
    /// with no credential check. Now it takes a fresh pick of its own and
    /// resolves it through the one resolver, so a sibling's draw landing in
    /// the global between the pick and the resolution does not move it.
    #[test]
    fn an_unpinned_respawn_takes_its_own_pick_not_the_global() {
        let _amb = crate::test_env::isolated_ambient();
        let _fleet = crate::mcp::fleet_policy_poller::pin_account_selection_for_test(Some(
            crate::settings::AccountSelectionMode::WeightedRandom,
        ));
        let (_mine_guard, mine) =
            crate::ai_provider::config::test_support::dir_with_live_credentials();
        let (_sibling_guard, sibling) =
            crate::ai_provider::config::test_support::dir_with_live_credentials();
        let _restore = crate::ai_provider::config::ResolvedConfigDirRestore::capture();

        let drawn = mine.clone();
        let dir = super::resolve_target_config_dir_with(None, move || {
            crate::ai_provider::set_resolved_config_dir(Some(drawn.clone()));
            crate::ai_provider::set_resolved_config_dir(Some(sibling));
            Some(drawn)
        })
        .unwrap();
        assert_eq!(dir, mine);
    }

    // -----------------------------------------------------------------------
    // The do-not-close-the-source divergence
    // -----------------------------------------------------------------------

    /// Handoff's step 6 closes the source
    /// (`POST /sessions/:id/handoff/complete`). A respawn must NOT: the source
    /// is already `closed`, and coord's `post_respawn` issues no `UPDATE`
    /// against `coord.sessions` either. This is a source guard — a future edit
    /// that adds a close here trips it.
    #[test]
    fn respawn_module_never_closes_the_source() {
        let src = include_str!("respawn.rs");
        // Scan the PRODUCTION half only: everything before the test module.
        // (This very test names the forbidden strings, so including it would
        // trip the guard on itself.)
        let production = src
            .split("#[cfg(test)]")
            .next()
            .expect("the module has a production half");
        // Ignore the doc/comment prose that explains the divergence; look only
        // at what the module could actually EXECUTE.
        let code: String = production
            .lines()
            .filter(|l| {
                let t = l.trim_start();
                !t.starts_with("//") && !t.starts_with("///") && !t.starts_with("//!")
            })
            .collect::<Vec<_>>()
            .join("\n");
        for forbidden in [
            "close_source",
            "http.delete",
            ".delete(",
            "DELETE",
            "handoff/complete",
        ] {
            assert!(
                !code.contains(forbidden),
                "the respawn arm must never close its source, but the module's code \
                 contains {forbidden:?}"
            );
        }
    }

    /// The source's reported state is carried through as information, and a
    /// `closed` source is the NORMAL case rather than a reason to bail — the
    /// catch-up route exists precisely because coord's handoff read filters
    /// `state <> 'closed'`.
    #[test]
    fn a_closed_source_is_the_normal_case() {
        let device = Uuid::new_v4();
        let tenant = Uuid::new_v4();
        let channel = format!("qontinui.sessions.{tenant}.{device}.respawn_request");
        let frame = ws_envelope(
            &channel,
            respawn_payload(Uuid::new_v4(), device, tenant, Some(Uuid::new_v4()), None),
        );
        let parsed = parse_respawn_push(&frame, device).unwrap();
        assert_eq!(parsed.source_state.as_deref(), Some("closed"));
    }

    // -----------------------------------------------------------------------
    // Transcript materialization helpers
    // -----------------------------------------------------------------------

    /// Plan `2026-11-10-migration-holds-for-missing-claude-cli` Phase 5: a
    /// received respawn whose CLI never launched gives its cap slot back
    /// (literal `cap_left`); one whose CLI launched and then died keeps it.
    #[test]
    fn a_received_respawn_that_never_launched_returns_its_cap_slot() {
        use crate::terminal::account_migration::{
            migration_cap_left, migration_cap_permits, MIGRATION_CAP,
        };
        use crate::terminal::respawn_launch::FirstSpawnError;
        use crate::terminal::respawn_liveness::RespawnOutcome;
        let died = |all_launch_failures| RespawnOutcome::Died {
            exit_code: Some(1),
            attempts: 3,
            retry_spawn_error: None,
            all_launch_failures,
        };
        let stamp = 1_790_000_000_000i64;
        for (i, (outcome, cap_left)) in [
            (died(true), MIGRATION_CAP),
            (
                RespawnOutcome::NotSpawned(FirstSpawnError::Spawn("exec failed".into())),
                MIGRATION_CAP,
            ),
            (died(false), MIGRATION_CAP - 1),
        ]
        .into_iter()
        .enumerate()
        {
            let sid = format!("cap-refund-receiver-{i}");
            assert!(
                migration_cap_permits(&sid, stamp),
                "the receiver takes a slot"
            );
            assert!(settle_respawn(Uuid::nil(), &sid, stamp, outcome).is_err());
            assert_eq!(migration_cap_left(&sid, stamp + 10), cap_left, "case {i}");
        }
    }

    /// Review A9: a slot the receiver took is given back when it never
    /// reaches the respawn (an early `?` — no app handle, no managed state),
    /// and kept once handed on to the respawn.
    #[test]
    fn a_cap_slot_dropped_before_the_respawn_is_given_back() {
        use crate::terminal::account_migration::{
            migration_cap_left, migration_cap_permits, CapSlot, MIGRATION_CAP,
        };
        let stamp = 1_791_000_000_000i64;
        let early = "cap-slot-receiver-early-exit";
        assert!(migration_cap_permits(early, stamp));
        let exit_early = || -> Result<(), RespawnError> {
            let _slot = CapSlot::new(early, stamp);
            Err(RespawnError::NoAppHandle)
        };
        assert!(exit_early().is_err());
        assert_eq!(migration_cap_left(early, stamp + 10), MIGRATION_CAP);

        let launched = "cap-slot-receiver-launched";
        assert!(migration_cap_permits(launched, stamp));
        assert_eq!(CapSlot::new(launched, stamp).launch(), stamp);
        assert_eq!(migration_cap_left(launched, stamp + 10), MIGRATION_CAP - 1);
    }

    /// The receiver reports a respawn whose every attempt died as a failure —
    /// never success — and says it is not retried (review finding 2: coord's
    /// materialized-child filter counts the dead attempts).
    #[test]
    fn the_receiver_reports_failure_on_died() {
        use crate::terminal::respawn_liveness::RespawnOutcome;
        let err = proven_terminal(
            Uuid::nil(),
            RespawnOutcome::Died {
                exit_code: Some(127),
                attempts: 3,
                retry_spawn_error: None,
                all_launch_failures: false,
            },
        )
        .unwrap_err();
        assert!(matches!(err, RespawnError::Died(_)), "{err:?}");
        let msg = err.to_string();
        assert!(
            msg.starts_with("respawn-died: exit 127 after 3 attempts"),
            "{msg}"
        );
        assert!(
            msg.contains("not retried") && msg.contains("re-issue"),
            "a died respawn must not claim it stays pending: {msg}"
        );
        let msg = proven_terminal(
            Uuid::nil(),
            RespawnOutcome::Died {
                exit_code: Some(127),
                attempts: 3,
                retry_spawn_error: Some("claude not found".into()),
                all_launch_failures: false,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(
            msg.starts_with(
                "respawn-died: exit 127 after 3 attempts; last retry could not spawn: claude not found"
            ),
            "{msg}"
        );
        assert!(matches!(
            proven_terminal(
                Uuid::nil(),
                RespawnOutcome::NotSpawned(
                    crate::terminal::respawn_launch::FirstSpawnError::Spawn("x".into())
                )
            ),
            Err(RespawnError::Spawn(_))
        ));
        // A running-but-unpainted pane holds the session: reported Ok, so the
        // catch-up does not spawn a second CLI beside it.
        assert_eq!(
            proven_terminal(
                Uuid::nil(),
                RespawnOutcome::Unconfirmed {
                    terminal_id: "t-u".into()
                }
            )
            .ok()
            .as_deref(),
            Some("t-u")
        );
        assert!(matches!(
            proven_terminal(Uuid::nil(), RespawnOutcome::ClosedByUser { attempts: 1 }),
            Err(RespawnError::ClosedByUser)
        ));
        assert_eq!(
            proven_terminal(
                Uuid::nil(),
                RespawnOutcome::Alive {
                    terminal_id: "t".into(),
                    attempts: 1
                }
            )
            .unwrap(),
            "t"
        );
    }

    #[test]
    fn transcript_bytes_concatenates_chunks_in_order() {
        let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s.as_bytes());
        let body = json!({
            "session_id": Uuid::nil(),
            "tier": "warm",
            "stream": "transcript",
            "chunks": [
                {"chunk_offset": 0, "payload_b64": b64("{\"type\":\"user\"}\n")},
                {"chunk_offset": 1, "payload_b64": b64("{\"type\":\"assistant\"}\n")},
                // An undecodable chunk is skipped, not fatal.
                {"chunk_offset": 2, "payload_b64": "!!!not base64!!!"},
            ],
            "count": 3,
        });
        let bytes = transcript_bytes_from_output_body(&body);
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "{\"type\":\"user\"}\n{\"type\":\"assistant\"}\n"
        );
    }

    #[test]
    fn transcript_bytes_empty_when_coord_serves_no_chunks() {
        assert!(transcript_bytes_from_output_body(&json!({"chunks": [], "count": 0})).is_empty());
        assert!(transcript_bytes_from_output_body(&json!({"count": 0})).is_empty());
        assert!(transcript_bytes_from_output_body(&json!({"error": "x"})).is_empty());
    }

    /// No local dir holds the transcript ⇒ `false` (the caller then tries
    /// coord), never a fabricated empty file at the destination.
    #[test]
    fn local_transcript_materialization_reports_absence_without_writing() {
        let tmp = std::env::temp_dir().join(format!(
            "qontinui-respawn-absent-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let dst = tmp.join(".claude-target");
        let found = materialize_transcript_locally(
            dst.to_str().unwrap(),
            "D:\\qontinui-root",
            "11111111-2222-3333-4444-555555555555",
        )
        .unwrap();
        assert!(!found);
        assert!(
            !dst.exists(),
            "absence must not leave an empty destination behind"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A transcript already present in the TARGET account's dir is enough —
    /// the copy is skipped and the respawn proceeds.
    #[test]
    fn local_transcript_already_in_target_is_accepted() {
        let tmp = std::env::temp_dir().join(format!(
            "qontinui-respawn-present-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let dst_cfg = tmp.join(".claude-target");
        let working_dir = "D:\\qontinui-root";
        let sid = "22222222-3333-4444-5555-666666666666";
        let path = crate::terminal::transcript::session_transcript_path(&dst_cfg, working_dir, sid);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"{\"type\":\"user\"}\n").unwrap();

        assert!(
            materialize_transcript_locally(dst_cfg.to_str().unwrap(), working_dir, sid).unwrap()
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Lay out `<cfg>/projects/<slug>/<sid>.jsonl` (with `main` bytes) plus
    /// `<sid>/` files given as `(relative path, bytes)`.
    fn seed_holder(
        cfg: &std::path::Path,
        working_dir: &str,
        sid: &str,
        main: &[u8],
        files: &[(&str, &[u8])],
    ) {
        let main_path = crate::terminal::transcript::session_transcript_path(cfg, working_dir, sid);
        std::fs::create_dir_all(main_path.parent().unwrap()).unwrap();
        std::fs::write(&main_path, main).unwrap();
        for (rel, bytes) in files {
            let path = main_path.parent().unwrap().join(sid).join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
    }

    /// Two holders, each with part of `<sid>/subagents/`, plus a target that
    /// already has the main transcript: the target ends with the UNION, i.e.
    /// neither the early "target already has it" return nor a stop after the
    /// first holder survives.
    #[test]
    fn local_materialization_carries_the_union_of_every_holder_even_into_a_present_target() {
        let tmp = std::env::temp_dir().join(format!(
            "qontinui-respawn-union-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let working_dir = "D:\\qontinui-root";
        let sid = "33333333-4444-5555-6666-777777777777";
        let (target, a, b) = (
            tmp.join(".claude-t"),
            tmp.join(".claude-a"),
            tmp.join(".claude-b"),
        );
        seed_holder(&target, working_dir, sid, b"{}\n{}\n{}\n", &[]);
        seed_holder(
            &a,
            working_dir,
            sid,
            b"{}\n",
            &[("subagents/agent-a.jsonl", b"a\n")],
        );
        seed_holder(
            &b,
            working_dir,
            sid,
            b"{}\n{}\n",
            &[("subagents/agent-b.jsonl", b"b\n")],
        );
        let candidates = [
            a.to_str().unwrap().to_string(),
            b.to_str().unwrap().to_string(),
        ];

        assert!(materialize_from(target.to_str().unwrap(), &candidates, working_dir, sid).unwrap());
        let sub = crate::terminal::transcript::session_transcript_path(&target, working_dir, sid)
            .parent()
            .unwrap()
            .join(sid)
            .join("subagents");
        assert!(
            sub.join("agent-a.jsonl").exists(),
            "first holder's subagents carried"
        );
        assert!(
            sub.join("agent-b.jsonl").exists(),
            "second holder's subagents carried"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A target that already holds `<sid>.jsonl` keeps it byte-for-byte even
    /// when a holder's copy is a LARGER append-only extension of it (the
    /// early-return rule), while that holder's `<sid>/` is still carried.
    #[test]
    fn local_materialization_keeps_a_present_target_transcript() {
        let tmp = std::env::temp_dir().join(format!(
            "qontinui-respawn-keep-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let working_dir = "D:\\qontinui-root";
        let sid = "55555555-6666-7777-8888-999999999999";
        let (target, holder) = (tmp.join(".claude-t"), tmp.join(".claude-h"));
        seed_holder(&target, working_dir, sid, b"{}\n", &[]);
        seed_holder(
            &holder,
            working_dir,
            sid,
            b"{}\n{\"more\":1}\n",
            &[("subagents/agent-h.jsonl", b"h\n")],
        );

        assert!(materialize_from(
            target.to_str().unwrap(),
            &[holder.to_str().unwrap().to_string()],
            working_dir,
            sid
        )
        .unwrap());
        let main = crate::terminal::transcript::session_transcript_path(&target, working_dir, sid);
        assert_eq!(
            std::fs::read(&main).unwrap(),
            b"{}\n",
            "the target's own transcript is kept, not replaced by a holder's"
        );
        assert!(
            main.parent()
                .unwrap()
                .join(sid)
                .join("subagents")
                .join("agent-h.jsonl")
                .is_file(),
            "the side-car carry still runs into a present target"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A holder that cannot be copied (its `<sid>.jsonl` is a directory) does
    /// not end the walk: the next holder still supplies the transcript. Only
    /// when NO holder succeeds is it an error.
    #[test]
    fn local_materialization_tries_every_holder_before_failing() {
        let tmp = std::env::temp_dir().join(format!(
            "qontinui-respawn-badholder-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let working_dir = "D:\\qontinui-root";
        let sid = "44444444-5555-6666-7777-888888888888";
        let (target, bad, good) = (
            tmp.join(".claude-t"),
            tmp.join(".claude-bad"),
            tmp.join(".claude-good"),
        );
        let bad_main = crate::terminal::transcript::session_transcript_path(&bad, working_dir, sid);
        std::fs::create_dir_all(&bad_main).unwrap(); // a DIRECTORY named <sid>.jsonl
        seed_holder(&good, working_dir, sid, b"{}\n", &[]);
        let bad_s = bad.to_str().unwrap().to_string();

        assert!(materialize_from(
            target.to_str().unwrap(),
            &[bad_s.clone(), good.to_str().unwrap().to_string()],
            working_dir,
            sid
        )
        .unwrap());
        assert!(
            crate::terminal::transcript::session_transcript_path(&target, working_dir, sid)
                .is_file()
        );

        let lone_target = tmp.join(".claude-lone");
        assert!(
            matches!(
                materialize_from(lone_target.to_str().unwrap(), &[bad_s], working_dir, sid),
                Err(RespawnError::Transcript(_))
            ),
            "every holder failing is an error, never a silent absence"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A stat that FAILS is not absence. The target's presence unreadable:
    /// the call fails before anything is carried — `exists()` would have read
    /// it as absent and extended the target from the holder instead of
    /// keeping it. A holder's presence unreadable: that holder is skipped and
    /// its error kept, so it is an error when no other holder supplies the
    /// transcript, and harmless when one does.
    ///
    /// Injected rather than real: a portable, non-`NotFound` stat failure is
    /// not reliably producible on both Windows and Linux test boxes.
    ///
    /// Mutation check: `stat(..).unwrap_or(false)` for the target, or
    /// `Err(_) => continue` without recording, each fail an assertion.
    #[test]
    fn a_failed_stat_is_an_error_not_an_absent_transcript() {
        let tmp = std::env::temp_dir().join(format!(
            "qontinui-respawn-stat-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let working_dir = "D:\\qontinui-root";
        let sid = "66666666-7777-8888-9999-aaaaaaaaaaaa";
        let (target, holder, good) = (
            tmp.join(".claude-t"),
            tmp.join(".claude-h"),
            tmp.join(".claude-g"),
        );
        seed_holder(&holder, working_dir, sid, b"{}\n", &[]);
        seed_holder(&good, working_dir, sid, b"{}\n", &[]);
        let target_main =
            crate::terminal::transcript::session_transcript_path(&target, working_dir, sid);
        let holder_main =
            crate::terminal::transcript::session_transcript_path(&holder, working_dir, sid);
        let denied = |bad: std::path::PathBuf| {
            move |p: &std::path::Path| {
                if p == bad {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                } else {
                    p.try_exists()
                }
            }
        };
        let holder_s = holder.to_str().unwrap().to_string();

        let got = materialize_from_with(
            target.to_str().unwrap(),
            std::slice::from_ref(&holder_s),
            working_dir,
            sid,
            denied(target_main.clone()),
        );
        assert!(
            matches!(&got, Err(RespawnError::Transcript(m)) if m.contains("stat of the target transcript")),
            "an unreadable target is an error, got {got:?}"
        );
        assert!(
            !target_main.exists(),
            "nothing is carried into a target whose presence is unknown"
        );

        let got = materialize_from_with(
            target.to_str().unwrap(),
            std::slice::from_ref(&holder_s),
            working_dir,
            sid,
            denied(holder_main.clone()),
        );
        assert!(
            matches!(&got, Err(RespawnError::Transcript(m)) if m.contains("stat of the holder transcript")),
            "the only holder unreadable is an error, never a silent absence, got {got:?}"
        );
        assert!(!target_main.exists());

        assert!(materialize_from_with(
            target.to_str().unwrap(),
            &[holder_s, good.to_str().unwrap().to_string()],
            working_dir,
            sid,
            denied(holder_main),
        )
        .unwrap());
        assert!(target_main.is_file(), "the next holder supplies it");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Round-11 S2: the target listed among the holders under another
    /// spelling is skipped like the exact spelling — it is never stat'ed or
    /// carried from as if it were a second account.
    ///
    /// Mutation check: comparing `src == config_dir` again stats the
    /// respelled target as a holder and fails the count.
    #[test]
    fn the_target_respelled_among_the_holders_is_not_a_holder() {
        let tmp = std::env::temp_dir().join(format!(
            "qontinui-respawn-self-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let working_dir = "D:/qontinui-root";
        let sid = "77777777-8888-9999-aaaa-bbbbbbbbbbbb";
        let target = tmp.join(".claude-t");
        seed_holder(&target, working_dir, sid, b"{}\n", &[]);
        let respelled = format!("{}/", target.join(".").display());
        let stats = std::cell::Cell::new(0_u32);
        let found = materialize_from_with(
            target.to_str().unwrap(),
            &[respelled],
            working_dir,
            sid,
            |p: &std::path::Path| {
                stats.set(stats.get() + 1);
                p.try_exists()
            },
        )
        .unwrap();
        assert!(found);
        assert_eq!(stats.get(), 1, "only the target's own presence is probed");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // -----------------------------------------------------------------------
    // Working-dir resolution
    // -----------------------------------------------------------------------

    #[test]
    fn working_dir_prefers_the_local_record_then_the_coord_repo() {
        // Nothing local, no coord repo ⇒ UNKNOWN.
        assert_eq!(resolve_working_dir(None, None), None);
        // Blank coord repo is still UNKNOWN, not an empty cwd.
        assert_eq!(resolve_working_dir(None, Some("   ")), None);
        // Coord repo alone.
        assert_eq!(
            resolve_working_dir(None, Some("D:/repo")).as_deref(),
            Some("D:/repo")
        );

        // A local record wins — it is authoritative for where the transcript
        // actually sits on this box.
        let rec = local_record("sess-x", "D:/local-checkout");
        assert_eq!(
            resolve_working_dir(Some(&rec), Some("D:/repo")).as_deref(),
            Some("D:/local-checkout")
        );

        // A local record with a blank working dir falls back rather than
        // handing the PTY an empty cwd.
        let mut blank = local_record("sess-x", "   ");
        blank.working_dir = Some(String::new());
        assert_eq!(
            resolve_working_dir(Some(&blank), Some("D:/repo")).as_deref(),
            Some("D:/repo")
        );

        // …and the record round-trips through the real store unchanged, so the
        // resolver is reading the shape the store actually persists.
        let dir = tempfile::tempdir().unwrap();
        let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
        store.record_open(local_record("sess-x", "D:/local-checkout"));
        let stored = store.get("sess-x").expect("record round-trips");
        assert_eq!(
            resolve_working_dir(Some(&stored), None).as_deref(),
            Some("D:/local-checkout")
        );
    }

    // -----------------------------------------------------------------------
    // Review finding 3: materialize runs off the /ws read loop
    // -----------------------------------------------------------------------

    /// `spawn_tracked` returns before the (minutes-long) materialize finishes,
    /// refuses a second task for the same source while the first runs, and
    /// frees the source when it ends.
    #[tokio::test]
    async fn a_respawn_materialize_runs_on_its_own_task_and_never_twice_at_once() {
        let running = Arc::new(RunningRespawns::default());
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_RESPAWNS));
        let source = Uuid::from_u128(7);
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let f = Arc::clone(&finished);
        let started = spawn_tracked(&running, &permits, source, async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            f.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(started);
        assert!(
            !finished.load(std::sync::atomic::Ordering::SeqCst),
            "the caller (the /ws read loop) is not made to wait for the materialize"
        );
        assert!(
            !spawn_tracked(&running, &permits, source, async {}),
            "a push + catch-up double delivery starts no second task"
        );
        for _ in 0..100 {
            if running.0.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
        assert!(
            running.0.lock().unwrap().is_empty(),
            "the source is released"
        );
        assert!(spawn_tracked(&running, &permits, source, async {}));
    }

    #[tokio::test]
    async fn concurrent_respawn_materializes_are_bounded() {
        let running = Arc::new(RunningRespawns::default());
        let permits = Arc::new(tokio::sync::Semaphore::new(2));
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for i in 0..6u128 {
            let (a, p) = (Arc::clone(&active), Arc::clone(&peak));
            assert!(spawn_tracked(
                &running,
                &permits,
                Uuid::from_u128(100 + i),
                async move {
                    let now = a.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    p.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    a.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                }
            ));
        }
        for _ in 0..200 {
            if running.0.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(running.0.lock().unwrap().is_empty());
        assert_eq!(peak.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// Round 2, finding 4b: the push and catch-up WIRING hand the materialize
    /// to its own task — both return while it is still running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn push_and_catch_up_delivery_never_wait_for_the_materialize() {
        let device = Uuid::from_u128(0xd1);
        let pending = |n: u128| -> PendingRespawn {
            serde_json::from_value(json!({
                "source_session_id": Uuid::from_u128(n),
                "target_device_id": device,
            }))
            .unwrap()
        };
        let slow = |done: Arc<std::sync::atomic::AtomicUsize>| {
            move |_r: PendingRespawn| {
                let done = Arc::clone(&done);
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        };
        let running = Arc::new(RunningRespawns::default());
        let permits = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_RESPAWNS));

        let done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let frame = json!({
            "channel": format!("qontinui.sessions.t.{device}.respawn_request"),
            "payload": serde_json::to_string(&json!({
                "source_session_id": Uuid::from_u128(1),
                "target_device_id": device,
            })).unwrap(),
        })
        .to_string();
        handle_push_frame_with(&running, &permits, device, &frame, slow(Arc::clone(&done)));
        assert_eq!(
            running.0.lock().unwrap().len(),
            1,
            "the push started a task"
        );
        assert_eq!(
            done.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the push wiring returned before the materialize finished"
        );

        replay_pending_with(
            &running,
            &permits,
            vec![pending(2), pending(3)],
            slow(Arc::clone(&done)),
        );
        assert_eq!(running.0.lock().unwrap().len(), 3);
        assert_eq!(
            done.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the catch-up wiring returned before any materialize finished"
        );
        for _ in 0..100 {
            if done.load(std::sync::atomic::Ordering::SeqCst) == 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(done.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// #3053: `materialize` waits out a runner-owned CLI install before its
    /// step-0 drain check and every step after it. A respawn with no Claude
    /// session id would otherwise be refused at step 1 at once (or deferred at
    /// step 0 by a drain); with the global in-progress flag held it is still
    /// pending, and once the install "ends" it returns that refusal. Deleting
    /// the `await_cli_update_quiescent().await` line at the top of
    /// [`materialize`] makes the first assertion fail.
    #[tokio::test]
    async fn materialize_waits_out_a_running_cli_install_before_step_zero() {
        let fx = crate::commands::terminal::coord_wiring::test_support::registry();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(
            SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap(),
        );
        let http = qontinui_runner_lib::outbound_net::client();
        let pending = PendingRespawn {
            source_session_id: Uuid::new_v4(),
            target_device_id: Uuid::new_v4(),
            tenant_id: None,
            session_kind: None,
            source_device_id: None,
            source_state: Some("closed".to_string()),
            claude_code_session_id: None,
            account: None,
            initial_prompt: None,
        };

        let mut install = crate::claude_cli_update::hold_global_flag_for_test();
        let run = materialize(&fx.registry, &store, &http, "http://127.0.0.1:1", &pending);
        tokio::pin!(run);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut run)
                .await
                .is_err(),
            "materialize ran its steps while a runner CLI install was running"
        );
        install.release();
        let res = tokio::time::timeout(std::time::Duration::from_secs(30), &mut run)
            .await
            .expect("materialize completes once the install ends");
        assert!(
            matches!(
                res,
                Err(RespawnError::NoClaudeSession(_)) | Err(RespawnError::DeferredByDrain(_))
            ),
            "{res:?}"
        );
    }
}

/// Which tier's transcript a respawn resumes from.
#[cfg(test)]
mod transcript_tier_tests {
    use super::*;
    use base64::Engine as _;
    use std::collections::HashMap;

    /// A tier whose read answers 500.
    const BROKEN: &str = "BROKEN";

    /// A coord that answers each tier from `(warm, cold)`; `None` is the 503 an
    /// unconfigured cold tier gives.
    async fn serve(warm: Option<&'static str>, cold: Option<&'static str>) -> String {
        use axum::extract::Query;
        use axum::http::StatusCode;
        let app = axum::Router::new().route(
            "/sessions/{id}/output",
            axum::routing::get(move |Query(q): Query<HashMap<String, String>>| async move {
                let body = match q.get("tier").map(String::as_str) {
                    Some("warm") => warm,
                    Some("cold") => cold,
                    other => panic!("unexpected tier {other:?}"),
                };
                match body {
                    None => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(serde_json::json!({"error": "cold_tier_not_configured"})),
                    ),
                    Some(BROKEN) => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({})),
                    ),
                    Some(text) => {
                        let chunks: Vec<_> = (!text.is_empty())
                            .then(|| {
                                serde_json::json!({
                                    "chunk_offset": 0,
                                    "payload_b64":
                                        base64::engine::general_purpose::STANDARD.encode(text),
                                })
                            })
                            .into_iter()
                            .collect();
                        (
                            StatusCode::OK,
                            axum::Json(serde_json::json!({ "chunks": chunks })),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        base
    }

    /// The transcript file a respawn writes, or `None` when it found none.
    async fn materialized(
        warm: Option<&'static str>,
        cold: Option<&'static str>,
    ) -> Result<Option<String>, RespawnError> {
        let _amb = crate::test_env::isolated_ambient();
        let base = serve(warm, cold).await;
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().to_str().unwrap();
        let sid = "33333333-3333-4333-8333-333333333333";
        let found = materialize_transcript_from_coord(
            &qontinui_runner_lib::outbound_net::client(),
            &base,
            Uuid::new_v4(),
            config_dir,
            "/work/dir",
            sid,
        )
        .await;
        let path =
            crate::terminal::transcript::session_transcript_path(dir.path(), "/work/dir", sid);
        let text = std::fs::read_to_string(path).ok();
        assert_eq!(matches!(found, Ok(true)), text.is_some());
        found.map(|_| text)
    }

    async fn resumed(warm: Option<&'static str>, cold: Option<&'static str>) -> Option<String> {
        materialized(warm, cold).await.unwrap()
    }

    #[tokio::test]
    async fn a_revived_session_resumes_from_its_archive_not_its_short_warm_window() {
        let got = resumed(Some("new\n"), Some("old\nolder\nnew\n")).await;
        assert_eq!(got.as_deref(), Some("old\nolder\nnew\n"));
    }

    #[tokio::test]
    async fn turns_the_archive_does_not_hold_yet_are_kept() {
        let got = resumed(Some("newest\n"), Some("old\nolder\noldest\n")).await;
        assert_eq!(got.as_deref(), Some("old\nolder\noldest\nnewest\n"));
        // The two windows overlap: the shared lines are written once.
        let got = resumed(Some("b\nc\nd\n"), Some("a\nb\nc\n")).await;
        assert_eq!(got.as_deref(), Some("a\nb\nc\nd\n"));
    }

    #[test]
    fn tiers_that_overlap_by_more_than_the_anchor_share_those_bytes_once() {
        let line = |n: usize| format!("{{\"uuid\":\"{n:040}\"}}\n");
        let lines = |r: std::ops::Range<usize>| r.map(line).collect::<String>().into_bytes();
        // On a line boundary, and with both windows cut inside a line.
        assert_eq!(join_tiers(lines(0..6), lines(3..9)), lines(0..9));
        let all = lines(0..9);
        let joined = join_tiers(all[..300].to_vec(), all[170..].to_vec());
        assert_eq!(joined, all);
    }

    #[test]
    fn warm_that_continues_the_archives_last_line_keeps_the_line_whole() {
        let join = |cold: &str, warm: &str| {
            String::from_utf8(join_tiers(cold.into(), warm.into())).unwrap()
        };
        assert_eq!(
            join("{\"a\":1}\n{\"b\":", "22}\n"),
            "{\"a\":1}\n{\"b\":22}\n"
        );
        // The byte the two sides happen to share is not an overlap.
        assert_eq!(join("{\"b\":2", "2}\n"), "{\"b\":22}\n");
        // A cut line followed by a new record does not swallow the record.
        assert_eq!(
            join("{\"a\":1}\n{\"b\":", "{\"c\":3}\n"),
            "{\"a\":1}\n{\"b\":\n{\"c\":3}\n"
        );
    }

    #[tokio::test]
    async fn a_swept_session_resumes_from_its_archive() {
        let got = resumed(Some(""), Some("archived\n")).await;
        assert_eq!(got.as_deref(), Some("archived\n"));
    }

    #[tokio::test]
    async fn warm_is_used_when_it_holds_all_of_the_archive_or_there_is_none() {
        let got = resumed(Some("one\ntwo\n"), Some("one\n")).await;
        assert_eq!(got.as_deref(), Some("one\ntwo\n"));
        let got = resumed(Some("one\n"), None).await;
        assert_eq!(got.as_deref(), Some("one\n"));
    }

    #[tokio::test]
    async fn no_tier_holding_anything_writes_nothing() {
        assert_eq!(resumed(Some(""), None).await, None);
    }

    #[tokio::test]
    async fn a_tier_that_cannot_be_read_fails_the_respawn() {
        for (warm, cold, tier) in [("new\n", BROKEN, "cold"), (BROKEN, "old\n", "warm")] {
            let got = materialized(Some(warm), Some(cold)).await;
            assert!(
                matches!(&got, Err(RespawnError::Transcript(m)) if m.contains(tier)),
                "{got:?}"
            );
        }
    }
}

/// The transcript fetch reads a rejection's body to the end (lifecycle plan
/// Phase 85) — fails if that drain is removed.
#[cfg(test)]
mod drain_tests {
    use super::*;
    use crate::session::drain_probe::DrainProbe;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn transcript_fetch_rejection_reads_the_body() {
        let _amb = crate::test_env::isolated_ambient();
        let probe = DrainProbe::spawn(500).await;
        let got = fetch_transcript_tier(
            &qontinui_runner_lib::outbound_net::client(),
            &probe.base,
            Uuid::new_v4(),
            "warm",
        )
        .await;
        assert!(got.is_err());
        probe.assert_all_drained().await;
    }
}
