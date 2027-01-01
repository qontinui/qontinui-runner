//! Coord-driven Claude Code subprocess runtime
//! (Phase 4 of `2026-05-19-coordinator-production-readiness.md`).
//!
//! Per `feedback_no_anthropic_api`: NEVER use `api.anthropic.com` or
//! `ANTHROPIC_API_KEY`. This module spawns the operator's `claude` CLI
//! as a subprocess; the operator's existing Claude Code subscription
//! covers all token cost. The subprocess inherits whatever auth the
//! operator's `claude` install has.
//!
//! **Exception: an install that declares a model gateway.** The accepted
//! decision record `gateway-tenants-route-every-model-call-through-the-gateway`
//! (2026-10-10) supersedes the rule above for gateway tenants only. Their
//! spawned `claude` children run under the runner-owned gateway
//! `CLAUDE_CONFIG_DIR`, with `ANTHROPIC_BASE_URL` pointed at the gateway and the
//! key supplied by the operator's `apiKeyHelper`. Subscription accounts and
//! account rotation are off. The env is applied by the credential scrub this
//! module's spawn seam already calls last (`finalize_headless_child_env`); the
//! mechanism is [`crate::model_gateway`]. Every other install keeps the rule
//! unchanged.
//!
//! ## Flow
//!
//! 1. `spawn_runtime()` connects this runner to coord's `/ws` and
//!    subscribes to `events.agent.spawn_requested.<this_device_id>`.
//! 2. On a spawn-request event, parse the `LaunchPayload`. For each
//!    allocated worktree, `git worktree add <path> <branch>` from the
//!    repo's primary tree (resolved by `QONTINUI_ROOT/<repo>`).
//! 3. Spawn `claude` CLI as a tokio child in the first worktree.
//!    Pipe initial_prompt into stdin; capture stdout+stderr line-by-line.
//! 4. Append each line to a per-agent log file AND POST to
//!    `/agents/:agent_id/log` (Phase 5 endpoint).
//! 5. Heartbeat the claim every 30s via `/claims/heartbeat`.
//! 6. `spawn-complete` once the child has started; on subprocess exit, POST
//!    `spawn-failed` (non-zero, stopped, blocked) or `spawn-exited` (clean
//!    exit, see [`terminal_report`]). Restart up to 3× on crash.
//!
//! ## Identity
//!
//! Reads `~/.qontinui/machine.json` for `device_id` (the same source
//! `fleet::heartbeat_to_coord` uses). The WS subscription filter is
//! per-device so a multi-machine fleet doesn't broadcast every spawn
//! to every runner.
//!
//! ## Failure posture
//!
//! - WS disconnects: reconnect with capped exponential backoff
//!   (2s → 60s). The loop never panics; failures `warn!` and retry.
//! - Coord unreachable on log/lifecycle POST: queue locally to a per-
//!   agent file and flush on the next successful POST. The runner
//!   doesn't block on coord ingest.
//! - `claude` binary not on PATH: log + POST `spawn-failed` with a
//!   clear reason; do not restart.
//!
//! ## Phase-5 coordination
//!
//! `/agents/:id/log` is owned by Wave 1 Agent D (Phase 5). If their
//! endpoint isn't live yet, POSTs return 404 and the local queue grows
//! until flush succeeds. The local file is the source of truth; coord
//! ingest is the streaming surface.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{debug, error, info, warn};

use crate::claude_session::spawn_preconditions::{SpawnPreconditions, SpawnStalledBody};
/// The runner's connected-vs-isolated decision, imported (not re-wrapped) from
/// its single definition in `profiles`. Every coord surface in this module
/// no-ops when it is `None` (the runner is standalone).
use qontinui_runner_lib::profiles::connected_coord_base;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

use crate::capability_manifest::{self, ProvisionReport};

/// The launch decision coord stamps on a spawn frame (`launch_model` /
/// `launch_effort` / `launch_settings`) and how this runner applies it — plan
/// `2026-11-15-operator-sets-spawn-model-and-effort-per-spawn-type` D6.
mod launch_frame;
mod pending_launches;
// coord's spawn precedence on pulled rows, and the pass's merge by it (plan
// `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns` Phase 4).
mod precedence;
use launch_frame::{AppliedLaunch, LaunchFrame, LaunchSeam};
use precedence::{deserialize_lenient_precedence, Precedence};
// The ACP arm of the headless continuation (plan
// `2026-11-13-acp-client-lane-for-acp-native-clis`): request parsing, refusal,
// skill inlining and the continuation verdict live beside this file so the
// 23k-line runtime only carries the dispatch.
mod acp_continuation;
use acp_continuation::{deserialize_lenient_harness, HarnessRequest};
// What a runner that is stopping may still say about its continuations (plan
// `2027-01-01-a-stopping-runner-reports-living-gate-continuations-as-ended`).
mod stopping;

// =============================================================================
// Wire shapes (mirror of qontinui-coord/src/agents_spawn.rs)
// =============================================================================

/// Inbound launch payload. Mirrors `agents_spawn::LaunchPayload` in coord.
/// Kept in lockstep manually: coord is the canonical wire owner, runner
/// is a structural duplicate so this module compiles without a path-dep.
#[derive(Debug, Clone, Deserialize)]
pub struct LaunchPayload {
    pub agent_id: uuid::Uuid,
    #[serde(default)]
    pub agent_session_id: Option<uuid::Uuid>,
    pub target_device_id: uuid::Uuid,
    pub worktrees: Vec<AllocatedWorktree>,
    /// Agent credential carried IN THE FRAME — legacy, **scheduled for
    /// deletion**. Plan
    /// `2026-09-13-coord-publishes-agent-jwts-on-a-redis-channel-fronted-by-an-unauthenticated-ws-firehose`
    /// Phase 3: the runner now mints the agent token itself against coord's
    /// `POST /agents/:agent_id/credential` door ([`fetch_agent_credential`])
    /// and reads this field ONLY on the rollout-fallback arm of
    /// [`decide_agent_credential`], taken when coord predates that door (a
    /// bare 404). `#[serde(default)]` so a frame WITHOUT the field — the
    /// follow-up coord PR that stops publishing it — still parses. That
    /// follow-up deletes both fields, the fallback arm and this comment.
    #[serde(default)]
    pub jwt: String,
    /// See [`LaunchPayload::jwt`] — same lifecycle, deleted together.
    #[serde(default)]
    pub jwt_exp: i64,
    pub initial_prompt: String,
    pub claim_token: String,
    /// Work unit this spawn belongs to, under the post-rename key.
    ///
    /// Read it through [`LaunchPayload::work_unit_slug`], never directly —
    /// coord emits BOTH keys during the dual window and the accessor applies
    /// the precedence.
    ///
    /// The `_new` suffix exists only to free the `work_unit_slug` *identifier*
    /// for the accessor; the WIRE key is plain `work_unit_slug` via the
    /// `rename`. Dropping that rename makes the runner silently look for a
    /// `work_unit_slug_new` key coord never sends, so the new-key path goes
    /// dead while the legacy fallback keeps it looking healthy.
    #[serde(default, rename = "work_unit_slug")]
    pub work_unit_slug_new: Option<String>,
    /// The legacy key. **Two fields, deliberately NOT `#[serde(alias)]`.**
    ///
    /// An alias would make serde treat the two spellings as the SAME field, so
    /// a body carrying both would fail with `duplicate field`. That hard-fail
    /// is the right behaviour for a REQUEST coord receives (one caller sends
    /// one name; both is genuinely ambiguous — see coord's `SpawnRequest`),
    /// but it is exactly wrong here: this struct parses a payload coord
    /// *deliberately* dual-emits during the rename window, so an alias would
    /// reject every spawn from a renamed coord. Verified: coord's
    /// `LaunchPayload` serializes `{"plan_slug":…,"work_unit_slug":…}`, which
    /// an aliased field rejects with ``duplicate field `work_unit_slug` ``.
    #[serde(default)]
    pub plan_slug: Option<String>,
    #[serde(default)]
    pub plan_phase: Option<u32>,
    #[serde(default)]
    pub correlation_topic: Option<String>,
    /// Optional per-spawn Claude account pin
    /// (plan `2026-08-25-general-purpose-session-spawn-machine-account-prompt`
    /// Phase 3). The value is the account LABEL — the config-dir basename, the
    /// same identity the per-device account feed publishes — or, equivalently,
    /// a friendly name or a full roster `config_dir`; all three resolve
    /// through [`crate::ai_provider::resolve_requested_account`].
    ///
    /// `Some` OVERRIDES [`crate::settings::AccountSelectionMode`] for this
    /// spawn only (a per-child `CLAUDE_CONFIG_DIR`, never the machine-global
    /// `switch_claude_account` mutation — that would leak one spawn's choice
    /// into every other session on the box). `None` leaves today's least-usage
    /// rotation untouched.
    ///
    /// An unresolvable pin FAILS the spawn (see [`resolve_spawn_account_with`]);
    /// it never degrades to rotation, because a pinned account silently ignored
    /// is indistinguishable from one honoured.
    #[serde(default)]
    pub account: Option<String>,
    /// The launch decision coord resolved for this spawn (`launch_model`,
    /// `launch_effort`, `launch_settings`; plan
    /// `2026-11-15-operator-sets-spawn-model-and-effort-per-spawn-type` V5).
    /// Flattened so the three keys sit at the frame's top level, exactly where
    /// coord's `LaunchDecision` puts them; every key defaults, so a coord that
    /// stamps nothing parses unchanged. Read it through
    /// [`LaunchFrame::resolve`], which drops any value outside the vocabularies.
    #[serde(flatten)]
    pub launch: LaunchFrame,
    /// Same key and semantics as [`GateContinuationPayload::harness`], for the
    /// `/agents/spawn` door: `{"acp": "<agent id>"}` runs the spawn under an ACP
    /// agent.
    #[serde(default, deserialize_with = "deserialize_lenient_harness")]
    pub harness: Option<HarnessRequest>,
    /// coord's spawn precedence for this launch ([`precedence`]); absent from
    /// an older coord or when coord resolved nothing. Read only by the
    /// pending-list pass's merge: a live frame's order is coord's own.
    #[serde(default, deserialize_with = "deserialize_lenient_precedence")]
    pub precedence: Option<Precedence>,
}

impl LaunchPayload {
    /// The work-unit slug under either wire spelling, new key winning.
    ///
    /// Coord dual-emits `work_unit_slug` alongside the legacy `plan_slug` for
    /// one release; after it drops the legacy key this collapses to a plain
    /// read of `work_unit_slug_new` and the `plan_slug` field goes away.
    pub fn work_unit_slug(&self) -> Option<&str> {
        self.work_unit_slug_new
            .as_deref()
            .or(self.plan_slug.as_deref())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AllocatedWorktree {
    pub repo: String,
    pub branch: String,
    pub parent_sha: String,
    pub worktree_path: String,
    pub status: String,
    #[serde(default)]
    pub push_ref: Option<String>,
    /// D3 — coord's verdict on how fresh `parent_sha` is, flattened onto the
    /// row. Every field defaults, so a payload from an older coord reads
    /// `Unknown` / `None` — never `Fresh`.
    #[serde(flatten)]
    pub parent_sha_provenance: crate::agent_worktree::ParentShaProvenance,
}

/// How a gate continuation should be surfaced to the operator.
///
/// `terminal` is the default (per the plan's Decision 1) so that a coord
/// that does NOT yet forward the field — every coord on `origin/main` today —
/// deserializes to the operator-visible mode. A parallel coord phase adds the
/// field; this arm tolerates both its absence (→ `Terminal`) and its presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Presentation {
    /// Open a visible terminal session the operator can see and interact with.
    /// **P2 wires the real visible-terminal branch**; in THIS phase it logs a
    /// warning and falls through to the headless flow.
    #[default]
    Terminal,
    /// Run the `claude` CLI as a headless tokio child (today's behavior, used
    /// for fleet/CI continuations with no interactive surface).
    Headless,
}

/// Minimal gate-continuation spawn payload published by coord's
/// `spawn_continuation()` to `events.agent.spawn_requested.<device>`.
///
/// This is **deliberately NOT** the full agent-spawn [`LaunchPayload`]: coord's
/// gate engine owns the *intent* (which repos, what prompt, how to present it)
/// but NOT the device-local resources (worktrees, claim token, JWT). Those are
/// minted on the runner — `agent_id`, `worktrees`, `jwt`, `jwt_exp`, and
/// `claim_token` are absent here on purpose, and the handler acquires them
/// device-locally via [`crate::agent_worktree::isolated_edit::acquire`]
/// (Decision 6). A `source` of `"gate_continuation"` is the wire discriminator
/// that routes a frame into this arm instead of the `LaunchPayload` arm.
#[derive(Debug, Clone, Deserialize)]
pub struct GateContinuationPayload {
    pub target_device_id: uuid::Uuid,
    pub initial_prompt: String,
    #[serde(default)]
    pub repos: Vec<String>,
    /// Defaults to [`Presentation::Terminal`] when coord omits the field
    /// (every coord on `origin/main` today omits it).
    #[serde(default)]
    pub presentation: Presentation,
    /// Wire discriminator. Always `"gate_continuation"` for this shape; the
    /// arm only deserializes a frame here after confirming this value, so a
    /// foreign `source` never reaches this struct.
    #[serde(default)]
    pub source: String,
    /// The gate anchor that cleared (for logging / correlation).
    #[serde(default)]
    pub anchor_key: Option<String>,
    /// Lowercase sha256 hex of the normalized skill + args of the work this
    /// continuation carries (coord computes it; never of the hint). The
    /// duplicate-anchor guard keys on `(anchor_key, work_identity)` so two
    /// gates sharing a `(unit, phase)` anchor but carrying DIFFERENT work both
    /// spawn. Absent on a coord that predates it - that frame alone falls back
    /// to anchor-only dedup, and its deferral stamp says so
    /// ([`duplicate_anchor_stamp_reason`]).
    #[serde(default)]
    pub work_identity: Option<String>,
    /// Intent-derived display name coord stamps for this spawn (e.g.
    /// `post-merge-runner#1863`). Becomes `claude --name`, the tab title and the
    /// commit `Session-Name` trailer. Absent on a coord that predates it.
    #[serde(default)]
    pub session_name: Option<String>,
    /// The gate row's id. Used to (1) dedupe a continuation delivered by BOTH
    /// the WS fast-path and the poll backstop against the process-wide
    /// [`dispatched_gate_ids`] set, (2) POST the `continuation-consumed` ack so
    /// coord stops re-listing it, and (3) tell the spawned session WHICH gate to
    /// report its own work outcome against
    /// (`QONTINUI_GATE_ID`, see [`reportable_gate_id`]).
    ///
    /// **Both surfaces stamp it.** coord's single payload builder
    /// (`build_continuation_spawn_payload`) emits `"gate_id": correlation_id`
    /// unconditionally into the one payload that serves BOTH the live WS frame
    /// and the WS-gap replay pull. (An earlier version of this comment claimed
    /// the coord on `origin/main` did not stamp it on WS frames; that was a
    /// dated claim and is false — production gates carry
    /// `consumed_outcome: "spawned"`, which this runner can only write when it
    /// HAS a gate id, and those are written from the live WS path.)
    ///
    /// **Still `Option` on purpose, and the slot is OVERLOADED.** `correlation_id`
    /// is a real `coord.gates` row id for a gate clearance but a freshly-minted
    /// **`dispatch_id`** for a work-unit DAG dispatch, which has no `coord.gates`
    /// row at all. The discriminator is [`Self::dispatch_id`]: a unit dispatch
    /// carries it, a gate continuation never does. Anything that addresses a
    /// GATE off this field must go through [`reportable_gate_id`] rather than
    /// reading it raw.
    #[serde(default)]
    pub gate_id: Option<uuid::Uuid>,
    /// The work-unit DAG dispatch id (added by the coord work-unit scheduler).
    /// A *unit* dispatch reuses this same `source:"gate_continuation"` frame shape
    /// but carries NO `gate_id` — it is keyed on `dispatch_id` instead. Used to (1)
    /// dedupe a unit continuation delivered by BOTH the live WS frame and the
    /// `pending-unit-dispatches` poll backstop against the process-wide
    /// [`dispatched_dispatch_ids`] set, and (2) POST the
    /// `unit-dispatches/{dispatch_id}/consumed` ack so coord stops re-listing it.
    ///
    /// **Optional on purpose**: a gate continuation never carries this; a unit
    /// dispatch always does. When BOTH `gate_id` and `dispatch_id` are absent the
    /// frame falls into the legacy no-dedupe/no-ack branch (a coord on
    /// `origin/main` today). The unit pull surface ALWAYS supplies it; coord also
    /// stamps it on the live unit WS frame.
    #[serde(default)]
    pub dispatch_id: Option<uuid::Uuid>,
    /// Explicit instance target (E2E carve-out). When set, ONLY the runner
    /// instance whose `QONTINUI_INSTANCE_NAME` equals this value spawns the
    /// continuation. When ABSENT (the normal case, and every coord on
    /// `origin/main` today), the continuation is addressed to the PRIMARY
    /// (`instance::instance_name() == None`) — temp/named runners skip it. Coord
    /// passes this through verbatim like `presentation`/`anchor_key`. See
    /// [`continuation_addressed_to_self`] for the matching rule.
    #[serde(default)]
    pub target_instance_name: Option<String>,
    /// The dispatch-time brief coord assembles from what it already holds — the
    /// plan stem behind the work-unit link, the PR the gate predicate names,
    /// that PR's `block_reason_*` history, and live findings on the resulting
    /// resource keys (coord plan
    /// `2026-09-09-pr-fix-autodispatch-arms-into-a-thin-brief-a-fifo-queue-and-a-gate-that-cannot-be-re-armed`,
    /// Phase 1b). Reaches the spawned session through
    /// `compose_continuation_system_prompt` on the TERMINAL path and
    /// `compose_continuation_headless_prompt` on the HEADLESS one.
    ///
    /// **This field is the OTHER HALF of a two-repo seam, and without it the
    /// coord key is a silent no-op.** This struct has no
    /// `#[serde(deny_unknown_fields)]`, so serde discards every key it does not
    /// name with no error and no log line — `delivery`, `allocation` and
    /// `required_capabilities` are dropped from coord's own frame that way
    /// today. A coord-side additive key therefore reaches the agent as NOTHING
    /// unless a field here reads it.
    ///
    /// Optional and lenient on purpose, in two stages — see
    /// [`deserialize_lenient_brief`]. Absent on every coord that predates the
    /// key. A shape this build cannot fully parse degrades to its `text` with
    /// defaulted metadata; only one with no readable `text` degrades to `None`.
    /// Neither ever fails the frame: a brief the runner cannot read is a brief,
    /// not a reason to drop the whole continuation.
    #[serde(default, deserialize_with = "deserialize_lenient_brief")]
    pub brief: Option<ContinuationBrief>,
    /// Coord's RE-DELIVERY annotation (plan
    /// `2026-10-01-a-lost-gate-continuation-is-never-re-delivered`, D4): present
    /// only when coord re-drove a continuation whose earlier attempt never
    /// started or crashed without reporting. The human half of the same
    /// annotation is a `[coord retry]` banner leading `brief.text`, which every
    /// brief-capable runner already renders; this typed half is what the
    /// in-process dedupe keys on ([`claim_gate_dispatch_attempt`]), so a
    /// re-delivered attempt is not dropped as a duplicate of the attempt this
    /// process already ran.
    ///
    /// Lenient like `brief`: an unreadable value is `None` and never fails the
    /// frame.
    #[serde(default, deserialize_with = "deserialize_lenient_retry")]
    pub retry: Option<ContinuationRetry>,
    /// The worktree allocation coord made for this continuation at dispatch
    /// time (`gates.rs` `allocate_continuation_claims`): `{agent_id,
    /// worktrees}`, attached when the continuation names repos. Only
    /// `agent_id` is read.
    ///
    /// This runner still materializes its OWN worktree through
    /// [`acquire_continuation_workdir`], so coord's rows are never used as a
    /// cwd. They are coord's record of the dispatch, though, carrying
    /// `dispatch_source = gate_continuation | unit_continuation`, and they were
    /// written with no session. After a successful spawn this runner reports
    /// the pinned Claude session against that `agent_id`
    /// ([`report_session_launched`]), so coord can bind those rows too (plan
    /// `2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state`
    /// Phase 4).
    ///
    /// Lenient like `brief`: a shape this build cannot read degrades to `None`
    /// and never fails the frame.
    #[serde(default, deserialize_with = "deserialize_lenient_allocation")]
    pub allocation: Option<ContinuationAllocation>,
    /// The launch decision coord resolved for this spawn (`launch_model`,
    /// `launch_effort`, `launch_settings`; plan
    /// `2026-11-15-operator-sets-spawn-model-and-effort-per-spawn-type` V5).
    /// Flattened so the three keys sit at the frame's top level, exactly where
    /// coord's `LaunchDecision` puts them; every key defaults, so a coord that
    /// stamps nothing parses unchanged. Read it through
    /// [`LaunchFrame::resolve`], which drops any value outside the vocabularies.
    #[serde(flatten)]
    pub launch: LaunchFrame,
    /// The harness this continuation asks to run under: `{"acp": "<agent id>"}`
    /// runs the HEADLESS arm under that ACP agent (`acp_agents` setting) instead
    /// of `claude -p`. Absent = Claude, which is every coord that predates the
    /// key.
    ///
    /// **Without this field an older runner drops the key silently** — this
    /// struct has no `deny_unknown_fields` — and would run Claude where an ACP
    /// agent was asked for. That hole is closed on the placement side instead:
    /// coord implies `required_capabilities += ["acp:<id>"]` from the same
    /// key, and a runner too old to read it advertises no `acp:*` token, so it
    /// is never placed.
    ///
    /// Lenient in ONE direction only: an unreadable value is carried as
    /// [`HarnessRequest::Unreadable`] and REFUSED (`spawn_failed:
    /// harness_unreadable: ...`), never read as "no harness".
    #[serde(default, deserialize_with = "deserialize_lenient_harness")]
    pub harness: Option<HarnessRequest>,
    /// The `dispatched_at` coord served beside this row in
    /// `pending-continuations` — the dispatch EPISODE the consume record names
    /// (plan `2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume`,
    /// D1 correction). Stamped by [`poll_row_delivery`] only, and
    /// echoed verbatim on the outcome post.
    ///
    /// `serde(skip)`, never read off the frame: a WS frame's own keys are not
    /// the row's `continuation_dispatched_at`, and a mismatched value would make
    /// coord's episode guard drop a genuine record. `None` (every WS delivery)
    /// omits the field, which is coord's pre-guard behaviour.
    #[serde(skip)]
    pub dispatched_at: Option<String>,
    /// coord's spawn precedence for this continuation or unit dispatch
    /// ([`precedence`]); absent from an older coord or when coord resolved
    /// nothing. Read only by the pending-list pass's merge.
    #[serde(default, deserialize_with = "deserialize_lenient_precedence")]
    pub precedence: Option<Precedence>,
}

/// The typed half of coord's re-delivery annotation. See
/// [`GateContinuationPayload::retry`].
#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
pub struct ContinuationRetry {
    /// 1-based re-delivery number (the first delivery carries no `retry`).
    /// Read leniently (a number or a numeric string); an unreadable value drops
    /// the whole annotation with a `warn!`, never silently.
    #[serde(default, deserialize_with = "deserialize_lenient_u32")]
    pub attempt: u32,
    /// Coord's class token (`never_started`, `work_crashed`, …) — logged.
    #[serde(default)]
    pub class: String,
    /// The budget coord bounds this family by.
    #[serde(default)]
    pub max_attempts: u32,
    /// The consume outcome the previous attempt ended with.
    #[serde(default)]
    pub prior_outcome: String,
    /// `spawn` (never ran) or `work` (ran and crashed).
    #[serde(default)]
    pub family: String,
}

fn deserialize_lenient_u32<'de, D>(d: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;
    let value = serde_json::Value::deserialize(d)?;
    let n = match &value {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(t) => t.trim().parse::<u64>().ok(),
        _ => None,
    };
    n.and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| D::Error::custom(format!("unreadable attempt {value}")))
}

fn deserialize_lenient_retry<'de, D>(d: D) -> Result<Option<ContinuationRetry>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(d)?;
    if value.is_null() {
        return Ok(None);
    }
    match serde_json::from_value::<ContinuationRetry>(value) {
        Ok(r) => Ok(Some(r)),
        Err(e) => {
            tracing::warn!(
                "gate continuation: `retry` key is unreadable ({e}) — treating the frame as a \
                 first delivery; on a device that already ran this gate the re-delivery will \
                 be dropped as a duplicate"
            );
            Ok(None)
        }
    }
}

impl GateContinuationPayload {
    /// The re-delivery attempt this frame is (0 = a first delivery).
    fn retry_attempt(&self) -> u32 {
        self.retry.as_ref().map_or(0, |r| r.attempt)
    }
}

/// The part of coord's dispatch-time continuation `allocation` this runner
/// reads. See [`GateContinuationPayload::allocation`].
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ContinuationAllocation {
    pub agent_id: uuid::Uuid,
}

/// Parse `allocation` without ever failing the whole continuation frame: an
/// absent, null or unreadable value is `None`.
fn deserialize_lenient_allocation<'de, D>(d: D) -> Result<Option<ContinuationAllocation>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(d)?;
    if value.is_null() {
        return Ok(None);
    }
    match serde_json::from_value::<ContinuationAllocation>(value) {
        Ok(a) => Ok(Some(a)),
        Err(e) => {
            tracing::warn!(
                "gate continuation: `allocation` key is not a shape this runner reads ({e}) — \
                 coord's dispatch rows for it will not learn their session"
            );
            Ok(None)
        }
    }
}

/// Coord's assembled continuation brief, as published on the spawn frame.
///
/// Every field defaults, so a coord that grows or drops a key here can never
/// fail the whole payload parse. `truncated` + `cap_chars` are carried rather
/// than inferred, because a bound that silently drops context is the failure
/// mode the flag exists to prevent.
///
/// **The bound is coord's, and argv is only HALF the reason for it.** On
/// `Presentation::Terminal` the text lands in `--append-system-prompt`, i.e. in
/// a process command line (under `CreateProcessW`'s 32767-character ceiling on
/// Windows). On `Presentation::Headless` it lands on the prompt, which
/// [`spawn_claude_child`] writes to the child's STDIN and never passes as argv
/// at all — no argv ceiling applies there. What holds on BOTH carriers is the
/// context budget: the same 2000 the registration-side rule writes to, so the
/// registrant's half and coord's half of one brief agree about "over budget".
/// The runner re-caps on neither path; it only reports.
#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
pub struct ContinuationBrief {
    /// The labelled-line brief itself. Empty ⇒ nothing to append.
    #[serde(default)]
    pub text: String,
    /// Whether coord had to cut. When true the text already carries the
    /// `[brief truncated at N chars -- full context: ...]` marker; this flag is
    /// the machine-readable twin of it, and `append_continuation_brief` re-adds
    /// the marker if a future coord ever sets the flag without writing one.
    #[serde(default)]
    pub truncated: bool,
    /// The character cap coord rendered against.
    #[serde(default)]
    pub cap_chars: Option<usize>,
    /// The rendered length coord measured.
    #[serde(default)]
    pub chars: Option<usize>,
    /// Provenance — `"coord_dispatch"` for the brief coord builds itself.
    #[serde(default)]
    pub assembled_by: Option<String>,
}

/// Deserialize `GateContinuationPayload::brief` WITHOUT letting a shape this
/// build does not understand fail the whole frame — and without letting ONE
/// unreadable field cost the whole brief.
///
/// The `brief` key is a two-repo contract, and the two repos ship on
/// independent cadences. Two distinct degradations, because they are two
/// distinct losses:
///
/// 1. **Whole-frame.** A plain `Option<ContinuationBrief>` would turn any future
///    coord-side shape change (a bare string, an array, a renamed discriminator)
///    into a hard parse error for the ENTIRE `GateContinuationPayload` — a
///    dropped CONTINUATION, strictly worse than a dropped brief. So: parse to a
///    `Value` first, then try the struct.
/// 2. **Whole-brief.** `#[serde(default)]` covers a MISSING key, never a
///    wrongly-typed one, so `serde_json::from_value` is all-or-nothing: a coord
///    sending `"chars": "199"` or `"truncated": null` would drop the brief's
///    TEXT along with the metadata field that was actually broken. The text is
///    the only part that reaches the model, so it is salvaged out of the `Value`
///    independently and the unreadable metadata is defaulted around it.
///
/// Only a shape with no readable `text` degrades to `None`.
///
/// One asymmetry in the salvage, and it is deliberate: an unreadable
/// `truncated` is read as `true`, not as the field's `false` default. `false`
/// is a claim that the brief is COMPLETE, and this arm is reached precisely
/// when coord said something this build could not parse — so the salvage
/// declines to make that claim, and
/// [`append_continuation_brief`]'s no-marker notice fires. An ABSENT
/// `truncated` is still `false`: a coord that never sets the key is not
/// asserting a cut.
fn deserialize_lenient_brief<'de, D>(d: D) -> Result<Option<ContinuationBrief>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(d)?;
    if value.is_null() {
        return Ok(None);
    }
    match serde_json::from_value::<ContinuationBrief>(value.clone()) {
        Ok(b) => Ok(Some(b)),
        Err(e) => match salvage_brief_text(&value) {
            Some(brief) => {
                tracing::warn!(
                    "gate continuation: `brief` key is not a shape this runner fully \
                     understands ({e}) — spawning with its TEXT and defaulted metadata"
                );
                Ok(Some(brief))
            }
            None => {
                tracing::warn!(
                    "gate continuation: `brief` key present, unreadable and carries no \
                     usable `text` — spawning WITHOUT it: {e}"
                );
                Ok(None)
            }
        },
    }
}

/// Pull the one field that reaches the model out of a `brief` object the struct
/// could not parse. `None` when there is no non-blank string `text` to carry —
/// there is then nothing to append and the brief is genuinely absent.
fn salvage_brief_text(value: &serde_json::Value) -> Option<ContinuationBrief> {
    let text = value.get("text")?.as_str()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(ContinuationBrief {
        text: text.to_string(),
        // Present-but-unreadable ⇒ assume a cut (never claim completeness);
        // absent ⇒ the field's own default.
        truncated: match value.get("truncated") {
            None => false,
            Some(v) => v.as_bool().unwrap_or(true),
        },
        cap_chars: value
            .get("cap_chars")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()),
        chars: value
            .get("chars")
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| usize::try_from(n).ok()),
        assembled_by: value
            .get("assembled_by")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string),
    })
}

/// Append coord's brief to the runner-context system prompt that every
/// continuation spawn already carries.
///
/// This is the `Presentation::Terminal` half of the seam; its sibling
/// `compose_continuation_headless_prompt` is the `Presentation::Headless` half.
/// BOTH exist because a brief appended at only one of them reaches only one of
/// the two spawn paths a gate continuation can take.
///
/// It is deliberately NOT wired into `run_condition_check_terminal`, the other
/// `build_continuation_claude_command` call site: that frame is a
/// `ConditionCheckPayload` with its own `source` discriminator and no `brief`
/// key at all.
///
/// The runner never re-caps: coord owns the bound and states it on the frame.
/// What the runner DOES guarantee is that a cut is never silent — if coord
/// flags `truncated` and its text carries no marker, one is appended here.
pub(crate) fn compose_continuation_system_prompt(
    runner_context: String,
    brief: Option<&ContinuationBrief>,
) -> String {
    append_continuation_brief(runner_context, brief)
}

/// Append coord's allocation notes (build siblings it could not expand) to a
/// continuation's system prompt or prompt, after a blank line. No notes ⇒ `base`
/// unchanged. The lines are already bounded single lines
/// (`agent_worktree::sibling_note_log_line`), and are labelled as coord's
/// report so the agent reads them as a fact about its checkout, not an order.
pub(crate) fn append_sibling_notes(base: String, notes: &[String]) -> String {
    if notes.is_empty() {
        return base;
    }
    let mut out = base;
    out.push_str(
        "\n\nAllocation notes from coord: it could not add these declared build siblings \
         to your worktree, so a build that needs them will fail on a missing checkout:",
    );
    for note in notes {
        out.push_str("\n- ");
        out.push_str(note);
    }
    out
}

/// Tell a continuation that its worktree acquire FAILED and it is running in
/// the runner's fallback cwd, after a blank line (plan
/// `2026-10-31-continuation-worktree-acquire-failure-strands-the-allocation-and-tells-the-session-nothing`
/// Phase 2). `cause == None` ⇒ `base` unchanged: a worktree was acquired, or
/// none was ever intended (worktree mode off, no repos).
///
/// Coord's prompt still says to leave "the allocated worktree" in place, and
/// before this note nothing contradicted it, so each such session spent a turn
/// rediscovering the mismatch as an unexplained anomaly. The note is a
/// runner report, labelled as a fact about the checkout and not an order,
/// like coord's allocation notes beside it; it names one optional door and
/// does not tell a read-only continuation to allocate. The cause is bounded
/// to one line by the same sanitizer as coord's notes.
pub(crate) fn append_no_worktree_note(base: String, workdir: &str, cause: Option<&str>) -> String {
    let Some(cause) = cause else {
        return base;
    };
    let cause = crate::agent_worktree::sibling_note_log_line(cause);
    let workdir = crate::agent_worktree::sibling_note_log_line(workdir);
    let mut out = base;
    out.push_str(&format!(
        "\n\nWorkspace note from the runner (a fact about your checkout, not an order): \
         your cwd `{workdir}` is the runner's shared fallback directory, not an isolated \
         worktree. Any worktree your prompt names was not created (cause: {cause}). \
         Peers' uncommitted state may be here. Before writing, allocate a worktree for \
         yourself (`allocate-worktree.sh` where this fleet ships it)."
    ));
    out
}

/// The TERMINAL presentation's full system prompt for a continuation: the
/// runner context plus coord's brief, coord's allocation notes and the
/// runner's no-worktree note. Pure, so both composed prompts are testable.
fn compose_continuation_terminal_system_prompt(
    runner_context: String,
    brief: Option<&ContinuationBrief>,
    sibling_notes: &[String],
    workdir: &str,
    no_worktree_cause: Option<&str>,
) -> String {
    append_no_worktree_note(
        append_sibling_notes(
            compose_continuation_system_prompt(runner_context, brief),
            sibling_notes,
        ),
        workdir,
        no_worktree_cause,
    )
}

/// The HEADLESS presentation's full prompt for a continuation — the same three
/// additions as [`compose_continuation_terminal_system_prompt`], on the prompt
/// because this presentation has no system-prompt carrier.
fn compose_continuation_headless_full_prompt(
    initial_prompt: &str,
    brief: Option<&ContinuationBrief>,
    sibling_notes: &[String],
    workdir: &str,
    no_worktree_cause: Option<&str>,
) -> String {
    append_no_worktree_note(
        append_sibling_notes(
            compose_continuation_headless_prompt(initial_prompt, brief),
            sibling_notes,
        ),
        workdir,
        no_worktree_cause,
    )
}

/// The HEADLESS half of the same seam.
///
/// `Presentation::Headless` reaches `run_continuation_headless` ->
/// `spawn_claude_child`, which renders the runner briefing into the child's
/// ENVIRONMENT (`QONTINUI_RUNNER_CONTEXT`) and passes no
/// `--append-system-prompt` at all — so there is no system-prompt argv here to
/// extend. The brief rides on the PROMPT instead, appended after a blank line,
/// which is byte-for-byte how coord delivers a registrant's `hint`
/// (`ParsedContinuation::initial_prompt` on the coord side). Same helper, same
/// truncation guarantee; only the carrier differs.
pub(crate) fn compose_continuation_headless_prompt(
    initial_prompt: &str,
    brief: Option<&ContinuationBrief>,
) -> String {
    append_continuation_brief(initial_prompt.to_string(), brief)
}

/// Append `brief.text` to `base` after a blank line, and make a cut LOUD.
///
/// Absent brief, or one whose text is blank ⇒ `base` unchanged, so a runner
/// talking to a coord that predates the key behaves exactly as it does today.
fn append_continuation_brief(base: String, brief: Option<&ContinuationBrief>) -> String {
    let Some(brief) = brief else {
        return base;
    };
    let text = brief.text.trim();
    if text.is_empty() {
        return base;
    }
    let mut out = base;
    out.push_str("\n\n");
    out.push_str(text);
    // The runner never re-caps — coord owns the bound and states it on the
    // frame. What it does guarantee is that a cut is never SILENT: if coord
    // flags `truncated` and its text carries no marker, say so here.
    if brief.truncated && !text.contains("[brief truncated") {
        out.push_str(
            "\n[brief truncated by coord -- it carried no marker; treat the context above as \
             INCOMPLETE and re-read the references it names]",
        );
    }
    out
}

/// The `source` discriminator coord stamps on a gate-continuation spawn frame.
const GATE_CONTINUATION_SOURCE: &str = "gate_continuation";

/// The `source` discriminator coord stamps on a condition-check spawn frame.
///
/// A condition check is coord dispatching an AI session to this runner to verify
/// UI "conditions" via the UI Bridge and report the result back with a curl. It
/// reuses the same `events.agent.spawn_requested.<device>` WS surface as a gate
/// continuation but carries an even MORE minimal payload (no repos, no gate id,
/// no worktree) — see [`ConditionCheckPayload`]. Routed by this `source` value
/// into [`dispatch_condition_check`] BEFORE the gate/`LaunchPayload` parses.
const CONDITION_CHECK_SOURCE: &str = "condition_check";

/// Minimal condition-check spawn payload published by coord to
/// `events.agent.spawn_requested.<device>`.
///
/// A condition check does NOT edit code — it drives the UI Bridge to verify a set
/// of UI conditions at `target_url` and curls the outcome back to coord. So,
/// unlike [`GateContinuationPayload`], it carries no `repos`, no worktree, no
/// gate id and needs no coord ack handshake: the operator-visible terminal spawn
/// is the whole contract. `initial_prompt` already contains the full UI Bridge
/// instructions and the report-back curl (coord composes it).
///
/// A `source` of `"condition_check"` is the wire discriminator that routes a
/// frame into [`dispatch_condition_check`] instead of the gate / `LaunchPayload`
/// arms.
/// `Debug` is HAND-WRITTEN, not derived — see the impl below. This struct holds
/// a credential in two places.
#[derive(Clone, Deserialize)]
pub struct ConditionCheckPayload {
    /// The coord run id this check belongs to (used for the terminal title and
    /// correlation logging). A UUID string.
    pub run_id: String,
    /// Explicit target device (defensive). Coord's WS pattern filter is already
    /// device-scoped, so this is usually redundant; when present and it does not
    /// match this runner's device id the frame is ignored. `Option` because a
    /// coord that relies solely on the WS filter may omit it.
    #[serde(default)]
    pub target_device_id: Option<String>,
    /// The URL whose UI conditions are being checked. Informational here (the
    /// prompt already embeds it); surfaced in logs for correlation.
    pub target_url: String,
    /// The full prompt to run in the spawned session — already contains the UI
    /// Bridge instructions and the report-back curl.
    pub initial_prompt: String,
    /// How to surface the session. Defaults to [`Presentation::Terminal`] when
    /// coord omits the field. A condition check is inherently operator-visible,
    /// so this handler always spawns a visible terminal; the field is carried for
    /// wire-compat and logged.
    #[serde(default)]
    pub presentation: Presentation,
    /// Wire discriminator. Always `"condition_check"` for this shape; the arm
    /// only deserializes a frame here after confirming this value.
    #[serde(default)]
    pub source: String,
    /// The per-run capability token that authenticates
    /// `POST /coord/condition-runs/{run_id}/report` — the ONLY credential that
    /// route accepts (it is public; a device JWT 403s there).
    ///
    /// Coord sends it as its own frame key since qontinui-coord#3856, and also
    /// embeds it in [`Self::initial_prompt`] for the spawned agent to curl with.
    /// The runner needs it too, so that a spawn which never happens can still
    /// report the run terminal instead of leaving it `running` forever — see
    /// [`report_condition_run_failed`]. `Option` because a coord build that
    /// predates #3856 sends no such key: [`condition_report_token`] then
    /// recovers the token from the prompt, and this field wins whenever it is
    /// present.
    #[serde(default)]
    pub report_token: Option<String>,
    /// Human name of the condition being checked, when coord supplies one.
    /// Drives the spawn name `check-<name>`; absent ⇒ the `Condition check <id8>`
    /// label and no `--name`.
    #[serde(default)]
    pub condition_name: Option<String>,
    /// The frame's `secrets` key: `ref -> value` for each `{{secret:<ref>}}`
    /// placeholder coord rendered into [`Self::initial_prompt`] in place of a
    /// credential. Held for this session and typed only by the SDK `type`
    /// action ([`crate::condition_secrets`]); empty from a coord that renders
    /// no placeholders.
    #[serde(default)]
    pub secrets: crate::condition_secrets::FrameSecrets,
    /// The launch decision coord resolved for this spawn (`launch_model`,
    /// `launch_effort`, `launch_settings`; plan
    /// `2026-11-15-operator-sets-spawn-model-and-effort-per-spawn-type` V5).
    /// Flattened so the three keys sit at the frame's top level, exactly where
    /// coord's `LaunchDecision` puts them; every key defaults, so a coord that
    /// stamps nothing parses unchanged. Read it through
    /// [`LaunchFrame::resolve`], which drops any value outside the vocabularies.
    #[serde(flatten)]
    pub launch: LaunchFrame,
}

/// Redacting `Debug`, deliberately not derived.
///
/// TWO fields carry the per-run report credential: `report_token` directly, and
/// `initial_prompt`, which is where coord actually ships it today (see
/// [`condition_report_token`]) — and which additionally embeds the operator's
/// `auth_setup` recipe, i.e. whatever login secret the tenant stored for the
/// target app. Nothing formats this struct today; a derive would make the next
/// `{:?}` in a log line leak both without anyone noticing. `initial_prompt` is
/// reported as a LENGTH so it stays diagnosable without being quotable, and
/// `secrets` (the values coord moves OUT of the prompt) as counts only.
impl std::fmt::Debug for ConditionCheckPayload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConditionCheckPayload")
            .field("run_id", &self.run_id)
            .field("target_device_id", &self.target_device_id)
            .field("target_url", &self.target_url)
            .field(
                "initial_prompt",
                &format_args!("<{} bytes>", self.initial_prompt.len()),
            )
            .field("presentation", &self.presentation)
            .field("source", &self.source)
            .field(
                "report_token",
                &format_args!(
                    "{}",
                    if self.report_token.is_some() {
                        "<redacted>"
                    } else {
                        "None"
                    }
                ),
            )
            .field("secrets", &self.secrets)
            .field("launch", &self.launch)
            .finish()
    }
}

/// Typed spawn lifecycle phase coord keys an outcome to. The runner emits ONLY
/// phases it can observe from its own subprocess bookkeeping — never
/// `subagent_resolved`, which lives inside `claude` and the runner cannot see.
///
/// `launched` accompanies a `spawn-complete` (the child process started);
/// `exited` accompanies a `spawn-failed` (the child failed to start, exited
/// non-zero, or a dispatch was refused); `blocked` accompanies a `spawn-failed`
/// that the trust gate refused BEFORE a child existed, and is separate from
/// `exited` because saying `exited` there would tell coord a process ran and
/// stopped. Serialized snake_case so coord's ingest can match a string
/// discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum SpawnPhase {
    Launched,
    Exited,
    /// The spawn was REFUSED before a child existed: either workspace trust
    /// could not be derived for the target and the tenant's autonomy dial
    /// forbids minting it (Phase 2 of
    /// `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`), or a coord
    /// launch was deferred under machine load (reason `deferred_load:…`, plan
    /// `2026-09-12-pr-fixer-spawns-default-on-bounded-and-coordinated-with-the-author`).
    Blocked,
}

/// The typed refusal `spawn_claude_child` returns when the trust gate blocks.
///
/// A distinct error TYPE rather than a formatted string, so a caller can post the
/// typed `spawn_blocked` lifecycle status with the full derivation attached
/// instead of losing it into a `spawn failure: <text>` reason. Recovered with
/// `anyhow::Error::downcast_ref`.
#[derive(Debug)]
pub struct SpawnBlocked {
    pub report: crate::claude_session::trust_gate::TrustGateReport,
    refusal: String,
}

impl std::fmt::Display for SpawnBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.refusal)
    }
}

impl std::error::Error for SpawnBlocked {}

/// The typed `spawn_blocked` report body — flat, so a consumer needs no second
/// lookup to see which conjunct refused and how it was decided.
#[derive(Debug, Clone, Serialize)]
struct SpawnBlockedBody {
    /// Fixed discriminator, matching `SpawnStalledBody::phase`'s idiom.
    phase: &'static str,
    reason: String,
    #[serde(flatten)]
    gate: crate::claude_session::trust_gate::TrustGateReport,
}

/// PR/head context coord uses to key a spawn outcome to a specific change.
/// `push_ref` is the agent worktree's push target (a git ref); `pr` is the PR
/// number when it is derivable from that ref (e.g. `refs/pull/123/head`) and
/// `None` otherwise — the runner never guesses a PR it cannot read off the ref.
///
/// Skipped entirely from the wire when both fields are absent so a spawn with
/// no PR context (gate continuations) serializes the legacy body verbatim.
#[derive(Debug, Clone, Default, Serialize)]
struct SpawnPrContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    push_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pr: Option<u64>,
}

impl SpawnPrContext {
    /// True iff there is no PR context to emit — used to skip the whole
    /// `push_ref`/`pr` block from the body when empty (legacy-shape parity).
    fn is_empty(&self) -> bool {
        self.push_ref.is_none() && self.pr.is_none()
    }

    /// Build a context from an optional push ref, deriving `pr` when the ref
    /// carries a `refs/pull/<n>/...` segment (the only ref shape from which a
    /// PR number is unambiguous). All other ref shapes leave `pr` absent.
    fn from_push_ref(push_ref: Option<&str>) -> Self {
        let pr = push_ref.and_then(pr_number_from_push_ref);
        SpawnPrContext {
            push_ref: push_ref.map(|s| s.to_string()),
            pr,
        }
    }
}

/// Env var (debug / `test-fixtures` builds only) that compresses the per-agent
/// TokenSlot's BOOKKEEPING `exp` to `now + n` seconds. Lets a test fire the
/// proactive-refresh boundary in seconds while the REAL JWT in the slot is still
/// valid and authenticates the refresh POST. Absent in release builds.
#[cfg(any(debug_assertions, feature = "test-fixtures"))]
const AGENT_JWT_EXP_COMPRESS_ENV: &str = "QONTINUI_AGENT_JWT_EXP_COMPRESS_SECS";

/// Resolve the bookkeeping `exp` to stamp into a freshly-seeded per-agent
/// `TokenSlot`. The real `payload.jwt` is NEVER touched — only this bookkeeping
/// value, which `agent_token::maybe_refresh` reads to decide whether to refresh.
///
/// In debug / `test-fixtures` builds, if `QONTINUI_AGENT_JWT_EXP_COMPRESS_SECS`
/// parses to an `i64` `n`, the result is clamped to `min(jwt_exp, now + n)` so a
/// test can compress the ~4h refresh boundary to seconds. In release builds (no
/// cfg) it is always `jwt_exp`.
#[cfg(any(debug_assertions, feature = "test-fixtures"))]
fn compressed_jwt_exp(jwt_exp: i64) -> i64 {
    match std::env::var(AGENT_JWT_EXP_COMPRESS_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
    {
        Some(n) => {
            let compressed = std::cmp::min(jwt_exp, chrono::Utc::now().timestamp() + n);
            tracing::warn!(
                "agent_runtime: {AGENT_JWT_EXP_COMPRESS_ENV}={n} set — compressing agent \
                 TokenSlot bookkeeping exp {jwt_exp} -> {compressed} (real JWT untouched; \
                 debug/test-fixtures only)"
            );
            compressed
        }
        None => jwt_exp,
    }
}

/// Release variant: no env knob exists, so the bookkeeping `exp` is always the
/// payload's real `exp`.
#[cfg(not(any(debug_assertions, feature = "test-fixtures")))]
fn compressed_jwt_exp(jwt_exp: i64) -> i64 {
    jwt_exp
}

/// Extract a PR number from a `refs/pull/<n>/head` (or `/merge`) push ref.
/// Returns `None` for any ref that is not in the GitHub pull-ref shape — the
/// runner only reports a PR it can read directly off the ref, never one it
/// would have to infer.
fn pr_number_from_push_ref(push_ref: &str) -> Option<u64> {
    let rest = push_ref.strip_prefix("refs/pull/")?;
    let (num, _) = rest.split_once('/')?;
    num.parse::<u64>().ok()
}

#[derive(Debug, Clone, Serialize)]
struct SpawnCompleteBody {
    pid: Option<i64>,
    note: Option<String>,
    /// Phase 4b: typed lifecycle phase (`launched`). Skipped when the enriched
    /// telemetry flag is off so the body is byte-identical to the legacy shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<SpawnPhase>,
    /// Phase 4b: PR/head context. Flattened so `push_ref`/`pr` sit at the top
    /// level alongside `phase`; skipped entirely when empty.
    #[serde(flatten, skip_serializing_if = "SpawnPrContext::is_empty")]
    pr_context: SpawnPrContext,
}

#[derive(Debug, Clone, Serialize)]
struct SpawnFailedBody {
    reason: String,
    exit_code: Option<i64>,
    restarts_attempted: Option<u32>,
    /// Phase 4b: typed lifecycle phase (`exited`). Skipped when the enriched
    /// telemetry flag is off so the body is byte-identical to the legacy shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<SpawnPhase>,
    /// Phase 4b: PR/head context. Flattened so `push_ref`/`pr` sit at the top
    /// level alongside `phase`; skipped entirely when empty.
    #[serde(flatten, skip_serializing_if = "SpawnPrContext::is_empty")]
    pr_context: SpawnPrContext,
}

/// Env flag (default ON) gating Phase 4b's enriched spawn-outcome telemetry.
/// When unset or any value other than `"0"`, `report_spawn_complete` /
/// `report_spawn_failed` stamp the typed `phase` + `push_ref`/`pr` context onto
/// their existing POST bodies (additive — coord ingest tolerates the extra
/// keys). Set `QONTINUI_SPAWN_OUTCOME_ENABLED=0` for a clean revert: the bodies
/// then serialize byte-identical to the pre-4b shape (`phase`/`push_ref`/`pr`
/// all skipped) so a coord that has not yet learned the new keys is unaffected.
fn spawn_outcome_enrichment_enabled() -> bool {
    std::env::var("QONTINUI_SPAWN_OUTCOME_ENABLED").as_deref() != Ok("0")
}

#[derive(Debug, Clone, Serialize)]
struct LogLine {
    /// `stdout` or `stderr`.
    stream: String,
    line: String,
    at: chrono::DateTime<chrono::Utc>,
}

#[derive(Debug, Clone, Serialize)]
struct ClaimHeartbeat {
    kind: String,
    resource_key: String,
    machine_id: String,
    ttl_seconds: i64,
    /// D1's declared-tenant half: coord's `ClaimRequest.tenant_id` is what it
    /// validates against `coord.tenant_devices` and stamps into the claim
    /// audit row's `metadata.tenant_id`. Omitted from the wire when the owning
    /// tenant is not known — coord then resolves server-side and counts it,
    /// which is strictly better than declaring a guess on a route where the
    /// body IS the tenancy.
    #[serde(skip_serializing_if = "Option::is_none")]
    tenant_id: Option<uuid::Uuid>,
}

// =============================================================================
// Configuration
// =============================================================================

/// Max consecutive crash-restarts before we give up on a subprocess.
const MAX_RESTARTS: u32 = 3;

/// Heartbeat cadence for the claim.
const HEARTBEAT_INTERVAL_SECS: u64 = 30;

/// Maximum number of buffered log lines we'll keep when coord is
/// unreachable. Older lines drop FIFO; the per-agent log file keeps the
/// full record regardless.
const LOG_FLUSH_QUEUE_CAP: usize = 1024;

/// Directory under `~/.qontinui` where per-agent run logs live. Created
/// on first use; one file per agent_id.
fn agent_logs_root() -> Option<PathBuf> {
    qontinui_runner_lib::ambient::qontinui_dir().map(|d| d.join("agent-runs"))
}

fn agent_log_path(agent_id: uuid::Uuid) -> Option<PathBuf> {
    agent_logs_root().map(|d| d.join(format!("{agent_id}.log")))
}

/// Resolve the coord WS URL, normalizing the scheme to `ws://` / `wss://` and
/// ensuring the `/ws` path is present (exactly once) with an `events.agent.*`
/// pattern filter.
///
/// Resolved through [`connected_coord_base`] — the SAME door
/// [`spawn_runtime`]'s gate uses. It previously read the raw profile
/// `coord_url` directly (`load_strict().ok()?.coord_url?`), which honored
/// neither `COORD_HTTP_URL` nor the hosted-tier default. That disagreed with
/// the gate: on a `qontinui_account`-tier runner whose profiles.json has no
/// `coord_url` — the shipped end-user configuration — the gate passed, then
/// this returned `None`, the subscriber loop exited `Ok(())`, and
/// `spawn_supervised_forever` read that as a restart. The result was a
/// permanent 5s→300s respawn loop with agent-spawn push delivery dead while the
/// logs claimed the runtime was up. (A launch published in that state is now
/// recovered by the `pending-launches` replay, [`pending_launches`], on the
/// backstop tick; the push path still has to come back for the fast path.) The
/// gate and the resolver must read the same fact.
///
/// [`connected_coord_base`] hands back the coord HTTP base with any `/ws`
/// suffix already stripped by `profiles::coord_ws_to_http` (so the shipped
/// `wss://coord.qontinui.io/ws` arrives here as `https://coord.qontinui.io`);
/// `qontinui_runner_lib::coord_ws::build_ws_url` then flips the scheme and
/// appends `/ws`. That append
/// stays idempotent because the builder also accepts a base that already ends
/// in `/ws`: producing `…/ws/ws` would 401 at the ALB and the subscribe loop
/// would never connect in prod. The coord `/ws` endpoint is a Redis pub/sub
/// bridge at the `/ws` path (not the root); connecting to the root also 401s.
///
/// The URL carries the closed-set subscription name `?subscribe=device`, which
/// coord resolves server-side to this device's spawn and stop channels from
/// the credential presented at upgrade (`qontinui_runner_lib::coord_ws`) —
/// never a caller-supplied uuid, so this resolver takes none.
fn coord_ws_url() -> Option<String> {
    let coord_base = connected_coord_base()?;
    Some(qontinui_runner_lib::coord_ws::build_ws_url(
        &coord_base,
        qontinui_runner_lib::coord_ws::Subscription::Device,
    ))
}

/// Read `~/.qontinui/machine.json` → device_id. Falls back to None.
/// `pub(crate)` so `mcp::session_message_poller` can stamp its
/// delivery-blocked surfacing POSTs with the device identity.
pub(crate) fn load_local_device_id() -> Option<uuid::Uuid> {
    qontinui_runner_lib::ambient::read_machine_json().device_uuid()
}

/// Path to the `claude` binary. Default: `claude` (PATH-resolved).
/// Override with `QONTINUI_CLAUDE_BIN` for testing (e.g. the
/// `mock_claude_cli` fixture in `bin/`).
pub(crate) fn claude_bin_path() -> String {
    std::env::var("QONTINUI_CLAUDE_BIN").unwrap_or_else(|_| "claude".to_string())
}

/// `resolved` when it is launchable, else the bare [`claude_bin_path`].
///
/// [`resolve_claude_bin`] accepts any regular file on unix bar npm's stub and
/// does not check the execute bit. A bare name goes through `execvp`, which skips a
/// non-executable PATH entry and keeps searching. Pinning an absolute path to
/// such a file would trade that for an `EACCES` on every attempt. On
/// Windows, and for anything that is not an absolute path, `resolved` is
/// returned as is.
fn launchable_or_bare(resolved: String) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let p = Path::new(&resolved);
        if p.is_absolute() {
            let executable = std::fs::metadata(p)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false);
            if !executable {
                return claude_bin_path();
            }
        }
    }
    resolved
}

/// Resolve `claude` to an absolute, directly-launchable executable path for
/// PTY-spawned continuation terminals (condition-check, gate-continuation).
///
/// These terminals spawn `claude` as the PTY child DIRECTLY (portable-pty
/// `CommandBuilder::new(program)` → Windows `CreateProcessW`), which does NOT
/// apply `PATHEXT`. A bare `"claude"` then resolves against the terminal's
/// PATH — where the always-on identity-shim dir is PREPENDED — to the
/// EXTENSIONLESS shim script, and `CreateProcessW` rejects that non-PE file
/// with `%1 is not a valid Win32 application (os error 193)`. Resolving to an
/// absolute executable in the RUNNER's env (which has no per-terminal shim
/// dir) sidesteps both the PATHEXT gap and the shim shadowing.
///
/// Only `.exe`/`.com` candidates are matched — `CreateProcessW` cannot launch
/// a `.bat`/`.cmd` script directly (that requires a `cmd.exe /c` wrapper,
/// which this direct-PTY-spawn path does not build), so matching one here
/// would trade one os-error-193 cause for another. An npm-only `claude`
/// install (ships only `claude.cmd`/`claude.ps1`, no `.exe`) has no native
/// candidate to find; this correctly falls through to the bare-name fallback
/// below — no worse than pre-fix behavior for that install shape.
///
/// Off Windows, npm's placeholder stub is not a candidate: it counts as a miss,
/// the same as the absent tool it stands in for mid-reinstall. The shims skip
/// it, but a path pinned here never reaches them. The stub has no shebang, so a
/// PTY child (portable-pty execs through `execvp`, which hands an `ENOEXEC`
/// file to `sh`) really runs it and exits 1 although the spawn succeeded. A gate
/// continuation's start verdict retries that; a condition check does not. On a
/// miss, the bare name normally finds the identity shim first on a PTY child's
/// PATH, and the shim's bounded wait applies; portable-pty tries `<cwd>/claude`
/// before PATH, so a workdir holding one takes it instead. (On Windows npm never
/// puts the stub on PATH as an `.exe`; its cmd-shim wrapper sits there instead.)
///
/// The walk skips every qontinui shim dir, and also the PERSISTENT identity
/// dir (`profile_cli::identity_shim_dir()`, resolved once from the ambient
/// home), whose `claude.exe` is the qontinui-shim stub and which the Settings
/// opt-in prepends to the user PATH.
///
/// Falls back to [`claude_bin_path`] when nothing resolves, so behavior is
/// never worse than the bare name. Does blocking filesystem stats and reads the
/// head of each candidate — callers on an async task must run this via
/// `spawn_blocking`.
pub(crate) fn resolve_claude_bin() -> String {
    try_resolve_claude_bin_in(std::env::var_os("PATH").as_deref()).unwrap_or_else(claude_bin_path)
}

/// [`resolve_claude_bin`] WITHOUT its bare-name fallback, and with
/// [`launchable_or_bare`]'s execute-bit check folded in: `None` when no
/// launchable `claude` resolves — nothing on PATH, only npm's placeholder stub,
/// or a resolved file that is not executable. An explicit absolute
/// `QONTINUI_CLAUDE_BIN` override is passed through unjudged.
///
/// For a caller that must never hand the PTY the bare name: a `--resume`
/// respawn whose bare `claude` finds the identity shim first on the pane's
/// PATH, misses again inside the shim's bounded wait during a CLI reinstall,
/// and exits 127 — the lost-session shape of plan
/// `2026-10-20-account-migration-respawn-dies-during-cli-reinstall-churn`
/// (D3.1). [`crate::claude_cli_spawn::resolve_resume_claude_bin`] retries it.
/// Blocking, like [`resolve_claude_bin`].
pub(crate) fn try_resolve_launchable_claude_bin() -> Option<String> {
    let bare = claude_bin_path();
    let resolved = try_resolve_claude_bin_in(std::env::var_os("PATH").as_deref())?;
    if std::path::Path::new(&bare).is_absolute() {
        return Some(resolved);
    }
    // `launchable_or_bare` answers the bare name for a non-executable file.
    let launchable = launchable_or_bare(resolved);
    (launchable != bare).then_some(launchable)
}

/// The PATH walk behind [`resolve_claude_bin`], over an explicit `path` value
/// (testable without replacing the process PATH). `None` on a miss.
fn try_resolve_claude_bin_in(path: Option<&std::ffi::OsStr>) -> Option<String> {
    let bare = claude_bin_path();
    // An explicit `QONTINUI_CLAUDE_BIN` override (or any absolute path) is
    // launchable as-is — no PATH search, no shim shadowing.
    if std::path::Path::new(&bare).is_absolute() {
        return Some(bare);
    }
    let path = path?;
    // Skip every qontinui shim/identity dir — ours or one inherited from
    // another session. They hold the extensionless script that triggers os
    // error 193 under a direct `CreateProcessW`, and a shim is never the real
    // tool. The PERSISTENT identity dir is skipped by path, because nothing in
    // its name or contents marks it: its `claude.exe` is the qontinui-shim
    // stub, and the Settings opt-in prepends it to the user PATH, so without
    // this skip the walk would resolve the stub as "the real claude". The
    // spawn would then exec the stub with no recursion guard set. Its path is
    // read from the ambient home ONCE, so the whole walk gets one answer.
    use crate::install_effects_producer::intercept::shim_materializer::is_qontinui_shim_dir;
    use qontinui_runner_lib::intercept_core::shim_dir::is_persistent_identity_dir_in;
    let persistent = qontinui_runner_lib::profile_cli::identity_shim_dir();
    // Only extensions CreateProcessW can natively launch — see doc comment.
    #[cfg(windows)]
    let exts: &[&str] = &[".exe", ".com"];
    for dir in std::env::split_paths(path) {
        if is_qontinui_shim_dir(&dir) || is_persistent_identity_dir_in(&dir, persistent.as_deref())
        {
            continue;
        }
        #[cfg(windows)]
        {
            for ext in exts {
                let cand = dir.join(format!("{bare}{ext}"));
                if cand.is_file() {
                    return Some(cand.to_string_lossy().into_owned());
                }
            }
        }
        #[cfg(not(windows))]
        {
            use qontinui_runner_lib::intercept_core::npm_placeholder::is_npm_placeholder;
            let cand = dir.join(&bare);
            if cand.is_file() && !is_npm_placeholder(&cand) {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    None
}

// =============================================================================
// Public entrypoint
// =============================================================================

/// Spawn the agent-runtime tokio task. Subscribes to spawn-request
/// events for the local `device_id`; on each event, runs a subprocess
/// against the allocated worktrees.
///
/// Wired in `main.rs` next to `fleet::spawn_heartbeat()`.
pub fn spawn_runtime() {
    // Anchor the presentation boot grace on the moment deliveries can begin.
    let _ = CONTINUATION_RUNTIME_STARTED.set(std::time::Instant::now());
    let device_id = match load_local_device_id() {
        Some(d) => d,
        None => {
            info!(
                "agent_runtime: ~/.qontinui/machine.json missing or device_id \
                 unparseable — agent spawn runtime disabled. Skipping."
            );
            return;
        }
    };

    if connected_coord_base().is_none() {
        info!(
            "agent_runtime: runner is ISOLATED (no coord configured, not a hosted \
             tier) — agent spawn runtime disabled. Skipping."
        );
        return;
    }

    info!("agent_runtime: starting for device_id={}", device_id);
    // Periodic backstop poll (always armed): drains a pending continuation /
    // unit dispatch even when every push-shaped trigger is missed — a lost WS
    // frame while connected, a load-deferred continuation whose terminal
    // exit-hook trigger never fired, a slot freed between WS connects.
    // Spawned independently of the WS pump so it survives subscription flaps.
    spawn_continuation_backstop_poll(device_id);
    // One catch-up poll when `.setup()` completes, for the terminal
    // continuations deferred while the Tauri runtime was still booting.
    spawn_runtime_ready_catch_up(device_id);
    // Supervised (panic net): a panic anywhere inside the WS pump used to kill
    // this bare task silently and permanently disable push delivery for the
    // process lifetime. The supervisor restarts it with backoff instead.
    spawn_supervised_delivery("spawn-request-subscriber", move || async move {
        if let Err(e) = subscribe_to_spawn_requests(device_id).await {
            error!("agent_runtime: subscriber exited with error: {e:#}");
        }
    });
}

/// Initial (and reset) restart backoff for a supervised delivery task.
const SUPERVISED_BACKOFF_BASE: Duration = Duration::from_secs(5);

/// Capped maximum restart backoff for a supervised delivery task.
const SUPERVISED_BACKOFF_CAP: Duration = Duration::from_secs(300);

/// A supervised delivery task that ran at least this long before dying counts
/// as a HEALTHY run: its next restart resets the backoff to
/// [`SUPERVISED_BACKOFF_BASE`] instead of continuing the doubling ladder.
const SUPERVISED_HEALTHY_RUN: Duration = Duration::from_secs(600);

/// Spawn a long-lived delivery task under a restart supervisor (panic net).
///
/// Both continuation-delivery tasks (the WS subscriber and the periodic
/// backstop poll) used to be bare `tokio::spawn`s with dropped `JoinHandle`s:
/// a single panic anywhere in their bodies killed the task SILENTLY and
/// PERMANENTLY — no more push frames / no more backstop polls for the process
/// lifetime, with nothing in the logs but the default panic print. This is an
/// OUTER panic net only — each task's internal reconnect / interval loop is
/// unchanged.
///
/// Thin wiring over the crate's ONE supervision idiom
/// ([`crate::mcp::task_supervisor`]) in its process-lifetime (no shutdown
/// signal) form, with the delivery ladder: base 5s, doubling, cap 300s, reset
/// after a 10-min healthy run — slower than the local relay/refresher
/// defaults because every restart here re-hits coord.
fn spawn_supervised_delivery<F, Fut>(name: &'static str, make_run: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let _handle = crate::mcp::task_supervisor::spawn_supervised_forever(
        name,
        SUPERVISED_BACKOFF_BASE,
        SUPERVISED_BACKOFF_CAP,
        SUPERVISED_HEALTHY_RUN,
        make_run,
    );
}

/// The base (and reset) reconnect back-off, in milliseconds.
const BACKOFF_BASE_MS: u64 = 2_000;

/// The capped maximum reconnect back-off, in milliseconds.
const BACKOFF_MAX_MS: u64 = 60_000;

/// A pump that stayed connected at least this long was a HEALTHY connection
/// that died — not a connect failure — so its disconnect must reset the
/// back-off to [`BACKOFF_BASE_MS`] (Fix (a)). See [`reset_backoff_after_pump`].
const HEALTHY_PUMP_THRESHOLD_SECS: u64 = 30;

/// Decide whether a finished pump should RESET the reconnect back-off.
///
/// Fix (a): an abnormal TCP drop (ALB idle-kill with no Close frame) surfaces
/// as `ws.next() → Some(Err)` → the `Err` arm of [`connect_and_pump`]'s caller.
/// Without this, the `Err` arm never reset `backoff_ms`, so the back-off ratchets
/// up to the [`BACKOFF_MAX_MS`] cap and PINS there forever — a 60s-connected /
/// 60s-disconnected duty cycle that drops every frame published in the gap.
///
/// The fix: a pump that *ran for a while* before dying was a healthy connection,
/// regardless of whether it returned `Ok` (clean Close) or `Err` (abnormal drop).
/// Only a pump that died almost immediately (a genuine connect/handshake failure
/// or an instant kick) should let the back-off keep climbing. This is a small
/// pure function so the decision is unit-testable without a live socket.
///
/// Returns `true` when `elapsed >= HEALTHY_PUMP_THRESHOLD_SECS`.
///
/// `elapsed` must be measured from the moment the socket was ESTABLISHED, not
/// from the start of the connect attempt — see [`pump_uptime`]. Since the
/// coord `/ws` connect became bounded
/// (`qontinui_runner_lib::coord_ws::CONNECT_TIMEOUT`), a connect that black-holes
/// for the whole budget returns `Err` after a wall time comparable to this
/// threshold. Measured across the connect, a timer serviced late on a loaded
/// box would make that FAILURE read as healthy uptime, reset the back-off to
/// [`BACKOFF_BASE_MS`], and produce a permanent ~2 s connect-storm against a
/// coord that is already unreachable — logged, wrongly, as a healthy
/// connection dying. Measuring from the socket removes the coupling entirely
/// rather than relying on the two constants keeping a safe margin.
fn reset_backoff_after_pump(elapsed: Duration) -> bool {
    elapsed.as_secs() >= HEALTHY_PUMP_THRESHOLD_SECS
}

/// How long the PUMP ran, given the instant the socket was established.
///
/// `None` means the socket was never established (the connect itself failed or
/// timed out), which is never healthy uptime however long the attempt took.
fn pump_uptime(connected_at: Option<std::time::Instant>) -> Duration {
    connected_at.map_or(Duration::ZERO, |at| at.elapsed())
}

/// Subscribe loop: connects to coord WS, filters for this device's
/// spawn-request channel, dispatches each accepted payload to
/// `run_agent_subprocess` in its own task. Reconnects with capped
/// exponential backoff.
///
/// ## Back-off reset (Fix (a))
///
/// The back-off resets to [`BACKOFF_BASE_MS`] in TWO cases:
/// 1. A clean pump return (`Ok`) — a graceful Close frame.
/// 2. ANY pump (Ok OR Err) that stayed connected longer than
///    [`HEALTHY_PUMP_THRESHOLD_SECS`] — a healthy connection that died, including
///    the abnormal-drop case where the ALB idle-kills the socket and the pump
///    surfaces a `ws.next() → Some(Err)`. Before this fix, the `Err` arm never
///    reset, so a recurring idle-kill ratcheted the back-off to the 60s cap and
///    pinned it there (a 60s-connected/60s-disconnected flap that dropped every
///    frame in the gap). Fix (b)'s keepalive ping prevents the idle-kill in the
///    first place; this reset is the belt-and-suspenders recovery if a drop still
///    occurs for any other reason.
async fn subscribe_to_spawn_requests(device_id: uuid::Uuid) -> anyhow::Result<()> {
    let ws_url = match coord_ws_url() {
        Some(u) => u,
        None => {
            warn!(
                "agent_runtime: runner is ISOLATED (no coord configured, not a hosted \
                 tier) — subscriber loop exiting"
            );
            return Ok(());
        }
    };
    let mut backoff_ms: u64 = BACKOFF_BASE_MS;
    loop {
        // Set by `connect_and_pump` the moment the socket is established, so
        // the health classifier below measures PUMP time and not the bounded
        // connect wait ahead of it. `None` ⇒ the connect never succeeded.
        let mut connected_at: Option<std::time::Instant> = None;
        let pump_result = connect_and_pump(&ws_url, device_id, &mut connected_at).await;
        let elapsed = pump_uptime(connected_at);
        match pump_result {
            Ok(()) => {
                debug!("agent_runtime: WS pump returned cleanly; reconnecting");
                backoff_ms = BACKOFF_BASE_MS;
            }
            Err(e) => {
                // A pump that ran long enough was a healthy connection that
                // died abnormally (e.g. ALB idle-kill), NOT a connect failure —
                // reset so we reconnect promptly instead of pinning at the cap.
                if reset_backoff_after_pump(elapsed) {
                    warn!(
                        "agent_runtime: WS pump error after {}s of healthy uptime ({e:#}); \
                         resetting back-off and reconnecting in {}s",
                        elapsed.as_secs(),
                        BACKOFF_BASE_MS / 1000
                    );
                    backoff_ms = BACKOFF_BASE_MS;
                } else {
                    warn!(
                        "agent_runtime: WS pump error ({e:#}); retrying in {}s",
                        backoff_ms / 1000
                    );
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        backoff_ms = (backoff_ms * 2).min(BACKOFF_MAX_MS);
    }
}

/// How often [`connect_and_pump`] sends an unsolicited WS Ping to keep the
/// connection from being idle-reaped (Fix (b)).
///
/// Coord's `/ws` subscription is quiet between spawns; the ALB in front of coord
/// has a ~60s idle timeout and silently kills any connection with no traffic for
/// that long (no Close frame — the next `ws.next()` yields `Some(Err)`). A 20s
/// keepalive keeps three pings inside every 60s window so the connection never
/// looks idle. Coord's `/ws` explicitly answers a client Ping with a Pong
/// (coord src/ws.rs), and this recv loop already swallows Pong frames.
const KEEPALIVE_INTERVAL_SECS: u64 = 20;

/// Single connect-and-pump iteration: opens the WS, listens for events,
/// dispatches spawn-requests. Returns on disconnect.
///
/// Coord's `/ws` endpoint is a Redis pub/sub bridge; the subscription is
/// chosen at upgrade time (client-sent Text frames are silently ignored) by
/// the closed-set name the URL from [`coord_ws_url`] carries (`?subscribe=device`),
/// and the device JWT is attached to the upgrade PER CONNECT by
/// `qontinui_runner_lib::coord_ws::connect` — so a reconnect after the ~4 h
/// device-token rollover presents the fresh token, never one captured at
/// startup.
///
/// ## Keepalive (Fix (b))
///
/// The recv loop `tokio::select!`s `ws.next()` against a
/// [`KEEPALIVE_INTERVAL_SECS`] interval that sends a `Ping`. Without it the ALB
/// idle-reaps the quiet subscription at ~60s, producing the connect/disconnect
/// flap. The interval uses [`MissedTickBehavior::Delay`] so a long
/// `handle_message` (a spawn dispatch) doesn't cause a burst of catch-up pings.
///
/// ## Poll-on-connect (Fix (c2))
///
/// Immediately after a successful connect we poll coord for any
/// gate-continuation dispatches that landed in a disconnect GAP (frames the WS
/// missed entirely). See [`fetch_pending_continuations`]. This is the at-least-
/// once replay backstop for Fix (c)'s lost-frame defect: the WS is the fast
/// path, the poll is the catch-up. Dedup against the process-wide
/// [`dispatched_gate_ids`] set keeps a frame delivered by BOTH paths from
/// double-spawning. The same pass replays coord-dispatched AGENT launches
/// ([`pending_launches`]), deduped by `agent_id` at [`deliver_launch`].
async fn connect_and_pump(
    ws_url: &str,
    device_id: uuid::Uuid,
    connected_at: &mut Option<std::time::Instant>,
) -> anyhow::Result<()> {
    use bytes::Bytes;
    use futures_util::{SinkExt, StreamExt};
    use tokio::time::MissedTickBehavior;
    use tokio_tungstenite::tungstenite::Message;

    let mut ws = qontinui_runner_lib::coord_ws::connect(ws_url, "agent_runtime").await?;
    *connected_at = Some(std::time::Instant::now());
    info!("agent_runtime: WS connected for device_id={device_id}");

    // Fix (c2): on every fresh connect, replay any gate-continuation dispatches
    // coord persisted while we were disconnected, then (same tick, back-to-back)
    // any work-unit dispatches, keyed on dispatch_id. Best-effort: a poll failure
    // must never abort the pump.
    //
    // SPAWNED, not awaited. A large pending list can take the whole
    // [`PENDING_LIST_FETCH_TIMEOUT`], and nothing below this point runs
    // until the replay returns: not the keepalive, so the ALB's ~60 s idle timer
    // (see [`KEEPALIVE_INTERVAL_SECS`]) would be running against this replay, and
    // not `ws.next()`, so live frames would wait behind it. A frame and a poll
    // racing for one gate is the ordinary case the in-process claim already
    // arbitrates.
    //
    // Coalesced with every other trigger ([`request_pending_replay`]): a WS flap
    // that reconnects while a replay is still running asks it for one more pass
    // instead of stacking a second pull of the same list on one slow link.
    request_pending_replay(
        device_id,
        ReplayTrigger::Connect,
        &tokio::runtime::Handle::current(),
    );

    let mut keepalive = tokio::time::interval(Duration::from_secs(KEEPALIVE_INTERVAL_SECS));
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The first immediate tick fires at once; skip it so we don't ping before
    // the connection has even settled (the next tick is a full interval out).
    keepalive.tick().await;

    loop {
        tokio::select! {
            // Keepalive: send an unsolicited Ping so the ALB never sees the
            // connection as idle. A send error means the socket is gone — surface
            // it as a pump error so the caller reconnects.
            _ = keepalive.tick() => {
                if let Err(e) = ws.send(Message::Ping(Bytes::new())).await {
                    warn!("agent_runtime: WS keepalive ping send failed: {e:#}");
                    return Err(anyhow::anyhow!("WS keepalive send: {e}"));
                }
            }
            // Inbound frame.
            maybe_msg = ws.next() => {
                let msg = match maybe_msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => {
                        warn!("agent_runtime: WS recv error: {e:#}");
                        return Err(anyhow::anyhow!("WS recv: {e}"));
                    }
                    None => {
                        // Stream ended (peer hung up without a Close frame).
                        return Ok(());
                    }
                };
                let txt = match msg {
                    Message::Text(t) => t.to_string(),
                    Message::Binary(b) => String::from_utf8_lossy(&b).to_string(),
                    Message::Ping(_) | Message::Pong(_) => continue,
                    Message::Close(_) => {
                        info!("agent_runtime: WS closed by peer");
                        return Ok(());
                    }
                    Message::Frame(_) => continue,
                };
                if let Err(e) = handle_message(&txt, device_id).await {
                    warn!("agent_runtime: handle_message error (continuing): {e:#}");
                }
            }
        }
    }
}

/// Parse a WS frame; if it's a spawn-request for this device, dispatch
/// it. Coord's WS surface wraps payloads in a `{channel, body}` envelope
/// for filtering; we attempt to peel that, but fall back to a direct
/// `LaunchPayload` parse for compatibility with simpler test fixtures.
async fn handle_message(txt: &str, device_id: uuid::Uuid) -> anyhow::Result<()> {
    let value: serde_json::Value = serde_json::from_str(txt)?;

    // Envelope shape from coord's `/ws` Redis->WS fanout (coord/src/ws.rs):
    //   {"channel":"events.agent.spawn_requested.<id>","payload":"<json-string>"}
    // where `payload` is the raw Redis message — the LaunchPayload serialized
    // as a STRING. Older/test fixtures used {"channel","body":<object>}; we
    // accept both (see `parse_envelope_payload`). On a miss we log + return Ok:
    // a malformed or foreign frame must never kill the subscribe loop, and a
    // coord predating the closed subscription set delivers its default
    // `events.*` universe on this socket, so there most frames legitimately
    // are not ours. The channel-name filter below is what keeps the new
    // `?subscribe=device` URL harmless against that older coord.
    if let Some(channel) = value.get("channel").and_then(|c| c.as_str()) {
        let spawn_ch = format!("events.agent.spawn_requested.{device_id}");
        let stop_ch = format!("events.agent.stop_requested.{device_id}");
        if channel == spawn_ch {
            // Decision 6: a gate-continuation frame carries coord's MINIMAL
            // payload (no agent_id/worktrees/jwt/claim_token), which can NEVER
            // deserialize into the full `LaunchPayload` the agent-spawn path
            // needs. Route it by its `source` discriminator into the dedicated
            // arm FIRST; only fall back to the `LaunchPayload` parse for the
            // agent-spawn source. This is the fix for the 2026-06-03
            // "dispatched but never consumed" drop.
            if envelope_is_condition_check(&value) {
                // Condition check: coord dispatched an AI session to verify UI
                // conditions via the UI Bridge and report back. Spawn an
                // operator-visible terminal — parallel to gate_continuation but
                // with no worktree / gate ack (there is no gate). Routed FIRST by
                // its `source` discriminator; the three spawn shapes are mutually
                // exclusive.
                match parse_condition_check_payload(&value) {
                    Some(payload) => dispatch_condition_check(payload, device_id),
                    None => warn!(
                        "agent_runtime: condition-check envelope on {channel} had no \
                         parseable payload/body"
                    ),
                }
            } else if envelope_is_gate_continuation(&value) {
                match parse_gate_continuation_payload(&value) {
                    Some(payload) => {
                        // DETACHED, deliberately: `dispatch_gate_continuation`
                        // now awaits the agent-registry check, which can pay a
                        // coord round-trip. `handle_message` runs INLINE in the
                        // WS read loop, so awaiting it here would stall the pump
                        // (missing keepalive ticks → coord drops the connection →
                        // reconnect churn → replay storm). Same reason
                        // `dispatch_condition_check` spawns detached. Outcome
                        // counts matter only on the poll path, which still awaits.
                        tokio::spawn(async move {
                            let _ = dispatch_gate_continuation(
                                payload,
                                device_id,
                                ContinuationDelivery::Payload,
                            )
                            .await;
                        });
                    }
                    None => warn!(
                        "agent_runtime: gate-continuation envelope on {channel} had no \
                         parseable payload/body"
                    ),
                }
            } else {
                match parse_envelope_payload(&value) {
                    Some(payload) => spawn_live_launch(payload),
                    None => {
                        warn!(
                        "agent_runtime: spawn envelope on {channel} had no parseable payload/body"
                    )
                    }
                }
            }
        } else if channel == stop_ch {
            // Operator stop (coord `agents_spawn::post_stop`): cancel the running
            // agent's token so its run loop kills the subprocess and does NOT
            // restart. No-op if this runner isn't running that agent_id.
            match parse_stop_agent_id(&value) {
                Some(agent_id) => {
                    let running_here = request_agent_stop(agent_id);
                    info!(
                        "agent_runtime: stop_requested agent_id={agent_id} (running_here={running_here})"
                    );
                }
                None => {
                    warn!("agent_runtime: stop envelope on {channel} had no parseable agent_id")
                }
            }
        }
        // Any other events.* frame (an older coord's default subscription
        // delivers all of them) is not ours — ignore.
        return Ok(());
    }

    // Bare-payload fallback (used by test fixtures + the no-envelope
    // coord WS variant).
    if value.get("agent_id").is_some() && value.get("worktrees").is_some() {
        let payload: LaunchPayload = serde_json::from_value(value)?;
        if payload.target_device_id != device_id {
            return Ok(());
        }
        spawn_live_launch(payload);
    }
    Ok(())
}

/// Extract a `LaunchPayload` from a coord `/ws` envelope.
///
/// Coord's fanout (`coord/src/ws.rs`) emits `{"channel", "payload": "<json>"}`
/// where `payload` is the raw Redis message — the LaunchPayload serialized as
/// a STRING. Older/test fixtures used `{"channel", "body": <object>}`. Accept
/// both field names, and accept the inner value as a JSON string (`from_str`)
/// or a nested object (`from_value`). Returns `None` if neither yields a
/// parseable payload.
fn parse_envelope_payload(envelope: &serde_json::Value) -> Option<LaunchPayload> {
    let inner = envelope.get("payload").or_else(|| envelope.get("body"))?;
    match inner.as_str() {
        Some(s) => serde_json::from_str(s).ok(),
        None => serde_json::from_value(inner.clone()).ok(),
    }
}

/// Peel a coord `/ws` envelope's inner payload into an owned
/// `serde_json::Value`, accepting both the `payload` (current coord) and
/// legacy `body` field names, and the inner value as a JSON string
/// (`from_str`) or a nested object. Returns `None` if neither yields valid
/// JSON. Shared by the gate-continuation and source-sniffing helpers so the
/// string-vs-object handling stays in lockstep with [`parse_envelope_payload`].
fn envelope_inner_value(envelope: &serde_json::Value) -> Option<serde_json::Value> {
    let inner = envelope.get("payload").or_else(|| envelope.get("body"))?;
    match inner.as_str() {
        Some(s) => serde_json::from_str(s).ok(),
        None => Some(inner.clone()),
    }
}

/// Does this spawn-request envelope carry the gate-continuation discriminator
/// (`source == "gate_continuation"`)? Used to route a frame into the dedicated
/// gate-continuation arm BEFORE attempting the full-`LaunchPayload` parse — the
/// two shapes are mutually exclusive (a gate-continuation frame has no
/// `agent_id`/`worktrees`/`jwt`, so it can never deserialize as a
/// `LaunchPayload`, and vice versa).
fn envelope_is_gate_continuation(envelope: &serde_json::Value) -> bool {
    envelope_inner_value(envelope)
        .and_then(|v| {
            v.get("source")
                .and_then(|s| s.as_str())
                .map(|s| s == GATE_CONTINUATION_SOURCE)
        })
        .unwrap_or(false)
}

/// Extract a [`GateContinuationPayload`] from a coord `/ws` envelope. Mirrors
/// [`parse_envelope_payload`]'s string-or-object inner handling. Returns `None`
/// if the inner JSON does not deserialize into the minimal continuation shape.
fn parse_gate_continuation_payload(
    envelope: &serde_json::Value,
) -> Option<GateContinuationPayload> {
    let inner = envelope_inner_value(envelope)?;
    serde_json::from_value(inner).ok()
}

/// Does this spawn-request envelope carry the condition-check discriminator
/// (`source == "condition_check"`)? Routes a frame into the dedicated
/// condition-check arm BEFORE the gate / full-`LaunchPayload` parses — the three
/// shapes are mutually exclusive by `source`. Mirrors
/// [`envelope_is_gate_continuation`].
fn envelope_is_condition_check(envelope: &serde_json::Value) -> bool {
    envelope_inner_value(envelope)
        .and_then(|v| {
            v.get("source")
                .and_then(|s| s.as_str())
                .map(|s| s == CONDITION_CHECK_SOURCE)
        })
        .unwrap_or(false)
}

/// Extract a [`ConditionCheckPayload`] from a coord `/ws` envelope. Mirrors
/// [`parse_gate_continuation_payload`]'s string-or-object inner handling.
/// Returns `None` if the inner JSON does not deserialize into the condition-check
/// shape.
fn parse_condition_check_payload(envelope: &serde_json::Value) -> Option<ConditionCheckPayload> {
    let inner = envelope_inner_value(envelope)?;
    serde_json::from_value(inner).ok()
}

/// Extract `agent_id` from a coord stop envelope (`{channel, payload|body}`),
/// whose inner is `{"agent_id": "<uuid>", "at": ...}`. Mirrors
/// `parse_envelope_payload`'s string-or-object inner handling.
fn parse_stop_agent_id(envelope: &serde_json::Value) -> Option<uuid::Uuid> {
    let inner = envelope.get("payload").or_else(|| envelope.get("body"))?;
    let obj: serde_json::Value = match inner.as_str() {
        Some(s) => serde_json::from_str(s).ok()?,
        None => inner.clone(),
    };
    obj.get("agent_id")
        .and_then(|v| v.as_str())
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
}

/// Per-agent cancellation registry. A coord `events.agent.stop_requested`
/// frame cancels the token for that agent_id; `run_agent_subprocess` selects
/// on it to kill the subprocess and break WITHOUT restarting. The entry is
/// inserted by [`register_launch_stop`] and removed when its [`LaunchStop`]
/// guard drops — on EVERY exit from the run task, a panic included.
///
/// Each entry carries the registering guard's unique token beside the
/// cancellation token, so a guard only ever removes its OWN entry.
#[allow(clippy::type_complexity)]
fn agent_stops() -> &'static std::sync::Mutex<
    std::collections::HashMap<uuid::Uuid, (u64, tokio_util::sync::CancellationToken)>,
> {
    static AGENT_STOPS: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<uuid::Uuid, (u64, tokio_util::sync::CancellationToken)>,
        >,
    > = std::sync::OnceLock::new();
    AGENT_STOPS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Source of [`LaunchStop`] tokens; unique for the process lifetime.
static NEXT_LAUNCH_STOP_TOKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Cancel a running agent's stop token. Returns true if the agent_id was
/// running on this runner (idempotent: cancelling an already-cancelled token
/// is a no-op).
fn request_agent_stop(agent_id: uuid::Uuid) -> bool {
    if let Some((_, tok)) = lock_recover(agent_stops(), "agent_stops").get(&agent_id) {
        tok.cancel();
        true
    } else {
        false
    }
}

/// A launch's registration in [`agent_stops`]. Created by
/// [`register_launch_stop`] and moved into the run task; dropping it removes
/// the entry exactly once, and only while the entry still carries THIS guard's
/// token. Because the guard is a value the task owns, a panic that unwinds or
/// aborts the task still releases the entry — without it, a panicked launch
/// would leave its agent_id registered forever, every re-delivery would be
/// refused as a duplicate, and coord's row would sit in `spawning`.
#[derive(Debug)]
struct LaunchStop {
    agent_id: uuid::Uuid,
    token: u64,
    cancel: tokio_util::sync::CancellationToken,
}

impl Drop for LaunchStop {
    fn drop(&mut self) {
        let mut stops = lock_recover(agent_stops(), "agent_stops");
        if stops.get(&self.agent_id).map(|(token, _)| *token) == Some(self.token) {
            stops.remove(&self.agent_id);
        }
    }
}

/// Register a coord launch's stop token, refusing a DUPLICATE delivery.
///
/// The duplicate check and the insert happen under ONE hold of the
/// [`agent_stops`] lock, so two deliveries of the same agent_id cannot both
/// register. `None` means the agent_id is already registered on this runner
/// (coord re-dispatches on reconnect, and the `pending-launches` replay
/// re-lists a row until its `consumed` lands): the caller must not start it
/// and must not report it, because the original delivery owns it.
///
/// The entry is held from delivery until the run task has fully settled what
/// it owes coord: a refusal's `spawn-failed` report (delivered or spooled), and
/// for a launch that started, its `consumed` ack (delivered, refused, or
/// spooled). So a second delivery can never slip in between a launch's end and
/// its report reaching coord or the spool; after the entry is released, a
/// spooled `consumed` bars the agent ([`deliver_launch`]) and a spooled refusal
/// is withdrawn by any later admission of it.
fn register_launch_stop(agent_id: uuid::Uuid) -> Option<LaunchStop> {
    let mut stops = lock_recover(agent_stops(), "agent_stops");
    if stops.contains_key(&agent_id) {
        return None;
    }
    let token = NEXT_LAUNCH_STOP_TOKEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let cancel = tokio_util::sync::CancellationToken::new();
    stops.insert(agent_id, (token, cancel.clone()));
    Some(LaunchStop {
        agent_id,
        token,
        cancel,
    })
}

/// What this process knows about one ADMITTED launch, from admission until its
/// run task ends: whether its agent process has started (the only state in
/// which `consumed` may be sent), and whether that ack has been SETTLED —
/// delivered, refused by coord, spooled, or lost with no store.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct AdmittedLaunch {
    started: bool,
    ack_settled: bool,
}

/// The launches this process has ADMITTED and whose run task has not yet
/// ended. A refused, load-deferred or drain-stopped launch is never recorded.
///
/// Bounded (review findings A2, A4, A5): an entry is removed in exactly one
/// place, [`note_launch_run_ended`], when the run task ends — whatever became
/// of the ack, and whether or not the launch ever started — while the launch's
/// stop entry is still held. Nothing else removes one, so no late ack answer
/// can reopen a window. Past the run's end, the duty to bar a re-launch belongs
/// to coord's closed ledger row or, until it is closed, to the spooled ack.
#[allow(clippy::type_complexity)]
fn admitted_launches(
) -> &'static std::sync::Mutex<std::collections::HashMap<uuid::Uuid, AdmittedLaunch>> {
    static ADMITTED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, AdmittedLaunch>>,
    > = std::sync::OnceLock::new();
    ADMITTED.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Record that `agent_id` was admitted. Called while the launch's stop entry
/// is held (see [`register_launch_stop`]).
fn note_launch_admitted(agent_id: uuid::Uuid) {
    lock_recover(admitted_launches(), "admitted_launches")
        .entry(agent_id)
        .or_default();
}

/// Apply `update` to an admitted entry. No-op for an id not recorded.
fn update_admitted(agent_id: uuid::Uuid, update: impl FnOnce(&mut AdmittedLaunch)) {
    if let Some(entry) = lock_recover(admitted_launches(), "admitted_launches").get_mut(&agent_id) {
        update(entry);
    }
}

/// The admitted launch's agent process has spawned for the first time.
fn note_launch_started(agent_id: uuid::Uuid) {
    update_admitted(agent_id, |e| e.started = true);
}

/// The started launch's `consumed` ack has settled, whatever the outcome.
fn note_launch_ack_settled(agent_id: uuid::Uuid) {
    update_admitted(agent_id, |e| e.ack_settled = true);
}

/// Has the admitted `agent_id` started? `false` for an id not recorded.
fn launch_has_started(agent_id: uuid::Uuid) -> bool {
    lock_recover(admitted_launches(), "admitted_launches")
        .get(&agent_id)
        .is_some_and(|e| e.started)
}

/// Is an ack still owed and unsettled for `agent_id` — started, not settled?
fn launch_ack_pending(agent_id: uuid::Uuid) -> bool {
    lock_recover(admitted_launches(), "admitted_launches")
        .get(&agent_id)
        .is_some_and(|e| e.started && !e.ack_settled)
}

/// The admitted launch's run task is done: remove its entry (and any
/// supersession mark). The ONLY removal (see [`admitted_launches`]); called
/// while the stop entry is still held.
fn note_launch_run_ended(agent_id: uuid::Uuid) {
    let mut admitted = lock_recover(admitted_launches(), "admitted_launches");
    let ended = admitted.remove(&agent_id);
    lock_recover(superseded_launches(), "superseded_launches").remove(&agent_id);
    drop(admitted);
    if ended.is_some_and(|e| e.started) {
        note_launch_recently_ended(agent_id, std::time::Instant::now());
    }
}

/// How long a STARTED launch whose run has ended stays barred from a fresh
/// delivery ([`deliver_launch`]). Covers the window in which coord may still
/// list or re-publish it — an ack still in the drain, a ledger row not yet
/// read as closed — without holding the id forever.
const RECENT_END_BAR: Duration = Duration::from_secs(600);

/// Started launches whose run ended within [`RECENT_END_BAR`], with when.
fn recently_ended_launches(
) -> &'static std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>> {
    static RECENT: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    RECENT.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Is an end at `ended_at` still inside the bar at `now`?
fn recent_end_bars(ended_at: std::time::Instant, now: std::time::Instant) -> bool {
    now.saturating_duration_since(ended_at) < RECENT_END_BAR
}

/// Record a started launch's run end, pruning ends already past the bar.
fn note_launch_recently_ended(agent_id: uuid::Uuid, now: std::time::Instant) {
    let mut recent = lock_recover(recently_ended_launches(), "recently_ended_launches");
    recent.retain(|_, ended_at| recent_end_bars(*ended_at, now));
    recent.insert(agent_id, now);
}

/// Did `agent_id` start and end its run on this runner within the bar?
fn launch_recently_ended(agent_id: uuid::Uuid) -> bool {
    let now = std::time::Instant::now();
    lock_recover(recently_ended_launches(), "recently_ended_launches")
        .get(&agent_id)
        .is_some_and(|ended_at| recent_end_bars(*ended_at, now))
}

/// Launches coord SUPERSEDED while this runner was starting them late (it had
/// read them as not started and revoked their tokens). Held until the run
/// task ends, so the run's stop path and tree cleanup read it.
fn superseded_launches() -> &'static std::sync::Mutex<std::collections::HashSet<uuid::Uuid>> {
    static SUPERSEDED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>,
    > = std::sync::OnceLock::new();
    SUPERSEDED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// coord superseded `agent_id`'s launch (`why` names the answer that said so:
/// `spawn-complete`'s 409 or `consumed`'s `already_refused`). Mark it, log it,
/// and stop the agent through the coord-stop path: its stop token is
/// cancelled, so the run loop kills the child and does not restart, and the
/// launch's trees are then removed as for a refused launch.
///
/// Acts ONLY while the launch is admitted — between its admission and the end
/// of its run task, the span its registration is held for — so the mark is
/// never permanent and never cancels a later registration of the same id. The
/// admitted lock is held across the mark and the stop request, so this cannot
/// interleave with [`note_launch_run_ended`]. Returns whether it acted.
fn note_launch_superseded(agent_id: uuid::Uuid, why: &str) -> bool {
    let admitted = lock_recover(admitted_launches(), "admitted_launches");
    if !admitted.contains_key(&agent_id) {
        info!(
            "agent_runtime: agent_id={agent_id}: coord closed the launch ({why}), but it is not admitted on this runner — nothing to stop"
        );
        return false;
    }
    lock_recover(superseded_launches(), "superseded_launches").insert(agent_id);
    let running_here = request_agent_stop(agent_id);
    drop(admitted);
    warn!(
        "agent_runtime: agent_id={agent_id} SUPERSEDED by coord ({why}) — it read the launch as not started and revoked its tokens; stopping the agent (running_here={running_here})"
    );
    true
}

/// The drain's hook for a SPOOLED `consumed` ack that coord answered
/// `already_refused`: stop the agent only when this process holds a live
/// registration for it (an admitted launch whose run task has not ended).
/// An ack spooled by an earlier process, or whose run already ended, has no
/// agent here to stop and is dropped. Returns whether it acted.
pub(crate) fn on_spooled_ack_superseded(agent_id: uuid::Uuid) -> bool {
    let registered = lock_recover(agent_stops(), "agent_stops").contains_key(&agent_id);
    registered
        && note_launch_superseded(agent_id, "a spooled consumed ack answered already_refused")
}

/// The stop reason a launch coord closed carries, wherever its run loop sees
/// the stop.
const COORD_CLOSED_LAUNCH_REASON: &str =
    "coord had closed this launch (superseded, refused or reclaimed)";

/// Did coord supersede `agent_id`'s launch during its current run?
fn launch_was_superseded(agent_id: uuid::Uuid) -> bool {
    lock_recover(superseded_launches(), "superseded_launches").contains(&agent_id)
}

/// Is `agent_id` recorded as admitted (its run task not yet ended)?
#[cfg(test)]
fn launch_was_admitted(agent_id: uuid::Uuid) -> bool {
    lock_recover(admitted_launches(), "admitted_launches").contains_key(&agent_id)
}

/// How long a run task that has ended waits for its started launch's
/// `consumed` ack to settle before releasing its stop entry. The settle is
/// bounded by three 5 s POSTs and 6 s of backoff, so this only waits out an
/// ack still in flight from a run that ended within seconds of starting.
const LAUNCH_ACK_SETTLE_WAIT: Duration = Duration::from_secs(30);

/// Wait (bounded by `limit`) until `agent_id` owes no unsettled ack. Polls the
/// admitted entry; returns at once for a launch that never started.
async fn await_launch_ack_settled(agent_id: uuid::Uuid, limit: Duration) {
    let deadline = tokio::time::Instant::now() + limit;
    while launch_ack_pending(agent_id) {
        if tokio::time::Instant::now() >= deadline {
            warn!(
                "agent_runtime: agent_id={agent_id}'s consumed ack had not settled {}s after its run ended; releasing the launch anyway",
                limit.as_secs()
            );
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Which delivery carried a coord agent launch to [`spawn_run_task`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchDelivery {
    /// The `events.agent.spawn_requested.<device_id>` WS frame.
    LiveFrame,
    /// A `GET /coord/agents/pending-launches` row ([`pending_launches`]).
    PendingReplay,
}

impl LaunchDelivery {
    fn label(self) -> &'static str {
        match self {
            Self::LiveFrame => "live frame",
            Self::PendingReplay => "pending-launches replay",
        }
    }
}

/// What [`deliver_launch`] did with one delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchDeliveryOutcome {
    /// Registered and handed to `start`: this delivery owns the launch.
    Started,
    /// Another delivery of the same agent_id is registered and has not
    /// started its agent (being authorized, held by the drain, materialising,
    /// or settling a refusal report). Left untouched, and owed no ack.
    InFlight,
    /// Another delivery of the same agent_id is registered and its agent
    /// process has started. Not launched again; the caller re-sends `consumed`.
    Running,
    /// A `consumed` ack for this agent_id is waiting in the spool: it started
    /// on this device (in this process or before a restart) and coord has not
    /// yet been told. Not launched again.
    AckSpooled,
    /// This agent_id started and ended its run on this runner within
    /// [`RECENT_END_BAR`]. Not launched again, and owed no ack.
    RecentlyEnded,
}

/// The ONE dedupe seam both deliveries of a coord agent launch go through.
/// `ack_spooled` is whether the spool holds an undelivered `consumed` for this
/// agent (read by the caller: once per pass for the replay, per frame for the
/// live path). Only when it does not, and the agent_id registers
/// ([`register_launch_stop`]), is the payload handed to `start`. A live frame
/// and a replayed `pending-launches` row for one agent_id therefore launch
/// once, whichever arrives first, however close together, and across a
/// restart while the ack is spooled. Synchronous and free of I/O, so the dedupe
/// is tested exactly as both paths run it.
///
/// Both bars — `ack_spooled` and the recent-end bar — are applied only AFTER
/// the registration succeeds, and a delivery they bar drops it again. A run
/// task records its end, and settles (and if need be spools) its ack, while it
/// still holds its registration, so a delivery that registers after that
/// release always sees the record. `ack_spooled` may come from a snapshot taken
/// earlier in the pass; an ack spooled after that snapshot belongs to a launch
/// that started, which the recent-end bar (read here, after registering)
/// covers for [`RECENT_END_BAR`].
fn deliver_launch<S>(
    payload: LaunchPayload,
    delivery: LaunchDelivery,
    ack_spooled: bool,
    start: S,
) -> LaunchDeliveryOutcome
where
    S: FnOnce(LaunchPayload, LaunchStop),
{
    let agent_id = payload.agent_id;
    match register_launch_stop(agent_id) {
        // Registered first, then barred: both bars are read while THIS
        // delivery holds the registration, so neither can race a run task that
        // records its end (or spools its ack) and then drops its own
        // registration — a run releases only after both are recorded.
        Some(registration) if ack_spooled => {
            drop(registration);
            info!(
                "agent_runtime: coord spawn-request agent_id={agent_id} via {} already started on this device (its consumed ack is spooled, awaiting delivery) — not launched again",
                delivery.label()
            );
            LaunchDeliveryOutcome::AckSpooled
        }
        Some(registration) if launch_recently_ended(agent_id) => {
            drop(registration);
            info!(
                "agent_runtime: coord spawn-request agent_id={agent_id} via {} started and ended on this runner within the last {}s — not launched again",
                delivery.label(),
                RECENT_END_BAR.as_secs()
            );
            LaunchDeliveryOutcome::RecentlyEnded
        }
        Some(registration) => {
            info!(
                "agent_runtime: spawn-request received agent_id={} worktrees={} via {}",
                agent_id,
                payload.worktrees.len(),
                delivery.label()
            );
            start(payload, registration);
            LaunchDeliveryOutcome::Started
        }
        None if launch_has_started(agent_id) => {
            info!(
                "agent_runtime: coord spawn-request agent_id={agent_id} via {} is already running on this runner — not launched again",
                delivery.label()
            );
            LaunchDeliveryOutcome::Running
        }
        None => {
            info!(
                "agent_runtime: coord spawn-request agent_id={agent_id} via {} is a duplicate delivery of a launch already registered on this runner — ignored, original left untouched",
                delivery.label()
            );
            LaunchDeliveryOutcome::InFlight
        }
    }
}

/// Per-agent teardown owed once a launch has been ADMITTED (it may have
/// materialized worktrees, a proxy nonce and daemons). Runs on drop, so the
/// run task's panic path pays it as well as its normal end:
/// drop the live-token slot so the proxy nonce hard-fails closed, revoke the
/// nonce registration itself (credential-hygiene Task 5), and stop the
/// per-agent durability + observability daemons. All three are synchronous,
/// idempotent over an agent that registered nothing, and POISON-TOLERANT: this
/// drop also runs during a panic unwind, where a panic on a poisoned lock
/// would abort the runner.
///
/// Keyed by `agent_id` with no token, so it must drop BEFORE the launch's
/// [`LaunchStop`]: while the stop entry is held no re-delivery of the same
/// agent_id can register, so this teardown can never strip a newer run's
/// token, nonces or daemons.
///
/// Holds the two registries and the daemon map it tears down by reference so
/// the drop runs through [`teardown_in`], which a test can drive over poisoned
/// LOCAL instances. Production builds it with [`AgentRunTeardown::global`].
#[allow(clippy::type_complexity)]
struct AgentRunTeardown<'a> {
    agent_id: uuid::Uuid,
    tokens: &'a crate::coord_mcp::AgentTokenRegistry,
    nonces: &'a crate::coord_mcp::NonceRegistry,
    daemons: &'a std::sync::Mutex<
        std::collections::HashMap<uuid::Uuid, crate::agent_daemons::AgentDaemons>,
    >,
}

impl AgentRunTeardown<'static> {
    /// The production teardown, over the process-global registries.
    fn global(agent_id: uuid::Uuid) -> Self {
        AgentRunTeardown {
            agent_id,
            tokens: crate::coord_mcp::AgentTokenRegistry::global(),
            nonces: crate::coord_mcp::NonceRegistry::global(),
            daemons: crate::agent_daemons::registry(),
        }
    }
}

impl Drop for AgentRunTeardown<'_> {
    fn drop(&mut self) {
        teardown_in(self.tokens, self.nonces, self.daemons, self.agent_id);
    }
}

/// The per-agent teardown over explicit registries: live-token removal,
/// proxy-nonce revoke, daemon stop. Every lock it takes recovers a poisoned
/// mutex.
#[allow(clippy::type_complexity)]
fn teardown_in(
    tokens: &crate::coord_mcp::AgentTokenRegistry,
    nonces: &crate::coord_mcp::NonceRegistry,
    daemons: &std::sync::Mutex<
        std::collections::HashMap<uuid::Uuid, crate::agent_daemons::AgentDaemons>,
    >,
    agent_id: uuid::Uuid,
) {
    tokens.remove(agent_id);
    nonces.revoke_agent_proxy_nonces(agent_id);
    crate::agent_daemons::stop_for_agent_in(daemons, agent_id);
}

/// How a coord launch came out of the drain hold.
#[derive(Debug, PartialEq, Eq)]
enum LaunchHold {
    /// The authorization allows the spawn.
    Admitted(crate::agent_authorization::SpawnDecision),
    /// The registry refused it (a standing decision, not a drain deferral).
    Refused(crate::agent_authorization::SpawnDecision),
    /// Coord stopped the agent while it was held.
    Stopped,
}

/// Authorize a coord launch, HOLDING while the device drain defers it: wait
/// for `wait_allowed` (or `stop`), then authorize again. A drain deferral is
/// never returned — only an allow, a registry refusal, or a stop.
async fn hold_launch_for_drain<A, AF, W, WF>(
    mut authorize: A,
    mut wait_allowed: W,
    stop: &tokio_util::sync::CancellationToken,
) -> LaunchHold
where
    A: FnMut() -> AF,
    AF: std::future::Future<Output = crate::agent_authorization::SpawnDecision>,
    W: FnMut() -> WF,
    WF: std::future::Future<Output = ()>,
{
    loop {
        if stop.is_cancelled() {
            return LaunchHold::Stopped;
        }
        let authz = authorize().await;
        if !authz.is_deferred_by_drain() {
            return if authz.allows_spawn() {
                LaunchHold::Admitted(authz)
            } else {
                LaunchHold::Refused(authz)
            };
        }
        info!(
            "agent_runtime: coord launch held — {}",
            authz.reason().unwrap_or("deferred by the device drain")
        );
        tokio::select! {
            _ = stop.cancelled() => return LaunchHold::Stopped,
            _ = wait_allowed() => {}
        }
    }
}

fn spawn_run_task(payload: LaunchPayload, delivery: LaunchDelivery, ack_spooled: bool) {
    // A DUPLICATE delivery of a launch this runner already holds is refused in
    // [`deliver_launch`], atomically with the stop registration: a second
    // insert would overwrite the live run's stop token and make it
    // unstoppable. It is NOT reported as spawn-failed: the original delivery
    // owns the launch, and a failure post would tell coord otherwise. A
    // delivery of a launch whose agent is RUNNING re-sends `consumed`, so a
    // lost ack is healed by the next replay pass rather than re-listed.
    let agent_id = payload.agent_id;
    // Machine-load ADMISSION for a pending-list pass row is taken in the START
    // closure: `deliver_launch` runs it synchronously, and only on its
    // `Started` arm, so it is still in the pass's order, while a duplicate
    // (in flight, running, ack-spooled or recently ended) takes no live
    // reading and records no pressure stop. The pass delivers its rows in
    // coord's precedence order, and only an admission taken in that order —
    // reserving its projected-cost unit before the next row is judged — lets
    // the lowest rank win the headroom (plan
    // `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
    // Phase 4). A live WS frame has no order to keep, so it is NOT admitted
    // here: the WS pump must not run the load reads inline, and its task admits
    // itself, as it always has.
    let outcome = deliver_launch(payload, delivery, ack_spooled, move |payload, stop| {
        let pre_admission = (delivery == LaunchDelivery::PendingReplay).then(|| {
            admit_launch(
                &live_terminal_predicate(),
                &crate::resource_guard::AdmissionReading::live,
            )
        });
        start_launch_task(payload, stop, pre_admission)
    });
    if outcome == LaunchDeliveryOutcome::Running {
        // One live attempt and no spool: the start already settled (and, if it
        // had to, spooled) this ack; this only shortcuts a lost one.
        tokio::spawn(async move {
            if pending_launches::post_launch_consumed(agent_id).await == ConsumedAnswer::Superseded
            {
                note_launch_superseded(agent_id, "consumed answered already_refused");
            }
        });
    }
}

/// A live `spawn_requested` frame's launch: reads the spool for this one agent
/// (live frames are rare enough to read it per frame), then the shared seam.
fn spawn_live_launch(payload: LaunchPayload) {
    let spooled = pending_launches::spooled_ack_agents_now();
    let ack_spooled = spooled.contains(&payload.agent_id);
    spawn_run_task(payload, LaunchDelivery::LiveFrame, ack_spooled);
}

/// The run task for a launch [`deliver_launch`] registered: authorize
/// (holding through a drain), admit under machine load, ack `consumed`, run.
///
/// `pre_admission` is the admission a pending-list pass took in rank order
/// ([`spawn_run_task`]); `None` (a live frame) admits inside the task. Either
/// way it is ACTED on after the registry authorization, so a registry refusal
/// is still the one reported when both refuse.
fn start_launch_task(
    payload: LaunchPayload,
    stop_registration: LaunchStop,
    pre_admission: Option<Result<AnchorReservation, String>>,
) {
    let agent_id = payload.agent_id;
    let stop = stop_registration.cancel.clone();
    let admitted_at_delivery = std::sync::Mutex::new(pre_admission);
    tokio::spawn(async move {
        // Owned by the task: its drop removes the stop entry on every exit
        // route below, a panic unwinding the task included.
        let stop_registration = stop_registration;
        // Until its first process starts, this launch ends when the runner
        // begins to stop, and is given back to coord through this spool
        // ([`stopping::launch_step`]).
        let spool = crate::session::closeout_spool::global();
        let progress = stopping::StartProgress::default();
        // Agent-registry spawn authorization (plan
        // `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c, served
        // clause `agent-spawn-authorization`). This is coord's primary
        // auto-dispatch funnel (`events.agent.spawn_requested.<device_id>`):
        // coord hands the runner a full launch payload and the agent runs on
        // the user's own AI quota, outliving the request entirely. Standing
        // per-path opt-in, default OFF for a fresh user.
        //
        // Inside the task, not before it: `authorize_spawn` can pay a coord
        // round-trip and both callers sit inline in the WS pump, which must
        // keep serving keepalives. The stop-token entry is registered
        // synchronously above (so an immediate stop request still finds the
        // agent) and is removed here on refusal; nothing else has been
        // created yet, so there is no other state to unwind.
        //
        // Coord-dispatched, so autonomous (plan
        // `2026-09-13-drained-runner-never-reaches-idle` D3). Coord's own seam
        // already withholds `spawn_requested` from a drained device; this is
        // defence in depth for a frame published just before the drain landed.
        // A drain deferral is HELD, not reported as a failure: the launch waits
        // (stoppable by coord's stop request) and is re-authorized the moment
        // autonomous spawns may run. The boot read comes first so a launch
        // delivered at boot is not judged against the not-yet-read state.
        let held = async {
            crate::coord_drain_state::await_boot_read(Duration::from_secs(15)).await;
            hold_launch_for_drain(
                || {
                    crate::agent_authorization::authorize_spawn(
                        None,
                        crate::agent_authorization::SpawnPath::StandingContinuation,
                        crate::agent_authorization::DrainAdmission::work(
                            crate::coord_drain_state::SpawnOrigin::CoordDispatch,
                            format!("agent:{agent_id}"),
                        ),
                    )
                },
                || {
                    // Held by the drain: give the delivery-time admission (and
                    // its unit) back now rather than pin headroom through the
                    // hold; the launch is re-admitted against a fresh reading
                    // once it ends.
                    drop(lock_recover(&admitted_at_delivery, "launch_admission").take());
                    crate::coord_drain_state::wait_until_allowed(
                        crate::coord_drain_state::SpawnOrigin::CoordDispatch,
                    )
                },
                &stop,
            )
            .await
        };
        let Some(hold) = stopping::launch_step(agent_id, &progress, spool.as_deref(), held).await
        else {
            drop(stop_registration);
            return;
        };
        let admission = admitted_at_delivery
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let authz = match hold {
            LaunchHold::Admitted(authz) | LaunchHold::Refused(authz) => authz,
            LaunchHold::Stopped => {
                info!(
                    "agent_runtime: coord spawn-request agent_id={agent_id} was stopped while \
                     held by the device drain — nothing was launched"
                );
                // The guard owns the entry: dropping it removes the registration
                // exactly once, and only while the entry still carries THIS
                // launch's token. A raw `remove` here would strip a re-delivered
                // launch's newer entry in the race the token exists to prevent.
                drop(stop_registration);
                return;
            }
        };
        if !authz.allows_spawn() {
            let reason = format!(
                "agent-registry spawn authorization refused this launch ({}): {}",
                authz.label(),
                authz.reason().unwrap_or("no reason recorded")
            );
            warn!("agent_runtime: coord spawn-request agent_id={agent_id} NOT launched — {reason}");
            // Report a TERMINAL outcome to coord, and only THEN release the
            // registration: until the report is delivered or spooled a second
            // delivery of this agent reads `InFlight` rather than racing it. `run_agent_subprocess` is the
            // only thing that posts spawn_complete/spawn_failed, so returning
            // silently would leave coord's agent row in `spawning` forever and
            // re-dispatch the same request on every reconnect — an endless
            // dispatch/refuse loop. A registry refusal is a standing decision,
            // so it is reported as a plain failure: "this device will not run
            // it, and here is why". (A LOAD refusal, below, is not standing and
            // is reported differently.)
            report_spawn_failed(agent_id, &reason, None, 0, None).await;
            drop(stop_registration);
            return;
        }
        // Machine-load backstop (plan
        // `2026-09-12-pr-fixer-spawns-default-on-bounded-and-coordinated-with-the-author`
        // Phase 1c): the SAME memory + thread guard the gate-continuation path
        // applies (`AdmissionReading::live`: the lanes `probe_for_spawn`
        // composes, charged with every spawn admitted and not yet running),
        // deferring on any tripped lane. Taken at delivery (above) unless a
        // drain hold gave it back, in which case it is taken now. An admitted
        // launch holds one projected-cost unit until its agent process starts
        // (see `admit_launch`). Acted on BEFORE `run_agent_subprocess`, which
        // is where the path rewrite, account resolution and worktree
        // materialization all happen — so a refused launch leaves no worktree,
        // no daemon and no proxy nonce behind; only the stop-token entry
        // exists, released when its guard drops.
        //
        // A launch payload has no deferred ack (continuations have
        // `continuation-deferred`; launches only `spawn-complete` /
        // `spawn-failed`). So a load refusal is posted as `spawn-failed` with a
        // reason beginning `deferred_load:`, which coord treats as RE-OFFERABLE:
        // it abandons the allocation and retires the dispatch dedup marker, so
        // the work is offered again on a later pass rather than latched failed.
        let admission = admission.unwrap_or_else(|| {
            admit_launch(
                &live_terminal_predicate(),
                &crate::resource_guard::AdmissionReading::live,
            )
        });
        let spawn_unit = match admission {
            Ok(unit) => unit,
            Err(reason) => {
                info!(
                    "agent_runtime: coord spawn-request agent_id={agent_id} deferred under \
                     machine load, NOT launched — {reason}"
                );
                // Settled (delivered or spooled) BEFORE the registration is
                // released, so a second delivery cannot start between the two;
                // a later admission withdraws the spooled report.
                report_launch_deferral(agent_id, &reason).await;
                drop(stop_registration);
                return;
            }
        };
        // ADMITTED. Recorded while the stop entry is still held, so no later
        // delivery of this agent_id — live frame or replay — launches it again
        // in this process (`register_launch_stop`). Any refusal of this agent
        // spooled earlier (a `deferred_load:` report still in the outbox) is
        // withdrawn: it is superseded, and replaying it now would tell coord a
        // running agent never started (review finding A2).
        //
        // The `consumed` ack is NOT sent here. Admission is not a start: the
        // worktree materialisation inside `run_agent_subprocess` is where most
        // launches fail (12 of 21 in Phase 0, coord finding
        // cb6af09b-4c16-4e75-85b5-aff1474b9e77), that failure must reach coord
        // as `spawn-failed`, and coord ignores a `spawn-failed` that arrives
        // after `consumed`. The ack
        // is sent from `run_agent_subprocess` once the agent process has
        // actually spawned ([`ack_launch_started`]).
        note_launch_admitted(agent_id);
        withdraw_spooled_refusals(agent_id, spool.as_deref());
        // Armed from admission on: `run_agent_subprocess` may register a proxy
        // nonce, a live agent token and daemons, and a panic inside it must not
        // leak them. See [`AgentRunTeardown`].
        let teardown = AgentRunTeardown::global(agent_id);
        // The projected-cost unit, parked for `run_agent_subprocess`'s first
        // start to settle; settled at the latest when this guard drops.
        let spawn_unit = LaunchSpawnUnit::hold(agent_id, spawn_unit);
        let run = run_agent_subprocess(payload, stop, progress.clone());
        if let Some(Err(e)) =
            stopping::launch_step(agent_id, &progress, spool.as_deref(), run).await
        {
            error!("agent_runtime: run_agent_subprocess failed: {e:#}");
        }
        drop(spawn_unit);
        // The run task is fully done: per-agent teardown FIRST, then the stop
        // entry LAST — reverse declaration order, the order a panic drops them
        // in too. The teardown is keyed by agent_id alone, so it must run while
        // the stop entry still bars a re-delivery of this agent_id from
        // registering; otherwise it could strip a newer run's token, nonces and
        // daemons.
        drop(teardown);
        // Still under the stop entry: a started launch's `consumed` ack must
        // settle (delivered, refused or spooled) before the registration goes,
        // then the admitted entry is removed — its only removal.
        await_launch_ack_settled(agent_id, LAUNCH_ACK_SETTLE_WAIT).await;
        note_launch_run_ended(agent_id);
        drop(stop_registration);
    });
}

/// Settle the launch-ledger `consumed` ack for a launch that has STARTED: its
/// worktrees are materialised and its agent process has spawned (the point the
/// `spawn-complete` report also marks). Bounded retry, then the durable spool
/// ([`settle_launch_consumed`]); whatever the outcome, the admitted entry is
/// marked settled so the run task's end can release the launch.
///
/// Only ever called from `run_agent_subprocess` on the first successful spawn —
/// never at admission. coord treats `consumed` as final and ignores a later
/// `spawn-failed`, so an ack sent before the start would swallow a
/// materialisation failure (a worktree `add` refused with `invalid reference`
/// was 12 of 21 launch failures in the plan's Phase 0 — coord finding
/// `cb6af09b-4c16-4e75-85b5-aff1474b9e77`, from coord CloudWatch
/// 2026-11-16..30), which must instead reach coord as `spawn-failed`.
async fn ack_launch_started(agent_id: uuid::Uuid) {
    note_launch_started(agent_id);
    let spool = crate::session::closeout_spool::global();
    let ack = settle_launch_consumed(
        agent_id,
        LAUNCH_CONSUMED_ATTEMPTS,
        launch_deferral_retry_delay,
        || pending_launches::post_launch_consumed(agent_id),
        spool.as_deref(),
    )
    .await;
    debug!("agent_runtime: agent_id={agent_id} consumed ack settled: {ack:?}");
    on_ack_settled(agent_id, ack);
}

/// Record a settled ack, and stop the agent when coord answered that it had
/// already superseded the launch.
fn on_ack_settled(agent_id: uuid::Uuid, ack: LaunchAckSettlement) {
    if ack == LaunchAckSettlement::Superseded {
        note_launch_superseded(agent_id, "consumed answered already_refused");
    }
    note_launch_ack_settled(agent_id);
}

/// Live attempts for a started launch's `consumed` ack before it is spooled.
/// The same bound (and 2 s / 4 s backoff) as a launch deferral report: at most
/// three 5 s POSTs and 6 s of backoff, off the spawn path.
const LAUNCH_CONSUMED_ATTEMPTS: u32 = 3;

/// One `consumed` POST's answer
/// ([`pending_launches::post_launch_consumed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsumedAnswer {
    /// 2xx: the ledger row is closed.
    Delivered,
    /// 2xx `already_refused`: coord superseded the launch. Not a delivery.
    Superseded,
    /// 404/409/422, or 403 naming `not_target_device`: coord's verdict on the
    /// ack.
    Rejected,
    /// Anything else: retry, then spool.
    Undelivered,
}

/// What finally became of an admitted launch's `consumed` ack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LaunchAckSettlement {
    /// coord took it (2xx): the ledger row is closed.
    Delivered,
    /// coord answered `already_refused`: it superseded this launch. Never
    /// retried, never spooled, never counted as delivered; the agent is
    /// stopped ([`note_launch_superseded`]).
    Superseded,
    /// coord refused it — a 404 (a coord predating the ledger has no route),
    /// 409, 422, or a 403 naming `not_target_device`. Its verdict; never
    /// spooled.
    Rejected,
    /// Undelivered after every live attempt and written to the session outbox;
    /// the `CoordSync` drain delivers it, and until then it bars a re-launch
    /// across a restart.
    Spooled,
    /// Undelivered and no durable store (no spool installed, or its write
    /// failed). Logged at warn.
    Lost,
}

/// Post the `consumed` ack up to `attempts` times (retrying only the
/// undelivered class), then settle it: still UNDELIVERED → spooled
/// ([`crate::session::launch_consumed_spool`]). Never a single fire-and-forget
/// POST: an ack that is neither delivered nor durably kept is what lets a
/// restarted runner launch the same agent again.
async fn settle_launch_consumed<P, Fut>(
    agent_id: uuid::Uuid,
    attempts: u32,
    retry_delay: fn(u32) -> Duration,
    mut post: P,
    spool: Option<&crate::session::closeout_spool::CloseoutSpool>,
) -> LaunchAckSettlement
where
    P: FnMut() -> Fut,
    Fut: std::future::Future<Output = ConsumedAnswer>,
{
    let mut outcome = ConsumedAnswer::Undelivered;
    for attempt in 0..attempts {
        outcome = post().await;
        if outcome != ConsumedAnswer::Undelivered {
            break;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(retry_delay(attempt)).await;
        }
    }
    match outcome {
        ConsumedAnswer::Delivered => LaunchAckSettlement::Delivered,
        ConsumedAnswer::Superseded => LaunchAckSettlement::Superseded,
        ConsumedAnswer::Rejected => LaunchAckSettlement::Rejected,
        ConsumedAnswer::Undelivered => {
            let Some(spool) = spool else {
                warn!(
                    "agent_runtime: launch consumed agent_id={agent_id} NOT delivered after {attempts} attempt(s) and NO durable spool is installed — a runner restart before coord hears it may re-launch this agent"
                );
                return LaunchAckSettlement::Lost;
            };
            match crate::session::launch_consumed_spool::spool_launch_consumed(spool, agent_id) {
                Ok(spooled) => {
                    warn!(
                        "agent_runtime: launch consumed agent_id={agent_id} NOT delivered after {attempts} attempt(s) — spooled to the session outbox (lane {}, seq {}); the coord drain delivers it",
                        spooled.session_id, spooled.seq
                    );
                    LaunchAckSettlement::Spooled
                }
                Err(e) => {
                    warn!(
                        "agent_runtime: launch consumed agent_id={agent_id} NOT delivered after {attempts} attempt(s) and the outbox spool FAILED ({e}) — a runner restart before coord hears it may re-launch this agent"
                    );
                    LaunchAckSettlement::Lost
                }
            }
        }
    }
}

/// Withdraw any spooled `spawn-failed` report for an agent being admitted
/// ([`crate::session::spawn_report_spool::withdraw_spawn_failed`]). Best
/// effort: a failed withdraw is logged and the stale report may still reach
/// coord. coord's rule that `refused_at` is stamped only while `consumed_at` is
/// unset helps only if this launch's `consumed` lands first.
fn withdraw_spooled_refusals(
    agent_id: uuid::Uuid,
    spool: Option<&crate::session::closeout_spool::CloseoutSpool>,
) {
    let Some(spool) = spool else {
        return;
    };
    match crate::session::spawn_report_spool::withdraw_spawn_failed(spool, agent_id) {
        Ok(0) => {}
        Ok(n) => info!(
            "agent_runtime: agent_id={agent_id} admitted — withdrew {n} spooled spawn-failed report(s) it supersedes"
        ),
        Err(e) => warn!(
            "agent_runtime: agent_id={agent_id} admitted, but withdrawing its spooled spawn-failed report(s) failed ({e})"
        ),
    }
}

// =============================================================================
// Gate-continuation path (Decision 6) + replay backstop (Fix (c2))
// =============================================================================

/// One row of coord's `GET /coord/agents/pending-continuations` response.
///
/// Wire contract (FIXED, coded against exactly):
/// `{"pending": [{"gate_id", "payload": {…}, "dispatched_at"}], "total": N}`,
/// where `payload` is the EXACT spawn-payload object coord publishes on the WS
/// channel (same shape [`GateContinuationPayload`] parses, now carrying
/// `gate_id`). Rows are dispatched-but-unconsumed within coord's replay window.
#[derive(Debug, Clone, Deserialize)]
struct PendingContinuation {
    gate_id: uuid::Uuid,
    payload: GateContinuationPayload,
    /// Threaded onto the payload ([`GateContinuationPayload::dispatched_at`])
    /// so the outcome post names the episode it consumes.
    #[serde(default)]
    dispatched_at: Option<String>,
    /// Coord's `coord.gates.continuation_spawn_attempts` for this row: the
    /// counter coord's re-drive CAS (`continuation_spawn_retry::REDRIVE_SQL`)
    /// bumps in the SAME statement that re-arms the row. It is the re-delivery
    /// episode key the poll path dispatches under
    /// ([`PendingContinuation::dispatch_attempt`]), because coord re-drives a
    /// row without rewriting its persisted payload — so the payload's `retry`
    /// block alone reads attempt 0 on every re-listing (plan
    /// `2026-10-09-a-re-listed-gate-continuation-is-silently-dropped-and-a-deferral-streak-has-no-clock` D1).
    ///
    /// Absent (an older coord), `null`, negative or unreadable all read 0 —
    /// never a parse failure, because one bad row must not drop the whole
    /// pending list.
    #[serde(default, deserialize_with = "deserialize_lenient_spawn_attempts")]
    continuation_spawn_attempts: u32,
    /// coord's spawn precedence stamped on the row ([`precedence`]); wins over
    /// the payload's own block in the pass's merge.
    #[serde(default, deserialize_with = "deserialize_lenient_precedence")]
    precedence: Option<Precedence>,
}

impl PendingContinuation {
    /// The re-delivery attempt this poll row is dispatched under:
    /// `max(payload.retry.attempt, continuation_spawn_attempts)`.
    ///
    /// Either source can only RAISE the attempt, and coord raises
    /// `continuation_spawn_attempts` only inside the CAS that re-arms the row,
    /// so the runner never sees a "new" episode coord did not create. If
    /// coord's `retry` block and this counter ever number episodes
    /// differently, `max()` can over-advance by one but never under-advance (a
    /// dropped re-delivery — the defect this exists to close). Coord has NO
    /// backstop for an over-advance: its consume claim carries no attempt and
    /// answers every copy, so the in-process dedupe is the only guard against a
    /// double spawn. That is why a poll row may advance the episode only past
    /// a `Sealed` or `Released` claim, never past a `Held` one (see
    /// [`gate_claim_verdict`]).
    fn dispatch_attempt(&self) -> u32 {
        self.payload
            .retry_attempt()
            .max(self.continuation_spawn_attempts)
    }
}

/// Lenient reader for [`PendingContinuation::continuation_spawn_attempts`]:
/// a non-negative integer (or a numeric string) that fits a `u32` is taken;
/// anything else — `null`, a negative, a float, out of range, garbage — reads
/// 0 with no error.
fn deserialize_lenient_spawn_attempts<'de, D>(d: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(d)?;
    let parsed = match &value {
        serde_json::Value::Number(n) => n.as_u64(),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    // Out of range reads 0 too: saturating to u32::MAX would pin the gate's
    // claim above every attempt coord could ever send.
    Ok(parsed.map_or(0, |n| u32::try_from(n).unwrap_or(0)))
}

/// The envelope of coord's `GET /coord/agents/pending-continuations` response.
#[derive(Debug, Clone, Deserialize)]
struct PendingContinuationsResponse {
    #[serde(default)]
    pending: Vec<PendingContinuation>,
    #[serde(default)]
    #[allow(dead_code)]
    total: i64,
}

/// The `continuation_consumed_outcome` tokens **this runner** can honestly
/// write.
///
/// coord's vocabulary is wider than this: `work_completed` and `work_abandoned`
/// are deliberately ABSENT here and must never be added. Both are claims about
/// whether the work happened, and the runner cannot observe that — it sees a PTY
/// open and a PTY close. Only the session itself can answer that question, which
/// is why the gate identity is injected into its environment
/// (`QONTINUI_GATE_ID` / `QONTINUI_GATE_DEVICE_ID`) and the session is the
/// AUTHORITATIVE producer. This enum is the runner's fallback vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContinuationOutcome {
    /// The spawn attempt succeeded — a process started. Says nothing at all
    /// about whether any work happened.
    Spawned,
    /// The spawn attempt failed; nothing was ever running.
    SpawnFailed,
    /// The spawned session's PTY exited and the session never reported a work
    /// outcome of its own.
    ///
    /// **Not `work_abandoned`** — that means "the session said it gave up",
    /// which is a statement the session makes, not one the runner may make on
    /// its behalf. **Never `work_completed`**: a session that exits cleanly
    /// having done nothing is precisely the case this whole mechanism exists to
    /// detect, so inferring success from a clean exit would re-create the defect
    /// one layer up.
    WorkUnreported,
}

impl ContinuationOutcome {
    /// The wire token coord's `normalize_consume_outcome` accepts. Byte-stable:
    /// coord matches these exactly and a rename is a wire break.
    ///
    /// `work_unreported` is the NEWEST of the three and lands in coord's
    /// `CONSUME_OUTCOME_TOKENS` / `is_work_outcome` in the same wave as this
    /// change (plan `2026-09-01-continuation-work-outcome-has-no-producer`).
    /// Against a coord that predates it the route answers **400** and
    /// [`post_continuation_outcome`] records [`OutcomeAck::NoVerdict`] — loud
    /// and harmless, never a false "recorded"; the gate simply keeps whatever
    /// it already had. This PR must therefore land AFTER the coord half.
    fn wire(self) -> &'static str {
        match self {
            Self::Spawned => "spawned",
            Self::SpawnFailed => "spawn_failed",
            Self::WorkUnreported => "work_unreported",
        }
    }

    /// Whether `recorded` (the value coord says it actually persisted) is THIS
    /// outcome.
    ///
    /// Not equality: coord persists a bare marker when there is no detail but
    /// `"<marker>: <first line, ≤200 chars>"` when there is, so a
    /// `spawn_failed` write reads back as `"spawn_failed: terminal session
    /// create failed"`. The markers are mutually non-prefixing, so a
    /// marker-plus-separator test is exact.
    fn matches_recorded(self, recorded: &str) -> bool {
        marker_matches(self.wire(), recorded)
    }
}

/// What coord's 200 said about an outcome POST — read from `outcome_recorded`,
/// never assumed from the status code.
///
/// The route returns 200 for a REFUSED outcome write too (the consume ack IS
/// recorded; only the outcome claim was rejected), so the status alone cannot
/// distinguish "persisted" from "silently declined". `outcome_recorded` carries
/// the value `continuation_consumed_outcome` actually holds now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OutcomeAck {
    /// coord echoed back the token we posted — it landed.
    Recorded,
    /// coord echoed a DIFFERENT standing value: our write matched zero rows and
    /// did not land. Carries what `continuation_consumed_outcome` actually
    /// reads now (a `null` echo becomes `"<null>"`).
    Superseded(String),
    /// No verdict is available: no coord base or client, a transport failure, a
    /// non-2xx, an unparseable body, or a 200 with no `outcome_recorded` field.
    /// **UNKNOWN, never "recorded"** — the transport-level cause is logged where
    /// it happens.
    NoVerdict,
}

/// Body for `POST /coord/gates/{gate_id}/continuation-consumed`.
///
/// Two shapes over the SAME route (coord's claim-then-outcome contract):
/// - `{device_id}` (no outcome) = the CLAIM, posted BEFORE spawning.
/// - `{device_id, outcome, detail?}` = the OUTCOME, posted AFTER the spawn
///   attempt resolves (`spawned` / `spawn_failed`) or after the spawned
///   session's PTY exits without reporting (`work_unreported`).
///
/// `outcome`/`detail`/`claude_code_session_id` are
/// `skip_serializing_if = Option::is_none` so the claim post serializes to
/// exactly `{device_id}` (byte-identical to the pre-restructure body coord
/// already accepts as the claim).
///
/// `claude_code_session_id` is the Claude Code session uuid this runner PINNED
/// for the spawned continuation (`--session-id <uuid>`). It rides the `spawned`
/// OUTCOME post — never the claim — and coord stamps it onto the continuation's
/// placeholder `coord.sessions` row (plan
/// `2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state`
/// Phase 1). A coord that predates the field ignores it (serde default).
#[derive(Debug, Clone, Serialize)]
struct ContinuationConsumedBody {
    device_id: uuid::Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    claude_code_session_id: Option<String>,
    /// The dispatch episode ([`GateContinuationPayload::dispatched_at`]),
    /// echoed verbatim on the OUTCOME shape only; coord records nothing (200,
    /// null echo) when it names a different episode than the row's.
    #[serde(skip_serializing_if = "Option::is_none")]
    dispatched_at: Option<String>,
}

impl ContinuationConsumedBody {
    /// The CLAIM body — no outcome. Posted before spawning.
    fn claim(device_id: uuid::Uuid) -> Self {
        Self {
            device_id,
            outcome: None,
            detail: None,
            claude_code_session_id: None,
            dispatched_at: None,
        }
    }

    /// The OUTCOME body — one [`ContinuationOutcome`] token plus an optional
    /// first-line detail. Posted after the spawn attempt resolves, or after the
    /// spawned session's PTY exits without having reported.
    ///
    /// `claude_code_session_id` is the pinned Claude session uuid; callers pass
    /// `Some` only on the [`ContinuationOutcome::Spawned`] post (the one moment
    /// it is both known and meaningful), `None` everywhere else.
    fn outcome(
        device_id: uuid::Uuid,
        outcome: ContinuationOutcome,
        detail: Option<String>,
        claude_code_session_id: Option<String>,
    ) -> Self {
        Self {
            device_id,
            outcome: Some(outcome.wire()),
            detail,
            claude_code_session_id,
            dispatched_at: None,
        }
    }

    /// Name the dispatch episode this outcome consumes (`None` = unknown,
    /// omitted from the body).
    fn at_episode(mut self, dispatched_at: Option<String>) -> Self {
        self.dispatched_at = dispatched_at;
        self
    }
}

/// The runner's decision after POSTing the consume CLAIM, derived purely from
/// the claim response (status + body). Factored out as a pure fn
/// ([`decide_spawn`]) so the 200 / 409-cancelled / 409-superseded /
/// 409-rerouted / 409-wrong_device / error branches are unit-testable without
/// a live coord.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SpawnDecision {
    /// Claim accepted (HTTP 200) → proceed to spawn.
    Spawn,
    /// Claim rejected (HTTP 409 `{"error":"cancelled", ...}`) → the continuation
    /// was withdrawn upstream; SKIP the spawn. Carries the cancel reason (if any)
    /// for the INFO log.
    SkipCancelled { reason: Option<String> },
    /// Claim refused (HTTP 409 `{"error":"superseded","winner_gate_id",
    /// "winner_state","supersession_key"}`) → coord folded this follow-up
    /// behind a sibling continuation for the same landed PR (the WINNER) and
    /// stamped the deferral itself; SKIP the spawn and RELEASE the local
    /// dispatch claim, because the row stays pending on coord and is
    /// re-listed (it proceeds later if the winner is released). Carries the
    /// winner's gate id when the body names one.
    ///
    /// Unrelated to [`OutcomeAck::Superseded`], which is about the OUTCOME
    /// write after a spawn not landing; this is the CLAIM before a spawn
    /// being refused.
    SkipSuperseded { winner_gate_id: Option<uuid::Uuid> },
    /// Claim refused (HTTP 409 `{"error":"rerouted","target_device_id",
    /// "rerouted_from"}`) → coord re-targeted this continuation to ANOTHER
    /// device after this one kept deferring its spawn (thread pressure), and
    /// our claim is the stale retry of a frame we still held locally. The row
    /// is no longer ours: SKIP the spawn, post NO outcome and NO deferral, and
    /// RELEASE the local dispatch claim. Spawning here — which is what the old
    /// "any other 409" arm did — is a double spawn, because the new target
    /// spawns the same continuation. Carries the new target device when the
    /// body names one as a UUID, for the INFO log only; the refusal itself is
    /// authoritative either way.
    ///
    /// Plan `2026-09-23-a-continuation-is-not-dispatched-until-the-spawn-actually-occurs`,
    /// Phase 3.
    SkipRerouted {
        target_device_id: Option<uuid::Uuid>,
    },
    /// Claim refused (HTTP 409 `{"error":"already_consumed","consumed_by",
    /// "consumed_at","consumed_outcome"}`) → ANOTHER device already claimed
    /// this continuation, and our claim is the loser's (typically a replayed
    /// frame this device still held). The row is consumed on coord and belongs
    /// to that device: SKIP the spawn, post NO outcome (coord's `consumed_by`
    /// guard would refuse it) and NO deferral (coord stamps a deferral only on
    /// an unconsumed row), and SEAL the local dispatch attempt exactly as the
    /// [`SpawnDecision::Spawn`] arm does, so no replayed copy of this attempt
    /// spawns. A legitimate coord re-drive (which increments the attempt) is
    /// claimed afresh by the poll row at that newer attempt; a WS frame
    /// carries no retry, so it claims at attempt 0, meets the seal and is
    /// dropped, and the re-drive lands up to one backstop poll tick later —
    /// the same as after an accepted `Spawn` seal. Carries the consumer device when the body names
    /// one as a UUID, for the INFO log only.
    ///
    /// Plan `2026-11-21-a-continuation-claim-from-a-second-device-is-answered-consumed-so-both-devices-spawn`,
    /// D2.
    SkipAlreadyConsumed { consumed_by: Option<uuid::Uuid> },
    /// Claim refused (HTTP 409 with a JSON body whose `error` is a string this
    /// build does not name — `expired`, or any refusal coord adds later) → every 409 the consume route answers is a refusal by
    /// contract, so a structured one this build cannot name is still a
    /// refusal: SKIP the spawn, post NO outcome and NO deferral, and RELEASE
    /// the local dispatch claim, because the row's state behind an unnamed
    /// refusal is unknown and coord's stall watcher, not the runner, owns a row
    /// that is refused forever. Carries the `error` string for the WARN log.
    /// An empty or non-JSON 409 is NOT this: the runner cannot tell a refusal
    /// from a proxy or transport artefact there, so it stays
    /// [`SpawnDecision::SpawnDespiteClaimError`].
    ///
    /// Plan `2026-11-21-a-continuation-claim-from-a-second-device-is-answered-consumed-so-both-devices-spawn`,
    /// D3.
    SkipRefused { error: String },
    /// Claim refused (HTTP 409 `{"error":"wrong_device","target_device_id"}`)
    /// → the continuation is `pin: "strict"` and this device is NOT its pin:
    /// "this device or nothing", for work that is local to the pinned device
    /// (its files, logs, scheduled tasks). SKIP the spawn, post NO outcome and
    /// NO deferral, and RELEASE the local dispatch claim. Spawning here — what
    /// the "any other 409" arm below does for a runner that predates this
    /// variant — starts a session that can only report `work_misrouted`, a
    /// RAM-holding process spawned to refuse. Coord wrote nothing and left the
    /// row pending at its pin, so the pin's own poll still delivers it.
    /// Carries the pin when the body names it as a UUID, for the INFO log only.
    ///
    /// Plan `2026-11-19-a-device-bound-continuation-holds-its-pin-and-a-misrouted-one-is-not-consumed`,
    /// Phase 2a.
    SkipWrongDevice {
        target_device_id: Option<uuid::Uuid>,
    },
    /// Network failure / timeout / any other non-2xx → PROCEED to spawn anyway
    /// (availability over consistency; the in-process dedupe still guards).
    /// Carries a human-readable cause for the WARN log, and how far the claim
    /// provably got — which decides what a seam refusal after this spawn
    /// records (see [`failed_spawn_disposition`]).
    SpawnDespiteClaimError {
        cause: String,
        claim_sent: ClaimSent,
    },
    /// A [`SpawnDecision::SpawnDespiteClaimError`] while autonomous spawns are
    /// paused by coord's device drain (drained, or drain state unknown): do NOT
    /// spawn; leave the row pending for the backstop poll, like a load deferral.
    /// Produced only by [`apply_drain_to_claim_with_role`].
    DeferClaimErrorByDrain {
        cause: String,
        reason: String,
        class: crate::coord_drain_state::DeferClass,
    },
}

/// How far a claim that ERRORED provably got. Structural, never string-matched
/// (plan
/// `2026-09-30-a-gate-continuation-is-claimed-before-the-resource-guard-and-the-claude-cli-check`,
/// D5).
///
/// The distinction exists for one decision: whether a spawn that then fails
/// at the seam with a retriable refusal may be deferred UNCLAIMED. That is
/// only safe when coord cannot have recorded the claim — a claim that DID
/// land leaves the row consumed, and deferring it would strand it
/// consumed-with-no-outcome, invisible to coord's backstop and to its
/// `spawn_failed` re-drive, which is strictly worse than the `spawn_failed` it
/// replaces. So anything short of proof is [`ClaimSent::Unknown`], and
/// `Unknown` changes nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimSent {
    /// No request bytes left this host: a connect failure on the requested
    /// URL (`reqwest::Error::is_connect`), a request that could not be built,
    /// or no shared coord client to send with.
    NotSent,
    /// The claim may have reached coord: a timeout, a send error after the
    /// connection was made, or any HTTP status coord answered with.
    Unknown,
}

/// Classify a claim POST's send error. PURE over the three facts it needs so
/// every arm is unit-testable.
///
/// `is_connect` is the one reqwest error class raised before any request bytes
/// are written — but only for the connection it names. The shared coord client
/// follows redirects (reqwest sets the redirect policy per CLIENT; a request
/// cannot override it), so a connect failure on a REDIRECT target means the
/// original POST did reach a server first. `NotSent` therefore also requires
/// the failing URL to be the one this request was sent to; a failing URL that
/// differs, or is absent, is [`ClaimSent::Unknown`].
fn classify_claim_send_error(
    is_connect: bool,
    failed_url: Option<&reqwest::Url>,
    requested_url: &reqwest::Url,
) -> ClaimSent {
    if is_connect && failed_url == Some(requested_url) {
        ClaimSent::NotSent
    } else {
        ClaimSent::Unknown
    }
}

impl SpawnDecision {
    /// How far an ERRORED claim got — `Some` only for
    /// [`SpawnDecision::SpawnDespiteClaimError`], the one decision that spawns
    /// without coord having accepted the claim.
    fn errored_claim_sent(&self) -> Option<ClaimSent> {
        match self {
            SpawnDecision::SpawnDespiteClaimError { claim_sent, .. } => Some(*claim_sent),
            _ => None,
        }
    }
}

/// PURE: fold the device drain into a claim decision. Only the "spawn anyway"
/// arm changes; a clean `Spawn` (coord accepted the claim while the drain was
/// clear enough to reach it) and every coord refusal (`SkipCancelled`,
/// `SkipSuperseded`, `SkipRerouted`, `SkipAlreadyConsumed`, `SkipRefused`, `SkipWrongDevice`) are left alone — a refusal spawns nothing,
/// so there is nothing for the drain to pause.
#[cfg(test)]
fn apply_drain_to_claim(
    decision: SpawnDecision,
    drain: &crate::coord_drain_state::CoordDrainState,
) -> SpawnDecision {
    apply_drain_to_claim_with_role(
        decision,
        drain,
        crate::coord_drain_state::RoleReading::Known(None),
    )
}

/// PURE: the drain re-check of a claim decision, with the device's dispatch role, so the
/// re-check after the claim's await also sees a role that closed the agent
/// lane while it waited.
fn apply_drain_to_claim_with_role(
    decision: SpawnDecision,
    drain: &crate::coord_drain_state::CoordDrainState,
    role: impl Into<crate::coord_drain_state::RoleReading>,
) -> SpawnDecision {
    match decision {
        SpawnDecision::SpawnDespiteClaimError { cause, claim_sent } => {
            match crate::coord_drain_state::gate_with_role_at(
                drain,
                role,
                crate::coord_drain_state::SpawnOrigin::GateContinuation,
                chrono::Utc::now(),
            ) {
                crate::coord_drain_state::DrainGate::Allow => {
                    SpawnDecision::SpawnDespiteClaimError { cause, claim_sent }
                }
                crate::coord_drain_state::DrainGate::Defer { reason, class } => {
                    SpawnDecision::DeferClaimErrorByDrain {
                        cause,
                        reason,
                        class,
                    }
                }
            }
        }
        other => other,
    }
}

/// The drain admission for a delivered continuation: a work-unit dispatch when
/// it carries a `dispatch_id`, otherwise a gate continuation, keyed by its id.
fn continuation_drain_admission(
    gate_id: Option<uuid::Uuid>,
    dispatch_id: Option<uuid::Uuid>,
) -> crate::agent_authorization::DrainAdmission {
    use crate::coord_drain_state::SpawnOrigin;
    match (dispatch_id, gate_id) {
        (Some(d), _) => crate::agent_authorization::DrainAdmission::work(
            SpawnOrigin::UnitContinuation,
            format!("dispatch:{d}"),
        ),
        (None, Some(g)) => crate::agent_authorization::DrainAdmission::work(
            SpawnOrigin::GateContinuation,
            format!("gate:{g}"),
        ),
        (None, None) => SpawnOrigin::GateContinuation.into(),
    }
}

/// [`continuation_drain_admission`] from the consume target the inner run
/// already resolved.
fn continuation_drain_admission_for(
    consume_target: ConsumeTarget,
) -> crate::agent_authorization::DrainAdmission {
    match consume_target {
        ConsumeTarget::Gate(g, _) => continuation_drain_admission(Some(g), None),
        ConsumeTarget::Dispatch(d) => continuation_drain_admission(None, Some(d)),
        ConsumeTarget::None => continuation_drain_admission(None, None),
    }
}

/// Decode coord's claim response into a [`SpawnDecision`] (pure — no I/O).
///
/// - 2xx → [`SpawnDecision::Spawn`].
/// - 409 with a JSON body whose `error == "cancelled"` →
///   [`SpawnDecision::SkipCancelled`] (reason from `cancel_reason`).
/// - 409 with a JSON body whose `error == "superseded"` →
///   [`SpawnDecision::SkipSuperseded`] (winner from `winner_gate_id`, when it
///   parses as a UUID).
/// - 409 with a JSON body whose `error == "rerouted"` →
///   [`SpawnDecision::SkipRerouted`] (new target from `target_device_id`, when
///   it parses as a UUID). Without this arm the rerouted refusal fell into the
///   "any other 409" spawn-anyway branch below and double-spawned.
/// - 409 with a JSON body whose `error == "already_consumed"` →
///   [`SpawnDecision::SkipAlreadyConsumed`] (consumer from `consumed_by`, when
///   it parses as a UUID). Another device won the first-claim-wins race.
/// - 409 with a JSON body whose `error == "wrong_device"` →
///   [`SpawnDecision::SkipWrongDevice`] (the pin from `target_device_id`, when
///   it parses as a UUID): a strict-pinned continuation claimed from a device
///   that is not its pin.
/// - 409 with a JSON body whose `error` is any OTHER string (`expired`, a
///   refusal coord adds later) →
///   [`SpawnDecision::SkipRefused`]. Every 409 on the consume route is a
///   refusal by contract, so an unnamed structured one is still a refusal.
/// - 409 with an empty / non-JSON body, or a JSON body with no string `error`,
///   and any other non-2xx status → [`SpawnDecision::SpawnDespiteClaimError`]
///   (availability over consistency: the runner cannot tell a refusal from a
///   proxy or transport artefact there).
///
/// Plan `2026-11-21-a-continuation-claim-from-a-second-device-is-answered-consumed-so-both-devices-spawn`
/// Phase 2 added the last two 409 arms.
///
/// `status` is the HTTP status code; `body` is the response body text (may be
/// empty / non-JSON — handled gracefully).
fn decide_spawn(status: u16, body: &str) -> SpawnDecision {
    if (200..300).contains(&status) {
        return SpawnDecision::Spawn;
    }
    if status == 409 {
        // Parse the cancelled shape: `{"error":"cancelled","cancel_reason":...}`.
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
            if v.get("error").and_then(|e| e.as_str()) == Some("cancelled") {
                let reason = v
                    .get("cancel_reason")
                    .and_then(|r| r.as_str())
                    .map(|s| s.to_string());
                return SpawnDecision::SkipCancelled { reason };
            }
            // The supersession shape: `{"error":"superseded","winner_gate_id":
            // <uuid>,"winner_state":<string>,"supersession_key":<string>}`.
            if v.get("error").and_then(|e| e.as_str()) == Some("superseded") {
                let winner_gate_id = v
                    .get("winner_gate_id")
                    .and_then(|w| w.as_str())
                    .and_then(|s| uuid::Uuid::parse_str(s).ok());
                return SpawnDecision::SkipSuperseded { winner_gate_id };
            }
            // The reroute shape: `{"error":"rerouted","target_device_id":<uuid>,
            // "rerouted_from":<uuid>}`. `rerouted_from` is this device and is
            // not read — the claim was ours to begin with.
            if v.get("error").and_then(|e| e.as_str()) == Some("rerouted") {
                let target_device_id = v
                    .get("target_device_id")
                    .and_then(|t| t.as_str())
                    .and_then(|s| uuid::Uuid::parse_str(s).ok());
                return SpawnDecision::SkipRerouted { target_device_id };
            }
            // The lost-race shape: `{"error":"already_consumed","consumed_by":
            // <uuid>,"consumed_at":<ts>,"consumed_outcome":<string>}`. Another
            // device consumed the row first.
            if v.get("error").and_then(|e| e.as_str()) == Some("already_consumed") {
                let consumed_by = v
                    .get("consumed_by")
                    .and_then(|c| c.as_str())
                    .and_then(|s| uuid::Uuid::parse_str(s).ok());
                return SpawnDecision::SkipAlreadyConsumed { consumed_by };
            }
            // The strict-pin shape: `{"error":"wrong_device",
            // "target_device_id":<uuid>}` - this device is not the pin. Without
            // this arm it fell into the spawn-anyway branch below.
            if v.get("error").and_then(|e| e.as_str()) == Some("wrong_device") {
                let target_device_id = v
                    .get("target_device_id")
                    .and_then(|t| t.as_str())
                    .and_then(|s| uuid::Uuid::parse_str(s).ok());
                return SpawnDecision::SkipWrongDevice { target_device_id };
            }
            // Any other structured refusal (`expired`, or one coord adds
            // after this build): still a refusal, so skip.
            if let Some(error) = v.get("error").and_then(|e| e.as_str()) {
                return SpawnDecision::SkipRefused {
                    error: error.to_string(),
                };
            }
        }
        // A 409 with no JSON body carrying a string `error` (empty, non-JSON,
        // a proxy artefact): it cannot be told from a non-refusal, so proceed
        // rather than silently drop the continuation.
        return SpawnDecision::SpawnDespiteClaimError {
            cause: format!(
                "claim returned 409 without a structured refusal body (no string `error`): {body}"
            ),
            // coord answered, so the claim reached it.
            claim_sent: ClaimSent::Unknown,
        };
    }
    SpawnDecision::SpawnDespiteClaimError {
        cause: format!("claim returned status {status}"),
        // Any status is an answer from coord: the claim may have landed.
        claim_sent: ClaimSent::Unknown,
    }
}

/// One-shot marker so a recovered lock poisoning is reported loudly exactly
/// once per process (recoveries after the first would be pure log noise —
/// every subsequent acquisition of a poisoned mutex re-observes the poison).
static LOCK_POISON_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Lock a continuation-runtime `std::sync::Mutex`, RECOVERING from poisoning
/// instead of propagating the panic.
///
/// These registries (`dispatched_gate_ids`, `dispatched_dispatch_ids`,
/// `continuation_sessions`, the deferred-stamp rate-limit map) hold plain
/// collections whose contents are valid even if a holder panicked mid-update —
/// recovery is always safe. A bare `.lock().unwrap()` here turned ONE panic
/// while holding the lock into a cascading panic at EVERY later delivery (a
/// permanently-dead continuation consumer); with this helper the poisoning is
/// loud (one `error!`) instead of lethal.
fn lock_recover<'a, T>(
    mutex: &'a std::sync::Mutex<T>,
    what: &'static str,
) -> std::sync::MutexGuard<'a, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        if !LOCK_POISON_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            error!(
                "agent_runtime: recovered a POISONED {what} lock — a prior holder \
                 panicked mid-update; continuing with the recovered state \
                 (reported once per process)"
            );
        }
        poisoned.into_inner()
    })
}

/// Monotonic counter for [`dispatched_gate_ids`]. Every won claim and every
/// seal takes the next value ([`next_claim_epoch`]); a poll run reads the
/// current value ([`current_claim_epoch`]) BEFORE it fetches the pending list,
/// so an entry whose epoch is larger was claimed or sealed after that list was
/// read.
static CLAIM_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The latest claim epoch handed out. A claim made after this read has a
/// strictly larger epoch.
fn current_claim_epoch() -> u64 {
    CLAIM_EPOCH.load(std::sync::atomic::Ordering::SeqCst)
}

/// Take the next claim epoch (strictly larger than any value read before).
fn next_claim_epoch() -> u64 {
    CLAIM_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// Process-wide set of gate_ids whose continuation we have ALREADY dispatched.
///
/// At-least-once delivery means a single continuation can arrive via BOTH the WS
/// fast-path and the poll backstop (Fix (c2)) — or via two successive polls
/// before the consumed-ack lands. This set is the dedupe guard: the FIRST
/// dispatch of a given `gate_id` inserts it; subsequent attempts short-circuit.
/// Continuations WITHOUT a `gate_id` (legacy coord) can't be deduped by id and
/// always dispatch — accepted, because legacy coord also never re-lists them via
/// the (new) poll surface, so the only delivery path is the single WS frame.
///
/// **Keyed on the gate id, valued by the highest re-delivery attempt claimed.**
/// Coord re-drives a continuation whose earlier attempt never started or
/// crashed (plan `2026-10-01-a-lost-gate-continuation-is-never-re-delivered`)
/// by resetting the SAME gate row, and a gate whose session ran stays claimed
/// here for the life of the process — so a set of bare ids would drop every
/// re-delivery to this device forever. A strictly LARGER attempt therefore
/// claims afresh — subject to the poll-row pinning in [`gate_claim_verdict`]
/// — while a duplicate of the same attempt (WS + poll) or a stale older one is
/// still dropped. This is the ONLY guard against a same-device
/// duplicate: coord's consume route answers `consumed` to a re-claim of an
/// already-consumed row rather than refusing it.
///
/// Each entry is `(attempt, state, epoch)` — `epoch` is the [`CLAIM_EPOCH`]
/// value taken when the entry was claimed and taken again when it was SEALED,
/// which lets a poll row tell a seal coord accepted BEFORE its pending list was
/// fetched from one accepted after (see [`gate_claim_verdict`]) — and a release
/// only TOMBSTONES the entry
/// for the attempt that holds it — it never removes it. An attempt whose claim
/// coord ACCEPTED is [`GateClaimState::Sealed`]: coord has consumed that row, so
/// nothing may re-open the attempt locally (a later error release is a no-op),
/// and the only way back in is a newer re-delivery attempt (review round 2 #1). Removing would let an
/// older attempt's release wipe a newer attempt's claim (a re-delivery that
/// arrived while the older task was still posting its outcome), after which
/// the newer attempt's second copy — or a stale older frame — would claim and
/// spawn again on the same device (review round 1 #1).
fn dispatched_gate_ids(
) -> &'static std::sync::Mutex<std::collections::HashMap<uuid::Uuid, (u32, GateClaimState, u64)>> {
    static DISPATCHED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, (u32, GateClaimState, u64)>>,
    > = std::sync::OnceLock::new();
    DISPATCHED.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Atomically claim a `gate_id` at re-delivery `attempt` (0 = first delivery)
/// for dispatch. Returns `true` if THIS call won the claim (caller should
/// dispatch); `false` if it must skip as a duplicate. Insert-and-test under one
/// lock so two concurrent deliveries can't both win.
///
/// The WS-frame rule, as a bool: wins iff nothing is held for this gate, the
/// held attempt is EARLIER, or the held attempt is THIS one and was released (a
/// local skip that left the row pending on coord, so its re-listing must
/// dispatch). Monotone: a frame of an older attempt never claims again,
/// released or not. The dispatcher goes through [`gate_claim_verdict`], which
/// adds the poll-row pinning; this form is the tests' handle on the base rule.
#[cfg(test)]
fn claim_gate_dispatch_attempt(gate_id: uuid::Uuid, attempt: u32) -> bool {
    try_claim_gate_dispatch_attempt(gate_id, attempt) == GateClaimAttempt::Won
}

/// The result of one [`try_claim_gate_dispatch_attempt`]: whether this call
/// won the claim, and — when it lost — what was held, so the dispatcher can
/// tell a plain duplicate from a contradiction with coord (see
/// [`ContinuationDelivery::GatePollRow`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateClaimAttempt {
    /// This call claimed the attempt; the caller dispatches.
    Won,
    /// Dropped: the gate already holds `held_attempt` in `held_state`.
    /// `after_listing` is true when that entry was claimed or sealed after the
    /// poll row's pending list was fetched (always false for a WS frame).
    Lost {
        held_attempt: u32,
        held_state: GateClaimState,
        after_listing: bool,
    },
}

/// [`claim_gate_dispatch_attempt`], reporting what blocked a losing claim
/// (the WS-frame rule: no poll-row pinning).
#[cfg(test)]
fn try_claim_gate_dispatch_attempt(gate_id: uuid::Uuid, attempt: u32) -> GateClaimAttempt {
    try_claim_gate_dispatch_attempt_as(gate_id, attempt, None)
}

/// The single place the claim rule lives. `poll_listed_epoch` is `None` for a
/// WS frame (plain monotone rule) and, for a poll row, the
/// [`current_claim_epoch`] read before its pending list was fetched. A poll
/// row is PINNED — it cannot advance past the prior claim at any attempt — when
/// that prior is `Held`, or was `Sealed` after the listing; see
/// [`gate_claim_verdict`] for why. Decided under the same lock as the insert,
/// so a WS frame and a poll row cannot both win.
fn try_claim_gate_dispatch_attempt_as(
    gate_id: uuid::Uuid,
    attempt: u32,
    poll_listed_epoch: Option<u64>,
) -> GateClaimAttempt {
    let mut held = lock_recover(dispatched_gate_ids(), "dispatched_gate_ids");
    let verdict = match held.get(&gate_id) {
        None => GateClaimAttempt::Won,
        Some(&(prev, state, epoch)) => {
            let after_listing = poll_listed_epoch.is_some_and(|listed| epoch > listed);
            let pinned = poll_listed_epoch.is_some()
                && (state == GateClaimState::Held
                    || (state == GateClaimState::Sealed && after_listing));
            let advances = attempt > prev && !pinned;
            if advances || (attempt == prev && state == GateClaimState::Released) {
                GateClaimAttempt::Won
            } else {
                GateClaimAttempt::Lost {
                    held_attempt: prev,
                    held_state: state,
                    after_listing,
                }
            }
        }
    };
    if verdict == GateClaimAttempt::Won {
        held.insert(gate_id, (attempt, GateClaimState::Held, next_claim_epoch()));
    }
    verdict
}

/// How a gate continuation reached [`dispatch_gate_continuation`] — which
/// decides the re-delivery attempt it claims under and how a lost claim is
/// classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContinuationDelivery {
    /// The live WS frame (or a work-unit dispatch replay, which carries no
    /// gate-level counter): the attempt is `payload.retry_attempt()` alone.
    /// A lost claim is classified a plain duplicate — the frame is a copy of an
    /// episode this process already claimed, or a stale one. (Coord's republish
    /// of a re-driven row carries no `retry`, so the frame cannot name its
    /// episode; the poll copy of that episode is what [`gate_claim_verdict`]
    /// pins against it.)
    Payload,
    /// A row of coord's `pending-continuations` list: the attempt is
    /// [`PendingContinuation::dispatch_attempt`] (the max of the payload's
    /// `retry` and coord's `continuation_spawn_attempts`). A row coord still
    /// lists UN-consumed whose attempt this process holds `Sealed` (coord
    /// accepted that attempt's consume claim) is a contradiction, not a
    /// duplicate — see [`gate_claim_verdict`]. `listed_epoch` is the
    /// [`current_claim_epoch`] read before the pending list was fetched.
    GatePollRow { attempt: u32, listed_epoch: u64 },
}

impl ContinuationDelivery {
    /// The attempt this delivery claims under.
    fn attempt(self, payload: &GateContinuationPayload) -> u32 {
        match self {
            ContinuationDelivery::Payload => payload.retry_attempt(),
            ContinuationDelivery::GatePollRow { attempt, .. } => attempt,
        }
    }
}

/// The dispatcher's in-process verdict on one gate delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateClaimVerdict {
    /// Claimed: dispatch it.
    Claim,
    /// A duplicate of an in-flight or earlier-consumed episode: drop it.
    Duplicate,
    /// A poll row coord lists un-consumed, at an attempt this process has
    /// `Sealed` (plan
    /// `2026-10-09-a-re-listed-gate-continuation-is-silently-dropped-and-a-deferral-streak-has-no-clock`
    /// D2). Coord says the row is pending; this process says coord consumed
    /// it. Still dropped — re-spawning it would be the double spawn the seal
    /// exists to stop — but loudly: `warn!` (rate-limited per gate) and its
    /// own poll-report reason, because each one is a re-delivery that will
    /// never run in this process.
    SealedButRelisted,
}

/// Claim `gate_id` for `delivery` and classify the result. Free of I/O apart
/// from the process-wide claim map and one rate-limited `warn!` (a poll row
/// pinned behind a stale-looking `Held` claim), so the dedupe contract is
/// testable without the async dispatcher's I/O.
///
/// **A poll row that meets a `Held` claim is a duplicate at ANY attempt.**
/// Coord's main writes no `retry` block, so a WS republish of a re-driven row
/// arrives as attempt 0 while the poll copy of the same episode arrives as
/// attempt K >= 1 (from `continuation_spawn_attempts`). If the poll copy could
/// advance past a held claim, a process holding nothing (or an older attempt)
/// would claim (0, Held) from the frame and then (K, Held) from the poll, and
/// both would reach coord's consume claim — which carries no attempt and
/// answers both, so that is a double spawn with nothing behind it to stop it.
///
/// **The same holds for a prior SEALED after the row's list was fetched.** A
/// frame's claim can be made before the fetch and its consume accepted after
/// it (the consume POST is still in flight while the GET reads the row), or the
/// whole claim-and-seal can land while the poll loop awaits earlier rows.
/// Either way the list still names the row at K although the frame has
/// consumed it, so the row is a duplicate. That is why the seal re-stamps the
/// entry's epoch. A seal stamped BEFORE the fetch means coord consumed the row
/// before the list was read, so a row still listed at K > its attempt is a
/// genuine re-drive. Pinning a late seal costs at most one backstop tick: a
/// row that really is still pending is listed again next poll, after the seal,
/// and claims then.
///
/// **Accepted gap: a claim that stays `Held` pins its gate for the process
/// lifetime.** A `SpawnDespiteClaimError` spawn is never sealed (coord may not
/// have recorded the consume, and its pending list keeps every un-consumed,
/// un-cancelled, un-expired row), so the row may still be listed for the
/// episode that already ran. The same pin follows a dispatch task that
/// panicked before releasing. Pinning is what stops that listing from spawning
/// a second time; the cost is that a later re-drive of that gate does not run
/// in this process. It is counted as `already_dispatched`, and a poll row
/// pinned at a LARGER attempt than the Held one warns (rate-limited per gate)
/// so the drop is visible. A double spawn is the worse failure.
///
/// Otherwise a `Sealed` prior (coord accepted that attempt; re-drive re-arms
/// only such rows) or a `Released` one lets the poll's counter open a new
/// episode. The WS-frame path keeps the plain monotone rule.
fn gate_claim_verdict(
    gate_id: uuid::Uuid,
    delivery: ContinuationDelivery,
    attempt: u32,
) -> GateClaimVerdict {
    let listed_epoch = match delivery {
        ContinuationDelivery::GatePollRow { listed_epoch, .. } => Some(listed_epoch),
        ContinuationDelivery::Payload => None,
    };
    match try_claim_gate_dispatch_attempt_as(gate_id, attempt, listed_epoch) {
        GateClaimAttempt::Won => GateClaimVerdict::Claim,
        GateClaimAttempt::Lost {
            held_attempt,
            held_state: GateClaimState::Sealed,
            after_listing: false,
        } if held_attempt == attempt && listed_epoch.is_some() => {
            GateClaimVerdict::SealedButRelisted
        }
        GateClaimAttempt::Lost {
            held_attempt,
            held_state: GateClaimState::Held,
            after_listing,
        } if attempt > held_attempt && listed_epoch.is_some() => {
            // A claim made after the listing is the ordinary WS/poll race, not
            // a stuck pin: only a claim older than the listing warns.
            if !after_listing && should_warn_pinned_behind_held(gate_id, std::time::Instant::now())
            {
                warn!(
                    "agent_runtime: gate-continuation gate_id={gate_id} is listed by coord at \
                     attempt {attempt}, but this process still holds attempt {held_attempt} \
                     un-sealed (in flight, or a spawn whose consume claim errored) — dropping \
                     the row to avoid a double spawn; if attempt {held_attempt} is no longer \
                     running, this re-drive will not run in this process. Counted as \
                     already_dispatched (warned once per gate per hour)"
                );
            }
            GateClaimVerdict::Duplicate
        }
        GateClaimAttempt::Lost { .. } => GateClaimVerdict::Duplicate,
    }
}

/// Per-gate last-warned times for the pinned-behind-Held warning.
fn pinned_behind_held_last_warn(
) -> &'static std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>> {
    static LAST: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    LAST.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Decide-and-record: should the pinned-behind-Held warning fire for
/// `gate_id` at `now`? At most once per [`SEALED_BUT_RELISTED_WARN_INTERVAL`]
/// per gate (the same backstop cadence applies).
fn should_warn_pinned_behind_held(gate_id: uuid::Uuid, now: std::time::Instant) -> bool {
    rate_limited_per_gate(
        pinned_behind_held_last_warn(),
        "pinned_behind_held_last_warn",
        gate_id,
        now,
    )
}

/// The poll-report outcome of a delivery the in-process dedupe dropped, or
/// `None` when it claimed (the dispatcher goes on to spawn). The single map
/// from [`GateClaimVerdict`] to [`DispatchOutcome`], shared by the dispatcher
/// and its tests.
fn gate_verdict_skip_outcome(
    gate_id: uuid::Uuid,
    verdict: GateClaimVerdict,
) -> Option<DispatchOutcome> {
    match verdict {
        GateClaimVerdict::Claim => None,
        GateClaimVerdict::Duplicate => Some(DispatchOutcome::AlreadyDispatched),
        GateClaimVerdict::SealedButRelisted => Some(DispatchOutcome::SealedButRelisted(gate_id)),
    }
}

/// Minimum interval between `sealed_but_relisted` warnings for the SAME gate.
/// The backstop re-lists the row every ~300 s, so an un-throttled warning is
/// ~12 lines an hour per stuck gate; one an hour keeps it loud and readable.
const SEALED_BUT_RELISTED_WARN_INTERVAL: Duration = Duration::from_secs(3600);

/// Per-gate last-warned times for the `sealed_but_relisted` warning.
fn sealed_but_relisted_last_warn(
) -> &'static std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>> {
    static LAST: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    LAST.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Decide-and-record: should the `sealed_but_relisted` warning fire for
/// `gate_id` at `now`? `true` at most once per
/// [`SEALED_BUT_RELISTED_WARN_INTERVAL`] per gate. Takes `now` so the window
/// is unit-testable (the shape of [`should_post_deferred_stamp`]).
fn should_warn_sealed_but_relisted(gate_id: uuid::Uuid, now: std::time::Instant) -> bool {
    rate_limited_per_gate(
        sealed_but_relisted_last_warn(),
        "sealed_but_relisted_last_warn",
        gate_id,
        now,
    )
}

/// `true` at most once per [`SEALED_BUT_RELISTED_WARN_INTERVAL`] per gate in
/// `last_warn`, recording `now` when it fires.
fn rate_limited_per_gate(
    last_warn: &std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>>,
    name: &'static str,
    gate_id: uuid::Uuid,
    now: std::time::Instant,
) -> bool {
    let mut map = lock_recover(last_warn, name);
    if let Some(last) = map.get(&gate_id) {
        if now.saturating_duration_since(*last) < SEALED_BUT_RELISTED_WARN_INTERVAL {
            return false;
        }
    }
    if map.len() > 1024 {
        map.retain(|_, t| now.saturating_duration_since(*t) < SEALED_BUT_RELISTED_WARN_INTERVAL);
    }
    map.insert(gate_id, now);
    true
}

/// Test shim: [`claim_gate_dispatch_attempt`] at attempt 0 (a first delivery).
#[cfg(test)]
fn claim_gate_dispatch(gate_id: uuid::Uuid) -> bool {
    claim_gate_dispatch_attempt(gate_id, 0)
}

/// Test shim: [`release_gate_dispatch_attempt`] at attempt 0.
#[cfg(test)]
fn release_gate_dispatch(gate_id: uuid::Uuid) {
    release_gate_dispatch_attempt(gate_id, 0);
}

/// The in-process state of one gate's highest claimed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateClaimState {
    /// Claimed and in flight.
    Held,
    /// Released by a local skip that left coord's row pending: the same
    /// attempt may claim again when it is re-listed.
    Released,
    /// Coord ACCEPTED this attempt's consume claim: the row is consumed there,
    /// so no copy of this attempt may ever spawn again in this process.
    Sealed,
}

/// Seal the claim `attempt` holds once coord accepted it (see
/// [`GateClaimState::Sealed`]), re-stamping its epoch so a poll listing read
/// before this seal is pinned behind it ([`gate_claim_verdict`]). Only a
/// `Held` claim is sealed. No-op for any other attempt.
fn seal_gate_dispatch_attempt(gate_id: uuid::Uuid, attempt: u32) {
    let mut held = lock_recover(dispatched_gate_ids(), "dispatched_gate_ids");
    if let Some(entry) = held.get_mut(&gate_id) {
        if entry.0 == attempt && entry.1 == GateClaimState::Held {
            entry.1 = GateClaimState::Sealed;
            entry.2 = next_claim_epoch();
        }
    }
}

/// Release the in-process gate-dispatch claim `attempt` holds
/// ([`claim_gate_dispatch_attempt`]) — a TOMBSTONE, and a no-op when a
/// different (newer) attempt holds the gate or this attempt is already
/// [`GateClaimState::Sealed`]. See [`dispatched_gate_ids`].
///
/// **The load-bearing half of the delivery-stall fix.** The dedupe set's ONLY
/// purpose is the WS+poll double-delivery race: an id must stay claimed only
/// while a dispatch is IN-FLIGHT or after the continuation was actually
/// CONSUMED on coord (the consume claim POSTed). Every LOCAL skip that leaves
/// the row pending on coord (LoadPressure, DuplicateAnchor, device-mismatch, an `Err`
/// before/around the consume claim) must release, or the skip is permanent for
/// the process lifetime: the backstop poll re-lists the row every tick and the
/// dispatcher drops it at the dedupe check forever — the exact mechanism that
/// stranded 51 continuations pending-with-null-outcomes over 2 days.
fn release_gate_dispatch_attempt(gate_id: uuid::Uuid, attempt: u32) {
    let mut held = lock_recover(dispatched_gate_ids(), "dispatched_gate_ids");
    if let Some(entry) = held.get_mut(&gate_id) {
        if entry.0 == attempt && entry.1 == GateClaimState::Held {
            entry.1 = GateClaimState::Released;
        }
    }
}

/// Process-wide set of work-unit `dispatch_id`s whose continuation we have
/// ALREADY dispatched. The sibling of [`dispatched_gate_ids`] for the work-unit
/// DAG dispatch path: a unit dispatch reuses the `gate_continuation` spawn frame
/// but is keyed on `dispatch_id` (it has no `gate_id`), so it needs its own
/// dedupe set. At-least-once delivery means a single unit dispatch can arrive via
/// BOTH the live WS frame and the `pending-unit-dispatches` poll backstop (or via
/// two successive polls before the consume ack lands); the FIRST dispatch inserts
/// the id and subsequent attempts short-circuit.
fn dispatched_dispatch_ids() -> &'static std::sync::Mutex<std::collections::HashSet<uuid::Uuid>> {
    static DISPATCHED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>,
    > = std::sync::OnceLock::new();
    DISPATCHED.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Atomically claim a `dispatch_id` for dispatch. Returns `true` if THIS call was
/// the first to claim it (caller should dispatch); `false` if it was already
/// claimed (a duplicate delivery — caller must skip). Insert-and-test under one
/// lock, exactly like [`claim_gate_dispatch_attempt`].
fn claim_dispatch_dispatch(dispatch_id: uuid::Uuid) -> bool {
    lock_recover(dispatched_dispatch_ids(), "dispatched_dispatch_ids").insert(dispatch_id)
}

/// Release an in-process unit-dispatch claim ([`claim_dispatch_dispatch`]) —
/// the sibling of [`release_gate_dispatch_attempt`] for the work-unit path. Load
/// bearing for the unit contract's at-least-once promise: a failed spawn is
/// deliberately left un-consumed so coord re-lists it, but WITHOUT this
/// release the re-listed row would be dropped at the in-process dedupe check
/// forever (the same permanent-deferral defect as the gate path).
fn release_dispatch_dispatch(dispatch_id: uuid::Uuid) {
    lock_recover(dispatched_dispatch_ids(), "dispatched_dispatch_ids").remove(&dispatch_id);
}

/// Release whichever in-process dedupe claim the dispatcher took for this
/// continuation, per its [`ConsumeTarget`]. Called from every LOCAL-skip exit
/// of [`run_gate_continuation_inner`] that leaves the row pending on coord
/// (see [`release_gate_dispatch_attempt`] for the invariant). [`ConsumeTarget::None`]
/// (legacy, no id) never claimed, so there is nothing to release.
fn release_local_dispatch_claim(consume_target: ConsumeTarget) {
    match consume_target {
        ConsumeTarget::Gate(gate_id, attempt) => release_gate_dispatch_attempt(gate_id, attempt),
        ConsumeTarget::Dispatch(dispatch_id) => release_dispatch_dispatch(dispatch_id),
        ConsumeTarget::None => {}
    }
}

/// Does coord leave the continuation row PENDING after this skip?
///
/// The asymmetry between the skip arms of the consume claim, as one pure
/// predicate, so the production match and its unit test cannot drift apart:
///
/// * [`SpawnDecision::SkipCancelled`] → **false**. coord answered the claim
///   with 409 `cancelled`, so the row is TERMINAL there and is never re-listed.
///   Keeping the id claimed cheaply absorbs any in-flight duplicate delivery of
///   the same cancelled gate.
/// * [`SpawnDecision::SkipSuperseded`] → **true**. coord did NOT stamp the row
///   consumed — it stamped `continuation_deferred_reason =
///   superseded_by:<winner>` and left it pending and re-listed, so the loser
///   proceeds on a later claim if the winner is released (spawn_failed /
///   work_abandoned / work_unreported). Keeping the id claimed would strand it
///   for the process lifetime (see [`release_gate_dispatch_attempt`]).
/// * [`SpawnDecision::SkipWrongDevice`] → **true**. coord wrote nothing and the
///   row stays pending at its strict pin; the id is released so a frame that
///   later names THIS device (the operator re-pinning, or a re-registration)
///   is not dropped at the dedupe check for the process lifetime.
/// * [`SpawnDecision::SkipRerouted`] → **true**, a deliberate choice. The row
///   IS still pending on coord, but targeted at another device — coord's
///   reroute is one OF RECORD (`REROUTE_OF_RECORD_SQL` rewrites the persisted
///   payload's `target_device_id`, not just the frame), and our poll filters on
///   that stored target — so our poll will not re-list it and the release buys
///   nothing in the common case. It
///   is kept for the uncommon one: a later reroute (or the offline re-target)
///   can pick THIS device again, and a kept claim would then drop that
///   re-delivery at the dedupe check for the process lifetime — the exact
///   stranding [`release_gate_dispatch_attempt`] exists to prevent. The cost of
///   releasing is at most one more consume claim on a stale duplicate
///   delivery, which coord refuses again with the same 409 — while coord is
///   reachable. If that later claim instead FAILS (timeout, 5xx), it lands in
///   [`SpawnDecision::SpawnDespiteClaimError`] and this device spawns beside
///   the new target: the same availability-over-consistency trade every
///   claim-error path already makes, and reachable only through an in-flight
///   duplicate or a frame-only offline republish.
/// * [`SpawnDecision::SkipAlreadyConsumed`] → **false**. Another device
///   consumed the row, so it is not pending for us, and the arm SEALS the
///   attempt rather than keeping or releasing it (see
///   [`settle_claim_decision`]). The claim set is keyed by ATTEMPT and coord's
///   re-drive increments it, so a legitimate re-delivery is claimed afresh
///   by the poll row at the newer attempt (a WS frame carries no retry and is
///   dropped against the seal until that poll tick). Releasing would instead re-open
///   this attempt to every replayed duplicate frame — the incident's own
///   shape — and any such re-claim that then failed at transport would become
///   [`SpawnDecision::SpawnDespiteClaimError`] and double-spawn (plan
///   `2026-11-21-a-continuation-claim-from-a-second-device-is-answered-consumed-so-both-devices-spawn`
///   D2).
/// * [`SpawnDecision::SkipRefused`] → **true**. The refusal is one this build
///   cannot name, so the row's state behind it is unknown; releasing costs at
///   most one more claim coord refuses again, and coord's stall watcher owns a
///   row refused forever (same plan, D3).
///
/// The remaining decisions spawn or defer, so none is a skip: `false`.
fn skip_leaves_row_pending(decision: &SpawnDecision) -> bool {
    matches!(
        decision,
        SpawnDecision::SkipSuperseded { .. }
            | SpawnDecision::SkipRerouted { .. }
            | SpawnDecision::SkipRefused { .. }
            | SpawnDecision::SkipWrongDevice { .. }
    )
}

/// Settle the in-process dispatch claim after a consume-claim SKIP. This is the
/// ONE release on that path — every skip arm of [`run_gate_continuation_inner`]
/// step 2 calls it and none releases anything itself, so the policy lives
/// behind [`skip_leaves_row_pending`] in exactly one place and the unit test
/// drives the production fn rather than a copy of it.
fn settle_skipped_claim(decision: &SpawnDecision, consume_target: ConsumeTarget) {
    if skip_leaves_row_pending(decision) {
        release_local_dispatch_claim(consume_target);
    }
}

/// What step 2 of [`run_gate_continuation_inner`] does next with coord's answer
/// to the consume claim.
#[derive(Debug, PartialEq, Eq)]
enum ClaimOutcome {
    /// coord accepted the claim — or could not answer it, which proceeds
    /// anyway (availability over consistency). Go on to the worktree acquire
    /// and the spawn.
    Spawn,
    /// coord refused. The log is written and the local claim settled; the
    /// caller returns without spawning.
    Skip,
    /// coord could not answer the claim AND autonomous spawns are paused by
    /// the device drain (drained, or the drain state unknown, which is what a
    /// coord outage becomes). The row is left PENDING for the backstop poll —
    /// the load-deferral shape, not a spawn and not a terminal skip. The log is
    /// written here; the caller awaits `defer_continuation_unclaimed`, which
    /// posts the deferred stamp and releases the local claim, so this arm
    /// deliberately does NOT settle it. Carries the drain's OWN deferral class
    /// so the stamp coord receives says `device_drain:drained` vs
    /// `device_drain:unknown` from the DECISION rather than from a re-read of
    /// the live state, which can have moved on since the claim was folded.
    DeferUnclaimed(crate::coord_drain_state::DeferClass),
}

/// Log coord's claim answer, settle the in-process dispatch claim, and say
/// whether the caller spawns — **the whole of step 2's decision handling**, so
/// [`run_gate_continuation_inner`] wires it in with ONE statement and a unit
/// test drives this fn rather than a re-implementation of a match arm.
///
/// That shape closes a real gap rather than tidying one. While the release sat
/// in the `SkipSuperseded` match arm, deleting **the call** — not the body of
/// [`settle_skipped_claim`], which a test did cover — left every test green
/// and stranded the superseded loser's gate id in
/// [`release_gate_dispatch_attempt`]'s claim set for the process lifetime, so coord's
/// re-listed row could never be re-claimed. The call site was the untested
/// half. Here there is no such statement to delete: the log, the settle and
/// the skip/spawn decision are one unit, and
/// `superseded_skip_releases_local_dispatch_claim_so_relist_reclaims` asserts
/// the [`ClaimOutcome`] **and** the resulting claim state for every
/// [`SpawnDecision`] variant except `SkipWrongDevice`, which
/// `a_wrong_device_refusal_skips_and_releases_the_claim` covers the same way.
///
/// The residual, stated rather than overstated: the gap is NARROWED to one
/// statement, not removed. Deleting the whole wiring line in
/// [`run_gate_continuation_inner`] still fails no test, because that fn has no
/// unit-test caller — but it is one statement carrying log, settle and
/// decision together, so there is no longer a partial deletion that leaves a
/// plausible-looking arm behind.
///
/// The asymmetry between the skips is not restated here — it is
/// [`skip_leaves_row_pending`], which [`settle_skipped_claim`] gates on, and
/// every skip arm calls it unconditionally so the policy stays in one place instead
/// of being an absence in one arm.
///
/// The decisions that are not skips (spawn, spawn-despite-claim-error, and the
/// drain deferral) must NOT release here: the claim they hold is the in-process
/// dedupe covering the spawn they are about to make, or the drain path settles
/// it itself.
fn settle_claim_decision(
    decision: &SpawnDecision,
    consume_target: ConsumeTarget,
    gate_id: uuid::Uuid,
) -> ClaimOutcome {
    match decision {
        SpawnDecision::Spawn => {
            // Coord accepted the claim: the row is consumed there. Seal the
            // attempt so a later error-path release cannot re-open it to a
            // late duplicate frame (which coord would answer `consumed` and the
            // runner would spawn a second time).
            if let ConsumeTarget::Gate(g, attempt) = consume_target {
                seal_gate_dispatch_attempt(g, attempt);
            }
            ClaimOutcome::Spawn
        }
        SpawnDecision::SpawnDespiteClaimError { cause, .. } => {
            warn!(
                "agent_runtime: continuation claim error (proceeding, in-process dedupe \
                 guards): {cause} (gate_id={gate_id})"
            );
            ClaimOutcome::Spawn
        }
        SpawnDecision::SkipCancelled { reason } => {
            info!(
                "agent_runtime: continuation cancelled upstream: {} — skipping spawn \
                 (gate_id={gate_id})",
                reason.as_deref().unwrap_or("(no reason given)")
            );
            // Keeps the claim: `skip_leaves_row_pending` is false here because
            // coord's row is terminal. The settle is called anyway — one
            // settle point for both skips.
            settle_skipped_claim(decision, consume_target);
            ClaimOutcome::Skip
        }
        SpawnDecision::DeferClaimErrorByDrain {
            cause,
            reason,
            class,
        } => {
            // Availability-over-consistency is suspended while autonomous
            // spawns are not allowed: a claim error during a drain (or an
            // unknown drain state, which is what a coord outage becomes) is a
            // leave-pending deferral, the load-deferral shape, not a spawn.
            warn!(
                "agent_runtime: continuation claim error while autonomous spawns are \
                 paused — deferring, row left pending: {cause}; {reason} (gate_id={gate_id})"
            );
            // NOT settled here: `defer_continuation_unclaimed` at the call site
            // releases the local claim after posting the deferred stamp.
            ClaimOutcome::DeferUnclaimed(*class)
        }
        SpawnDecision::SkipSuperseded { winner_gate_id } => {
            info!(
                "agent_runtime: continuation superseded by a sibling follow-up for the \
                 same landed PR — skipping spawn (gate_id={gate_id} winner_gate_id={})",
                winner_gate_id
                    .as_ref()
                    .map(|w| w.to_string())
                    .unwrap_or_else(|| "(not named)".to_string())
            );
            // RELEASES, unlike the cancelled arm, because coord left the row
            // pending and re-listed — the asymmetry lives in
            // `skip_leaves_row_pending`. No deferred stamp is posted from
            // here: coord wrote it in the refusing transaction.
            settle_skipped_claim(decision, consume_target);
            ClaimOutcome::Skip
        }
        SpawnDecision::SkipRerouted { target_device_id } => {
            info!(
                "agent_runtime: continuation rerouted by coord to another device after this \
                 one kept deferring its spawn — skipping spawn, the row is not ours \
                 (gate_id={gate_id} target_device_id={})",
                target_device_id
                    .as_ref()
                    .map(|t| t.to_string())
                    .unwrap_or_else(|| "(not named)".to_string())
            );
            // RELEASES (see `skip_leaves_row_pending` for why that is chosen
            // rather than incidental). No outcome and no deferred stamp: the
            // row now belongs to the new target, and a deferral from us would
            // write this device's pressure onto a row another device owns.
            settle_skipped_claim(decision, consume_target);
            ClaimOutcome::Skip
        }
        SpawnDecision::SkipAlreadyConsumed { consumed_by } => {
            info!(
                "agent_runtime: SkipAlreadyConsumed — continuation already consumed by \
                 another device — skipping spawn, the row is not ours \
                 (gate_id={gate_id} consumed_by={})",
                consumed_by
                    .as_ref()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "(not named)".to_string())
            );
            // SEALS, as the Spawn arm does: the row is consumed on coord, so
            // no replayed copy of this attempt may spawn; a re-drive arrives
            // as a newer attempt. `skip_leaves_row_pending` is false, so the
            // settle below releases nothing — it is called so every skip arm
            // goes through the one settle point. No outcome (the consumer's
            // guard would refuse it) and no deferral (coord stamps one only on
            // an unconsumed row).
            if let ConsumeTarget::Gate(g, attempt) = consume_target {
                seal_gate_dispatch_attempt(g, attempt);
            }
            settle_skipped_claim(decision, consume_target);
            ClaimOutcome::Skip
        }
        SpawnDecision::SkipWrongDevice { target_device_id } => {
            info!(
                "agent_runtime: continuation is strict-pinned to another device - skipping \
                 spawn, coord left the row pending at its pin (gate_id={gate_id} \
                 target_device_id={})",
                target_device_id
                    .as_ref()
                    .map(|t| t.to_string())
                    .unwrap_or_else(|| "(not named)".to_string())
            );
            // RELEASES (`skip_leaves_row_pending`). No outcome and no deferred
            // stamp: coord wrote nothing, and a deferral from this device would
            // put its pressure on a row only the pin may run.
            settle_skipped_claim(decision, consume_target);
            ClaimOutcome::Skip
        }
        SpawnDecision::SkipRefused { error } => {
            // WARN: an unnamed refusal means this build predates a coord
            // contract — the skip is right, but the build is behind.
            warn!(
                "agent_runtime: continuation claim refused by coord with an error this \
                 build does not name ({error}) — skipping spawn, row released locally \
                 (gate_id={gate_id})"
            );
            // RELEASES: the row's state behind an unnamed refusal is unknown.
            // No outcome and no deferral.
            settle_skipped_claim(decision, consume_target);
            ClaimOutcome::Skip
        }
    }
}

// =============================================================================
// Continuation-session registry (P3 anchor_key dedup) and unattended admission
// =============================================================================

/// The env override that USED to set a fixed count cap on unattended sessions.
///
/// **Retired 2026-10-03** (plan
/// `2026-10-03-retire-the-continuation-session-cap-and-let-the-queue-pre-check-read-both-resource-lanes`).
/// Operator direction, verbatim: *"there shouldn't be a fixed session cap. the
/// cap should have to do with the box's resources"*, and *"in the runner, spawns
/// are blocked when the memory or threads are low so a cap may not be needed at
/// all."* Admission of an unattended continuation or coord launch is decided by
/// the two MEASURED lanes the PTY seam already enforces —
/// [`crate::resource_guard::probe_for_spawn`]: free memory (commit on Windows,
/// `MemAvailable` elsewhere) and the runner's thread count — and by nothing
/// else. See [`evaluate_continuation_guard`] for why no count replaces it.
///
/// The variable is still READ, once, so a box that sets it (spaceship set 9)
/// says in its log that the override is dead instead of letting the operator
/// believe it still holds. [`warn_if_retired_cap_env_set`].
const RETIRED_CONTINUATION_SESSION_CAP_ENV: &str = "QONTINUI_CONTINUATION_SESSION_CAP";

/// Log ONE `warn!` per process when the retired count-cap override is set.
fn warn_if_retired_cap_env_set() {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        if let Ok(value) = std::env::var(RETIRED_CONTINUATION_SESSION_CAP_ENV) {
            warn!(
                "agent_runtime: {RETIRED_CONTINUATION_SESSION_CAP_ENV}={value} is set but RETIRED \
                 and ignored — there is no fixed continuation session cap any more; unattended \
                 spawns are admitted by the memory and thread lanes \
                 (resource_guard::probe_for_spawn). Remove the variable."
            );
        }
    });
}

/// One registered continuation-spawned session.
#[derive(Debug, Clone)]
struct ContinuationSession {
    /// The runner-local terminal id (`TerminalManager` key) — used to test
    /// liveness against the manager.
    terminal_id: String,
    /// The gate `anchor_key` this continuation was spawned for, if any. The
    /// dedup key: a second continuation with the same live `anchor_key` is a
    /// re-cleared gate / duplicate and must not double-spawn.
    ///
    /// **Not an address.** An anchor key is `unit:<work_unit_id>:<phase_name>`
    /// or `claim:<claim_kind>:<resource_key>` (coord's `format_anchor_key`) and
    /// is one-to-MANY over gates, so it can never be resolved back to a gate
    /// row. Anything that needs to address a gate uses [`Self::gate_id`], which
    /// is CARRIED rather than derived.
    anchor_key: Option<String>,
    /// The work identity the continuation was spawned with (see
    /// [`GateContinuationPayload::work_identity`]); with `anchor_key` it is the
    /// dedup slot ([`AnchorSlot`]). `None` = an old coord's frame.
    work_identity: Option<String>,
    /// The `coord.gates` row this continuation reports its outcome to, when
    /// there is one — carried from `payload.gate_id` at spawn so the exit hook
    /// can POST the terminal outcome without a lookup that does not exist.
    ///
    /// `None` for a work-unit DAG dispatch (which reuses the same wire slot for
    /// a `dispatch_id` and has no gate row) and for a legacy frame carrying no
    /// id at all. See [`reportable_gate_id`].
    gate_id: Option<uuid::Uuid>,
    /// When this entry was registered — the session's lifetime for the
    /// `work_unreported` detail's `after=` field is measured from here.
    registered_at: std::time::Instant,
    /// The device that CLAIMED [`Self::gate_id`]'s continuation, when it may
    /// differ from this boot's local device id: set for a continuation a boot
    /// restore re-registered (plan `2026-10-03-…` D3), from the durable
    /// record's stored consuming id. coord's outcome UPDATE is keyed
    /// `AND continuation_consumed_by`, so the outcome producers prefer this over
    /// [`load_local_device_id`] (see [`outcome_device_for`]). `None` for a
    /// continuation this process spawned, whose claimer IS the local device.
    consuming_device_id: Option<uuid::Uuid>,
    /// The pane's PTY child is a SHELL with `claude --resume` typed into it,
    /// not the agent itself: true only for a continuation a boot restore
    /// re-registered ([`register_restored_continuation`], plan `2026-10-03-…`
    /// D3), whose pane `terminal_create` made. The pane's exit facts then
    /// describe the shell, so [`agent_exit_facts`] withholds its code and the
    /// outcome classifies `unknown` (or `closed`), never `crashed`/`clean` on
    /// the shell's say-so. A SUCCESSFUL account-migration hop respawns the
    /// agent as the direct child and clears it (`account_migration.rs`); a
    /// failed hop re-pins onto the old shell pane and keeps it.
    ///
    /// Known limit: every adoption sets it, including the rare adoption of a
    /// pane `create_terminal_session_backend` spawned directly (a restored
    /// continuation migrated before either adoption door fired). That errs to
    /// `exit=unknown`, which coord never re-delivers.
    shell_hosted: bool,
}

/// The `work_unreported` detail BOTH outcome producers post for `session`
/// ([`prune_dead_continuations`], [`notify_continuation_terminal_exit`]): the
/// pane's exit facts masked by [`agent_exit_facts`], the lifetime from
/// registration, and the terminal id. One function so the two cannot drift on
/// the mask.
fn continuation_exit_detail(
    session: &ContinuationSession,
    exit: Option<crate::terminal::session::PaneExitFacts>,
    exited_at: Option<std::time::Instant>,
) -> String {
    work_unreported_detail(
        exit.map(|f| agent_exit_facts(session, f)),
        session_lifetime(session.registered_at, exited_at),
        &session.terminal_id,
    )
}

/// The exit facts that describe the AGENT for `session`: the pane's own facts,
/// except that a [`ContinuationSession::shell_hosted`] pane's exit CODE is the
/// shell's and is withheld (`code: None`). `close_requested` is kept — a
/// runner-initiated close of the pane is still the close it was.
fn agent_exit_facts(
    session: &ContinuationSession,
    facts: crate::terminal::session::PaneExitFacts,
) -> crate::terminal::session::PaneExitFacts {
    if session.shell_hosted {
        crate::terminal::session::PaneExitFacts {
            code: None,
            close_requested: facts.close_requested,
        }
    } else {
        facts
    }
}

/// The device id a work-outcome POST for `session` must present: the
/// continuation's stored CONSUMING device when it carries one, else this boot's
/// local id. `None` when neither is known — the post is then skipped.
fn outcome_device_for(
    session: &ContinuationSession,
    local_device_id: Option<uuid::Uuid>,
) -> Option<uuid::Uuid> {
    session.consuming_device_id.or(local_device_id)
}

/// The value behind [`continuation_sessions`]: the LIVE continuation sessions
/// plus the anchors RESERVED by dispatches that passed the guard and have not
/// yet registered (or given up).
///
/// Both halves sit under ONE mutex on purpose. P3's "is this anchor taken?"
/// scan and its "then it is mine" reservation must be a single critical
/// section, or two dispatches for one anchor can both scan an empty registry,
/// both drop the lock, and both spawn — the burst window
/// [`evaluate_continuation_guard`]'s doc describes. A second mutex for the
/// reservations would reintroduce exactly that gap between the two reads.
#[derive(Debug, Default)]
struct ContinuationRegistry {
    /// Registered, running continuation sessions keyed by `terminal_id`.
    live: std::collections::HashMap<String, ContinuationSession>,
    /// Anchors held by an in-flight dispatch OR by a session mid-account-
    /// migration, each mapped to the
    /// [`AnchorReservationToken`] of the ONE [`AnchorReservation`] that owns
    /// it: inserted inside a registry critical section — by
    /// [`evaluate_continuation_guard`] (the dispatch path) or by
    /// [`Self::take_live_reserving_anchor`] (the migration lift) — and removed
    /// only by that entry's owner: its drop on every non-spawn
    /// exit, or [`AnchorReservation::handed_to_registry`] when the live entry
    /// replaces it. A reservation is not a running session, so it costs the
    /// machine nothing the load lanes can READ yet — which is exactly why a
    /// dispatch's permit is also charged as projected cost
    /// ([`Self::reserved_spawns`]).
    ///
    /// **The account-migration hop holds its anchor here for the whole
    /// respawn.** The hop lifts a continuation off its terminal
    /// ([`take_continuation_registration`]) and respawns `claude` — a
    /// SYNCHRONOUS call of seconds, not an await — before re-pinning it
    /// ([`restore_continuation_registration`]). The lift therefore takes an
    /// OWNED reservation on the anchor in the same critical section that
    /// removes the live row ([`Self::take_live_reserving_anchor`]), and the
    /// re-pin settles it, so there is no instant at which this registry
    /// believes the anchor is free. A same-anchor dispatch arriving inside the
    /// window reads `Reserved` and is deferred for re-delivery — the same
    /// answer it would get were the session not migrating. Before that, the
    /// anchor was in neither half across the hop and such a dispatch passed
    /// P3 and spawned, leaving TWO live continuation sessions on one anchor:
    /// the double-spawn the reservation exists to prevent, reached by a route
    /// the reservation did not cover (plan
    /// `2026-09-19-the-account-migration-hop-leaves-its-anchor-unheld-so-a-same-anchor-continuation-double-spawns`).
    ///
    /// **Keyed by anchor, OWNED by token.** A removal matching on the anchor
    /// string alone lets a caller drop a reservation it never took, and that
    /// hazard survives the fix above: the re-pin now settles its OWN permit,
    /// but a by-key removal anywhere would still steal whatever entry
    /// currently sits under the key — freeing its holder's own later removal
    /// to take a THIRD dispatch's, and putting two sessions on one anchor by
    /// the other route. Carrying the token makes every removal a no-op unless
    /// the remover holds the entry it names.
    pending_anchors: std::collections::HashMap<AnchorSlot, AnchorReservationToken>,
    /// How many continuations have passed [`evaluate_continuation_guard`] with
    /// `Proceed` and are not yet registered (or given up): each is charged
    /// against the resource lanes as a PROJECTED cost
    /// ([`crate::resource_guard::AdmissionReading::projected`]) until its
    /// [`AnchorReservation`] settles — [`AnchorReservation::handed_to_registry`]
    /// (terminal), [`AnchorReservation::release`] (headless), or its drop on any
    /// other exit.
    ///
    /// **Why it exists.** Neither lane can see a continuation whose `claude`
    /// has not started, and the stretch from the guard to the PTY crosses the
    /// coord consume claim, the worktree acquire and the trust warm-up. A replay
    /// of N pending rows used to read the same pre-burst headroom N times and
    /// admit all N (2026-10-27 on spaceship: 20 passed the guard at once, as
    /// measured in the Why of plan
    /// `2026-10-28-gate-continuation-cap-is-a-real-permit`). The
    /// count is read and incremented under THIS lock in the same critical
    /// section, so concurrent guard passes are serialized: headroom for K admits
    /// at most K. It is a PROJECTION over the box's readings, never a fixed cap
    /// (the count cap stays retired; plan
    /// `2026-10-28-finished-gate-continuations-never-free-a-slot-so-the-box-deadlocks-at-the-continuation-cap`
    /// D2).
    ///
    /// Counted for anchor-less continuations too (their permit holds no anchor
    /// but is still counted), which a count of `pending_anchors` could not do.
    /// The account-migration hop's permit is NOT counted: that session's
    /// `claude` is already running and already in the readings.
    ///
    /// **Launches hold units too** (plan
    /// `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
    /// Phase 4): a coord agent launch [`admit_launch`] admits reserves one
    /// ([`AnchorReservation::spawn_unit`]) until its agent STARTS
    /// ([`settle_launch_spawn_unit`], at the Claude spawn and before the ACP
    /// run) or the launch ends unstarted. So a pass that mixes continuations
    /// and launches charges every admitted, not-yet-running row of either kind,
    /// in the order the rows were admitted.
    ///
    /// **Residual, stated.** The unit settles when the session REGISTERS
    /// (its transcript exists), not when the readings have caught up with its
    /// memory and threads: a freshly started `claude` is well under
    /// [`crate::resource_guard::PER_SESSION_RSS_BYTES`], and the thread reading
    /// is memoized for [`crate::health_monitor::THREAD_READING_TTL`]. So the
    /// single-instant burst (one replay pass) is bounded; staggered waves a few
    /// seconds apart are bounded only partly. In the other direction a
    /// never-started retry holds its unit across its retries, which only
    /// over-charges.
    reserved_spawns: usize,
}

impl ContinuationRegistry {
    /// Insert the LIVE entry for `terminal_id` — the one place a
    /// [`ContinuationSession`] is built, shared by the two registration paths
    /// ([`register_continuation_session_with_device`] and
    /// [`AnchorReservation::handed_to_registry`]) so they cannot drift.
    fn insert_live(
        &mut self,
        terminal_id: String,
        anchor_key: Option<String>,
        work_identity: Option<String>,
        gate_id: Option<uuid::Uuid>,
        consuming_device_id: Option<uuid::Uuid>,
        shell_hosted: bool,
    ) {
        self.live.insert(
            terminal_id.clone(),
            ContinuationSession {
                terminal_id,
                anchor_key,
                work_identity,
                gate_id,
                registered_at: std::time::Instant::now(),
                consuming_device_id,
                shell_hosted,
            },
        );
    }

    /// Lift the LIVE entry for `terminal_id` and, when it carried an
    /// `anchor_key`, RESERVE that anchor — both under the ONE lock acquisition
    /// this `&mut self` borrow represents.
    ///
    /// **The single lock is the whole property.** Removing the live row and
    /// then reserving the anchor in a second acquisition reopens exactly the
    /// gap this closes: a same-anchor dispatch scheduled between the two reads
    /// the anchor as free, passes P3 and spawns, and the migration's re-pin
    /// then puts a second live session on the same anchor. It is the same
    /// reason the registry keeps ONE mutex for both halves (see
    /// [`ContinuationRegistry`]).
    ///
    /// Returns the removed [`ContinuationSession`] with the permit that now
    /// holds its anchor, or `None` when `terminal_id` was not a registered
    /// continuation (an operator tab).
    ///
    /// **`Occupied` is defensive and NOT silent.** It is unreachable **through
    /// the dispatch path** — [`evaluate_continuation_guard`]'s live scan runs
    /// before its
    /// `pending_anchors` arm, so no dispatch can hold a reservation on an
    /// anchor whose session is live. That is narrower than "unreachable": it
    /// does not rule out reaching this arm from a pre-existing
    /// two-live-sessions-on-one-anchor state, which is exactly the state this
    /// method exists to stop being created, and which
    /// [`register_continuation_session_with_device`] can still re-create because it
    /// inserts a `live` row without consulting `pending_anchors` — and which
    /// the guard now creates ON PURPOSE when it admits a re-run past a holder
    /// that marked itself finished ([`Self::live_slot_holder`]). Either way
    /// this registry must never let one
    /// caller displace another's token. The foreign entry is left exactly as
    /// it stands, an [`AnchorReservation::none`] is carried instead, and a
    /// `warn!` names the anchor so a state nobody expects announces itself.
    ///
    /// **Accepted residual, stated rather than hidden:** on this arm the
    /// migrating session's anchor is held by a STRANGER's permit, and if that
    /// stranger RELEASES WITHOUT INSERTING A LIVE ROW the anchor goes into
    /// neither half and the original double-spawn window is back for the rest
    /// of the respawn. Two paths do that: the permit's `Drop` on any non-spawn
    /// exit, and [`AnchorReservation::release`], the headless arm, which frees
    /// the anchor deliberately *after* a successful spawn because headless
    /// sessions are outside the P3 live registry. What does NOT do it is a stranger settling
    /// through [`AnchorReservation::handed_to_registry`]: that inserts a
    /// LIVE row for the anchor under the same lock that frees the pending
    /// entry, so P3's live scan still answers `DuplicateAnchor(Live)` and no
    /// window opens.
    ///
    /// Leaving the foreign token alone is still correct, though **not** for
    /// the reason a by-key steal is wrong: [`Self::release_owned`] is the only
    /// remover and it compares the token, so a displaced stranger's own later
    /// removal is a NO-OP, never a steal of a third holder's entry. The real
    /// cost of displacing is that it overwrites the registry's only record
    /// that the stranger holds this anchor, leaving the migration's permit as
    /// the sole entry. Note it is NOT the migration's *settle* that then hurts
    /// — `handed_to_registry` inserts a live row on the anchor from BOTH arms
    /// of the respawn match, so after a settle the anchor reads `Live`, just
    /// as it does for the stranger's own settle two paragraphs up. The harm is
    /// one step further out: any path where the migration's permit drops
    /// WITHOUT settling — the RAII panic backstop, or a future early exit
    /// inside the window, which is exactly what the paired `GUARD:` markers in
    /// `migrate_session` exist to forbid — frees an anchor a still-in-flight
    /// stranger believes it holds, and the next dispatch spawns alongside it.
    /// The `warn!` is what makes the residual visible either way.
    ///
    /// The carried `anchor_key` survives that arm because
    /// [`restore_continuation_registration`] re-pins from the
    /// [`CarriedContinuation`], never from the permit.
    fn take_live_reserving_anchor(
        &mut self,
        terminal_id: &str,
    ) -> Option<(ContinuationSession, AnchorReservation)> {
        let session = self.live.remove(terminal_id)?;
        // Constructed INSIDE the critical section and returned out of it —
        // never assigned over a live permit, whose `Drop` would re-lock the
        // non-reentrant mutex this borrow already holds (the hazard
        // `evaluate_continuation_guard` documents at length).
        let reservation = match session.slot() {
            Some(slot) => match self.pending_slot_holder(&slot) {
                Some(_) => {
                    tracing::warn!(
                        anchor = %slot.anchor,
                        work_identity = ?slot.work_identity,
                        terminal_id = %terminal_id,
                        "continuation lift found the anchor already reserved by another holder — \
                         leaving that reservation intact and carrying no permit across the hop. \
                         The dispatch path cannot produce this (P3's live scan precedes its \
                         reservation arm), so look instead for a live row inserted past \
                         pending_anchors — register_continuation_session_with_device does that — for two \
                         overlapping lifts on one anchor, or for a FINISHED holder the guard \
                         released (the `admitted past finished holder` info line), which leaves \
                         two live rows on one slot by design"
                    );
                    AnchorReservation::none()
                }
                None => {
                    let token = next_anchor_reservation_token();
                    self.pending_anchors.insert(slot.clone(), token);
                    AnchorReservation::owning(slot, token)
                }
            },
            // An anchor-less continuation holds nothing to hold.
            None => AnchorReservation::none(),
        };
        Some((session, reservation))
    }

    /// Drop the [`Self::pending_anchors`] entry `anchor` names — but ONLY if
    /// this registry still holds that exact `token`, i.e. only if the caller is
    /// its owner.
    ///
    /// **The one and only place a `pending_anchors` entry is ever removed.**
    /// Both release paths route through it: [`release_anchor_reservation`],
    /// which every [`AnchorReservation`] drop calls, and
    /// [`AnchorReservation::handed_to_registry`], which settles the entry under
    /// the same lock that inserts the live row. They used to carry a copy each,
    /// and the second copy was reachable by no test at all — making it
    /// unconditional failed nothing, while re-opening exactly the
    /// steal-a-foreign-reservation class the token exists to close (see
    /// [`Self::pending_anchors`]). The account-migration hop now settles its
    /// OWN permit through [`AnchorReservation::handed_to_registry`], so it is
    /// no longer the standing instance of a by-key steal — the comparison is
    /// what keeps any future remover from becoming one. One comparison means
    /// `stale_reservation_drop_cannot_steal_a_foreign_reservation` covers both
    /// paths, and making it unconditional fails that test.
    fn release_owned(&mut self, slot: &AnchorSlot, token: AnchorReservationToken) {
        if self.pending_anchors.get(slot) == Some(&token) {
            self.pending_anchors.remove(slot);
        }
    }

    /// The live session whose slot conflicts with `slot`, if any
    /// ([`AnchorSlot::conflicts_with`]), skipping any session
    /// `holder_released` says has DECLARED its work finished.
    ///
    /// **A finished session holds no anchor.** The dedup exists so one piece
    /// of work is not run by two sessions at once. A session that has marked
    /// itself `finished` (`POST /sessions/{id}/finish`, the `/finish-session`
    /// door) has said its work is over; its pane can still be open for hours
    /// — the finished-close wind-down refuses while the pane has tool-shell
    /// children — and keyed on pane liveness alone it kept refusing the very
    /// continuation it re-armed for itself (dossier
    /// `continuation-anchor-dedup-drops-distinct-work`; the measured case is
    /// gate 3bc561ef's `/stack-prod-apply` re-run, deferred against the idle
    /// pane of the session that registered it).
    ///
    /// `holder_released` is a SNAPSHOT taken outside the registry lock (see
    /// [`evaluate_continuation_guard_releasing`]), never a store read made
    /// under it. A holder that later revives (its finished mark undone) does
    /// NOT get the anchor back from a session already admitted past it: the
    /// release is logged when it happens so that state can be found.
    ///
    /// **Why the mark alone, and not "finished AND no live child".** The
    /// measured holders all still had child processes the wind-down counts as
    /// work (idle tool shells, a stray wait loop) — that is WHY their panes
    /// stayed open — so a child-free condition would release none of them.
    /// The mark is the session's own statement, made through a door that
    /// refuses while live background work remains (`/finish-session`), so a
    /// finished session still running the same work in a tool shell has
    /// broken that contract; the admitted-past log names it if it happens.
    fn live_slot_holder(
        &self,
        slot: &AnchorSlot,
        holder_released: &dyn Fn(&str) -> bool,
    ) -> Option<&ContinuationSession> {
        self.live.values().find(|s| {
            s.slot().is_some_and(|held| held.conflicts_with(slot))
                && !holder_released(&s.terminal_id)
        })
    }

    /// The pending reservation whose slot conflicts with `slot`, if any.
    fn pending_slot_holder(&self, slot: &AnchorSlot) -> Option<AnchorReservationToken> {
        self.pending_anchors
            .iter()
            .find(|(held, _)| held.conflicts_with(slot))
            .map(|(_, token)| *token)
    }
}

impl ContinuationSession {
    /// This session's dedup slot, or `None` for an anchor-less continuation.
    fn slot(&self) -> Option<AnchorSlot> {
        self.anchor_key.as_ref().map(|anchor| AnchorSlot {
            anchor: anchor.clone(),
            work_identity: self.work_identity.clone(),
        })
    }
}

/// The duplicate-anchor dedup key: the gate anchor AND the identity of the work
/// the continuation carries. An anchor is one-to-many over gates, and two gates
/// on one `(unit, phase)` anchor may carry different work (different skill or
/// args) - keyed on the anchor alone the second was refused as a duplicate of
/// work it does not duplicate. There is deliberately no anchor-only form: a
/// frame from a coord that sends no `work_identity` is the slot with
/// `work_identity: None`, which [`Self::conflicts_with`] treats as "identity
/// unknown, so assume the same work" - the old behaviour, for that frame only.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct AnchorSlot {
    anchor: String,
    work_identity: Option<String>,
}

impl AnchorSlot {
    /// Build a slot from a frame's `anchor_key` and `work_identity`; `None`
    /// when the frame has no anchor (nothing to dedup).
    fn new(anchor_key: Option<&str>, work_identity: Option<&str>) -> Option<Self> {
        anchor_key.map(|anchor| Self {
            anchor: anchor.to_string(),
            work_identity: work_identity.map(str::to_string),
        })
    }

    /// Two slots are the same work when the anchors match and the identities
    /// match; an unknown identity on either side (an old coord) cannot prove
    /// the work differs, so it conflicts with any identity on that anchor.
    fn conflicts_with(&self, other: &Self) -> bool {
        self.anchor == other.anchor
            && match (&self.work_identity, &other.work_identity) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
    }
}

/// Proof that the holder is the one who took a given
/// [`ContinuationRegistry::pending_anchors`] entry: a process-unique number
/// minted with the entry and carried by the [`AnchorReservation`] that owns it.
/// An anchor is one-to-many over dispatches over time, so the key alone
/// identifies the SLOT, never the holder.
type AnchorReservationToken = u64;

/// Mint the next reservation token. Monotonic and process-wide: a token is
/// never reused, so a stale reservation can never match a later holder's entry
/// for the same anchor.
fn next_anchor_reservation_token() -> AnchorReservationToken {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Process-wide registry of continuation-spawned terminal sessions, keyed by
/// `terminal_id`. Distinct from [`dispatched_gate_ids`] (which dedupes a single
/// `gate_id` delivered twice): this tracks LIVE sessions so a re-cleared gate
/// (new `gate_id`, same `anchor_key`) is deduped (P3) — and, beside them, the anchors reserved by dispatches still
/// between the guard and the spawn (see [`ContinuationRegistry`]).
/// Serializes every test that touches [`continuation_sessions`] — the tests
/// here reset it wholesale, so a test in another module registering into it
/// must hold this too.
#[cfg(test)]
pub(crate) static CONTINUATION_REGISTRY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn continuation_sessions() -> &'static std::sync::Mutex<ContinuationRegistry> {
    static SESSIONS: std::sync::OnceLock<std::sync::Mutex<ContinuationRegistry>> =
        std::sync::OnceLock::new();
    SESSIONS.get_or_init(|| std::sync::Mutex::new(ContinuationRegistry::default()))
}

/// The `coord.gates` row the LIVE continuation in `terminal_id` reports to, or
/// `None` when the registry holds no entry for that terminal or holds one with
/// no gate (a work-unit dispatch).
///
/// Read-only. It is how the Stop-hook verdict scopes its default-on arm to gate
/// continuations ([`crate::mcp::continuation_verdict::mode_for_terminal`]) —
/// by the runner's own record, never by a title or by the session's
/// environment, which the runner cannot read.
pub(crate) fn live_gate_continuation_gate_id(terminal_id: &str) -> Option<uuid::Uuid> {
    lock_recover(continuation_sessions(), "continuation_sessions")
        .live
        .get(terminal_id)
        .and_then(|s| s.gate_id)
}

/// `(terminal_id, gate_id)` for every LIVE continuation that has a gate row —
/// a snapshot taken under the registry lock and returned with it released.
/// The finish relay ([`crate::session::continuation_finish_relay`]) walks it.
pub(crate) fn live_gate_continuations() -> Vec<(String, uuid::Uuid)> {
    lock_recover(continuation_sessions(), "continuation_sessions")
        .live
        .iter()
        .filter_map(|(tid, s)| s.gate_id.map(|g| (tid.clone(), g)))
        .collect()
}

/// The `coord.gates` row this continuation may report a work outcome to, or
/// `None` when there is no gate row to report to at all.
///
/// **The wire slot is overloaded.** coord's single payload builder stamps
/// `"gate_id": correlation_id`, which is a real gate row id for a gate clearance
/// but a freshly-minted `dispatch_id` for a work-unit DAG dispatch — and a unit
/// dispatch has NO `coord.gates` row, so a `continuation-consumed` POST against
/// it 404s into the void. The discriminator is `dispatch_id`: a unit dispatch
/// carries it, a gate continuation never does.
///
/// Every producer added by
/// `2026-09-01-continuation-work-outcome-has-no-producer` — the env injection
/// into the spawned session AND the runner's own exit fallback — is gated on
/// this fn, so the "which id is this?" question is answered in exactly one
/// place. `None` means "inject nothing, post nothing"; an ABSENT
/// `QONTINUI_GATE_ID` is the session's signal that there is no gate to report to.
///
/// Pure over the payload so the discrimination is unit-testable.
fn reportable_gate_id(payload: &GateContinuationPayload) -> Option<uuid::Uuid> {
    match (payload.gate_id, payload.dispatch_id) {
        (Some(gate_id), None) => Some(gate_id),
        _ => None,
    }
}

/// Whether THIS runner instance should spawn a continuation addressed to
/// `target_instance_name`.
///
/// A continuation spawns on EXACTLY the instance it is addressed to. An absent
/// target (`None`) addresses the PRIMARY, whose `instance_name()` is also `None`,
/// so the rule collapses to a single equality:
///
/// | `target_instance_name` | spawns on |
/// |---|---|
/// | `None` (normal)        | the primary only (`instance_name() == None`) |
/// | `Some("test-xyz")`     | only the secondary named `"test-xyz"` |
///
/// Note this also keeps the primary from double-spawning a continuation that is
/// explicitly addressed to a named secondary (`Some(t)` ≠ primary's `None`).
///
/// Pure over (`target`, `this_instance`) so the primary-only / named-carve-out
/// policy is unit-testable without env or a live dispatcher. The real call site
/// ([`dispatch_gate_continuation`]) passes `instance::instance_name()` as
/// `this_instance`.
fn continuation_addressed_to_self(
    target_instance_name: Option<&str>,
    this_instance_name: Option<&str>,
) -> bool {
    target_instance_name == this_instance_name
}

/// Drop registry entries whose terminal is no longer live, using `is_live`
/// (`terminal_id -> bool`), and report each of them.
///
/// Nothing is dropped and nothing is reported once this runner is stopping:
/// the terminals the manager has let go of are unknown then, not dead
/// ([`stopping::take_dead_continuations`]).
fn prune_dead_continuations(is_live: &dyn Fn(&str) -> bool) {
    prune_dead_continuations_from(stopping::current_terminal_manager().as_deref(), is_live);
}

/// [`prune_dead_continuations`] for an explicit terminal manager, whose
/// `is_shutting_down` says whether this runner is stopping. `None` (no Tauri
/// runtime) is a runner that is not.
fn prune_dead_continuations_from(
    manager: Option<&crate::terminal::TerminalManager>,
    is_live: &dyn Fn(&str) -> bool,
) {
    let reaped = stopping::take_dead_continuations(is_live, &|| {
        manager.is_some_and(crate::terminal::TerminalManager::is_shutting_down)
    });
    if reaped.is_empty() {
        return;
    }

    // The reaper is the SECOND producer path, and the only one that covers the
    // two cases the PTY exit hook cannot:
    //   * the hook is installed only inside the `Ok(coord_id)` arm of the
    //     terminal's coord registration, so a best-effort registration failure
    //     leaves a continuation with no exit hook at all;
    //   * registration (`handed_to_registry` on dispatch, `register_continuation_session_with_device` on restore/migration) runs AFTER the PTY is already
    //     executing, so a session that dies instantly exits before it is
    //     registered and its hook finds nothing to deregister.
    // Both end as an entry whose terminal is no longer live — exactly what this
    // fn reaps — and both are precisely the "ended having done nothing"
    // population the outcome exists to name. Requires a runtime (this fn is
    // sync and is also called from unit tests) and a device id; without either,
    // the reap still happens and only the report is skipped.
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let local_device_id = load_local_device_id();
    for exited in &reaped {
        let session = &exited.session;
        let snapshot = pane_exit_facts(&session.terminal_id);
        let detail = continuation_exit_detail(
            session,
            snapshot.map(|(f, _)| f),
            snapshot.map(|(_, at)| at),
        );
        // A restored continuation reports under its stored CONSUMING device,
        // never this boot's (plan 2026-10-03 D3).
        if let Some(device_id) = outcome_device_for(session, local_device_id) {
            spawn_work_unreported_fallback(
                &handle,
                exited.report_to(),
                device_id,
                &session.terminal_id,
                detail,
            );
        }
    }
}

/// Who owns an anchor the guard found taken (the payload of
/// [`ContinuationGuard::DuplicateAnchor`]).
#[derive(Debug, PartialEq, Eq)]
enum AnchorHolder {
    /// A registered, running continuation session — its `terminal_id`, so the
    /// operator can be pointed at the tab that is doing the work.
    Live(String),
    /// The anchor is held by a `pending_anchors` permit rather than a live
    /// row. TWO holders reach this, and the variant does not say which:
    /// a dispatch that passed this guard and has not yet spawned (or given
    /// up) — the reservation [`evaluate_continuation_guard`] takes inside its
    /// P3 critical section — or a session mid-account-migration, whose lift
    /// holds the anchor across the respawn
    /// ([`ContinuationRegistry::take_live_reserving_anchor`]).
    /// The variant carries no `terminal_id` either way, so there is nothing to
    /// focus — not because no terminal exists (during a migration the OLD pane
    /// is untouched and still running at its limit prompt; it is closed only
    /// after the re-pin), but because a permit names an anchor and not a tab.
    /// The row is deferred exactly as for a live holder and re-delivery
    /// finds either the registered session or a released anchor.
    Reserved,
}

/// Outcome of the pre-spawn continuation guard (P3 dedup + machine load).
#[derive(Debug, PartialEq, Eq)]
enum ContinuationGuard {
    /// Clear to spawn — no live duplicate, and neither resource lane tripped.
    Proceed,
    /// This `anchor_key` is already taken (P3): skip the spawn (re-cleared gate
    /// / duplicate). Carries WHO holds it — a live session, or a permit holder
    /// (a dispatch still between the guard and its spawn, or a session
    /// mid-account-migration; see [`AnchorHolder::Reserved`]).
    DuplicateAnchor(AnchorHolder),
    /// The machine is short of a measured resource: the composed verdict over
    /// the free memory lane and the thread lane (heavier wins), with admitted
    /// but not yet running continuations charged as projected cost
    /// ([`crate::resource_guard::AdmissionReading::projected`]), returned
    /// something other than `Proceed`. Defer the spawn.
    ///
    /// Carries the severity word (`"warn"` / `"critical"`) beside the
    /// observation that produced it, so the log and the coord stamp name the
    /// REAL numbers — the reading, the limit it crossed, and (through the
    /// observation's metric) WHICH lane: `thread_pressure:` for threads,
    /// `commit_pressure:` for memory ([`load_pressure_stamp_reason`]).
    LoadPressure {
        /// `"warn"` or `"critical"` — which limit the reading crossed. Comes
        /// from [`crate::resource_guard::SpawnGate::tripped`], never re-derived
        /// here, so the word and the number can never disagree.
        severity: &'static str,
        observation: crate::resource_guard::GateObservation,
    },
}

/// Pre-spawn guard: prune dead sessions, then enforce P3 (anchor_key dedup) and
/// machine load. Pure over (`anchor_key`, `is_live`, the injected load reading)
/// so it is unit-testable without a live `TerminalManager` and without a live
/// reading.
///
/// Order matters:
///
/// 1. **Dedup first.** A duplicate of an already-running anchor is reported as a
///    dedup (the honest reason) rather than "loaded" — and it is also the one
///    verdict that is true regardless of machine state: spawning it would be
///    wrong on an idle box too.
///
///    **First in COST as well as in verdict**, which is why the load verdict
///    arrives as a closure rather than as a value. `pending_list_pass`
///    evaluates it once per row coord returns — a route coord serves with no
///    `LIMIT` — so a batch of rows stranded on `duplicate_anchor` runs this
///    guard once per row. Passing the reading as an
///    *argument expression* would evaluate every one of those readings before
///    this arm discarded them: on Windows that is a system-wide
///    `CreateToolhelp32Snapshot` per row (plus a `settings.json` stat/parse and
///    a `GlobalMemoryStatusEx`), landing at the exact instant the machine is
///    starved. Taken lazily, a deduped row pays nothing.
/// 2. **Machine load next** — the heavier of the memory and thread lanes, the
///    same composed verdict the PTY seam enforces. The pre-check used to read
///    the thread lane only, so a CRITICAL memory reading was first seen AFTER
///    coord's consume claim, at the PTY seam, where it is a terminal
///    `spawn_failed` that nothing re-delivers. Reading both lanes here makes
///    memory pressure a deferral, like thread pressure always was.
///
///    **Deferring at memory WARN is NEW, and deliberate.** The seam only refuses
///    at CRITICAL, so a memory WARN reading used to spawn (with a toast). It now
///    defers an unattended spawn, by operator direction (an unattended spawn
///    defers at WARN, an operator's own spawn refuses only at CRITICAL — the same
///    asymmetry the thread lane has always had). The cost, stated so it is
///    watched rather than discovered: a box whose IDLE free memory sits under the
///    warn floor defers every unattended spawn until memory frees; the memory
///    lane has no at-rest re-basing like the thread lane's. That state is visible
///    on `/health` `spawnAdmission.memory` and on coord as `commit_pressure:warn`
///    deferral stamps.
///
/// Operator sessions never enter the registry and never reach this guard.
///
/// ## There is no count cap, by decision
///
/// A fixed count (`DEFAULT_CONTINUATION_SESSION_CAP` = 64, overridable by
/// `QONTINUI_CONTINUATION_SESSION_CAP`) used to sit after the load lanes. It was
/// retired on 2026-10-03 by operator direction (see
/// [`RETIRED_CONTINUATION_SESSION_CAP_ENV`]): a number that says nothing about
/// the box decided admission, and on spaceship (`=9`) it deferred gate `e46eb573`'s
/// continuation five times between 16:10Z and 20:14Z on 2026-10-02 while the
/// operator saw seven sessions (measured; dossier
/// `gate-continuation-work-never-happens`).
/// Its doc justified it as a backstop for costs the thread lane cannot see; each
/// is bounded elsewhere, measured against `origin/main` when it was removed:
///
/// - **Postgres connections.** A continuation is an external `claude` process;
///   it reaches Postgres only through runner HTTP handlers, which check out of
///   the runner's pool, fixed at `max_size(8)` with 5 s timeouts
///   (`database/pg/mod.rs`). More sessions queue on the pool; they open no
///   connections.
/// - **coord-mcp JWT mints.** Sessions do not mint. The loopback proxy forwards
///   each request with the device credential from the shared refresher slot,
///   re-minted per DEVICE on `REFRESH_CHECK_INTERVAL` (300 s,
///   `mcp/device_jwt_refresher.rs`); a session's own nonce is local randomness.
/// - **Each session's own `claude` process.** Its memory is what the memory lane
///   reads (commit charge on Windows, `MemAvailable` elsewhere). The THREAD lane
///   does not see it: it counts the RUNNER's own threads only (the Windows walk
///   is system-wide in cost but filtered to this PID, `health_monitor`), so it
///   sees a session's terminal reader/waiter threads, not the child's.
/// - **Per-`CreateProcess` kernel / csrss overhead, and the OS task ceiling.**
///   Bounded by NOTHING in steady state — not by the count either, which never
///   measured them. A Linux runner's children also share its systemd unit's
///   `pids.max` and `kernel.threads-max`, which no lane reads; the burst RATE is
///   owned by plans
///   `2026-10-01-runner-spawn-bursts-are-unregulated-coord-must-admit-spawns-per-machine`
///   and `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`,
///   and a task-ceiling lane, if one is needed, by the resource-guard follow-ups.
///   The count was never a semaphore either: every task of one poll read the
///   same pre-burst count.
///
/// The ANCHOR half of a check-to-register permit does exist ([`AnchorReservation`],
/// taken inside this guard's critical section), so a same-anchor twin cannot
/// pass within one burst. So does the COST half: a `Proceed` charges one
/// projected session ([`ContinuationRegistry::reserved_spawns`]) against the
/// readings until the permit settles, decided and recorded under one lock, so
/// a burst of N rows with headroom for K admits at most K. That is a
/// projection over the box's readings, not a count: with calm readings it
/// admits everything, as the operator direction requires.
///
/// ## Any non-`Proceed` verdict defers — deliberately more eager than `admit_spawn`
///
/// [`crate::resource_guard::admit_spawn`] refuses an operator's own spawn only
/// at [`crate::resource_guard::SpawnGate::Critical`]. This guard defers at
/// `Warn` as well, and the asymmetry is the whole reason `probe_for_spawn()`
/// hands back the verdict instead of a bool.
///
/// The two callers pay completely different prices for being wrong. A gate
/// continuation is a queued, unattended dispatch: deferring it costs nothing but
/// latency, leaves the row pending and unconsumed on coord, and self-heals —
/// [`spawn_continuation_backstop_poll`] re-delivers it within one interval, and
/// the capacity-freed exit hook usually sooner. Back-pressure that arrives early
/// is the entire point of a queue. An operator's terminal has a human waiting in
/// front of it and no re-delivery path at all; refusing that on a soft signal is
/// the false positive `resource_guard`'s doctrine ranks worst.
///
/// So: cheap and reversible ⇒ act on the light verdict; expensive and terminal
/// ⇒ act only on the heavy one. Same numbers, folded once in `resource_guard`;
/// different trip points, chosen by the caller that bears the cost.
fn evaluate_continuation_guard(
    anchor_key: Option<&str>,
    work_identity: Option<&str>,
    is_live: &dyn Fn(&str) -> bool,
    load_reading: &dyn Fn() -> crate::resource_guard::AdmissionReading,
) -> (ContinuationGuard, AnchorReservation) {
    evaluate_continuation_guard_releasing(
        anchor_key,
        work_identity,
        is_live,
        &|_| false,
        load_reading,
    )
}

/// [`evaluate_continuation_guard`] with the P3 scan told which live holders
/// have declared their work finished (`holder_released`, by `terminal_id`):
/// such a holder still runs — it is NOT reaped, and its exit hook still
/// reports for its own gate — but it no longer owns the anchor, so the
/// continuation it is blocking proceeds. See
/// [`ContinuationRegistry::live_slot_holder`].
fn evaluate_continuation_guard_releasing(
    anchor_key: Option<&str>,
    work_identity: Option<&str>,
    is_live: &dyn Fn(&str) -> bool,
    holder_released: &dyn Fn(&str) -> bool,
    load_reading: &dyn Fn() -> crate::resource_guard::AdmissionReading,
) -> (ContinuationGuard, AnchorReservation) {
    warn_if_retired_cap_env_set();
    // Prune runs `is_live` OUTSIDE the registry lock (see its doc); the P3
    // scan below then runs under a freshly-acquired lock.
    prune_dead_continuations(is_live);
    // Same discipline for `holder_released`: it reads the session lifecycle
    // store, whose own lock is held across file I/O, so it is evaluated
    // OUTSIDE the registry lock, on a snapshot of the live holders of THIS
    // slot only (an anchor-less continuation asks nothing). A session
    // registered between this snapshot and the P3 scan is not in the set, so
    // it keeps the dedup — the safe direction.
    let released: std::collections::HashSet<String> =
        match AnchorSlot::new(anchor_key, work_identity) {
            Some(slot) => {
                let holders: Vec<String> =
                    lock_recover(continuation_sessions(), "continuation_sessions")
                        .live
                        .values()
                        .filter(|s| s.slot().is_some_and(|held| held.conflicts_with(&slot)))
                        .map(|s| s.terminal_id.clone())
                        .collect();
                holders
                    .into_iter()
                    .filter(|tid| holder_released(tid))
                    .collect()
            }
            None => std::collections::HashSet::new(),
        };
    let is_released = |tid: &str| released.contains(tid);
    // The permit this evaluation takes, if it takes one, RETURNED OUT of the
    // critical section that mints it — never assigned over a placeholder
    // declared above the lock.
    //
    // That distinction is the whole shape of this block. An assignment over a
    // live `AnchorReservation` runs the OLD value's `Drop` at the point of
    // assignment, which here is inside the critical section, and that `Drop`
    // releases through the very mutex being held. It is harmless today only
    // because `release_anchor_reservation` early-returns on a `None` permit
    // before it reaches `lock_recover` — a coincidence of the placeholder
    // being empty, not a property anyone stated. `std::sync::Mutex` is not
    // reentrant, so the first release path that locks unconditionally
    // self-deadlocks the one mutex the entire continuation path shares: on the
    // SUCCESS path, under load, and in no test. Binding the permit as this
    // block's value removes the placeholder, so there is nothing to drop in
    // here and no such change can reintroduce the hazard.
    //
    // Handed back to the caller only with a `Proceed`; every other exit drops
    // it — outside the lock — and dropping is what gives the anchor back.
    let reservation = {
        let mut registry = lock_recover(continuation_sessions(), "continuation_sessions");

        if let Some(slot) = AnchorSlot::new(anchor_key, work_identity) {
            // P3: a LIVE session already holds this (anchor_key, work_identity)
            // slot -> dedup.
            if let Some(existing) = registry.live_slot_holder(&slot, &is_released) {
                return (
                    ContinuationGuard::DuplicateAnchor(AnchorHolder::Live(
                        existing.terminal_id.clone(),
                    )),
                    AnchorReservation::none(),
                );
            }
            // P3, same critical section: a dispatch that passed this guard
            // earlier and has not yet registered holds the anchor too.
            // Otherwise it is ours from here on — the reservation is taken
            // BEFORE the lock drops, so a second evaluation racing this one
            // cannot also read the anchor as free. `AnchorReservation` carries
            // it from here.
            if registry.pending_slot_holder(&slot).is_some() {
                return (
                    ContinuationGuard::DuplicateAnchor(AnchorHolder::Reserved),
                    AnchorReservation::none(),
                );
            }
            let token = next_anchor_reservation_token();
            registry.pending_anchors.insert(slot.clone(), token);
            // The permit leaves this critical section as an owned RAII
            // value. Nothing else can mint one for this slot, and
            // nothing else can remove the entry it names (see
            // `ContinuationRegistry::pending_anchors`).
            AnchorReservation::owning(slot, token)
        } else {
            // An anchor-less continuation reserves nothing and releases
            // nothing — a permit over no anchor, whose drop is a no-op
            // wherever it happens.
            AnchorReservation::none()
        }
    };
    // The registry lock is RELEASED before the load reading is taken. The
    // reading is a synchronous OS read (and, in the live wrapper, a settings
    // load), and holding a process-global mutex across it would park
    // `register_continuation_session_with_device` and every
    // other guard behind one syscall.
    // The ANCHOR is reserved above, so the load verdict below must give it back
    // when it refuses.
    //
    // ANY tripped verdict defers (see the asymmetry argument above). An
    // unreadable sensor produces `Proceed` inside `resource_guard` — UNKNOWN ⇒
    // spawn, the fail-open doctrine this subsystem is built on — so a missing
    // reading can never wedge the queue shut.
    let reading = load_reading();
    // PROJECTED COST, decided and recorded in ONE critical section. The reading
    // above cannot see a continuation that passed this guard and has not yet
    // started its `claude`, so every such admission is charged against it
    // ([`ContinuationRegistry::reserved_spawns`]). Reading the count and
    // incrementing it under the same lock is what serializes CONCURRENT guard
    // passes: of N tasks evaluating one pre-burst reading at once, only as many
    // as the projected headroom allows read `Proceed`. The projection is pure
    // arithmetic over the reading taken above — no OS read and no log write
    // under the lock (the shadowed-lane line is written after it is released).
    let (verdict, pending, shadowed) = {
        let mut registry = lock_recover(continuation_sessions(), "continuation_sessions");
        let pending = registry.reserved_spawns;
        let (projected, shadowed) = reading.projected(pending);
        let verdict = match projected.tripped() {
            Some((severity, observation)) => ContinuationGuard::LoadPressure {
                severity,
                observation: observation.clone(),
            },
            None => ContinuationGuard::Proceed,
        };
        if verdict == ContinuationGuard::Proceed {
            registry.reserved_spawns += 1;
        }
        (verdict, pending, shadowed)
    };
    crate::resource_guard::note_admission_shadowed_lane(shadowed.as_ref());
    // A load deferral leaves the row pending for re-delivery; the re-delivery
    // must find the anchor free, not reserved by this refused evaluation. Only
    // a `Proceed` leaves the reservation behind, for the caller to carry.
    if verdict != ContinuationGuard::Proceed {
        if pending > 0 {
            info!(
                "agent_runtime: continuation admission charged {pending} admitted, \
                 not-yet-registered spawn(s) as projected cost before deferring"
            );
        }
        // RAII rather than a release call: dropping the permit this evaluation
        // minted gives that anchor back, and it can give back nothing else.
        // Dropped OUTSIDE the lock — its drop takes the same mutex.
        drop(reservation);
        return (verdict, AnchorReservation::none());
    }
    // Admitted past finished holder(s) of this slot: say so, since a holder
    // that is later revived now shares the anchor with this session. The ids
    // are the snapshot's: a holder that exited in between may be among them.
    if !released.is_empty() {
        let mut finished_holders: Vec<&String> = released.iter().collect();
        finished_holders.sort();
        info!(
            anchor_key = ?anchor_key,
            work_identity = ?work_identity,
            finished_holders = ?finished_holders,
            "agent_runtime: continuation admitted past finished holder(s) of this anchor — \
             a session marked finished no longer owns it; if one is later revived, two sessions \
             hold this anchor"
        );
    }
    // The count was taken above; the permit now owns giving it back.
    let mut reservation = reservation;
    reservation.counted = true;
    (verdict, reservation)
}

/// Prefix of the `spawn-failed` reason a load-deferred coord launch reports.
///
/// **A wire value.** A launch payload has no deferred ack (only
/// `spawn-complete` / `spawn-failed` exist for it), so a load refusal rides
/// `spawn-failed`, and coord's handler recognises this prefix as RE-OFFERABLE:
/// it abandons the allocation and retires the dispatch dedup marker so the work
/// is offered again on a later pass instead of latching as a failure. Plan
/// `2026-09-12-pr-fixer-spawns-default-on-bounded-and-coordinated-with-the-author`
/// Phase 1c. Rewording it silently turns every deferral into a terminal failure.
const DEFERRED_LOAD_REASON_PREFIX: &str = "deferred_load:";

/// The `spawn-failed` reason for a load-refused launch, or `None` when the
/// verdict admits it.
///
/// Shape: `deferred_load:<class>:<detail>`, with NO whitespace, so that the
/// `<class>:<detail>` grammar this file's stamps follow (class = text before the
/// first colon) still holds after coord strips the prefix:
/// `deferred_load:thread_pressure:warn:300_over_256`,
/// `deferred_load:commit_pressure:warn:<free>_under_<floor>`.
fn launch_deferral_reason(verdict: &crate::resource_guard::SpawnGate) -> Option<String> {
    let (severity, observation) = verdict.tripped()?;
    Some(format!(
        "{DEFERRED_LOAD_REASON_PREFIX}{}",
        load_pressure_stamp_reason(severity, observation)
    ))
}

/// The launch admission decision `spawn_run_task` takes before
/// `run_agent_subprocess`: prune dead continuations (the reaper is also the
/// `work_unreported` reporter for a dead continuation, so every admission is a
/// chance to report one promptly), then defer on ANY tripped verdict of the
/// composed memory + thread probe — the same rule
/// [`evaluate_continuation_guard`] applies, so the two unattended paths can
/// never disagree about when the machine is too loaded.
///
/// No slot: an admitted launch is judged by what the machine has left,
/// exactly as a continuation is (see [`evaluate_continuation_guard`] on why the
/// count cap was retired). No duplicate arm: [`register_launch_stop`] is the
/// launch path's duplicate gate. No anchor dedup: a launch payload has no
/// anchor key.
///
/// `Ok(unit)` admits and RESERVES one projected-cost unit
/// ([`ContinuationRegistry::reserved_spawns`]), decided and recorded in one
/// critical section exactly as a continuation's is, so a burst of launches —
/// or a pending-list pass admitting launches and continuations in coord's
/// precedence order — admits only as many as the projected headroom allows
/// (plan `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
/// Phase 4). The unit settles when the launch's agent process first starts
/// ([`settle_launch_spawn_unit`]), when the readings begin to show it, so a
/// RUNNING launch is never charged twice; dropping it unsettled (any refusal
/// after admission) gives it back. `Err(reason)` refuses with the
/// `deferred_load:` reason to report.
fn admit_launch(
    is_live: &dyn Fn(&str) -> bool,
    load_reading: &dyn Fn() -> crate::resource_guard::AdmissionReading,
) -> Result<AnchorReservation, String> {
    warn_if_retired_cap_env_set();
    prune_dead_continuations(is_live);
    let reading = load_reading();
    // Charged with every spawn admitted and not yet running — continuations
    // and launches alike — and, when admitted, charging one more, under ONE
    // lock acquisition (pure arithmetic inside it), so concurrent admissions
    // serialize exactly as the continuation guard's do.
    let (decision, pending, shadowed) = {
        let mut registry = lock_recover(continuation_sessions(), "continuation_sessions");
        let pending = registry.reserved_spawns;
        let (decision, shadowed) = launch_admission(&reading, pending);
        if decision.is_ok() {
            registry.reserved_spawns += 1;
        }
        (decision, pending, shadowed)
    };
    crate::resource_guard::note_admission_shadowed_lane(shadowed.as_ref());
    if decision.is_err() {
        // The same projection the decision was taken from (pure arithmetic),
        // re-read for the tripped lane's observation: the decision itself
        // carries only the stamp string.
        let (projected, _) = reading.projected(pending);
        if let Some((severity, observation)) = projected.tripped() {
            crate::pressure_stop::record_observation(
                crate::pressure_stop::StopKind::DeferredLaunch,
                severity,
                crate::pressure_stop::WhatClass::CoordLaunch,
                observation,
                // The reading is charged with admitted, not-yet-running
                // continuations: a projection whenever any are pending.
                serde_json::json!({
                    "observed_is_projection": pending > 0,
                    "projected_pending_spawns": pending,
                }),
            );
        }
    }
    // The unit counted above is owned by the permit from here on.
    decision.map(|()| AnchorReservation::spawn_unit())
}

/// Admitted launches' projected-cost units, held from admission until the
/// launch's agent process first starts ([`settle_launch_spawn_unit`]) or its
/// run task ends ([`LaunchSpawnUnit`]'s drop), keyed by agent id. A launch is
/// registered once per agent at a time ([`register_launch_stop`]), so one key
/// holds at most one unit.
fn launch_spawn_units(
) -> &'static std::sync::Mutex<std::collections::HashMap<uuid::Uuid, AnchorReservation>> {
    static UNITS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, AnchorReservation>>,
    > = std::sync::OnceLock::new();
    UNITS.get_or_init(Default::default)
}

/// Give back `agent_id`'s projected-cost unit, if it still holds one: its
/// agent process has started, so the readings now see it. Idempotent. The
/// unit is dropped OUTSIDE this map's lock (its drop takes the registry's).
fn settle_launch_spawn_unit(agent_id: uuid::Uuid) {
    let unit = lock_recover(launch_spawn_units(), "launch_spawn_units").remove(&agent_id);
    drop(unit);
}

/// The run task's hold on its launch's projected-cost unit: parks the unit
/// where the first start can settle it ([`settle_launch_spawn_unit`]), and
/// settles it on drop — the run's end, a panic included — if nothing did.
struct LaunchSpawnUnit(uuid::Uuid);

impl LaunchSpawnUnit {
    fn hold(agent_id: uuid::Uuid, unit: AnchorReservation) -> Self {
        let previous =
            lock_recover(launch_spawn_units(), "launch_spawn_units").insert(agent_id, unit);
        drop(previous);
        Self(agent_id)
    }
}

impl Drop for LaunchSpawnUnit {
    fn drop(&mut self) {
        settle_launch_spawn_unit(self.0);
    }
}

/// PURE: [`admit_launch`]'s decision over one reading and its pending charge,
/// with the shadowed lane beside it (logged by the caller, outside any lock).
///
/// The decision is [`crate::resource_guard::AdmissionReading::projected`] at
/// `pending`, which is EXACTLY the projection
/// [`crate::launch_capacity::launch_headroom`] counts from — so the headroom
/// this device publishes is `0` precisely when this refuses (pinned by
/// `launch_capacity`'s `launch_headroom_is_zero_exactly_when_admit_launch_refuses`,
/// plan `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
/// Phase 2 step 2). Split out so that test can drive the real decision without
/// the process-global continuation registry.
pub(crate) fn launch_admission(
    reading: &crate::resource_guard::AdmissionReading,
    pending: usize,
) -> (Result<(), String>, Option<crate::resource_guard::SpawnGate>) {
    let (projected, shadowed) = reading.projected(pending);
    let decision = match launch_deferral_reason(&projected) {
        Some(reason) => Err(reason),
        None => Ok(()),
    };
    (decision, shadowed)
}

/// [`evaluate_continuation_guard`] with the load reading taken LIVE through
/// [`crate::resource_guard::AdmissionReading::live`] — both lanes' readings
/// from [`crate::resource_guard::lane_verdicts`] (the same read the spawn
/// seam's [`crate::resource_guard::probe_for_spawn`] composes) plus the
/// projected per-session cost.
///
/// The split exists so the guard itself stays pure over its inputs (the property
/// its own doc claims and its unit tests rely on): a test injects a closure
/// returning a [`crate::resource_guard::AdmissionReading`], while the one production
/// call site — [`run_gate_continuation_inner`]'s step 1 — takes this wrapper and
/// pays the reading.
///
/// The function itself is passed, NOT called: `&AdmissionReading::live`
/// coerces the `fn` item to the guard's `&dyn Fn() -> AdmissionReading`
/// parameter, so the reading happens inside the guard, after the dedup arm —
/// the whole point of the lazy parameter.
///
/// `lane_verdicts()` short-circuits on a disabled session guard before touching
/// either sensor, and the thread reading behind it is memoized for
/// [`crate::health_monitor::THREAD_READING_TTL`].
fn evaluate_continuation_guard_live(
    anchor_key: Option<&str>,
    work_identity: Option<&str>,
    is_live: &dyn Fn(&str) -> bool,
) -> (ContinuationGuard, AnchorReservation) {
    evaluate_continuation_guard_releasing(
        anchor_key,
        work_identity,
        is_live,
        &finished_holder_predicate(),
        &crate::resource_guard::AdmissionReading::live,
    )
}

/// The live `holder_released` predicate: `true` for a terminal whose open
/// lifecycle row carries a `finished_at` mark — the session declared its work
/// done. No Tauri runtime or no lifecycle store (headless, unit tests) means
/// no terminal is released, which is the pre-fix behaviour: UNKNOWN keeps the
/// dedup, it never opens it.
fn finished_holder_predicate() -> impl Fn(&str) -> bool {
    use std::sync::Arc;
    let store: Option<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>> =
        crate::tauri_app_handle::current().and_then(|app| {
            tauri::Manager::try_state::<
                Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>,
            >(&app)
            .map(|s| s.inner().clone())
        });
    finished_holder_predicate_from(store)
}

/// [`finished_holder_predicate`] over an explicit store, so the wiring is
/// testable without a Tauri runtime. The open row
/// [`crate::session::session_lifecycle_store::SessionLifecycleStore::find_open_by_terminal`]
/// ranks first on the terminal decides; its ranking is that method's, not
/// re-derived here.
fn finished_holder_predicate_from(
    store: Option<std::sync::Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>,
) -> impl Fn(&str) -> bool {
    move |terminal_id: &str| {
        store
            .as_ref()
            .and_then(|s| s.find_open_by_terminal(terminal_id))
            .is_some_and(|rec| rec.finished_at.is_some())
    }
}

/// Step 1 of [`run_gate_continuation_inner`] for `payload`: the live guard
/// over its anchor and work identity, against the live terminal registry.
/// Synchronous, so [`dispatch_gate_continuation`] takes it in the pass's
/// precedence order before spawning the run task.
fn admit_continuation(payload: &GateContinuationPayload) -> (ContinuationGuard, AnchorReservation) {
    evaluate_continuation_guard_live(
        payload.anchor_key.as_deref(),
        payload.work_identity.as_deref(),
        &live_terminal_predicate(),
    )
}

/// [`admit_continuation`] for [`dispatch_gate_continuation`]'s in-order
/// admission, or `None` when [`run_gate_continuation_inner`] will leave the
/// row before its Step 1 anyway: a payload for another device (its Step 0),
/// or a presentation runtime still booting (its Step 0b). Both are cheap,
/// synchronous reads, so a row that is about to be skipped or deferred never
/// takes, and briefly holds, a projected-cost unit and an anchor that a
/// lower-ranked row in the same pass could have used.
fn admit_continuation_in_order(
    payload: &GateContinuationPayload,
    device_id: uuid::Uuid,
    consume_target: ConsumeTarget,
) -> Option<(ContinuationGuard, AnchorReservation)> {
    if payload.target_device_id != device_id
        || continuation_runtime_booting(&payload.presentation, consume_target)
    {
        return None;
    }
    Some(admit_continuation(payload))
}

/// Step 0b's predicate: a re-deliverable continuation (not the legacy
/// `ConsumeTarget::None`) whose presentation runtime is still booting.
fn continuation_runtime_booting(
    presentation: &Presentation,
    consume_target: ConsumeTarget,
) -> bool {
    !matches!(consume_target, ConsumeTarget::None)
        && presentation_runtime_verdict(
            presentation,
            crate::tauri_app_handle::runtime_ready(),
            continuation_runtime_age(),
            presentation_boot_grace(),
        ) == PresentationRuntime::Booting
}

/// The `/health` `spawnAdmission` block: what unattended admission would decide
/// RIGHT NOW, and from which readings — so "why was this continuation
/// deferred?" is answerable from data on the box, not only from the stamp a
/// deferral left on coord.
///
/// Read through [`crate::resource_guard::lane_verdicts`], the SAME read
/// [`crate::resource_guard::probe_for_spawn`] gates on, so the route and the gate
/// cannot compute different verdicts. It writes no shadowed-lane log, so a
/// polled route costs nothing beyond the (memoized) readings.
///
/// Its projection charges every reserved unit — admitted continuations not
/// yet registered, and admitted coord agent launches whose agent has not yet
/// started ([`admit_launch`]) — so a launch and a continuation admitted in the
/// same pass are both visible here before either `claude` runs.
pub(crate) fn spawn_admission_health_json() -> serde_json::Value {
    let lanes = crate::resource_guard::lane_verdicts();
    let (live, reserved) = {
        let registry = lock_recover(continuation_sessions(), "continuation_sessions");
        (registry.live.len(), registry.reserved_spawns)
    };
    spawn_admission_json(
        lanes.as_ref(),
        live,
        reserved,
        crate::resource_guard::ProjectedSpawnCost::live(),
    )
}

/// Admitted, not-yet-running continuations AND launches — the pending charge
/// [`admit_launch`] applies — for the launch capacity the host-lane sample
/// publishes ([`crate::launch_capacity::live_with_memory`]).
pub(crate) fn reserved_spawns_now() -> usize {
    lock_recover(continuation_sessions(), "continuation_sessions").reserved_spawns
}

/// The severity word of a lane verdict, `"proceed"` when nothing tripped.
fn verdict_word(gate: &crate::resource_guard::SpawnGate) -> &'static str {
    gate.tripped()
        .map(|(severity, _)| severity)
        .unwrap_or("proceed")
}

/// PURE builder behind [`spawn_admission_health_json`].
///
/// `lanes: None` is a DISABLED session guard: no reading was taken, so every
/// reading renders `null` and `enabled` says why — never a confident `0`
/// [policy: `unknown-must-not-render-as-a-default`]. An unreadable sensor inside
/// an enabled guard is `null` on its own field and `proceed` on its verdict,
/// which is exactly the fail-open verdict the gate applies.
///
/// `verdict` / `deferStamp` are the PROJECTED composed verdict — the readings
/// with `reserved_spawns` admitted, not-yet-running continuations and coord
/// agent launches (a launch's unit settles when its agent starts) charged at
/// `cost` — so the route says what the next admission would decide, exactly as
/// [`evaluate_continuation_guard`] would. The per-lane `verdict`s stay the
/// raw readings' own.
fn spawn_admission_json(
    lanes: Option<&crate::resource_guard::LaneVerdicts>,
    live_continuations: usize,
    reserved_spawns: usize,
    cost: crate::resource_guard::ProjectedSpawnCost,
) -> serde_json::Value {
    // The launch capacity this device publishes on its host-lane sample — the
    // same function, so `/health` and coord read one number (plan
    // `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
    // Phase 2 step 3).
    let launch = crate::launch_capacity::launch_headroom(
        lanes,
        reserved_spawns,
        cost,
        crate::launch_capacity::LAUNCH_HEADROOM_CAP,
    );
    let Some(lanes) = lanes else {
        return serde_json::json!({
            "enabled": false,
            "verdict": "proceed",
            "deferStamp": null,
            "memory": null,
            "threads": null,
            "liveContinuations": live_continuations,
            "reservedSpawns": reserved_spawns,
            "countCap": "retired",
            "launchHeadroom": launch.headroom,
            "launchVerdict": launch.verdict.as_str(),
        });
    };
    let composed = crate::resource_guard::projected_verdict(Some(lanes), reserved_spawns, cost);
    let defer_stamp = composed
        .tripped()
        .map(|(severity, observation)| load_pressure_stamp_reason(severity, observation));
    serde_json::json!({
        "enabled": true,
        "verdict": verdict_word(&composed),
        // The `continuation-deferred` reason the pre-check would stamp now.
        "deferStamp": defer_stamp,
        "memory": {
            "lane": lanes.memory_lane,
            "metric": crate::resource_guard::LaneMetric::FreeCommitBytes.wire_name(),
            "freeCommitBytes": lanes.free_commit_bytes,
            "freePhysBytes": lanes.free_phys_bytes,
            "warnFloorBytes": lanes.warn_free_commit_bytes,
            "criticalFloorBytes": lanes.critical_free_commit_bytes,
            "verdict": verdict_word(&lanes.memory),
        },
        // The GRADED reading (raw minus the idle blocking pool) the lane
        // judged, `null` only when the OS thread table could not be read —
        // UNKNOWN, which fails open to `proceed` exactly as the gate does. The
        // raw census is `threadCensus` on this same route.
        "threads": {
            "metric": crate::resource_guard::LaneMetric::ThreadCount.wire_name(),
            "gradedThreads": lanes.threads.graded,
            "warnCeiling": lanes.threads.warn_ceiling,
            "criticalCeiling": lanes.threads.critical_ceiling,
            "verdict": verdict_word(&lanes.threads.verdict),
        },
        // Registered continuation sessions (P3's population) — reported, never
        // an admission input since the count cap was retired.
        "liveContinuations": live_continuations,
        // Admitted, not-yet-registered continuations, charged against the
        // readings as projected cost (`verdict` above already includes them).
        "reservedSpawns": reserved_spawns,
        "countCap": "retired",
        // Further projected launches admitted before one is refused (`0` =
        // the next launch is refused), and the verdict behind it — what the
        // host-lane sample publishes to coord.
        "launchHeadroom": launch.headroom,
        "launchVerdict": launch.verdict.as_str(),
    })
}

/// Insert a live continuation row for a caller that holds NO reservation. The
/// entry is reaped lazily by
/// [`prune_dead_continuations`] the next time the guard runs.
///
/// (Its first line used to say "a freshly-spawned continuation session (after
/// `create_terminal_session_backend` succeeds)". That has not been this
/// function's caller for some time — the dispatch path registers through
/// [`AnchorReservation::handed_to_registry`]. Since plan 2026-10-03 D3 the
/// permit-less arm of [`restore_continuation_registration`] calls
/// [`register_continuation_session_with_device`] directly, so this wrapper is
/// TEST-ONLY.)
///
/// **Touches [`ContinuationRegistry::live`] only — never `pending_anchors`.**
/// This is the registration path for a caller that holds NO reservation. A by-key
/// removal here would steal whatever reservation currently sits under the
/// anchor, which is not this caller's to take — see
/// [`ContinuationRegistry::pending_anchors`]. Every caller that DOES hold a
/// reservation registers through [`AnchorReservation::handed_to_registry`]
/// instead — the dispatch path, and the migrating hop, which now carries an
/// owned permit across the respawn — because that inserts the live entry and
/// gives its own permit back under one lock acquisition, so there is no
/// instant at which a same-anchor dispatch sees neither.
#[cfg(test)]
fn register_continuation_session(
    terminal_id: String,
    anchor_key: Option<String>,
    gate_id: Option<uuid::Uuid>,
) {
    register_continuation_session_with_device(terminal_id, anchor_key, None, gate_id, None);
}

/// The production registration path (the test-only `register_continuation_session` wraps it), carrying the continuation's CONSUMING
/// device id — for a continuation whose claimer may not be this boot's local
/// device (a boot-restored one, plan `2026-10-03-…` D3, and the account
/// migration's re-pin of such a session). Same registry rules otherwise.
fn register_continuation_session_with_device(
    terminal_id: String,
    anchor_key: Option<String>,
    work_identity: Option<String>,
    gate_id: Option<uuid::Uuid>,
    consuming_device_id: Option<uuid::Uuid>,
) {
    register_continuation_session_hosted(
        terminal_id,
        anchor_key,
        work_identity,
        gate_id,
        consuming_device_id,
        false,
    );
}

/// [`register_continuation_session_with_device`] plus the pane's hosting
/// ([`ContinuationSession::shell_hosted`]).
fn register_continuation_session_hosted(
    terminal_id: String,
    anchor_key: Option<String>,
    work_identity: Option<String>,
    gate_id: Option<uuid::Uuid>,
    consuming_device_id: Option<uuid::Uuid>,
    shell_hosted: bool,
) {
    lock_recover(continuation_sessions(), "continuation_sessions").insert_live(
        terminal_id,
        anchor_key,
        work_identity,
        gate_id,
        consuming_device_id,
        shell_hosted,
    );
}

/// Drop the pending reservation `held` names — but only if the registry still
/// holds that exact token, i.e. only if the caller is its owner. Idempotent;
/// `None` (an anchor-less continuation, or a refused evaluation) holds nothing
/// and releases nothing.
///
/// The token comparison is the whole safety property: without it this removes
/// whatever reservation currently sits under the key, which is not necessarily
/// the one the caller took (see [`ContinuationRegistry::pending_anchors`]). It
/// is not written here — it is [`ContinuationRegistry::release_owned`], the
/// single comparison this path shares with the hand-over.
fn release_anchor_reservation(held: Option<(&AnchorSlot, AnchorReservationToken)>) {
    let Some((anchor, token)) = held else {
        return;
    };
    // The owner comparison itself lives on the registry — one copy, shared
    // with `AnchorReservation::handed_to_registry`.
    lock_recover(continuation_sessions(), "continuation_sessions").release_owned(anchor, token);
}

/// A same-anchor reservation in [`ContinuationRegistry::pending_anchors`].
/// Two producers: a `Proceed` from [`evaluate_continuation_guard`], carried by
/// [`run_gate_continuation_inner`] from the guard through the spawn; and
/// [`ContinuationRegistry::take_live_reserving_anchor`], carried by the
/// account-migration hop from the lift through the respawn to the re-pin.
///
/// RAII rather than a release call on each exit: the path from the guard to a
/// registered session crosses an authorization check, the coord consume claim
/// (two skip arms, and a `SpawnDespiteClaimError` that proceeds), a worktree
/// acquire and two presentation fns with their
/// own early returns, and every one of them must release or the anchor is
/// dead until the runner restarts. Dropping releases, so an exit added later
/// is covered without knowing this type exists — and so is a task aborted at
/// runtime shutdown.
///
/// **It is the only thing that can release the anchor it names, and it can
/// release nothing else.** The entry it owns carries the
/// [`AnchorReservationToken`] minted with it, every removal compares that
/// token, and the reservation itself can only be MINTED alongside the entry —
/// by [`evaluate_continuation_guard`] or by
/// [`ContinuationRegistry::take_live_reserving_anchor`], each inside the
/// critical section that inserts it. There is no
/// constructor that takes a bare key, so no caller can fabricate a permit for
/// an anchor it did not reserve. The two exits that do not simply drop are
/// [`Self::handed_to_registry`] (the terminal arm: insert the live entry and
/// give the permit back under ONE lock acquisition, so the anchor is never
/// held by neither) and [`Self::release`] (the headless arm spawned; that path
/// never registers, so the anchor goes back the moment the child exists —
/// headless sessions are outside the P3 live registry).
///
/// **`pub(crate)` for one reason only: to be CARRIED.** The account-migration
/// hop takes a permit in [`take_continuation_registration`] and hands it to
/// [`restore_continuation_registration`] (`terminal::account_migration`), and
/// a module-private type in those `pub(crate)` signatures is
/// `E0446: private type in public interface`. Everything that gives the permit
/// meaning stays private to this module — the [`Self::held`] field, the
/// [`AnchorReservationToken`] inside it, and every constructor — so no caller
/// outside can mint one, inspect one, or settle one; it can only move it from
/// the lift to the re-pin, or drop it.
#[must_use = "dropping the reservation releases the anchor immediately"]
pub(crate) struct AnchorReservation {
    /// The anchor this reservation owns, with the token that proves the
    /// ownership. `None` holds nothing: an anchor-less continuation, or an
    /// evaluation that took no permit.
    held: Option<(AnchorSlot, AnchorReservationToken)>,
    /// Whether this permit holds one [`ContinuationRegistry::reserved_spawns`]
    /// unit, given back exactly once when the permit settles. Set only by
    /// [`evaluate_continuation_guard`] on `Proceed`, in the critical section
    /// that increments the count.
    counted: bool,
}

impl AnchorReservation {
    /// A permit over nothing — holds no anchor, releases nothing on drop.
    fn none() -> Self {
        Self {
            held: None,
            counted: false,
        }
    }

    /// A permit over no anchor that owns one projected-cost unit, minted only
    /// by [`admit_launch`] right after the critical section that counted it.
    fn spawn_unit() -> Self {
        Self {
            held: None,
            counted: true,
        }
    }

    /// Take custody of the `pending_anchors` entry the caller just inserted
    /// for `anchor_key` under `token` — [`evaluate_continuation_guard`] on the
    /// dispatch path, [`ContinuationRegistry::take_live_reserving_anchor`] on
    /// the migration lift. Minted with the entry and never from a
    /// key alone, which is what makes ownership checkable.
    fn owning(slot: AnchorSlot, token: AnchorReservationToken) -> Self {
        Self {
            held: Some((slot, token)),
            counted: false,
        }
    }

    /// Release now: the headless child is running and nothing will register
    /// this anchor, so the guard must stop reporting it as taken.
    fn release(self) {
        drop(self);
    }

    /// Hand the anchor over to the registry: insert the LIVE entry for
    /// `terminal_id` and give this permit back, under ONE lock acquisition, so
    /// no same-anchor dispatch can observe the anchor held by neither half.
    /// Consumes the permit — there is nothing left to fire later, and the
    /// token would refuse it anyway.
    fn handed_to_registry(
        mut self,
        terminal_id: String,
        gate_id: Option<uuid::Uuid>,
        consuming_device_id: Option<uuid::Uuid>,
    ) {
        // Taken out of `self` so this fn settles the entry and the drop below
        // is a no-op: one removal, not two.
        let held = self.held.take();
        let counted = std::mem::take(&mut self.counted);
        let anchor_key = held.as_ref().map(|(slot, _)| slot.anchor.clone());
        let work_identity = held
            .as_ref()
            .and_then(|(slot, _)| slot.work_identity.clone());
        let mut registry = lock_recover(continuation_sessions(), "continuation_sessions");
        registry.insert_live(
            terminal_id,
            anchor_key,
            work_identity,
            gate_id,
            consuming_device_id,
            false,
        );
        if let Some((anchor, token)) = held {
            // Owner-checked like every other removal, through the SAME
            // comparison — `release_owned` is the only remover there is, so
            // this path cannot drift away from the drop path.
            registry.release_owned(&anchor, token);
        }
        // The projected cost becomes a live row in the SAME acquisition, so no
        // concurrent guard sees the unit and the row both, or neither (what
        // the readings show of the new session is another matter — see
        // `ContinuationRegistry::reserved_spawns`'s residual).
        if counted {
            registry.reserved_spawns = registry.reserved_spawns.saturating_sub(1);
        }
    }
}

impl Drop for AnchorReservation {
    fn drop(&mut self) {
        if std::mem::take(&mut self.counted) {
            // One acquisition for both halves; `release_anchor_reservation`
            // would lock a second time, so the anchor is settled here directly.
            // Saturating, and deliberately not asserted: a Drop must not panic
            // on this path, and a registry reset under a live permit (the
            // tests' `clear_continuation_registry`) is legitimate.
            let mut registry = lock_recover(continuation_sessions(), "continuation_sessions");
            registry.reserved_spawns = registry.reserved_spawns.saturating_sub(1);
            if let Some((anchor, token)) = self.held.as_ref() {
                registry.release_owned(anchor, *token);
            }
            return;
        }
        release_anchor_reservation(self.held.as_ref().map(|(slot, token)| (slot, *token)));
    }
}

// =============================================================================
// Capacity-freed re-poll (Defect A item 3, layered on #484)
// =============================================================================

/// Capacity-freed re-poll trigger: called from two on-exit hooks in
/// `commands/terminal.rs` — `create_terminal_session_backend`'s (a
/// continuation-spawned PTY) and `terminal_create`'s (the pane a boot restore
/// resumes a continuation into, plan 2026-10-03 D3) — the instant the PTY exits;
/// and directly from the post-start-verdict path for a terminal that had already
/// exited by the time `spawned` was posted.
///
/// Drops the exited terminal from the live continuation registry and — only if
/// it WAS a registered continuation session — asks for an immediate
/// pending-list replay ([`request_pending_replay`]) so a previously-deferred
/// (load-pressure) continuation drains promptly into the freed slot instead of
/// waiting for an unrelated WS reconnect. When a replay is already running,
/// the request is one more pass after it, so the drain waits out the rest of
/// that pass rather than racing it with a second pull of the same list. That
/// is usually one pull (bounded at [`PENDING_LIST_FETCH_TIMEOUT`]) and its rows,
/// but a pass that stamps a deferral on every row of a long refused backlog can
/// run for minutes.
///
/// **Ordinary operator tabs never trigger a poll.** An operator tab is not in
/// the continuation registry, so the deregister below misses and this returns
/// early — a pure no-op. The only `terminal_create` panes that ARE registered
/// are boot-restored continuations (D3), and for those the poll is wanted:
/// they held a cap slot. The registry check is what keeps unrelated tab closes
/// from causing poll storms.
///
/// No device id → no-op (the poll has no target); a deferral that happened
/// without a resolvable device id is covered by the WS-reconnect catch-up.
///
/// `rt_handle` is the tokio runtime handle captured at hook-install time: the
/// PTY waiter that fires this hook is a bare OS thread with NO runtime context,
/// so a direct `tokio::spawn` here would panic ("there is no reactor running").
/// `None` (no runtime was current at install — headless/unit-test) → the poll is
/// skipped and the periodic backstop / WS-reconnect catch-up covers it.
///
/// `exit` is what the PTY waiter saw ([`crate::terminal::session::PaneExitFacts`]);
/// `None` (a caller without it) falls back to the live `TerminalManager`'s
/// record of the pane, and to `exit=unknown` when the pane is gone.
pub(crate) fn notify_continuation_terminal_exit(
    terminal_id: &str,
    rt_handle: Option<&tokio::runtime::Handle>,
    exit: Option<crate::terminal::session::PaneExitFacts>,
) {
    let Some(exited) = deregister_exited_continuation(terminal_id) else {
        return;
    };
    let (exit, exited_at) = match exit {
        Some(f) => (Some(f), None),
        None => match pane_exit_facts(terminal_id) {
            Some((f, at)) => (Some(f), Some(at)),
            None => (None, None),
        },
    };
    let detail = continuation_exit_detail(&exited.session, exit, exited_at);
    let local_device_id = load_local_device_id();
    // The outcome goes out under the continuation's CONSUMING device (a
    // boot-restored session's may not be this boot's — plan 2026-10-03 D3);
    // the capacity re-poll below is this device's own business.
    let outcome_device_id = outcome_device_for(&exited.session, local_device_id);
    if outcome_device_id.is_none() {
        return;
    }
    let Some(handle) = rt_handle else {
        debug!(
            "agent_runtime: continuation terminal_id={terminal_id} exited but no tokio \
             handle to poll on — relying on the periodic backstop / next WS reconnect"
        );
        return;
    };
    debug!(
        "agent_runtime: continuation terminal_id={terminal_id} exited — \
         kicking capacity-freed pending-continuations poll"
    );
    // Two independent tasks, deliberately. The capacity-freed re-poll exists to
    // drain a load-deferred continuation PROMPTLY; putting a 5s-timeout
    // network POST in front of it would tax that latency for an unrelated
    // concern, and an aborted outcome task would take the polls with it.
    if let Some(outcome_device_id) = outcome_device_id {
        // Always `Some` past the early return above; kept as a pattern so a
        // future relaxation of that guard cannot post under a missing id.
        spawn_work_unreported_fallback(
            handle,
            exited.report_to(),
            outcome_device_id,
            terminal_id,
            detail,
        );
    }
    // The re-poll lists THIS device's pending rows — never the claimer's.
    let Some(device_id) = local_device_id else {
        return;
    };
    // Coalesced: a burst of exits asks a running replay for one more pass, which
    // starts after this slot freed, instead of each pulling the whole list.
    request_pending_replay(device_id, ReplayTrigger::CapacityFreed, handle);
}

/// The finished mark of the session in `terminal_id` changed. If it is now set
/// (an unmark releases nothing) and that terminal hosts a
/// registered continuation, its anchor slot is now released
/// ([`finished_holder_predicate`]) although no terminal exited, so ask for a
/// replay: a row deferred as its duplicate is admitted now instead of at the
/// next backstop tick. Any other terminal is a no-op. Must run on a tokio
/// runtime, and not under the lifecycle store's locks.
pub(crate) fn notify_continuation_holder_finished(terminal_id: &str, finished_at: Option<i64>) {
    if !finish_releases_a_continuation(terminal_id, finished_at) {
        return;
    }
    let Some(device_id) = load_local_device_id() else {
        return;
    };
    request_pending_replay(
        device_id,
        ReplayTrigger::HolderFinished,
        &tokio::runtime::Handle::current(),
    );
}

/// Whether `terminal_id` hosts a registered gate continuation. Its crash is
/// coord's to re-deliver ([`notify_continuation_terminal_exit`] reports it), so
/// the runner's own crash resume stands down.
pub(crate) fn hosts_live_continuation(terminal_id: &str) -> bool {
    lock_recover(continuation_sessions(), "continuation_sessions")
        .live
        .contains_key(terminal_id)
}

/// Whether a finished mark of `finished_at` on `terminal_id` releases a
/// registered continuation's anchor slot.
fn finish_releases_a_continuation(terminal_id: &str, finished_at: Option<i64>) -> bool {
    finished_at.is_some() && hosts_live_continuation(terminal_id)
}

/// Fire the runner-side work-outcome fallback for one ended continuation, if it
/// had a gate to report to.
///
/// Split out because BOTH ways a continuation session can leave the registry
/// need it: the PTY exit hook ([`notify_continuation_terminal_exit`]) and the
/// lazy liveness reaper ([`prune_dead_continuations`]), which is the only path
/// that sees a session whose exit hook was never installed (coord registration
/// failed) or which exited before its post-spawn `register` landed.
fn spawn_work_unreported_fallback(
    handle: &tokio::runtime::Handle,
    gate: Option<ExitedGate>,
    device_id: uuid::Uuid,
    terminal_id: &str,
    detail: String,
) {
    let Some(gate) = gate else {
        return;
    };
    let terminal_id = terminal_id.to_string();
    // The episode is MOVED into the task, already taken: the task may first
    // run after a fresh claim of the same gate has remembered its own.
    handle.spawn(async move {
        post_work_unreported_fallback(gate, device_id, &terminal_id, detail).await;
    });
}

/// The gate an ended continuation reports `work_unreported` to, and the
/// dispatch episode it was claimed under (`None` = unknown).
///
/// The episode is taken from the episode book in the same step that removes
/// the registration from `live` ([`ExitedContinuation::left_live`]), never
/// later in the posting task: a fresh claim of the same gate can remember its
/// own episode before that task is first polled, and the old run's outcome
/// would then be posted under the new run's episode.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExitedGate {
    gate_id: uuid::Uuid,
    dispatched_at: Option<String>,
}

/// A gate whose dispatch episode is unknown — coord applies its pre-guard
/// behaviour to an outcome that names none.
impl From<uuid::Uuid> for ExitedGate {
    fn from(gate_id: uuid::Uuid) -> Self {
        Self {
            gate_id,
            dispatched_at: None,
        }
    }
}

/// A registration that has just left `live` — through the PTY exit hook or the
/// liveness reaper — with its gate's episode already taken from the book.
#[derive(Debug)]
struct ExitedContinuation {
    session: ContinuationSession,
    /// The episode the gate was claimed under, taken as the entry left `live`.
    episode: Option<String>,
}

impl ExitedContinuation {
    /// Wrap a registration just removed from `live`, taking its gate's
    /// episode in the same step. Called with the registry lock held.
    fn left_live(session: ContinuationSession) -> Self {
        let episode = session
            .gate_id
            .and_then(crate::session::continuation_outcome_outbox::take_episode);
        Self { session, episode }
    }

    /// The gate to report to, with the episode — `None` when the session had
    /// no gate (a work-unit dispatch, or a legacy frame).
    fn report_to(&self) -> Option<ExitedGate> {
        self.session.gate_id.map(|gate_id| ExitedGate {
            gate_id,
            dispatched_at: self.episode.clone(),
        })
    }
}

/// Reads through to the registration that left `live`.
#[cfg(test)]
impl std::ops::Deref for ExitedContinuation {
    type Target = ContinuationSession;

    fn deref(&self) -> &ContinuationSession {
        &self.session
    }
}

/// How a continuation session that STARTED ended — the `exit=` class of the
/// `work_unreported` detail coord classifies (plan
/// `2026-10-01-a-lost-gate-continuation-is-never-re-delivered`, D2). Coord
/// re-delivers ONLY [`WorkExit::Crashed`]; the wire tokens are a contract with
/// `continuation_spawn_retry::classify_work_exit` and must not be renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WorkExit {
    /// The process ended on its own with a failing code.
    Crashed,
    /// The process ended on its own with code 0 (`/exit`, including the
    /// drained runner's graceful exit of a `finished` session).
    Clean,
    /// A killing teardown was requested first: an operator close, a shutdown.
    Closed,
    /// Nothing is known: no exit facts, or no recorded code.
    Unknown,
}

impl WorkExit {
    fn wire(self) -> &'static str {
        match self {
            Self::Crashed => "crashed",
            Self::Clean => "clean",
            Self::Closed => "closed",
            Self::Unknown => "unknown",
        }
    }

    /// Classify the waiter's facts. A requested close wins over the code — a
    /// killed child exits non-zero, and reading that as a crash would re-deliver
    /// work its operator (or its runner's shutdown and durable restore) ended
    /// on purpose. The close verdict is the waiter's own (the `CloseIntent`
    /// a runner-initiated close records before its kill, read in
    /// `terminal::session::Waiter::settled`). `pane_io` reports the process's
    /// real exit status (a signal death reads as 1 on unix, with no signal
    /// attribution), so exit 130 — the conventional interrupted-by-user status
    /// — is read as a deliberate end. A misread costs a retry, never a double.
    fn classify(exit: Option<crate::terminal::session::PaneExitFacts>) -> Self {
        match exit {
            None => Self::Unknown,
            Some(f) if f.close_requested => Self::Closed,
            Some(f) => match f.code {
                Some(0) => Self::Clean,
                Some(130) => Self::Closed,
                Some(_) => Self::Crashed,
                None => Self::Unknown,
            },
        }
    }
}

/// The one-line `work_unreported` detail:
/// `exit=<class> code=<n|none> after=<secs>s terminal=<id>`. Single-line and
/// short by construction (coord keeps the first line, cut at 200 chars), with
/// the class FIRST because coord's classifier reads only the leading token.
fn work_unreported_detail(
    exit: Option<crate::terminal::session::PaneExitFacts>,
    lifetime: std::time::Duration,
    terminal_id: &str,
) -> String {
    let code = exit
        .and_then(|f| f.code)
        .map_or_else(|| "none".to_string(), |c| c.to_string());
    format!(
        "exit={} code={code} after={}s terminal={terminal_id}",
        WorkExit::classify(exit).wire(),
        lifetime.as_secs()
    )
}

/// The live `TerminalManager`'s exit facts for `terminal_id`, or `None` when
/// there is no manager (headless / unit tests) or the pane is gone. The
/// reaper's evidence: it can deregister a session BEFORE that session's own
/// exit hook runs (the waiter clears `is_alive` first), and coord admits only
/// ONE `spawned → work_*` write, so the reaper must classify from the same
/// facts the hook would have rather than post `unknown` over a crash.
///
/// Returns the waiter's FROZEN snapshot (facts + exit instant), so a tab the
/// operator closed after the crash still reads as the crash it was. A pane the
/// manager no longer holds reads `None` → `exit=unknown`, which is never
/// re-delivered: the conservative direction, reachable only when the session
/// had no exit hook (its coord registration failed) AND its tab was closed
/// before the reaper ran.
fn pane_exit_facts(
    terminal_id: &str,
) -> Option<(crate::terminal::session::PaneExitFacts, std::time::Instant)> {
    use std::sync::Arc;
    let app = crate::tauri_app_handle::current()?;
    let manager = tauri::Manager::try_state::<Arc<crate::terminal::TerminalManager>>(&app)?
        .inner()
        .clone();
    manager
        .get(terminal_id)
        .and_then(|sess| sess.exit_snapshot())
}

/// The session's lifetime: registration to the recorded exit instant when
/// there is one (the reaper can run hours after the exit — review round 1 #6),
/// else registration to now (the hook runs at the exit).
fn session_lifetime(
    registered_at: std::time::Instant,
    exited_at: Option<std::time::Instant>,
) -> std::time::Duration {
    exited_at
        .map(|at| at.saturating_duration_since(registered_at))
        .unwrap_or_else(|| registered_at.elapsed())
}

/// The runner-side FALLBACK producer: the continuation's PTY exited and nothing
/// said whether the work happened, so say exactly that and nothing more.
///
/// Posts [`ContinuationOutcome::WorkUnreported`] unconditionally rather than
/// checking first. coord permits exactly ONE `spawned → work_*` transition and
/// refuses `work_* → work_*`, so if the SESSION already reported (the
/// authoritative producer, via `QONTINUI_GATE_ID`) this write matches zero rows
/// and the session's answer stands. That server-side rule IS the sequencing — a
/// client-side "read then decide" would only add a race.
///
/// Never fails the exit path: every arm logs and returns.
async fn post_work_unreported_fallback(
    gate: impl Into<ExitedGate>,
    device_id: uuid::Uuid,
    terminal_id: &str,
    detail: String,
) {
    let ExitedGate {
        gate_id,
        dispatched_at: episode,
    } = gate.into();
    // The detail is [`work_unreported_detail`]'s one line — HOW the session
    // ended, which is what lets coord re-deliver a crash and leave a deliberate
    // end alone. Coord persists `work_unreported: <detail>`.
    // Durable (a real outcome on a consumed row), on the same per-gate lane
    // as `spawned`, so a queued `spawned` stays ahead of it. Names the episode
    // the session was claimed under, when the poll told us — taken from the
    // book when the registration left `live` (see [`ExitedGate`]), so this
    // post is its only use. Where the post is written ahead, a NoVerdict leaves
    // the queued row carrying the episode in its own payload; with no coord
    // configured ([`OutcomeDoor::live`] is `None`) nothing is written ahead and
    // the episode goes with the outcome, which is not recorded at all.
    let ack = post_continuation_outcome(
        gate_id,
        device_id,
        ContinuationOutcome::WorkUnreported,
        Some(detail),
        None,
        episode,
        true,
    )
    .await;
    match ack {
        OutcomeAck::Recorded => {
            info!(
                "agent_runtime: continuation terminal_id={terminal_id} gate_id={gate_id} exited \
                 without reporting — recorded work_unreported"
            );
        }
        // The DESIGNED outcome when the session reported for itself: option (B)
        // won and its answer stands. Informational, not a fault.
        OutcomeAck::Superseded(standing) if is_session_work_outcome(&standing) => {
            info!(
                "agent_runtime: continuation terminal_id={terminal_id} gate_id={gate_id} exited — \
                 the session already reported {standing:?}; runner fallback correctly refused"
            );
        }
        // Any other standing value means the fallback did NOT land and no
        // session reported either: the gate is left answering a question nobody
        // asked it. A refused write is a failure to report, not a success.
        OutcomeAck::Superseded(standing) => {
            warn!(
                "agent_runtime: continuation terminal_id={terminal_id} gate_id={gate_id} exited — \
                 work_unreported REFUSED; continuation_consumed_outcome still reads {standing:?}"
            );
        }
        // Transport/contract failure — already logged at the POST. Say plainly
        // that the outcome is UNKNOWN rather than letting the silence read as
        // success.
        OutcomeAck::NoVerdict => {
            warn!(
                "agent_runtime: continuation terminal_id={terminal_id} gate_id={gate_id} exited — \
                 work_unreported POST returned no verdict; the recorded outcome is UNKNOWN"
            );
        }
    }
}

/// The THIRD `work_unreported` producer (plan
/// `2026-10-03-a-runner-crash-leaves-its-continuations-spawned-forever-…` D2):
/// a continuation whose runner CRASHED, found dead by the NEXT process when the
/// lifecycle poll closes its durable record non-restorably.
///
/// The two in-process producers above die with the runner, so without this the
/// gate stays `spawned` forever — and a supersession loser is refused forever
/// behind it. Unlike [`post_work_unreported_fallback`] this carries a detail in
/// the exit-class grammar proposed by runner#1902 (`exit=crashed …`, both that
/// PR and coord#2729 still open), so the lost work can be re-delivered once
/// coord#2729 lands. It posts under the record's STORED consuming device id,
/// never this boot's.
///
/// Same safety as the fallback: coord admits one `spawned → work_*` transition,
/// so a session that reported for itself before the crash keeps its answer.
/// Never fails the caller: every arm logs and returns.
pub(crate) async fn post_runner_restart_unreported(
    gate_id: uuid::Uuid,
    consuming_device_id: uuid::Uuid,
    detail: String,
    dispatched_at: Option<String>,
) {
    match post_continuation_outcome(
        gate_id,
        consuming_device_id,
        ContinuationOutcome::WorkUnreported,
        Some(detail.clone()),
        // A runner-restart report is the runner's own voice about a session
        // that is gone; like the in-process fallback it names no session.
        None,
        // The episode the crashed process claimed under, read back from the
        // durable lifecycle record (`gate_dispatched_at`): its in-memory book
        // died with it. `None` when the record never learned one.
        dispatched_at,
        // Durable: a real outcome on a consumed row.
        true,
    )
    .await
    {
        OutcomeAck::Recorded => {
            info!(
                "agent_runtime: continuation gate_id={gate_id} was lost to a runner restart — \
                 recorded work_unreported ({detail})"
            );
        }
        OutcomeAck::Superseded(standing) if is_session_work_outcome(&standing) => {
            info!(
                "agent_runtime: continuation gate_id={gate_id} lost to a runner restart — the \
                 session already reported {standing:?}; runner-restart report correctly refused"
            );
        }
        // An earlier `work_unreported` (a bare fallback from before the crash,
        // or this same report from a prior boot) already stands. coord refuses
        // `work_* → work_*` and the gate is already released, so this is a
        // benign refusal, not a failure to report.
        OutcomeAck::Superseded(standing)
            if marker_matches(ContinuationOutcome::WorkUnreported.wire(), &standing) =>
        {
            info!(
                "agent_runtime: continuation gate_id={gate_id} lost to a runner restart — \
                 {standing:?} already stands; runner-restart report benignly refused"
            );
        }
        OutcomeAck::Superseded(standing) => {
            warn!(
                "agent_runtime: continuation gate_id={gate_id} lost to a runner restart — \
                 work_unreported REFUSED; continuation_consumed_outcome still reads {standing:?}"
            );
        }
        OutcomeAck::NoVerdict => {
            warn!(
                "agent_runtime: continuation gate_id={gate_id} lost to a runner restart — \
                 work_unreported POST returned no verdict; the recorded outcome is UNKNOWN"
            );
        }
    }
}

/// Re-register a continuation that a boot restore RESUMED in this process (plan
/// `2026-10-03-…` D3) on its new terminal, so the PTY-exit hook and the reaper
/// cover its eventual death exactly as they cover a freshly spawned one.
///
/// No anchor: the anchor key is process-memory only and did not survive the
/// restart. A resumed continuation therefore takes a cap slot but does not
/// dedupe a same-anchor dispatch (P3) — the gate it continues is already
/// consumed, so no such dispatch is outstanding for it.
///
/// `consuming_device_id` is the record's STORED claimer: the exit hook and
/// reaper post under it rather than this boot's local id, which coord's
/// `AND continuation_consumed_by` term would refuse after a re-pairing.
pub(crate) fn register_restored_continuation(
    terminal_id: String,
    gate_id: uuid::Uuid,
    consuming_device_id: Option<uuid::Uuid>,
) {
    // The resumed pane is a `terminal_create` shell with the resume typed into
    // it, so its exit facts are the shell's (see `shell_hosted`).
    register_continuation_session_hosted(
        terminal_id,
        None,
        None,
        Some(gate_id),
        consuming_device_id,
        true,
    );
}

/// Drop one live continuation registration without an exit (tests in other
/// modules, which must not reset the whole registry).
#[cfg(test)]
pub(crate) fn deregister_continuation_for_test(terminal_id: &str) {
    deregister_exited_continuation(terminal_id);
}

/// The `(gate_id, consuming_device_id)` a live continuation registration
/// carries, by terminal (tests).
#[cfg(test)]
pub(crate) fn registered_continuation_gate(
    terminal_id: &str,
) -> Option<(Option<uuid::Uuid>, Option<uuid::Uuid>)> {
    lock_recover(continuation_sessions(), "continuation_sessions")
        .live
        .get(terminal_id)
        .map(|s| (s.gate_id, s.consuming_device_id))
}

/// Whether `recorded` is an outcome only the SESSION can write — i.e. the
/// runner's fallback was correctly refused because the authoritative producer
/// got there first.
///
/// Deliberately excludes `work_unreported`, the runner's own token: a duplicate
/// exit posting it again matches coord's idempotent `= $2` term and comes back
/// [`OutcomeAck::Recorded`], so it never reaches this test at all.
///
/// Shaped to match what coord actually persists, which is not symmetric:
/// `work_completed` is always the bare marker (the fixed string is what lets
/// coord's transition guard compare it exactly), while `work_abandoned` carries
/// `": <first line, ≤200 chars>"` whenever a detail was sent.
pub(crate) fn is_session_work_outcome(recorded: &str) -> bool {
    recorded == "work_completed" || marker_matches("work_abandoned", recorded)
}

/// `recorded` is `marker`, either bare or in coord's `"<marker>: <detail>"`
/// form. Allocation-free, and never matches a longer marker that merely starts
/// with this one (`work_completedish` is not `work_completed`).
fn marker_matches(marker: &str, recorded: &str) -> bool {
    recorded == marker
        || recorded
            .strip_prefix(marker)
            .is_some_and(|rest| rest.starts_with(": "))
}

/// Remove an exited terminal from the live continuation registry, returning the
/// removed [`ContinuationSession`] iff it WAS a registered continuation session
/// (i.e. its exit just freed a continuation cap slot, so a deferred continuation
/// should be re-polled — AND its `gate_id`, if any, is now reportable).
///
/// `Some` / `None` carries exactly the `true` / `false` this used to return; the
/// value is returned instead of dropped because it holds the only gate address
/// the exit path will ever get (an `anchor_key` cannot be resolved to a gate).
///
/// Pure over the registry (the only side effect is the removal), so the
/// capacity-freed re-poll decision is unit-testable without a tokio runtime or a
/// live `TerminalManager`. Operator tabs are never in the registry → `None`.
fn deregister_exited_continuation(terminal_id: &str) -> Option<ExitedContinuation> {
    // `lock_recover`, not a bare `.lock()` + `unwrap_or(None)`: a poisoned lock
    // must not silently leak the cap slot AND permanently disable the
    // work-outcome fallback for every later continuation. The other two writers
    // ([`register_continuation_session_with_device`], [`prune_dead_continuations`]) already
    // recover; this one was the odd one out.
    lock_recover(continuation_sessions(), "continuation_sessions")
        .live
        .remove(terminal_id)
        .map(ExitedContinuation::left_live)
}

/// A continuation registration lifted off one terminal so it can be re-pinned
/// onto another — the account-migration hop, which tears the old PTY down and
/// respawns the SAME session under a different account.
///
/// Exists because a migration close is **not** an exit: reporting
/// `work_unreported` there would be a false negative on the fleet's most routine
/// interruption, and an irreversible one (coord admits exactly one
/// `spawned → work_*` move, so the resumed session could never correct it).
///
/// Deliberately NOT `Clone`: the derive had no caller (both production sites
/// borrow with `as_ref()` and then move), and the permit that now travels
/// beside it across the hop is a unique RAII capability — a second copy of the
/// registration would invite a second re-pin the one permit cannot settle.
#[derive(Debug)]
pub(crate) struct CarriedContinuation {
    /// The anchor this continuation was spawned for (P3 dedup key).
    pub anchor_key: Option<String>,
    /// The work identity it was spawned with (the second half of the dedup slot).
    pub work_identity: Option<String>,
    /// The gate it reports its work outcome to, if any.
    pub gate_id: Option<uuid::Uuid>,
    /// The device that claimed that gate, when it may not be this boot's (a
    /// boot-restored continuation — plan 2026-10-03 D3).
    pub consuming_device_id: Option<uuid::Uuid>,
    /// The lifted entry's [`ContinuationSession::shell_hosted`]: still true of
    /// the OLD pane. A hop that respawns the agent as the new pane's direct
    /// child clears it before the re-pin; a hop that fails and re-pins onto
    /// the old pane keeps it.
    pub shell_hosted: bool,
}

/// Lift a continuation's registry entry off `terminal_id` WITHOUT treating the
/// removal as an exit — and WITHOUT ever letting go of its anchor.
///
/// Call this BEFORE closing a PTY you are about to respawn: the entry is gone,
/// so [`notify_continuation_terminal_exit`] finds nothing and posts no outcome,
/// and the caller re-pins it onto the new terminal with
/// [`restore_continuation_registration`]. `None` = this terminal was not a
/// continuation (an operator tab), and the caller does nothing.
///
/// **The returned [`AnchorReservation`] is the point.** The lift and the
/// reservation happen under one lock ([`ContinuationRegistry::take_live_reserving_anchor`]),
/// so the anchor passes straight from the live row to an owned permit with no
/// instant in between. The caller MUST carry that permit to the re-pin —
/// dropping it releases the anchor and reopens the window a same-anchor
/// dispatch double-spawns through.
///
/// ⚠️ **NOTHING MECHANICAL ENFORCES THAT, so read this before editing the
/// caller.** The RAII drop is the PANIC backstop and nothing more: it makes a
/// panic between the lift and the re-pin release the anchor, which is correct
/// there because nothing will re-pin. The property that matters — *no early
/// exit between the lift and the re-pin* — is a **reviewer obligation, not a
/// compiler-checked one**. `#[must_use]` does not cover it: the permit IS used
/// (it is bound at the lift), so inserting a `?` or a `return Err(..)` between
/// the lift and the `carried_continuation.settle` call (the migration wraps
/// the permit in `respawn_liveness::OwedSettle`, which turns such an exit into a
/// `warn!` and a re-pin onto the old terminal) drops it on the way out, releases the anchor,
/// and silently reopens this window with **no compiler warning, no clippy
/// lint, and no failing test** — none of the tests calls `confirm_migration`.
/// A `let (carried, _) = …` or `let Some((c, _permit)) = …` is the same silent
/// drop. Both ends of the window in
/// `crate::terminal::account_migration::confirm_migration` carry a `GUARD:`
/// marker comment so the span is greppable; keep them there.
pub(crate) fn take_continuation_registration(
    terminal_id: &str,
) -> Option<(CarriedContinuation, AnchorReservation)> {
    let lifted = lock_recover(continuation_sessions(), "continuation_sessions")
        .take_live_reserving_anchor(terminal_id);
    lifted.map(|(session, reservation)| {
        (
            CarriedContinuation {
                anchor_key: session.anchor_key,
                work_identity: session.work_identity,
                gate_id: session.gate_id,
                consuming_device_id: session.consuming_device_id,
                shell_hosted: session.shell_hosted,
            },
            reservation,
        )
    })
}

/// Re-pin a [`CarriedContinuation`] onto a terminal id — the new PTY after a
/// successful respawn, or the OLD one when the respawn failed (leaving it
/// registered against a dead terminal is what lets
/// [`prune_dead_continuations`] report the honest `work_unreported`) — and
/// settle the permit [`take_continuation_registration`] handed out.
///
/// **The live row's `anchor_key` is `carried`'s, never the permit's**, and the
/// two branches exist for exactly that reason.
/// [`AnchorReservation::handed_to_registry`] derives the row it inserts from
/// the permit it consumes, so calling it with an
/// [`AnchorReservation::none`] — the anchor-less case, or the defensive
/// `Occupied` arm of the lift — would re-pin the session with
/// `anchor_key: None` and silently destroy its P3 dedup identity: a worse
/// failure than the window this pair closes. So:
///
/// - the permit holds an anchor ⇒ hand it over, which inserts the live row and
///   releases the pending entry under one lock. The anchor it carries is by
///   construction the one the lift took off this terminal, so the inserted key
///   equals `carried.anchor_key`;
/// - the permit holds nothing ⇒ [`register_continuation_session_with_device`] with
///   `carried.anchor_key`.
///
/// No THIRD settle path is added: both arms already existed, and
/// [`ContinuationRegistry::release_owned`] stays the only remover of a
/// `pending_anchors` entry, which is the property its own doc claims.
pub(crate) fn restore_continuation_registration(
    terminal_id: String,
    carried: CarriedContinuation,
    reservation: AnchorReservation,
) {
    // The permit-holding branch inserts the live row from the PERMIT's anchor
    // (`handed_to_registry` derives it there), so the two arguments must name
    // the same anchor. They do by construction — `take_live_reserving_anchor`
    // only mints an `owning(anchor)` permit when the lifted session's
    // `anchor_key` IS that anchor — but a mismatched pair would re-pin the
    // session under the WRONG P3 dedup identity, silently, which is the same
    // class of failure as the `anchor_key: None` one the two arms exist to
    // prevent. Free in release; turns "by construction" into something a test
    // run checks.
    //
    // ⚠️ It is CONDITIONED on the permit holding one, and must stay that way.
    // The permit-less arm is reached with a `carried.anchor_key` of `Some(..)`
    // every time the defensive `Occupied` branch of the lift fires, so an
    // unconditional `held == carried.anchor_key` compare would fire there and
    // take `migration_lift_does_not_displace_a_foreign_reservation` down with
    // it. The claim checked here is "IF a permit came back, its anchor is this
    // session's" — never "a permit always came back".
    if let Some((held_slot, _)) = reservation.held.as_ref() {
        debug_assert_eq!(
            Some(held_slot.anchor.as_str()),
            carried.anchor_key.as_deref(),
            "the permit's anchor must be the one the lift took off this terminal",
        );
        debug_assert_eq!(
            held_slot.work_identity, carried.work_identity,
            "the permit's work identity must be the one the lift took off this terminal",
        );
    }
    if reservation.held.is_some() {
        // Only a dispatched continuation holds an anchor permit, and its pane
        // runs the agent directly; a restored one has no anchor.
        debug_assert!(
            !carried.shell_hosted,
            "a shell-hosted (restored) continuation carries no anchor permit"
        );
        reservation.handed_to_registry(terminal_id, carried.gate_id, carried.consuming_device_id);
    } else {
        // A permit over nothing: its drop is a no-op, and the anchor the
        // session actually had lives on `carried`.
        drop(reservation);
        register_continuation_session_hosted(
            terminal_id,
            carried.anchor_key,
            carried.work_identity,
            carried.gate_id,
            carried.consuming_device_id,
            carried.shell_hosted,
        );
    }
}

/// Default backstop-poll cadence (5 min). Env-tunable via
/// [`CONTINUATION_BACKSTOP_POLL_SECS_ENV`].
const CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT: u64 = 300;

/// Floor for the backstop-poll cadence — a misconfigured tiny value must not
/// turn the safety net into a coord hammer.
const CONTINUATION_BACKSTOP_POLL_SECS_FLOOR: u64 = 30;

/// Env var overriding the backstop-poll cadence (seconds). Default
/// [`CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT`], floored at
/// [`CONTINUATION_BACKSTOP_POLL_SECS_FLOOR`].
const CONTINUATION_BACKSTOP_POLL_SECS_ENV: &str = "RUNNER_CONTINUATION_BACKSTOP_POLL_SECS";

/// Resolve the backstop-poll cadence from a raw env value. Pure over the input
/// so the default / floor / garbage-fallback policy is unit-testable without
/// env mutation: unset or non-numeric → default; numeric → floored.
fn resolve_backstop_poll_secs(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.max(CONTINUATION_BACKSTOP_POLL_SECS_FLOOR))
        .unwrap_or(CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT)
}

/// The configured backstop-poll cadence (env override, else the default).
fn continuation_backstop_poll_secs() -> u64 {
    resolve_backstop_poll_secs(
        std::env::var(CONTINUATION_BACKSTOP_POLL_SECS_ENV)
            .ok()
            .as_deref(),
    )
}

/// Spawn the periodic backstop poll task (Defect A item 3, backstop half;
/// always-on since the `2026-07-03-subagent-stall-watchdog` plan).
///
/// A best-effort safety net for EVERY lost-wakeup path, not just the
/// capacity-freed exit-hook trigger ([`notify_continuation_terminal_exit`]):
/// a WS frame lost while connected, a continuation terminal whose coord
/// registration failed (so no on-exit hook was installed), or a slot that
/// frees while the runner is between WS connects — none of these may strand a
/// pending continuation on coord's queue until an unrelated WS reconnect
/// happens to re-poll. Every [`continuation_backstop_poll_secs`] this task
/// polls coord for pending continuations and unit dispatches
/// **unconditionally**.
///
/// It used to poll only after at least one load deferral this process
/// lifetime (the deleted `at_cap_deferral_happened` arming flag) — but that
/// gate meant a WS frame lost while connected, with no load deferral and no
/// terminal exit, stranded a continuation until the next reconnect. The tick
/// is two cheap authenticated GETs against coord; paying them every interval
/// buys at-least-once delivery for the whole class.
///
/// Spawned once per process from [`spawn_runtime`]. Independent of the WS pump
/// so it keeps draining even while the subscription is flapping.
fn spawn_continuation_backstop_poll(device_id: uuid::Uuid) {
    // Supervised (panic net): a panic inside one tick used to kill this bare
    // task silently — no more backstop polls for the process lifetime. See
    // [`spawn_supervised_delivery`]; the interval loop itself is unchanged.
    spawn_supervised_delivery("continuation-backstop-poll", move || {
        continuation_backstop_poll_loop(device_id)
    });
}

/// The backstop poll's interval loop body (runs forever; restarted by the
/// supervisor if it ever panics or returns).
async fn continuation_backstop_poll_loop(device_id: uuid::Uuid) {
    let secs = continuation_backstop_poll_secs();
    let mut interval = tokio::time::interval(Duration::from_secs(secs));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick — the WS-connect replay covers startup.
    interval.tick().await;
    let wedged_after = Duration::from_secs(secs).max(REPLAY_WEDGED_AFTER);
    loop {
        interval.tick().await;
        debug!(
            "agent_runtime: backstop poll firing (every {secs}s, always armed) \
             for device_id={device_id}"
        );
        // Through the coalescer, then wait (bounded) for the replay to go idle,
        // so a slow replay delays the next tick rather than stacking requests.
        let progress_before = PENDING_REPLAY.progress();
        request_pending_replay(
            device_id,
            ReplayTrigger::Backstop,
            &tokio::runtime::Handle::current(),
        );
        let settled = tokio::time::timeout(wedged_after, PENDING_REPLAY.idle())
            .await
            .is_ok();
        // The wedge arm. Every other trigger shares the coalescer's state, so a
        // replay that never ends would silence them all; the backstop stays an
        // independent safety net by running a pass itself when the replay has
        // completed no step (no pull, no row, no pass) in the whole wait. A
        // replay that is slow but stepping, e.g. one stamping a deferral on
        // every row of a long refused list, is left alone.
        if replay_wedged(settled, progress_before, PENDING_REPLAY.progress()) {
            warn!(
                "agent_runtime: the pending-list replay made no progress in {}s; the \
                 backstop runs a pass itself for device_id={device_id}",
                wedged_after.as_secs()
            );
            pending_list_pass(device_id).await;
        }
    }
}

/// Liveness predicate for the continuation guard, backed by the process-global
/// `TerminalManager`. Returns `terminal_id -> still running?`. When there is no
/// Tauri runtime / no managed `TerminalManager` (headless or unit-test context)
/// every terminal id reads as NOT live — the registry is empty there anyway, so
/// the guard is a no-op.
fn live_terminal_predicate() -> impl Fn(&str) -> bool {
    let manager = stopping::current_terminal_manager();
    move |terminal_id: &str| {
        manager
            .as_ref()
            .and_then(|m| m.get(terminal_id))
            .map(|sess| sess.is_alive())
            .unwrap_or(false)
    }
}

/// Tauri event the frontend listens for to surface a continuation terminal:
/// switch the main view to the Terminal panel and select the target tab.
const EVENT_TERMINAL_FOCUS_REQUEST: &str = "terminal-focus-request";

/// Payload for [`EVENT_TERMINAL_FOCUS_REQUEST`]. `terminal_id` is the session
/// the frontend should select; the App-level listener also switches the main
/// view to the Terminal panel.
#[derive(Serialize)]
struct TerminalFocusRequest<'a> {
    terminal_id: &'a str,
}

/// The spawn origin of a delivered continuation: a work-unit dispatch when it
/// carries a `dispatch_id`, otherwise a gate continuation — the same split
/// [`continuation_drain_admission`] makes.
fn continuation_spawn_origin(
    payload: &GateContinuationPayload,
) -> crate::coord_drain_state::SpawnOrigin {
    if payload.dispatch_id.is_some() {
        crate::coord_drain_state::SpawnOrigin::UnitContinuation
    } else {
        crate::coord_drain_state::SpawnOrigin::GateContinuation
    }
}

/// A condition check is coord-dispatched (the origin its drain gate uses).
const CONDITION_CHECK_SPAWN_ORIGIN: crate::coord_drain_state::SpawnOrigin =
    crate::coord_drain_state::SpawnOrigin::CoordDispatch;

/// Emit a `terminal-focus-request` to the MAIN window only — when the focus
/// coalescer surfaces it.
///
/// `origin` is why the terminal was spawned. Continuations and condition checks
/// are coalesced to at most one view-switch decision per minute across all of
/// them, and a looping agent's first spawn is decided in the tab-only window. The
/// decision is made at the create, so the requests that follow their start
/// verdicts can land closer together than that
/// ([`crate::terminal::focus_coalescer`], plan
/// `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`
/// D3); a terminal whose create-time `terminal-created` already carried the
/// decision reuses it, so a tab that was not selected is never followed by a
/// view switch to it. A suppressed request is a `debug!` and a `/health`
/// `focusCoalescer.suppressedTotal` count, never silent.
///
/// Uses `emit_to(get_main_window_label(), …)` — NOT the bare global `emit`
/// (the `terminal-created` broadcast pattern) — so a pop-out webview is not
/// yanked to this tab. The canonical main-window-label accessor
/// (`qontinui_runner_lib::get_main_window_label()`, returns `"main"`) matches
/// the #473 `ui-bridge:invoke-request` scoping.
pub(crate) fn emit_terminal_focus_request(
    app: &tauri::AppHandle,
    terminal_id: &str,
    origin: crate::coord_drain_state::SpawnOrigin,
) {
    if crate::terminal::focus_coalescer::decide_for_focus(origin, terminal_id) {
        emit_terminal_focus_event(app, terminal_id);
    }
}

/// The raw `terminal-focus-request` emit, scoped to the MAIN window. Every
/// caller decides through [`crate::terminal::focus_coalescer`] first.
fn emit_terminal_focus_event(app: &tauri::AppHandle, terminal_id: &str) {
    use tauri::Emitter;
    let payload = TerminalFocusRequest { terminal_id };
    if let Err(e) = app.emit_to(
        qontinui_runner_lib::get_main_window_label(),
        EVENT_TERMINAL_FOCUS_REQUEST,
        &payload,
    ) {
        warn!(
            "agent_runtime: failed to emit {EVENT_TERMINAL_FOCUS_REQUEST} for \
             terminal_id={terminal_id}: {e}"
        );
    }
}

/// Bring the existing live continuation tab a duplicate-anchor dispatch was
/// folded onto (P3) to focus. Emits the SAME `terminal-focus-request` event as
/// a fresh continuation so the operator sees the live session rather than
/// nothing happening. Acquires the process-global `AppHandle`; in a headless /
/// unit-test context (no Tauri runtime) it debug-logs and returns.
fn focus_existing_continuation(terminal_id: &str) {
    match crate::tauri_app_handle::current() {
        Some(app) => {
            // A REFOCUS: it only peeks the live terminal's pending
            // create-time decision, so it can never consume it and leave the
            // original's own focus request a fresh decision.
            let surface = crate::terminal::focus_coalescer::decide_for_refocus(
                crate::coord_drain_state::SpawnOrigin::GateContinuation,
                terminal_id,
            );
            debug!(
                "agent_runtime: duplicate continuation folded onto existing live \
                 terminal_id={terminal_id} — refocus decided surface={surface}"
            );
            if surface {
                emit_terminal_focus_event(&app, terminal_id);
            }
        }
        None => {
            debug!(
                "agent_runtime: duplicate continuation folded onto existing live \
                 terminal_id={terminal_id} but no Tauri AppHandle (headless) — \
                 cannot emit focus-request"
            );
        }
    }
}

/// The coord ack surface a continuation must drive after it is handled. Threaded
/// through [`run_gate_continuation_inner`] so the SHARED spawn machinery is
/// reused while the ack differs per kind:
///
/// - [`ConsumeTarget::Gate`] — the gate continuation contract: a consume CLAIM is
///   POSTed BEFORE spawning (a `409 cancelled` skips the spawn) and a typed
///   OUTCOME (`spawned`/`spawn_failed`) is POSTed after, both on
///   `/coord/gates/{gate_id}/continuation-consumed`.
/// - [`ConsumeTarget::Dispatch`] — the work-unit dispatch contract: NO
///   claim-before-spawn (the CAS already made dispatch at-most-once-create); a
///   single idempotent consume ack is POSTed AFTER a successful handle on
///   `/coord/agents/unit-dispatches/{dispatch_id}/consumed`. A failed spawn is
///   deliberately NOT acked so coord re-lists it on the next reconnect
///   (at-least-once).
/// - [`ConsumeTarget::None`] — legacy coord (neither id): spawn once, no ack.
#[derive(Debug, Clone, Copy)]
enum ConsumeTarget {
    /// A gate continuation: the gate id and the re-delivery attempt this run
    /// claimed (0 = first delivery), so its release tombstones only its own
    /// claim.
    Gate(uuid::Uuid, u32),
    Dispatch(uuid::Uuid),
    None,
}

/// Shared dispatch seam for BOTH the WS fast-path and the poll backstop.
///
/// **Claim-then-spawn-then-outcome** (the coord continuation contract). For a
/// payload carrying a `gate_id` the whole dispatch is one async task that:
///
/// 1. **Agent-registry authorization** (`agent-spawn-authorization`), then
///    **fast-path dedupe**: [`claim_gate_dispatch_attempt`]
///    against the in-process set — a duplicate delivery (same `gate_id`) is
///    dropped here so a continuation delivered by both transports never even
///    starts a second task. This is the in-process guard; the network claim
///    below is the durable cross-restart one.
/// 2. **CLAIM, then SPAWN, then OUTCOME** inside one async task
///    ([`run_gate_continuation_owned`]): the #469 local guards run, then the
///    consume-CLAIM is POSTed and awaited BEFORE spawning — a `409 cancelled`
///    SKIPS the spawn (closes the poll→cancel→spawn race); a network/other
///    error PROCEEDS (availability over consistency). After the spawn attempt
///    resolves, the honest OUTCOME (`spawned` / `spawn_failed`) is POSTed.
///
/// Absent `gate_id` (legacy coord) → no dedupe-by-id, no claim, no outcome:
/// dispatch exactly once via [`spawn_gate_continuation_task`] (unchanged).
///
/// Returns the fast-path outcome so the poll path can aggregate honest per-run
/// counts for the coord self-report ([`post_continuation_poll_report`]); the WS
/// fast-path ignores it (and dispatches this fn detached, since the
/// agent-registry check below may pay a coord round-trip and the WS read loop
/// must keep serving keepalives).
async fn dispatch_gate_continuation(
    payload: GateContinuationPayload,
    device_id: uuid::Uuid,
    delivery: ContinuationDelivery,
) -> DispatchOutcome {
    // Instance-targeting self-gate (primary-only by default). A continuation
    // spawns on EXACTLY the instance it is addressed to; an absent
    // `target_instance_name` addresses the PRIMARY (`instance_name() == None`).
    // Enforced HERE — before the in-process dedupe and any coord claim, and on
    // BOTH the WS fast-path and the replay-poll path (both route through this
    // fn) — so a temp/named runner never spawns a continuation meant for the
    // primary. This is the load-bearing fix for the temp-runner overflow: the
    // coord consume claim is keyed on `device_id` alone (idempotent-200, NOT
    // first-claimer-wins) and every runner instance on this machine shares the
    // device id, so coord cannot route a continuation to one instance — the
    // instance must gate itself. No coord claim/outcome is posted on this skip:
    // the addressed instance owns the claim+spawn (contract item 4).
    if !continuation_addressed_to_self(
        payload.target_instance_name.as_deref(),
        crate::instance::instance_name().as_deref(),
    ) {
        debug!(
            "agent_runtime: gate-continuation not addressed to this instance \
             (this={:?}, target={:?}); skipping — the addressed instance spawns it",
            crate::instance::instance_name(),
            payload.target_instance_name,
        );
        return DispatchOutcome::NotAddressedToSelf;
    }

    // Agent-registry spawn authorization (plan
    // `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c, served clause
    // `agent-spawn-authorization`). A gate continuation / work-unit dispatch
    // OUTLIVES the request that created it, so it is a `standing_continuation`:
    // standing per-path opt-in, default OFF for a fresh user, never implied by
    // a task. Checked HERE — after the addressed-to-self gate (so a
    // continuation meant for another instance costs no lookup) and BEFORE the
    // dedupe claim, so a denied continuation is never claimed and stays
    // re-listable if the user later opts in.
    //
    // Note: an anchor key is a gate label, not a registry agent name, so this
    // resolves against the per-path row. `crate::agent_authorization::SpawnDecision`
    // is spelled out because this module has its OWN unrelated `SpawnDecision`
    // (coord's claim verdict) — do not import it.
    //
    // The drain is checked first inside `authorize_spawn`: a continuation on a
    // drained device is deferred exactly like a registry refusal — no claim,
    // row left pending, a non-consuming stamp naming the drain.
    let authz = crate::agent_authorization::authorize_spawn(
        None,
        crate::agent_authorization::SpawnPath::StandingContinuation,
        continuation_drain_admission(payload.gate_id, payload.dispatch_id),
    )
    .await;
    if !authz.allows_spawn() {
        let reason = authz.reason().unwrap_or("no reason recorded").to_string();
        warn!(
            "agent_runtime: gate-continuation (gate_id={:?}, dispatch_id={:?}, source={}) \
             NOT dispatched — {}: {}",
            payload.gate_id,
            payload.dispatch_id,
            payload.source,
            authz.label(),
            reason
        );
        // Stamp a NON-CONSUMING reason so coord can see WHY the row is sitting
        // pending, exactly as the load-pressure / `duplicate_anchor` guards do. The
        // row stays pending and re-listable (no consume claim is taken), but
        // without this stamp coord sees a pending row with a null reason — the
        // shape that stranded 51 continuations for two days.
        if let Some(gate_id) = payload.gate_id {
            if should_post_deferred_stamp(gate_id, std::time::Instant::now()) {
                post_continuation_deferred(
                    gate_id,
                    device_id,
                    authorization_deferral_stamp_reason(&authz),
                )
                .await;
            }
        }
        return DispatchOutcome::Denied;
    }
    if let crate::agent_authorization::SpawnDecision::Warn { reason } = &authz {
        warn!(
            "agent_runtime: gate-continuation (gate_id={:?}) proceeding under a \
             warn_proceed disposition: {}",
            payload.gate_id, reason
        );
    }

    if let Some(gate_id) = payload.gate_id {
        // Fast-path dedupe: drop an in-process duplicate before any claim.
        // (The agent-registry check above is the one I/O that precedes it — it
        // must, so a refused dispatch never claims anything.)
        //
        // The attempt is the payload's `retry` on a WS frame, and on a poll row
        // the max of that and coord's `continuation_spawn_attempts` — the
        // counter coord's re-drive bumps without rewriting the payload, so a
        // re-driven row is a NEW episode here rather than a duplicate of the
        // sealed one (plan 2026-10-09-a-re-listed-gate-continuation… D1).
        let attempt = delivery.attempt(&payload);
        if payload.retry.is_some() && payload.retry_attempt() == 0 {
            warn!(
                "agent_runtime: gate-continuation gate_id={gate_id} carries a coord `retry` \
                 annotation with no readable attempt — treated as attempt 0 (dispatching \
                 under attempt {attempt}); on a device that already ran this gate at that \
                 attempt the re-delivery will be dropped as a duplicate"
            );
        }
        let verdict = gate_claim_verdict(gate_id, delivery, attempt);
        match verdict {
            GateClaimVerdict::Claim => {}
            GateClaimVerdict::Duplicate => {
                // A poll row of an in-flight re-drive is re-listed every
                // backstop tick until it settles, so only a WS frame earns
                // the `info!`; poll duplicates stay at `debug!`.
                if attempt > 0 && delivery == ContinuationDelivery::Payload {
                    info!(
                        "agent_runtime: gate-continuation gate_id={gate_id} re-delivery attempt \
                         {attempt} already dispatched in this process; skipping duplicate"
                    );
                }
                debug!(
                    "agent_runtime: gate-continuation gate_id={gate_id} attempt={attempt} \
                     already dispatched; skipping duplicate"
                );
            }
            GateClaimVerdict::SealedButRelisted => {
                if should_warn_sealed_but_relisted(gate_id, std::time::Instant::now()) {
                    warn!(
                        "agent_runtime: gate-continuation gate_id={gate_id} is re-listed by \
                         coord as PENDING at attempt {attempt}, but this process holds that \
                         attempt in held state Sealed (coord accepted its consume claim) — \
                         dropping it to avoid a double spawn; it will not run in this process \
                         until coord re-drives it as a newer attempt \
                         (continuation_spawn_attempts > {attempt}). Counted as \
                         skip_reasons.sealed_but_relisted (warned once per gate per hour)"
                    );
                }
            }
        }
        if let Some(outcome) = gate_verdict_skip_outcome(gate_id, verdict) {
            return outcome;
        }
        if let Some(retry) = payload.retry.as_ref() {
            info!(
                "agent_runtime: gate-continuation gate_id={gate_id} is coord RE-DELIVERY attempt \
                 {}/{} ({} family, class {}); prior outcome {:?}",
                retry.attempt, retry.max_attempts, retry.family, retry.class, retry.prior_outcome
            );
        }
        if attempt > payload.retry_attempt() {
            info!(
                "agent_runtime: gate-continuation gate_id={gate_id} is coord RE-DRIVE attempt \
                 {attempt} (continuation_spawn_attempts on the pending row; the payload carried \
                 no newer `retry`) — claimed as a new episode"
            );
        }
        // ADMISSION, here and synchronously, before the task is spawned: the
        // pending-list pass dispatches its rows in coord's precedence order,
        // and only an admission taken in that order (with its projected-cost
        // unit reserved before the next row is judged) lets the lowest rank
        // win the headroom. The verdict and its permit travel into the task.
        let target = ConsumeTarget::Gate(gate_id, attempt);
        let admission = admit_continuation_in_order(&payload, device_id, target);
        // One task owns the whole claim → spawn → outcome handshake. The #469
        // local guards are applied FIRST inside `run_gate_continuation_inner`,
        // then the consume-CLAIM is awaited (contract item 4: claim only after
        // the local cap passes), then spawn-or-skip, then the outcome POST.
        tokio::spawn(async move {
            if let Err(e) = run_gate_continuation_inner(payload, device_id, target, admission).await
            {
                error!("agent_runtime: run_gate_continuation (gate_id={gate_id}) failed: {e:#}");
                // An errored run is no longer in-flight. Release its in-process
                // claim: this re-opens the attempt ONLY when coord never
                // accepted the claim (`SpawnDespiteClaimError` — the row may
                // still be pending and re-listed). A run whose claim coord
                // accepted was SEALED in `settle_claim_decision`, so this is a
                // no-op for it; coord's re-drive arrives as a newer attempt.
                release_gate_dispatch_attempt(gate_id, attempt);
            }
        });
        DispatchOutcome::Dispatched
    } else if let Some(dispatch_id) = payload.dispatch_id {
        // Work-unit DAG dispatch: reuses the `gate_continuation` spawn frame but
        // is keyed on `dispatch_id` (no gate_id). Applies on BOTH the live WS
        // frame AND the `pending-unit-dispatches` replay-poll path (both route
        // through here), so dedupe + ack happen regardless of arrival path.
        //
        // Fast-path dedupe: drop an in-process duplicate before any claim.
        // (The agent-registry check above is the one I/O that precedes it — it
        // must, so a refused dispatch never claims anything.)
        if !claim_dispatch_dispatch(dispatch_id) {
            debug!(
                "agent_runtime: unit-dispatch dispatch_id={dispatch_id} already dispatched; \
                 skipping duplicate"
            );
            return DispatchOutcome::AlreadyDispatched;
        }
        // One task owns spawn → consume-ack. Unlike the gate path there is NO
        // claim-before-spawn: the scheduler's `metadata.dispatched_at` CAS is the
        // single dispatch authority (at-most-once-create); this record is only the
        // replay payload, so the runner just spawns and acks the consume on a
        // successful handle (a failed spawn stays un-consumed → re-listed next
        // reconnect = at-least-once).
        //
        // Admitted here, synchronously, for the reason the gate arm gives.
        let target = ConsumeTarget::Dispatch(dispatch_id);
        let admission = admit_continuation_in_order(&payload, device_id, target);
        tokio::spawn(async move {
            if let Err(e) = run_gate_continuation_inner(payload, device_id, target, admission).await
            {
                error!(
                    "agent_runtime: run_gate_continuation (dispatch_id={dispatch_id}) failed: {e:#}"
                );
                // A failed spawn is deliberately left un-consumed so coord
                // re-lists it — the re-listed row must not be dropped at the
                // in-process dedupe forever (see release_dispatch_dispatch).
                release_dispatch_dispatch(dispatch_id);
            }
        });
        DispatchOutcome::Dispatched
    } else {
        // Legacy coord: neither gate_id nor dispatch_id → no dedupe-by-id and no
        // claim/outcome. Dispatch once with no coord handshake (unchanged).
        spawn_gate_continuation_task(payload, device_id);
        DispatchOutcome::Dispatched
    }
}

/// Synchronous fast-path outcome of [`dispatch_gate_continuation`] — what the
/// dispatcher decided BEFORE any I/O. Consumed by the poll path to build the
/// per-run self-report counts; the WS fast-path ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchOutcome {
    /// A run task was spawned (or the legacy no-id dispatch fired): the id (if
    /// any) was NEWLY claimed by this delivery.
    Dispatched,
    /// Dropped at the in-process dedupe — this id is in-flight or consumed.
    AlreadyDispatched,
    /// A poll row coord lists un-consumed at an attempt this process holds
    /// `Sealed` ([`GateClaimVerdict::SealedButRelisted`]). Dropped like a
    /// duplicate, but counted and named separately in the poll report,
    /// because coord and this process contradict each other about the row.
    SealedButRelisted(uuid::Uuid),
    /// Not addressed to this instance (the addressed instance spawns it).
    NotAddressedToSelf,
    /// Refused by the agent registry (`agent-spawn-authorization`): the
    /// tenant/user has not opted this device into standing continuations, or
    /// has disabled them with a `block`/`degrade` disposition. No coord claim
    /// is taken, so the row stays re-listable if the user opts in later.
    Denied,
}

/// The whole-request bound on one pending-list pull (gate continuations, and
/// work-unit dispatches), BODY INCLUDED (`RequestBuilder::timeout` runs until
/// the body has been read).
///
/// The continuation list has no fixed size. Coord returns every
/// dispatched-but-unconsumed row in the replay window, each carrying its full
/// spawn payload, so the list grows exactly when continuations are not being
/// consumed. And the list is not the only factor: the link is. On merytshost
/// (device eb2155ed) at about 17:00 UTC on 2026-11-02, a curl of this route
/// (coord finding 92333ba0-e0c8-4158-9118-844f0b6e3d20) returned 193 rows,
/// 636 KB, in 9.9-12.7 s at about 50 KB/s. That was inside the window, about
/// 15:00 to 20:00 UTC, when the runner's own pulls kept failing: that day's log
/// holds 98
/// `pending-continuations parse failed (continuing): error decoding response
/// body` lines (the former 5 s bound failing a pull mid-body, reported as a
/// decode error) beside 148 successful listings of 241-419 rows, nearly all
/// outside the window. Lists of 191-192 rows fit under 5 s on 2026-11-04. So
/// link speed, not list size alone, decided whether a pull fit, and when it did
/// not, the replay backstop went dark.
///
/// Sized against that tail with room to grow, and still well under the 300 s
/// backstop cadence ([`CONTINUATION_BACKSTOP_POLL_SECS_DEFAULT`]). A failure is
/// still only a missed poll, retried on the next tick.
const PENDING_LIST_FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Coalesces every pull of the pending lists into one replay at a time. A WS
/// flap reconnects on a 2 s doubling backoff, a burst of continuation exits
/// kicks one re-poll each, and the backstop and runtime-ready catch-up tick on
/// their own clocks. Unguarded, each of those would start its own pull of the
/// same list: the pulls split one slow link, each is more likely to hit the
/// bound, and the last to finish (possibly a `fetch_failed` one) overwrites
/// coord's per-device poll report. A plain skip would be worse: a row coord
/// dispatched (or a slot that freed) after a running replay took its list is
/// missing from that list, so a request that arrives mid-replay asks for one
/// more pass rather than none.
///
/// Every trigger goes through it ([`request_pending_replay`]), so the two polls
/// never run concurrently with themselves. The one exception is the backstop's
/// wedge arm ([`continuation_backstop_poll_loop`]), which runs a pass itself
/// when the coalesced replay has made no progress for [`REPLAY_WEDGED_AFTER`].
///
/// One atomic state word, so every transition is a single atomic step:
/// [`Self::IDLE`] (no replay), [`Self::RUNNING`] (a replay is running and owes
/// no pass) and [`Self::OWED`] (a replay is running, or is being started, and
/// owes a pass). The ordering is SeqCst throughout: a request that lands
/// between the replay's last `take_pass` and its `release` is kept only because
/// `release` sees it.
struct ReplayCoalescer {
    state: std::sync::atomic::AtomicU8,
    /// Woken when a replay ends (released or abandoned), for [`Self::idle`].
    ended: tokio::sync::Notify,
    /// Steps completed so far: each pull, each row, each pass. The backstop
    /// reads it to tell a replay that is slow (still stepping) from one that is
    /// wedged (no step in a whole wait).
    progress: std::sync::atomic::AtomicU64,
}

impl ReplayCoalescer {
    const IDLE: u8 = 0;
    const RUNNING: u8 = 1;
    const OWED: u8 = 2;

    const fn new() -> Self {
        Self {
            state: std::sync::atomic::AtomicU8::new(Self::IDLE),
            ended: tokio::sync::Notify::const_new(),
            progress: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The running replay completed a step (a pull, a row, a pass).
    fn note_progress(&self) {
        self.progress.fetch_add(1, Ordering::SeqCst);
    }

    /// How many steps have completed, for comparing across a wait.
    fn progress(&self) -> u64 {
        self.progress.load(Ordering::SeqCst)
    }

    /// A trigger asks for a replay. `true`: none was running, and the caller
    /// starts one (which owes this pass). `false`: one is running, and it will
    /// make another pass for this request.
    fn request(&self) -> bool {
        self.state.swap(Self::OWED, Ordering::SeqCst) == Self::IDLE
    }

    /// The running replay asks whether a pass is owed (and consumes the request).
    fn take_pass(&self) -> bool {
        self.state
            .compare_exchange(
                Self::OWED,
                Self::RUNNING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    /// The running replay found no pass owed and ends, unless a request landed
    /// after its last `take_pass`: then the state is `OWED`, the replay keeps
    /// running (`true`) and makes that pass.
    fn release(&self) -> bool {
        match self.state.compare_exchange(
            Self::RUNNING,
            Self::IDLE,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {
                self.ended.notify_waiters();
                false
            }
            Err(Self::OWED) => true,
            // Only the running replay releases or abandons, so `IDLE` here is
            // unreachable; ending is the safe reading of it.
            Err(_) => {
                self.ended.notify_waiters();
                false
            }
        }
    }

    /// A replay that panicked, or that the runtime dropped before or while it
    /// ran, gives the state up so the next request can start one. A pass it
    /// still owed is dropped with it and its waiters are released: the next
    /// request, from any trigger, runs it. Returns whether a pass was owed.
    fn abandon(&self) -> bool {
        let owed = self.state.swap(Self::IDLE, Ordering::SeqCst) == Self::OWED;
        self.ended.notify_waiters();
        owed
    }

    /// Resolves once no replay is running and no pass is owed: at once when
    /// that already holds, else when the running replay ends after every extra
    /// pass a request asked it for. So a trigger that requested a pass and then
    /// waits here resumes after a pass that started after its request has
    /// completed, or after the replay was abandoned.
    async fn idle(&self) {
        loop {
            // Registered before the state is read, so an end between the read
            // and the await still wakes this waiter.
            let ended = self.ended.notified();
            let mut ended = std::pin::pin!(ended);
            ended.as_mut().enable();
            if self.state.load(Ordering::SeqCst) == Self::IDLE {
                return;
            }
            ended.await;
        }
    }
}

/// The backstop's wedge decision: its bounded wait for the replay ran out
/// (`settled` false) and the replay completed no step across the whole wait.
/// A replay that is slow but stepping, or that went idle, is not wedged.
fn replay_wedged(settled: bool, progress_before: u64, progress_after: u64) -> bool {
    !settled && progress_before == progress_after
}

/// Run `pass` through `coalescer` on `handle`: start a replay task when none is
/// running (`true`), else ask the running one for another pass (`false`). The
/// replay loops until no pass is owed, counting each completed pass.
///
/// The abandon guard is built BEFORE the spawn and moved into the task, so it
/// drops (and gives the flag up) however the task ends: a panicking pass, a
/// task dropped at runtime shutdown, and a task the runtime drops without ever
/// polling it because it was already shutting down. Built inside the task, that
/// last case would leave the state running for the life of the process, and every
/// later request would fold into a replay that does not exist.
fn spawn_coalesced_replay<F, Fut>(
    coalescer: &'static ReplayCoalescer,
    handle: &tokio::runtime::Handle,
    pass: F,
) -> bool
where
    F: Fn() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send,
{
    if !coalescer.request() {
        return false;
    }
    struct AbandonOnDrop(&'static ReplayCoalescer);
    impl Drop for AbandonOnDrop {
        fn drop(&mut self) {
            if self.0.abandon() {
                warn!(
                    "agent_runtime: a pending-list replay ended without making a pass it owed \
                     (a pass panicked, or the runtime dropped the task); the next request runs it"
                );
            }
        }
    }
    let guard = AbandonOnDrop(coalescer);
    handle.spawn(async move {
        loop {
            while coalescer.take_pass() {
                pass().await;
                coalescer.note_progress();
            }
            if !coalescer.release() {
                break;
            }
        }
        // A normal end released the flag above; nothing left to abandon.
        std::mem::forget(guard);
    });
    true
}

/// The one coalescer every pending-list trigger goes through.
static PENDING_REPLAY: ReplayCoalescer = ReplayCoalescer::new();

/// What asked for a pending-list replay, named in its log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayTrigger {
    /// A fresh WS connect: what coord persisted while the WS was down.
    Connect,
    /// The periodic backstop tick ([`continuation_backstop_poll_loop`]).
    Backstop,
    /// A continuation terminal exited and freed a slot
    /// ([`notify_continuation_terminal_exit`]).
    CapacityFreed,
    /// The presentation runtime became ready ([`spawn_runtime_ready_catch_up`]).
    RuntimeReady,
    /// A live continuation marked itself finished and so released its anchor
    /// slot ([`notify_continuation_holder_finished`]).
    HolderFinished,
}

impl ReplayTrigger {
    fn label(self) -> &'static str {
        match self {
            Self::Connect => "on-connect",
            Self::Backstop => "backstop",
            Self::CapacityFreed => "capacity-freed",
            Self::RuntimeReady => "runtime-ready",
            Self::HolderFinished => "holder-finished",
        }
    }
}

/// One pass over the pending lists: FETCH the gate-continuation list, the
/// work-unit dispatches and the agent launches ([`pending_launches`]), MERGE
/// them by coord's precedence rank ([`merge_pass_rows`]), then dispatch every
/// row in that order. The only place any of the three pulls is called; every
/// caller goes through [`request_pending_replay`], except the backstop's wedge
/// arm.
///
/// Admission runs in the merged order, synchronously in this pass: a
/// continuation's guard ([`evaluate_continuation_guard`]) inside
/// [`dispatch_gate_continuation`] and a launch's ([`admit_launch`]) inside
/// [`spawn_run_task`], each before its task is spawned and each reserving a
/// projected-cost unit when it admits. (A live WS launch frame is admitted
/// inside its own task instead, so the WS pump runs no load reads; a
/// continuation addressed to another device, or one whose presentation
/// runtime is still booting, takes no admission at all.) So with headroom for one, the
/// lowest-ranked row is the one admitted, whichever list it came from (plan
/// `2026-12-12-merge-train-sessions-take-precedence-over-other-spawns`
/// Phase 4). Rows from an older coord carry no rank and keep today's order:
/// continuations, unit dispatches, launches.
///
/// Each pull, and each row, notes a step on [`PENDING_REPLAY`], so the
/// backstop's wedge decision reads a long pass that is still stepping as
/// slow, not stuck.
///
/// **Accepted residuals, stated** (review of Phase 4):
/// - A4: a launch's admission is decided on the readings at DELIVERY, then
///   acted on after the task's boot-read and drain-authorization awaits, so
///   the reading it rests on can be stale by then. The unit it reserved is
///   what keeps a burst bounded meanwhile; a launch held through a drain drops
///   its delivery-time admission and re-admits when the hold lifts.
/// - A7: pulled launch rows are replayed some time after their fetch, so a row
///   can have changed on coord by then; the `already_refused` / superseded
///   handling of the launch acks covers it.
/// - The `DeferredLaunch` pressure observation is recorded where
///   [`admit_launch`] refuses, at admission, so it is written even when the
///   registry authorization then refuses the same launch and that refusal is
///   the one reported to coord.
async fn pending_list_pass(device_id: uuid::Uuid) {
    // Nothing listed now would be started: the next runner's first pass lists
    // all of it again.
    if stopping::runner_stopping() {
        debug!("agent_runtime: pending-list pass skipped: this runner is stopping");
        return;
    }
    let continuations = fetch_pending_continuations(device_id).await;
    PENDING_REPLAY.note_progress();
    let unit_dispatches = fetch_pending_unit_dispatches(device_id).await;
    PENDING_REPLAY.note_progress();
    let launches = pending_launches::fetch_pending_launches(device_id).await;
    PENDING_REPLAY.note_progress();

    let (continuation_rows, listed_epoch, mut counts) = match continuations {
        ContinuationPull::Listed { rows, listed_epoch } => {
            let counts = PollRunCounts {
                listed_n: rows.len(),
                ..Default::default()
            };
            (rows, listed_epoch, Some(counts))
        }
        // No coord, or a failed pull that already self-reported: nothing to
        // dispatch and no second report.
        ContinuationPull::NotListed => (Vec::new(), 0, None),
    };
    let rows = merge_pass_rows(continuation_rows, unit_dispatches, launches);
    if !rows.is_empty() {
        info!("{}", pass_order_line(device_id, &rows));
    }
    // One outbox read for the whole pass (not one per launch row).
    let spooled = if rows.iter().any(|r| matches!(r, PassRow::Launch(_))) {
        pending_launches::spooled_ack_agents_now()
    } else {
        std::collections::HashSet::new()
    };
    for row in rows {
        match row {
            PassRow::Continuation(row) => {
                let (payload, delivery) = poll_row_delivery(row, listed_epoch);
                let outcome = dispatch_gate_continuation(payload, device_id, delivery).await;
                if let Some(counts) = counts.as_mut() {
                    counts.record(outcome);
                }
            }
            PassRow::UnitDispatch(row) => {
                // Outcome counts are aggregated for gate continuations only.
                let _ = dispatch_gate_continuation(
                    unit_dispatch_payload(row),
                    device_id,
                    ContinuationDelivery::Payload,
                )
                .await;
            }
            PassRow::Launch(row) => {
                pending_launches::replay_launch_row(row, device_id, &spooled);
            }
        }
        PENDING_REPLAY.note_progress();
    }
    if let Some(counts) = counts {
        // Still self-report on an empty list: a zero-listed report every tick
        // is the liveness evidence coord uses to tell "poll running, queue
        // empty" apart from "poll dead".
        post_continuation_poll_report(device_id, counts).await;
    }
}

/// One row of a [`pending_list_pass`], from whichever of the three pulls
/// listed it.
#[derive(Debug)]
enum PassRow {
    /// A gate continuation (`pending-continuations`).
    Continuation(PendingContinuation),
    /// A work-unit DAG dispatch (`pending-unit-dispatches`).
    UnitDispatch(PendingUnitDispatch),
    /// An agent launch (`pending-launches`).
    Launch(pending_launches::PendingLaunchRow),
}

impl PassRow {
    /// coord's rank for this row: the row's own block, else its payload's.
    fn rank(&self) -> Option<u32> {
        match self {
            Self::Continuation(r) => {
                precedence::effective_rank(r.precedence.as_ref(), r.payload.precedence.as_ref())
            }
            Self::UnitDispatch(r) => {
                precedence::effective_rank(r.precedence.as_ref(), r.payload.precedence.as_ref())
            }
            Self::Launch(r) => r.rank(),
        }
    }

    /// The class beside the rank, for the pass's log line.
    fn class(&self) -> Option<&str> {
        match self {
            Self::Continuation(r) => {
                precedence::effective_class(r.precedence.as_ref(), r.payload.precedence.as_ref())
            }
            Self::UnitDispatch(r) => {
                precedence::effective_class(r.precedence.as_ref(), r.payload.precedence.as_ref())
            }
            Self::Launch(r) => r.class(),
        }
    }

    /// `kind=id`, naming the row in the pass's log line.
    fn label(&self) -> String {
        match self {
            Self::Continuation(r) => format!("continuation gate_id={}", r.gate_id),
            Self::UnitDispatch(r) => format!("unit_dispatch dispatch_id={}", r.dispatch_id),
            Self::Launch(r) => format!("launch agent_id={}", r.agent_id),
        }
    }
}

/// The three pulls of one pass merged into the order their rows are
/// dispatched (and so admitted) in: ranked rows first, lower rank first;
/// unranked rows after them. Stable: equal ranks, and every unranked row,
/// keep today's order — continuations, then unit dispatches, then launches,
/// each in the order coord listed it.
fn merge_pass_rows(
    continuations: Vec<PendingContinuation>,
    unit_dispatches: Vec<PendingUnitDispatch>,
    launches: Vec<pending_launches::PendingLaunchRow>,
) -> Vec<PassRow> {
    let rows: Vec<PassRow> = continuations
        .into_iter()
        .map(PassRow::Continuation)
        .chain(unit_dispatches.into_iter().map(PassRow::UnitDispatch))
        .chain(launches.into_iter().map(PassRow::Launch))
        .collect();
    precedence::merge_by_rank(rows, PassRow::rank)
}

/// The pass's merged order on ONE log line, each row with its rank (`-` for
/// none) and class.
fn pass_order_line(device_id: uuid::Uuid, rows: &[PassRow]) -> String {
    let order: Vec<String> = rows
        .iter()
        .map(|row| {
            let rank = row
                .rank()
                .map_or_else(|| "-".to_string(), |n| n.to_string());
            format!(
                "{} rank={rank} class={}",
                row.label(),
                row.class().unwrap_or("-")
            )
        })
        .collect();
    format!(
        "agent_runtime: pending-list pass for device_id={device_id} dispatches {} row(s) in \
         precedence order: [{}]",
        rows.len(),
        order.join("; ")
    )
}

/// How long a trigger waits for the pass it asked for, and how long the
/// backstop waits before it treats a replay that has made NO progress as
/// wedged. A pass can legitimately run for minutes: the first pass after boot,
/// and the first each hour, stamps a deferral (a 5 s-bounded POST) on every row
/// the registry or a drain refuses, and a backlog runs to hundreds of rows. But
/// it steps at least once per pull (bounded at [`PENDING_LIST_FETCH_TIMEOUT`])
/// and once per row, so a replay with no step in ten fetch bounds is stuck.
const REPLAY_WEDGED_AFTER: Duration =
    Duration::from_secs(10 * PENDING_LIST_FETCH_TIMEOUT.as_secs());

/// Ask for a [`pending_list_pass`]. SPAWNED on `handle`, never awaited by the
/// caller, and coalesced through [`PENDING_REPLAY`]: when a replay is already
/// running this asks it for one more pass and returns, and that pass starts
/// once the running one ends. A caller that needs the pass to have run awaits
/// [`ReplayCoalescer::idle`] on [`PENDING_REPLAY`] afterwards, bounded by
/// [`REPLAY_WEDGED_AFTER`].
///
/// `handle` rather than `tokio::spawn`: the capacity-freed trigger fires on the
/// PTY waiter's bare OS thread, which has no runtime context.
///
/// A coalesced request is served under the running replay's `device_id`. Every
/// trigger names this runner's one device: [`spawn_runtime`] reads
/// `machine.json` once for the pump, the backstop and the catch-up, and the
/// capacity-freed and holder-finished triggers read the same file.
fn request_pending_replay(
    device_id: uuid::Uuid,
    trigger: ReplayTrigger,
    handle: &tokio::runtime::Handle,
) {
    let trigger = trigger.label();
    if spawn_coalesced_replay(&PENDING_REPLAY, handle, move || {
        pending_list_pass(device_id)
    }) {
        debug!("agent_runtime: {trigger} pending-list replay starting for device_id={device_id}");
    } else {
        debug!(
            "agent_runtime: {trigger} pending-list replay for device_id={device_id} coalesced \
             into the one still running (it makes another pass)"
        );
    }
}

/// Why a pending-list pull failed. A non-2xx status is kept as a status so a
/// caller can treat one (a 404 from an undeployed route) differently; every
/// other failure is the sentence the caller logs.
#[derive(Debug)]
enum PendingListFetchError {
    Status(reqwest::StatusCode),
    Failed(String),
}

impl std::fmt::Display for PendingListFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status(status) => write!(f, "GET returned {status}"),
            Self::Failed(why) => f.write_str(why),
        }
    }
}

/// Pull and decode one pending list (gate continuations or work-unit
/// dispatches). It separates a body that could not be READ (a timeout mid-body:
/// the list is too large for the bound or the link) from one that was read and
/// does not PARSE (a contract break): `resp.json()` reports both as `error
/// decoding response body`, and those two call for different fixes.
async fn fetch_pending_list<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<T, PendingListFetchError> {
    fetch_pending_request(client.get(url), timeout).await
}

/// [`fetch_pending_list`] over a caller-built GET, for a pending list whose
/// route needs a credential the anonymous sibling routes do not
/// ([`pending_launches`] attaches the device JWT). Same bound, same read/parse
/// split.
async fn fetch_pending_request<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
    timeout: Duration,
) -> Result<T, PendingListFetchError> {
    let resp = request
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| PendingListFetchError::Failed(format!("GET failed: {e:#}")))?;
    if !resp.status().is_success() {
        return Err(PendingListFetchError::Status(resp.status()));
    }
    let body = resp.bytes().await.map_err(|e| {
        let why = if e.is_timeout() {
            format!("timed out at the {}s bound", timeout.as_secs_f32())
        } else {
            "connection failed".to_string()
        };
        PendingListFetchError::Failed(format!("body read failed ({why}): {e:#}"))
    })?;
    serde_json::from_slice(&body).map_err(|e| {
        PendingListFetchError::Failed(format!("parse failed ({} bytes): {e:#}", body.len()))
    })
}

/// What one pass's gate-continuation pull produced.
#[derive(Debug)]
enum ContinuationPull {
    /// No coord configured, or the pull failed (that failure already
    /// self-reported): nothing to dispatch, no further report.
    NotListed,
    /// coord answered: the rows (possibly none) and the claim epoch read
    /// BEFORE the fetch (see [`gate_claim_verdict`]).
    Listed {
        rows: Vec<PendingContinuation>,
        listed_epoch: u64,
    },
}

/// Pull coord's gate-continuation dispatches that landed while this runner was
/// disconnected (Fix (c2)), for [`pending_list_pass`] to merge and replay.
///
/// `GET <coord_http_base>/coord/agents/pending-continuations?device_id=<uuid>`
/// returns the dispatched-but-unconsumed rows in coord's replay window. The
/// pass stamps each row's `gate_id` onto its payload ([`poll_row_delivery`])
/// and routes it through [`dispatch_gate_continuation`], which dedupes against
/// the in-process set, admits it, spawns the continuation, and acks
/// `continuation-consumed`.
///
/// **Best-effort, warn-and-continue**: coord unreachable, a non-2xx status, or a
/// parse error all `warn!` once, self-report the failure, and answer
/// [`ContinuationPull::NotListed`] — the live WS subscription proceeds
/// regardless (a missed poll is retried on the next pass).
async fn fetch_pending_continuations(device_id: uuid::Uuid) -> ContinuationPull {
    let Some(base) = connected_coord_base() else {
        return ContinuationPull::NotListed;
    };
    let url = format!("{base}/coord/agents/pending-continuations?device_id={device_id}");
    // Read before the fetch: a claim made after this point may have consumed a
    // row the list still names (see `gate_claim_verdict`).
    let listed_epoch = current_claim_epoch();
    // Every fetch-failure exit below still self-reports (all-zeros +
    // `skip_reasons.fetch_failed`): coord must be able to tell "poll loop
    // alive but the pull route failing" apart from "poll loop dead".
    let Some(client) = crate::coord_http::coord_client() else {
        warn!("agent_runtime: pending-continuations: no shared coord client");
        post_continuation_poll_report(device_id, PollRunCounts::fetch_failure()).await;
        return ContinuationPull::NotListed;
    };
    let body: PendingContinuationsResponse =
        match fetch_pending_list(client, &url, PENDING_LIST_FETCH_TIMEOUT).await {
            Ok(b) => b,
            Err(why) => {
                warn!("agent_runtime: pending-continuations {why} (continuing)");
                post_continuation_poll_report(device_id, PollRunCounts::fetch_failure()).await;
                return ContinuationPull::NotListed;
            }
        };
    if body.pending.is_empty() {
        debug!("agent_runtime: pending-continuations poll: none pending for device_id={device_id}");
    } else {
        info!(
            "agent_runtime: pending-continuations poll: {} pending for device_id={device_id} — replaying",
            body.pending.len()
        );
    }
    ContinuationPull::Listed {
        rows: body.pending,
        listed_epoch,
    }
}

/// Turn one `pending-continuations` row into what the dispatcher takes: the
/// payload, with the row's authoritative `gate_id` stamped on (so the shared
/// seam dedupes + acks even if coord omitted it inside `payload`), and the
/// [`ContinuationDelivery::GatePollRow`] keyed on the row's episode —
/// `max(payload retry, continuation_spawn_attempts)`, stamped with the
/// `listed_epoch` read before the list was fetched. The poll loop's whole
/// per-row mapping, pure so it is tested as the loop runs it.
fn poll_row_delivery(
    row: PendingContinuation,
    listed_epoch: u64,
) -> (GateContinuationPayload, ContinuationDelivery) {
    let delivery = ContinuationDelivery::GatePollRow {
        attempt: row.dispatch_attempt(),
        listed_epoch,
    };
    let mut payload = row.payload;
    payload.gate_id = Some(row.gate_id);
    payload.dispatched_at = row.dispatched_at;
    (payload, delivery)
}

/// Aggregate counts from one [`pending_list_pass`]'s continuation rows, feeding the
/// coord self-report. `listed_n` = rows fetched; `dispatched_n` = ids NEWLY
/// claimed this run; the skip counters are the per-reason drops (dedupe,
/// sealed-but-relisted, not addressed to this instance, …), and
/// skipped = listed − dispatched.
/// `fetch_failed` marks a run whose pending-list pull itself failed (client
/// build / GET / non-2xx / parse) — reported so coord can tell "poll loop
/// alive but the pull route failing" apart from "poll loop dead" (the exact
/// ambiguity the self-report exists to kill).
#[derive(Debug, Default, Clone)]
struct PollRunCounts {
    listed_n: usize,
    dispatched_n: usize,
    already_dispatched: usize,
    not_addressed_to_self: usize,
    /// Refused by the agent registry (`agent-spawn-authorization`). Counted
    /// separately so coord can tell "the user has not opted this device into
    /// standing continuations" apart from a dedupe drop or a dead poll loop —
    /// the two look identical in `skipped_n` alone.
    spawn_authorization_denied: usize,
    /// Poll rows coord lists un-consumed at an attempt this process holds
    /// `Sealed` ([`DispatchOutcome::SealedButRelisted`]). A partition of the
    /// skips, NOT a subset of `already_dispatched`: each such row is counted
    /// here only.
    sealed_but_relisted: usize,
    /// The first [`SEALED_BUT_RELISTED_GATE_IDS_CAP`] gate ids behind
    /// `sealed_but_relisted`, in poll order. Bounded so a pathological list
    /// cannot grow the report body; the count above stays exact.
    sealed_but_relisted_gate_ids: Vec<uuid::Uuid>,
    fetch_failed: bool,
}

/// Upper bound on `sealed_but_relisted_gate_ids` in one poll report (plan
/// `2026-10-09-a-re-listed-gate-continuation-is-silently-dropped-and-a-deferral-streak-has-no-clock` D2).
const SEALED_BUT_RELISTED_GATE_IDS_CAP: usize = 20;

impl PollRunCounts {
    /// The counts for a run whose pending-list pull failed before any row was
    /// listed: all zeros + the `fetch_failed` skip reason.
    fn fetch_failure() -> Self {
        Self {
            fetch_failed: true,
            ..Default::default()
        }
    }

    /// Fold one row's [`DispatchOutcome`] into the counts — the single place
    /// the poll loop's per-row accounting lives.
    fn record(&mut self, outcome: DispatchOutcome) {
        match outcome {
            DispatchOutcome::Dispatched => self.dispatched_n += 1,
            DispatchOutcome::AlreadyDispatched => self.already_dispatched += 1,
            DispatchOutcome::SealedButRelisted(gate_id) => {
                self.sealed_but_relisted += 1;
                if self.sealed_but_relisted_gate_ids.len() < SEALED_BUT_RELISTED_GATE_IDS_CAP {
                    self.sealed_but_relisted_gate_ids.push(gate_id);
                }
            }
            DispatchOutcome::NotAddressedToSelf => self.not_addressed_to_self += 1,
            DispatchOutcome::Denied => self.spawn_authorization_denied += 1,
        }
    }
}

/// Wire body for `POST /coord/agents/continuation-poll-report`.
#[derive(Debug, Serialize)]
struct ContinuationPollReportBody {
    device_id: uuid::Uuid,
    listed_n: usize,
    dispatched_n: usize,
    skipped_n: usize,
    /// Count-only histogram: coord's `sanitize_skip_reasons` coerces every
    /// value to an integer, so ids can never ride here.
    skip_reasons: std::collections::BTreeMap<&'static str, usize>,
    /// The gate ids behind `skip_reasons.sealed_but_relisted`, at most
    /// [`SEALED_BUT_RELISTED_GATE_IDS_CAP`]. Omitted when empty, so a report
    /// with no such row keeps its pre-existing wire shape; coord's request
    /// type does not deny unknown fields, so an older coord ignores it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    sealed_but_relisted_gate_ids: Vec<uuid::Uuid>,
}

impl ContinuationPollReportBody {
    fn new(device_id: uuid::Uuid, counts: PollRunCounts) -> Self {
        let mut skip_reasons = std::collections::BTreeMap::new();
        if counts.already_dispatched > 0 {
            skip_reasons.insert("already_dispatched", counts.already_dispatched);
        }
        if counts.not_addressed_to_self > 0 {
            skip_reasons.insert("not_addressed_to_self", counts.not_addressed_to_self);
        }
        if counts.sealed_but_relisted > 0 {
            skip_reasons.insert("sealed_but_relisted", counts.sealed_but_relisted);
        }
        if counts.spawn_authorization_denied > 0 {
            skip_reasons.insert(
                "spawn_authorization_denied",
                counts.spawn_authorization_denied,
            );
        }
        if counts.fetch_failed {
            skip_reasons.insert("fetch_failed", 1);
        }
        Self {
            device_id,
            listed_n: counts.listed_n,
            dispatched_n: counts.dispatched_n,
            skipped_n: counts.listed_n.saturating_sub(counts.dispatched_n),
            skip_reasons,
            sealed_but_relisted_gate_ids: counts.sealed_but_relisted_gate_ids,
        }
    }
}

/// POST the per-run poll self-report to coord
/// (`POST /coord/agents/continuation-poll-report`). Pure observability: lets
/// coord tell a live-but-empty poll apart from a dead poll loop, and surfaces
/// a runner that lists rows every tick but dispatches none (the permanent
/// dedupe-drop stall this plan fixes). **Best-effort, never affects
/// delivery**: a 404 (coord's route not deployed yet — parallel phase) is
/// `debug!`; any other non-2xx or transport error is one `warn!`.
async fn post_continuation_poll_report(device_id: uuid::Uuid, counts: PollRunCounts) {
    let Some(base) = connected_coord_base() else {
        return;
    };
    let url = format!("{base}/coord/agents/continuation-poll-report");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!("agent_runtime: poll-report: no shared coord client (continuing)");
        return;
    };
    let body = ContinuationPollReportBody::new(device_id, counts);
    // coord-tenant-scope(device): body is ContinuationPollReportBody::new(device_id, counts) (:2241); coord's poll-report row has no tenant column and the handler takes no auth extractor.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            debug!(
                "agent_runtime: poll self-report posted (listed={} dispatched={} skipped={})",
                body.listed_n, body.dispatched_n, body.skipped_n
            );
        }
        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
            debug!("agent_runtime: poll-report POST 404 (endpoint not deployed yet; continuing)");
        }
        Ok(resp) => {
            warn!(
                "agent_runtime: poll-report POST returned {} (continuing)",
                resp.status()
            );
        }
        Err(e) => warn!("agent_runtime: poll-report POST failed (continuing): {e:#}"),
    }
}

/// One row of coord's `GET /coord/agents/pending-unit-dispatches` response.
///
/// LOCKED wire contract (coded against exactly):
/// `{"pending": [{"dispatch_id", "payload": {…}, "dispatched_at"}], "total": N}`,
/// where `payload` is the EXACT work-unit spawn frame coord publishes on the WS
/// channel (the same `source:"gate_continuation"` shape [`GateContinuationPayload`]
/// parses). The sibling of [`PendingContinuation`] keyed on `dispatch_id` instead
/// of `gate_id`. Rows are dispatched-but-unconsumed.
#[derive(Debug, Clone, Deserialize)]
struct PendingUnitDispatch {
    dispatch_id: uuid::Uuid,
    payload: GateContinuationPayload,
    #[serde(default)]
    #[allow(dead_code)]
    dispatched_at: Option<String>,
    /// coord's spawn precedence stamped on the row ([`precedence`]); wins over
    /// the payload's own block in the pass's merge.
    #[serde(default, deserialize_with = "deserialize_lenient_precedence")]
    precedence: Option<Precedence>,
}

/// The envelope of coord's `GET /coord/agents/pending-unit-dispatches` response.
#[derive(Debug, Clone, Deserialize)]
struct PendingUnitDispatchesResponse {
    #[serde(default)]
    pending: Vec<PendingUnitDispatch>,
    #[serde(default)]
    #[allow(dead_code)]
    total: i64,
}

/// Pull coord's work-unit DAG dispatches that landed while this runner was
/// disconnected, for [`pending_list_pass`] to merge and replay. The sibling of
/// [`fetch_pending_continuations`] for the work-unit path, pulled in the SAME
/// pass.
///
/// `GET <coord_http_base>/coord/agents/pending-unit-dispatches?device_id=<uuid>`
/// returns the dispatched-but-unconsumed rows for this device. The pass stamps
/// each row's `dispatch_id` onto its payload ([`unit_dispatch_payload`]) and
/// routes it through [`dispatch_gate_continuation`] — exactly as the gate pull
/// stamps `gate_id`.
///
/// **Best-effort, warn-and-continue**: coord unreachable, a non-2xx status (incl.
/// a 404 if coord's endpoint is not deployed), or a parse error all
/// `warn!`/`debug!` once and answer an empty list — the live WS subscription
/// proceeds regardless (a missed poll is retried on the next pass; at-least-once
/// is preserved).
async fn fetch_pending_unit_dispatches(device_id: uuid::Uuid) -> Vec<PendingUnitDispatch> {
    let Some(base) = connected_coord_base() else {
        return Vec::new();
    };
    let url = format!("{base}/coord/agents/pending-unit-dispatches?device_id={device_id}");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!("agent_runtime: pending-unit-dispatches: no shared coord client");
        return Vec::new();
    };
    // The same bound as the gate-continuation pull, body included. The former
    // 5 s bound failed this pull 29 times on merytshost on 2026-11-02 (27
    // `GET failed`, 2 `error decoding response body`), on the same slow link.
    let body: PendingUnitDispatchesResponse =
        match fetch_pending_list(client, &url, PENDING_LIST_FETCH_TIMEOUT).await {
            Ok(b) => b,
            // A 404 is expected until coord's Phase 2 endpoint is deployed — log at
            // debug for that, warn for anything else.
            Err(PendingListFetchError::Status(reqwest::StatusCode::NOT_FOUND)) => {
                debug!(
                    "agent_runtime: pending-unit-dispatches GET 404 (endpoint not deployed \
                     yet; continuing)"
                );
                return Vec::new();
            }
            Err(why) => {
                warn!("agent_runtime: pending-unit-dispatches {why} (continuing)");
                return Vec::new();
            }
        };
    if body.pending.is_empty() {
        debug!(
            "agent_runtime: pending-unit-dispatches poll: none pending for device_id={device_id}"
        );
    } else {
        info!(
            "agent_runtime: pending-unit-dispatches poll: {} pending for device_id={device_id} — \
             replaying",
            body.pending.len()
        );
    }
    body.pending
}

/// One `pending-unit-dispatches` row as the dispatcher takes it: the row's
/// `dispatch_id` is authoritative and is stamped onto the payload, so the
/// shared seam dedupes by `dispatch_id` and acks the unit consume route even
/// if coord omitted it inside `payload`. A unit dispatch has no gate-level
/// re-delivery counter, so it is keyed on its payload exactly like a WS frame.
fn unit_dispatch_payload(row: PendingUnitDispatch) -> GateContinuationPayload {
    let mut payload = row.payload;
    payload.dispatch_id = Some(row.dispatch_id);
    payload
}

/// POST the consume CLAIM (`{device_id}`, no outcome) for a dispatched gate
/// continuation and decode the response into a [`SpawnDecision`]. This is the
/// claim-BEFORE-spawn gate: it is AWAITED, and its result decides whether the
/// runner spawns.
///
/// - 200 → [`SpawnDecision::Spawn`].
/// - 409 `{"error":"cancelled", cancel_reason}` → [`SpawnDecision::SkipCancelled`].
/// - 409 `{"error":"superseded", winner_gate_id, …}` → [`SpawnDecision::SkipSuperseded`].
/// - 409 `{"error":"rerouted", target_device_id, …}` → [`SpawnDecision::SkipRerouted`].
/// - 409 `{"error":"already_consumed", consumed_by, …}` → [`SpawnDecision::SkipAlreadyConsumed`].
/// - 409 with any other string `error` (`expired`, …) →
///   [`SpawnDecision::SkipRefused`].
/// - 409 `{"error":"wrong_device", target_device_id}` → [`SpawnDecision::SkipWrongDevice`].
/// - 5s timeout / network failure / any other non-2xx →
///   [`SpawnDecision::SpawnDespiteClaimError`] (availability over consistency —
///   preserves the pre-restructure behavior; the in-process dedupe still guards).
///
/// No `coord_http_base` (legacy / no coord configured) → proceed: there is no
/// claim surface to consult, so the in-process dedupe is the only guard, as
/// before.
///
/// **Drain (plan `2026-09-13-drained-runner-never-reaches-idle`, Phase 3):**
/// every error arm — no coord base, no client, a failed POST, an unexpected
/// status — goes through [`apply_drain_to_claim_with_role`], so while the device is
/// drained or its drain state is unknown the "spawn anyway" becomes
/// [`SpawnDecision::DeferClaimErrorByDrain`], a leave-pending deferral.
async fn post_continuation_claim(gate_id: uuid::Uuid, device_id: uuid::Uuid) -> SpawnDecision {
    let decision = claim_before_spawn(gate_id, device_id).await;
    let (drain, role) = crate::coord_drain_state::current_with_role();
    apply_drain_to_claim_with_role(decision, &drain, role)
}

/// The claim request itself, before the drain is applied.
async fn claim_before_spawn(gate_id: uuid::Uuid, device_id: uuid::Uuid) -> SpawnDecision {
    let Some(base) = connected_coord_base() else {
        // No coord configured: there is no claim surface to consult, and a
        // runner with no coord URL is `NotEnrolled`, so no device drain can
        // apply either. Proceed quietly, as before — this is not a claim error.
        return SpawnDecision::Spawn;
    };
    let url = format!("{base}/coord/gates/{gate_id}/continuation-consumed");
    let Some(client) = crate::coord_http::coord_client() else {
        return SpawnDecision::SpawnDespiteClaimError {
            cause: "no shared coord client".to_string(),
            // Nothing was sent: there was nothing to send it with.
            claim_sent: ClaimSent::NotSent,
        };
    };
    let body = ContinuationConsumedBody::claim(device_id);
    send_continuation_claim(
        // coord-tenant-scope(device): only gate_id and device_id are in scope (:2390); the continuation-consumed ack is keyed gate_id+device_id, with no auth extractor and no tenant.
        crate::auth::attach_device_auth(client.post(&url))
            .timeout(Duration::from_secs(5))
            .json(&body),
    )
    .await
}

/// Send a built claim request and decode the answer. Split from
/// [`claim_before_spawn`] so the send-error classification ([`ClaimSent`]) is
/// driven by a test against a real local listener, not re-implemented.
async fn send_continuation_claim(request: reqwest::RequestBuilder) -> SpawnDecision {
    // Split so the URL this request was sent to is known when classifying a
    // send error (see `classify_claim_send_error` on redirects).
    let (client, built) = request.build_split();
    let built = match built {
        Ok(built) => built,
        // The request could not even be built: nothing was sent.
        Err(e) => {
            return SpawnDecision::SpawnDespiteClaimError {
                cause: format!("claim POST could not be built: {e:#}"),
                claim_sent: ClaimSent::NotSent,
            }
        }
    };
    let requested_url = built.url().clone();
    match client.execute(built).await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            // Body is needed only to distinguish the 409 cancelled / superseded /
            // rerouted / wrong_device shapes; read it unconditionally (small) and tolerate a read error.
            let text = resp.text().await.unwrap_or_default();
            decide_spawn(status, &text)
        }
        // The cause CHAIN with a `[timeout]` / `[connect]` tag: a bare `{e:#}`
        // on a reqwest error printed only "error sending request for url (…)",
        // which left the 2026-10-22 incident unable to say which fault it was.
        Err(e) => SpawnDecision::SpawnDespiteClaimError {
            cause: format!(
                "claim POST failed: {}",
                crate::session::coord_sync::transport_error(&e)
            ),
            claim_sent: classify_claim_send_error(e.is_connect(), e.url(), &requested_url),
        },
    }
}

/// Where a consume OUTCOME post goes: coord's base URL, the HTTP client, and
/// the durable store's install point. Production resolves one per post
/// ([`OutcomeDoor::live`]); the wiring tests build one over a fake coord.
struct OutcomeDoor<'a> {
    base: String,
    /// `None` = the runner has no shared coord client; the write-ahead copy is
    /// left for the drain, which has its own.
    client: Option<&'a reqwest::Client>,
    installer: &'a crate::session::continuation_outcome_outbox::Installer,
}

impl OutcomeDoor<'static> {
    /// The live door, or `None` when no coord is configured (nothing to post
    /// to and nothing to retry against).
    fn live() -> Option<Self> {
        Some(Self {
            base: connected_coord_base()?,
            client: crate::coord_http::coord_client(),
            installer: crate::session::continuation_outcome_outbox::installer(),
        })
    }
}

/// POST the consume OUTCOME (`{device_id, outcome, detail?, dispatched_at?}`)
/// after the spawn attempt resolves, or after the spawned session's PTY exits
/// without having reported. NEVER crashes the caller.
///
/// **Durable** (plan
/// `2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume`,
/// Phase 2). It is NOT safe to assume "coord already recorded the claim": on
/// the [`SpawnDecision::SpawnDespiteClaimError`] path this post is the ONLY
/// record of the consume, and the 2026-10-22 brownout saw hundreds of these
/// posts fail. So when `durable`, the record is written to the session outbox
/// (kind `gate_continuation_outcome`) BEFORE the one direct 5 s attempt; the
/// direct answer then ACKs it (a confirmed 2xx, or a 400/404/409/422 refusal)
/// or leaves it for the `coord_sync` drain, which retries until coord answers.
/// A gate with a record already pending is written behind it and not posted
/// directly, so the lane's order holds. All of that lives in
/// [`crate::session::continuation_outcome_outbox`]; `durable` is that module's
/// `durable_retry_applies` for this post.
///
/// **Verifies by read.** The route answers 200 for a REFUSED outcome write as
/// well as an accepted one — the consume ack is recorded either way, and only
/// the outcome claim may be declined by the transition rule. So the status code
/// is not the answer; `outcome_recorded` in the 200 body is, and this returns
/// the resulting [`OutcomeAck`] rather than reporting a success it did not
/// verify. Callers decide the log level: an echo that differs is EXPECTED on the
/// [`ContinuationOutcome::WorkUnreported`] fallback (the session reported first,
/// which is the intended sequencing) and surprising anywhere else.
async fn post_continuation_outcome(
    gate_id: uuid::Uuid,
    device_id: uuid::Uuid,
    outcome: ContinuationOutcome,
    detail: Option<String>,
    claude_code_session_id: Option<String>,
    dispatched_at: Option<String>,
    durable: bool,
) -> OutcomeAck {
    let Some(door) = OutcomeDoor::live() else {
        return OutcomeAck::NoVerdict;
    };
    post_continuation_outcome_via(
        &door,
        gate_id,
        device_id,
        outcome,
        detail,
        claude_code_session_id,
        dispatched_at,
        durable,
    )
    .await
}

/// [`post_continuation_outcome`] through an explicit [`OutcomeDoor`] — the
/// seam the wiring tests drive.
#[allow(clippy::too_many_arguments)]
async fn post_continuation_outcome_via(
    door: &OutcomeDoor<'_>,
    gate_id: uuid::Uuid,
    device_id: uuid::Uuid,
    outcome: ContinuationOutcome,
    detail: Option<String>,
    claude_code_session_id: Option<String>,
    dispatched_at: Option<String>,
    durable: bool,
) -> OutcomeAck {
    use crate::session::continuation_outcome_outbox as outbox;
    let token = outcome.wire();
    // Capped once, so the direct body and the queued row carry the same text
    // (a `spawn_failed` detail is an error chain; the row is trim-exempt).
    let detail = detail.map(outbox::bound_detail);
    let record = outbox::ContinuationOutcomeRecord {
        gate_id,
        device_id,
        outcome: token.to_string(),
        detail: detail.clone(),
        claude_code_session_id: claude_code_session_id.clone(),
        dispatched_at: dispatched_at.clone(),
    };
    // Write-ahead: on disk (or in the pre-install buffer) before the network.
    // `_hold` keeps the drain off this gate's lane until the direct attempt
    // below is settled (dropped at return), so the row is posted once at a time.
    let (written, _hold) = door.installer.write_ahead_held(&record, durable);
    if !written.posts_directly() {
        // Behind a pending record for this gate, or already pending: the
        // drain posts the lane in order.
        return OutcomeAck::NoVerdict;
    }
    let url = format!(
        "{}/coord/gates/{gate_id}/continuation-consumed",
        door.base.trim_end_matches('/')
    );
    let Some(client) = door.client else {
        outbox::handle_direct_failure(
            door.installer,
            &written,
            &outbox::DirectFailure::NoClient,
            &record,
        );
        return OutcomeAck::NoVerdict;
    };
    let body =
        ContinuationConsumedBody::outcome(device_id, outcome, detail, claude_code_session_id)
            .at_episode(dispatched_at);
    // coord-tenant-scope(device): ContinuationConsumedBody::outcome(device_id, ..); same device-keyed route — coord resolves the gate row from the path gate_id plus the verified claiming device, and the optional claude_code_session_id is a value it STAMPS onto that row, never a key it scopes or looks up by.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            // ACK the written-ahead copy only when coord confirmed the consume.
            outbox::handle_direct_answer(door.installer, &written, &record, status, &text);
            let ack = classify_outcome_ack(outcome, &text);
            debug!(
                "agent_runtime: continuation-outcome posted gate_id={gate_id} \
                 outcome={token} ack={ack:?}"
            );
            if let Some(sent) = body.claude_code_session_id.as_deref() {
                match classify_session_binding(&text) {
                    SessionBinding::Bound(verdict) => debug!(
                        "agent_runtime: continuation-outcome gate_id={gate_id} \
                         claude_code_session_id={sent} binding={verdict}"
                    ),
                    SessionBinding::NotBound(verdict) => warn!(
                        "agent_runtime: continuation-outcome gate_id={gate_id} \
                         claude_code_session_id={sent} NOT bound by coord: \
                         claude_code_session_binding={verdict:?}"
                    ),
                    // `info`, not `warn`: until coord's binding field ships
                    // (coord #2743) every post lands here, and that is expected.
                    SessionBinding::Unreported => info!(
                        "agent_runtime: continuation-outcome gate_id={gate_id} \
                         claude_code_session_id={sent} — coord's 200 carried no \
                         claude_code_session_binding; binding UNKNOWN (a coord predating \
                         the field ignores it)"
                    ),
                }
            }
            ack
        }
        // A non-2xx: coord's own answer is logged by the module, and the
        // written-ahead copy is dropped only on a content refusal.
        Ok(resp) => {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            outbox::handle_direct_failure(
                door.installer,
                &written,
                &outbox::DirectFailure::Status { status, body },
                &record,
            );
            OutcomeAck::NoVerdict
        }
        Err(e) => {
            outbox::handle_direct_failure(
                door.installer,
                &written,
                &outbox::DirectFailure::Transport(crate::session::coord_sync::transport_error(&e)),
                &record,
            );
            OutcomeAck::NoVerdict
        }
    }
}

/// What coord said it did with a `claude_code_session_id` the runner sent on an
/// outcome post — its `claude_code_session_binding` response field.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionBinding {
    /// `bound` / `already_bound`: the placeholder row carries the id.
    Bound(String),
    /// Any other verdict coord named (`no_placeholder`, `device_mismatch`,
    /// `claim_arm`, …) — the id did NOT land.
    NotBound(String),
    /// No such field (or not a string): coord did not say. UNKNOWN, never bound.
    Unreported,
}

/// Pure over coord's 200 body so every arm is unit-testable without coord.
fn classify_session_binding(body: &str) -> SessionBinding {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return SessionBinding::Unreported;
    };
    match v
        .get("claude_code_session_binding")
        .and_then(|b| b.as_str())
    {
        Some(b @ ("bound" | "already_bound")) => SessionBinding::Bound(b.to_string()),
        Some(other) => SessionBinding::NotBound(other.to_string()),
        None => SessionBinding::Unreported,
    }
}

/// Read coord's 200 body and say whether `posted` actually landed.
///
/// Pure over (`posted`, response body) so the refused / accepted / silent-coord
/// arms are unit-testable without a live coord. A body with no
/// `outcome_recorded` key, or a `null` one we cannot attribute, is
/// [`OutcomeAck::NoVerdict`] — UNKNOWN, never "recorded".
fn classify_outcome_ack(posted: ContinuationOutcome, body: &str) -> OutcomeAck {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return OutcomeAck::NoVerdict;
    };
    match v.get("outcome_recorded") {
        // A coord that does not send the field at all tells us nothing.
        None => OutcomeAck::NoVerdict,
        // An explicit null means the column stands UNSET — our write did not
        // land, and there is a concrete standing value to report ("nothing").
        Some(serde_json::Value::Null) => OutcomeAck::Superseded("<null>".to_string()),
        Some(serde_json::Value::String(recorded)) => {
            if posted.matches_recorded(recorded) {
                OutcomeAck::Recorded
            } else {
                OutcomeAck::Superseded(recorded.clone())
            }
        }
        // Any other JSON type is a contract we do not understand.
        Some(_) => OutcomeAck::NoVerdict,
    }
}

/// POST a SPAWN-RESOLUTION outcome (`spawned` / `spawn_failed`) and log a
/// refused write.
///
/// At spawn-resolution nothing should ever have written the column yet, so a
/// [`OutcomeAck::Superseded`] here is genuinely surprising — a duplicate
/// dispatch, a foreign device holding the claim, or (rarely) a session so
/// short-lived that the exit fallback beat this POST. Always `warn!`.
async fn post_spawn_outcome(
    gate_id: uuid::Uuid,
    device_id: uuid::Uuid,
    outcome: ContinuationOutcome,
    detail: Option<String>,
    // The pinned Claude session uuid — `Some` only on a `Spawned` outcome.
    claude_code_session_id: Option<String>,
    // The dispatch episode this run was claimed under (`None` = unknown).
    dispatched_at: Option<String>,
    // Whether coord CONFIRMED the consume claim (a 200). Decides whether a
    // failed `spawn_failed` earns a durable retry; `spawned` always does.
    claim_confirmed: bool,
) {
    // A failed spawn never reaches the PTY exit fallback, so the episode it
    // was remembered under for that fallback is forgotten here.
    if outcome == ContinuationOutcome::SpawnFailed {
        crate::session::continuation_outcome_outbox::take_episode(gate_id);
    }
    let Some(door) = OutcomeDoor::live() else {
        return;
    };
    post_spawn_outcome_via(
        &door,
        gate_id,
        device_id,
        outcome,
        detail,
        claude_code_session_id,
        dispatched_at,
        claim_confirmed,
    )
    .await;
}

/// [`post_spawn_outcome`] through an explicit [`OutcomeDoor`] — the seam the
/// wiring tests drive, so the `claim_confirmed` gate is covered.
#[allow(clippy::too_many_arguments)]
async fn post_spawn_outcome_via(
    door: &OutcomeDoor<'_>,
    gate_id: uuid::Uuid,
    device_id: uuid::Uuid,
    outcome: ContinuationOutcome,
    detail: Option<String>,
    claude_code_session_id: Option<String>,
    dispatched_at: Option<String>,
    claim_confirmed: bool,
) {
    let durable = crate::session::continuation_outcome_outbox::durable_retry_applies(
        outcome.wire(),
        claim_confirmed,
    );
    if let OutcomeAck::Superseded(standing) = post_continuation_outcome_via(
        door,
        gate_id,
        device_id,
        outcome,
        detail,
        claude_code_session_id,
        dispatched_at,
        durable,
    )
    .await
    {
        warn!(
            "agent_runtime: continuation-outcome gate_id={gate_id} REFUSED — posted {} but \
             continuation_consumed_outcome reads {standing:?}; the spawn outcome did NOT land",
            outcome.wire()
        );
    }
}

/// Minimum interval between deferred-stamp posts for the SAME gate id. The
/// backstop re-lists a deferred row every ~300s; without this limit a 2-day
/// load stall would post ~576 stamps per gate.
const CONTINUATION_DEFERRED_STAMP_INTERVAL: Duration = Duration::from_secs(3600);

/// Per-gate last-posted times for the deferred stamp (in-process rate limit).
fn deferred_stamp_last_post(
) -> &'static std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>> {
    static LAST: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<uuid::Uuid, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    LAST.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Decide-and-record: should a deferred stamp be posted for `gate_id` at
/// `now`? `true` at most once per [`CONTINUATION_DEFERRED_STAMP_INTERVAL`] per
/// gate (and records `now` as the last post when it says `true`). Takes `now`
/// as a parameter so the rate-limit window is unit-testable.
fn should_post_deferred_stamp(gate_id: uuid::Uuid, now: std::time::Instant) -> bool {
    let mut map = lock_recover(deferred_stamp_last_post(), "deferred_stamp_last_post");
    if let Some(last) = map.get(&gate_id) {
        if now.saturating_duration_since(*last) < CONTINUATION_DEFERRED_STAMP_INTERVAL {
            return false;
        }
    }
    // Opportunistic bound: entries older than the window can never suppress
    // again — drop them once the map is large so it can't grow unboundedly.
    if map.len() > 1024 {
        map.retain(|_, t| now.saturating_duration_since(*t) < CONTINUATION_DEFERRED_STAMP_INTERVAL);
    }
    map.insert(gate_id, now);
    true
}

/// Wire body for `POST /coord/gates/{gate_id}/continuation-deferred`.
#[derive(Debug, Clone, Serialize)]
struct ContinuationDeferredBody {
    device_id: uuid::Uuid,
    reason: String,
}

// ---------------------------------------------------------------------------
// The deferred-stamp `reason` vocabulary — the WIRE VALUES coord groups on
// ---------------------------------------------------------------------------

/// The `reason` a `duplicate_anchor` deferral stamps.
///
/// These four constructors exist so the stamp strings have exactly one author.
/// They are wire values: coord groups pending continuations by the `<class>`
/// prefix, so a reword here is a schema change at the far end, and a test that
/// merely *mirrored* the `format!` at each arm would pin nothing (the previous
/// one mirrored a string that had already been inlined into a `warn!`, and so
/// pinned the wording of a log line while advertising itself as a wire
/// contract). Each arm below calls one of these; the test calls the same ones.
fn duplicate_anchor_stamp_reason(holder: &AnchorHolder, work_identity: Option<&str>) -> String {
    // The detail names WHICH work holds the anchor. A slot conflicts only on the
    // same identity, or when either side's identity is unknown, so the deferred
    // frame's own identity is the contested one. A frame from a coord that sends
    // none was deduped on the anchor alone, and the stamp says so rather than
    // letting the missing field read as "different work".
    let work = match work_identity {
        Some(id) => format!("work_identity={}", id.chars().take(12).collect::<String>()),
        None => "work_identity=none:anchor_only".to_string(),
    };
    match holder {
        AnchorHolder::Live(existing_terminal_id) => {
            format!("duplicate_anchor:{existing_terminal_id}:{work}")
        }
        // A reservation has no terminal id; the detail names the holder's
        // kind instead so the class parser still finds a non-empty detail.
        AnchorHolder::Reserved => format!("duplicate_anchor:reserved:{work}"),
    }
}

/// The `reason` a thread-pressure deferral stamps: the severity word and the
/// REAL numbers, so coord can group by class AND see what the machine was
/// carrying. `<observed>_over_<limit>` rather than a second colon-separated pair
/// because the class parser splits on the first colon and the severity is the
/// detail's own first field.
fn thread_pressure_stamp_reason(
    severity: &str,
    observation: &crate::resource_guard::GateObservation,
) -> String {
    format!(
        "thread_pressure:{severity}:{}_over_{}",
        observation.observed, observation.limit
    )
}

/// The `reason` a memory-pressure deferral stamps:
/// `commit_pressure:<severity>:<observed>_under_<limit>`, both in BYTES of free
/// commit (`MemAvailable` off Windows). `_under_` rather than the thread stamp's
/// `_over_`: free memory trips by falling BELOW its floor, and the stamp reads in
/// the direction of the comparison.
fn commit_pressure_stamp_reason(
    severity: &str,
    observation: &crate::resource_guard::GateObservation,
) -> String {
    format!(
        "commit_pressure:{severity}:{}_under_{}",
        observation.observed, observation.limit
    )
}

/// The stamp for a load deferral, lane-correct: the thread lane keeps
/// [`thread_pressure_stamp_reason`] (a wire class coord and the web already
/// group on), the memory lane stamps [`commit_pressure_stamp_reason`]. The lane
/// is read off the observation's METRIC, never re-derived from the severity.
///
/// `pub(crate)` so `pressure_stop` records the same grammar as a stop event's
/// `reason` rather than spelling it a second time.
pub(crate) fn load_pressure_stamp_reason(
    severity: &str,
    observation: &crate::resource_guard::GateObservation,
) -> String {
    match observation.metric {
        crate::resource_guard::LaneMetric::ThreadCount => {
            thread_pressure_stamp_reason(severity, observation)
        }
        crate::resource_guard::LaneMetric::FreeCommitBytes => {
            commit_pressure_stamp_reason(severity, observation)
        }
    }
}

/// When [`spawn_runtime`] started — the earliest instant a continuation can be
/// delivered. Anchors [`presentation_boot_grace`]. Unset (a unit test, or a
/// runner whose runtime never started) reads as age zero.
static CONTINUATION_RUNTIME_STARTED: std::sync::OnceLock<std::time::Instant> =
    std::sync::OnceLock::new();

/// How long after the continuation runtime starts a not-yet-ready Tauri
/// runtime is read as BOOTING (defer unclaimed) rather than ABSENT (a runner
/// with no webview runtime at all, which keeps the claim-then-`spawn_failed`
/// behaviour). `.setup()` completes within seconds of a start; the grace is
/// sized so a slow, loaded boot still lands inside it.
///
/// Twice the default backstop poll interval (300 s): a dispatch deferred at
/// boot is re-delivered by [`spawn_runtime_ready_catch_up`] the moment setup
/// completes, and failing that by the backstop poll, whose first tick fires at
/// one interval — so the grace must outlast that tick with room to spare, or a
/// slow setup would flip `Booting` to `Absent` exactly at the re-delivery.
const PRESENTATION_BOOT_GRACE_FLOOR: std::time::Duration = std::time::Duration::from_secs(600);

/// The effective boot grace: [`PRESENTATION_BOOT_GRACE_FLOOR`], or twice the
/// configured backstop interval when `RUNNER_CONTINUATION_BACKSTOP_POLL_SECS`
/// raises it — so the grace always outlasts the backstop's first tick.
fn presentation_boot_grace() -> std::time::Duration {
    boot_grace_for_backstop(continuation_backstop_poll_secs())
}

/// Pure core of [`presentation_boot_grace`].
///
/// Capped at [`PRESENTATION_BOOT_GRACE_CEILING`]: a headless runner defers
/// terminal continuations unclaimed for the whole grace, so an absurd backstop
/// override must not stretch that indefinitely.
fn boot_grace_for_backstop(backstop_secs: u64) -> std::time::Duration {
    PRESENTATION_BOOT_GRACE_FLOOR
        .max(std::time::Duration::from_secs(
            backstop_secs.saturating_mul(2),
        ))
        .min(PRESENTATION_BOOT_GRACE_CEILING)
}

/// Upper bound on [`presentation_boot_grace`].
const PRESENTATION_BOOT_GRACE_CEILING: std::time::Duration = std::time::Duration::from_secs(3600);

/// Whether the runtime a continuation's presentation needs is in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PresentationRuntime {
    /// Proceed to the guards and the claim.
    Ready,
    /// The Tauri runtime is still coming up: defer UNCLAIMED so the row stays
    /// pending on coord and is re-delivered once setup has run.
    Booting,
    /// No Tauri runtime long past boot — proceed exactly as before, so the
    /// terminal path records the honest `spawn_failed`.
    Absent,
}

/// Pure verdict for [`PresentationRuntime`] (plan
/// `2026-09-17-a-gate-continuation-delivered-before-the-runner-finishes-booting-is-consumed-as-spawn-failed-and-never-retried`,
/// Phase 1).
///
/// The measured defect: `spawn_runtime` starts before `.setup()` stores the
/// `AppHandle` and manages `SessionRegistry`, so a boot delivers the pending
/// backlog into a runtime that cannot open a terminal. Each dispatch used to
/// CLAIM its gate and then post `spawn_failed: no Tauri AppHandle …`, and a
/// claimed continuation is never re-driven — ~186 continuations on one box
/// across five boots. Only the terminal presentation reaches Tauri state;
/// the headless one spawns a child process and needs none.
fn presentation_runtime_verdict(
    presentation: &Presentation,
    runtime_ready: bool,
    runtime_age: std::time::Duration,
    grace: std::time::Duration,
) -> PresentationRuntime {
    match presentation {
        Presentation::Headless => PresentationRuntime::Ready,
        Presentation::Terminal if runtime_ready => PresentationRuntime::Ready,
        Presentation::Terminal if runtime_age < grace => PresentationRuntime::Booting,
        Presentation::Terminal => PresentationRuntime::Absent,
    }
}

/// The age of the continuation runtime, zero when it was never anchored.
fn continuation_runtime_age() -> std::time::Duration {
    CONTINUATION_RUNTIME_STARTED
        .get()
        .map(|t| t.elapsed())
        .unwrap_or_default()
}

/// How many catch-up polls [`spawn_runtime_ready_catch_up`] runs once ready.
const RUNTIME_READY_CATCH_UP_POLLS: u32 = 3;

/// Spacing between those catch-up polls.
const RUNTIME_READY_CATCH_UP_SPACING: Duration = Duration::from_secs(10);

/// Re-poll pending continuations the moment the Tauri runtime becomes ready.
///
/// A boot deferral (see [`presentation_runtime_verdict`]) leaves the row
/// pending on coord, but nothing else re-delivers it promptly: coord's stall
/// watcher re-dispatches only rows younger than its alert threshold (a boot
/// backlog is mostly older), and the backstop poll skips its immediate tick.
/// So this task waits for [`crate::tauri_app_handle::runtime_ready`], then runs
/// a short run of catch-up polls. It gives up at [`presentation_boot_grace`] — past that a
/// dispatch is no longer deferred, so there is nothing to catch up — and then
/// parks, because the supervisor restarts a task that returns.
fn spawn_runtime_ready_catch_up(device_id: uuid::Uuid) {
    spawn_supervised_delivery("continuation-runtime-ready-catch-up", move || async move {
        let grace = presentation_boot_grace();
        while !crate::tauri_app_handle::runtime_ready() && continuation_runtime_age() < grace {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if crate::tauri_app_handle::runtime_ready() {
            info!(
                "agent_runtime: presentation runtime ready {}s after start — catch-up polls \
                 for continuations deferred while booting",
                continuation_runtime_age().as_secs()
            );
            // Several polls, not one: a dispatch that read "not ready" just
            // before setup finished can still hold its in-process claim when
            // the first poll lands (that poll then skips it as already
            // dispatched), and a single GET can fail on a box still busy
            // booting. Unit dispatches are deferred by the same verdict.
            //
            // Each through the coalescer, waiting (bounded) for the pass it asked
            // for before the spacing starts, so these stay several distinct
            // passes even when the on-connect replay is running at the same time.
            for attempt in 0..RUNTIME_READY_CATCH_UP_POLLS {
                if attempt > 0 {
                    tokio::time::sleep(RUNTIME_READY_CATCH_UP_SPACING).await;
                }
                request_pending_replay(
                    device_id,
                    ReplayTrigger::RuntimeReady,
                    &tokio::runtime::Handle::current(),
                );
                let _ = tokio::time::timeout(REPLAY_WEDGED_AFTER, PENDING_REPLAY.idle()).await;
            }
        }
        std::future::pending::<()>().await;
    });
}

/// The `reason` a coord-device-drain deferral stamps: `device_drain:drained` or
/// `device_drain:unknown` (the `<class>:<detail>` grammar), so coord can tell a
/// drained runner's pending rows from a registry refusal or a full cap.
fn drain_stamp_reason(class: crate::coord_drain_state::DeferClass) -> String {
    format!("device_drain:{}", class.label())
}

/// The stamp for an authorization that did not allow the spawn: the drain's
/// own class for a drain deferral, the registry's otherwise.
fn authorization_deferral_stamp_reason(
    authz: &crate::agent_authorization::SpawnDecision,
) -> String {
    if let Some(class) = authz.drain_class() {
        drain_stamp_reason(class)
    } else {
        spawn_authorization_stamp_reason(authz.label())
    }
}

/// The `reason` an agent-registry refusal stamps, from
/// [`crate::agent_authorization::SpawnDecision::label`].
///
/// **The one class delimited by `_`, not `:`** — `spawn_authorization_deny`,
/// `spawn_authorization_degrade_to_inline`, and so on. It predates the
/// `<class>:<detail>` grammar the other three follow, coord already groups on
/// the value as it stands, and renaming it would strand every stamp already
/// written. Documented as the exception rather than quietly "fixed", because a
/// grammar with an undocumented exception is worse than one with a documented
/// one.
fn spawn_authorization_stamp_reason(label: &str) -> String {
    format!("spawn_authorization_{label}")
}

/// POST the NON-CONSUMING deferred stamp for a locally-skipped continuation
/// (`POST /coord/gates/{gate_id}/continuation-deferred`, body
/// `{device_id, reason}`).
///
/// The COMPLETE `reason` vocabulary, which is what coord-side grouping keys on
/// (each with its constructor above — do not spell one inline):
///
/// | reason | stamped by | constructor |
/// |---|---|---|
/// | `duplicate_anchor:<terminal_id>:work_identity=<first 12 hex or none:anchor_only>` \| `duplicate_anchor:reserved:work_identity=...` | a live session already owns the anchor \| a permit holder has reserved it (an in-flight dispatch, or a session mid-account-migration) | [`duplicate_anchor_stamp_reason`] |
/// | `thread_pressure:<severity>:<observed>_over_<limit>` | the machine is out of OS threads (`severity` = `warn` \| `critical`) | [`thread_pressure_stamp_reason`] |
/// | `commit_pressure:<severity>:<observed>_under_<limit>` | the machine is short of free memory (bytes of free commit; `MemAvailable` off Windows) | [`commit_pressure_stamp_reason`] |
/// | `claude_cli_unavailable:<enoent\|eacces\|not_on_path\|errno_N>` | the `claude` CLI this continuation would exec is not launchable — before the claim, or at the seam after a claim that never reached coord | [`claude_cli_unavailable_stamp_reason`] |
/// | `device_drain:<class>` | coord holds this device drained | [`drain_stamp_reason`] |
/// | `spawn_authorization_<label>` | the agent registry refused the spawn | [`spawn_authorization_stamp_reason`] |
///
/// All but the last follow `<class>:<detail>`; `spawn_authorization_` is
/// delimited by `_` and predates the grammar — see
/// [`spawn_authorization_stamp_reason`].
///
/// **Retired:** `at_cap:<cap>`, the fixed count cap's stamp, is no longer
/// written by this build (see [`RETIRED_CONTINUATION_SESSION_CAP_ENV`]). Older
/// runner builds still write it until rebuilt, and historical rows carry it, so
/// consumers keep reading it.
///
/// This replaces the old cap arm's `report_spawn_failed` lifecycle post,
/// which polluted the agent-lifecycle channel with fake spawn failures for
/// rows that were merely deferred. The stamp leaves the gate's continuation
/// lifecycle untouched (still pending, still re-deliverable) — it only gives
/// coord an honest, queryable "a runner saw this and deferred it" signal.
/// Rate-limited per gate via [`should_post_deferred_stamp`] (once per hour).
/// **Best-effort, but loud on loss**: a non-2xx or transport error is one
/// `warn!` and we move on. A lost stamp is not cosmetic — coord's deferral
/// escalation reads these stamps, so a silently failing post makes a stuck row
/// look like one that was deferred once and is quietly waiting (plan
/// `2026-10-09-a-re-listed-gate-continuation-is-silently-dropped-and-a-deferral-streak-has-no-clock`
/// Phase 2). The success path stays `debug!`.
async fn post_continuation_deferred(gate_id: uuid::Uuid, device_id: uuid::Uuid, reason: String) {
    let Some(base) = connected_coord_base() else {
        return;
    };
    let url = format!("{base}/coord/gates/{gate_id}/continuation-deferred");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!(
            "agent_runtime: continuation-deferred: no shared coord client \
             gate_id={gate_id} — the deferral stamp did NOT land (continuing)"
        );
        return;
    };
    let body = ContinuationDeferredBody { device_id, reason };
    // coord-tenant-scope(device): ContinuationDeferredBody{device_id, reason} (:2529); same unauthenticated device-keyed posture, no tenant column.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            debug!(
                "agent_runtime: continuation-deferred posted gate_id={gate_id} reason={}",
                body.reason
            );
        }
        Ok(resp) => {
            warn!(
                "agent_runtime: continuation-deferred POST gate_id={gate_id} returned {} — \
                 the deferral stamp did NOT land (reason={}; continuing)",
                resp.status(),
                body.reason
            );
        }
        Err(e) => warn!(
            "agent_runtime: continuation-deferred POST gate_id={gate_id} failed — the \
             deferral stamp did NOT land (reason={}; continuing): {e:#}",
            body.reason
        ),
    }
}

/// Body for `POST /coord/agents/unit-dispatches/{dispatch_id}/consumed`.
///
/// The work-unit consume contract is simpler than the gate's claim-then-outcome:
/// a single idempotent ack carrying only the runner's `device_id` (the read was
/// narrowed by `device_id` on the pull, so the consume re-asserts ownership).
/// Coord responds `{dispatch_id, consumed:true}` and a second consume is a no-op
/// success (`consumed_at` set once).
#[derive(Debug, Clone, Serialize)]
struct UnitDispatchConsumedBody {
    device_id: uuid::Uuid,
}

/// POST the work-unit dispatch consume ack
/// (`POST /coord/agents/unit-dispatches/{dispatch_id}/consumed` body
/// `{device_id}`) AFTER a unit continuation has been handled (spawned). The
/// sibling of [`post_continuation_outcome`] for the unit path: best-effort, 5s
/// timeout, a failure `warn!`s once and is swallowed (coord keeps the row
/// un-consumed and re-lists it on the next reconnect — at-least-once, never
/// crashes the caller). Idempotent on coord's side.
///
/// No `coord_http_base` (legacy / coord not configured) → no-op: there is no
/// consume surface to ack against (the unit pull also can't have happened).
async fn post_unit_dispatch_consumed(dispatch_id: uuid::Uuid, device_id: uuid::Uuid) {
    let Some(base) = connected_coord_base() else {
        return;
    };
    let url = format!("{base}/coord/agents/unit-dispatches/{dispatch_id}/consumed");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!(
            "agent_runtime: unit-dispatch consume: no shared coord client \
             dispatch_id={dispatch_id}"
        );
        return;
    };
    let body = UnitDispatchConsumedBody { device_id };
    // coord-tenant-scope(device): UnitDispatchConsumedBody{device_id} (:2590); coord marks the dispatch consumed by dispatch_id alone -- no tenant, no auth extractor.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            debug!("agent_runtime: unit-dispatch consume posted dispatch_id={dispatch_id}");
        }
        Ok(resp) => {
            warn!(
                "agent_runtime: unit-dispatch consume POST dispatch_id={dispatch_id} returned {} \
                 (continuing)",
                resp.status()
            );
        }
        Err(e) => warn!(
            "agent_runtime: unit-dispatch consume POST dispatch_id={dispatch_id} failed \
             (continuing): {e:#}"
        ),
    }
}

/// First line of an error message (for the `spawn_failed` outcome `detail`).
fn first_line(msg: &str) -> String {
    msg.lines().next().unwrap_or("").trim().to_string()
}

/// The shared tail of EVERY unclaimed deferral in
/// [`run_gate_continuation_inner`]: stamp coord with a non-consuming reason,
/// then release the in-process dedupe claim. Callers: the step-1 local guards,
/// the drain deferral of an errored claim, the pre-claim spawn-readiness check
/// ([`claim_if_spawn_ready`]), and the step-4 seam refusal after a claim that
/// provably never reached coord ([`settle_failed_gate_spawn`]).
///
/// One helper rather than three copies of the same eight lines, because the two
/// invariants it encodes are the ones the 2026-07 delivery-stall incident was
/// caused by getting wrong, and an invariant maintained in three places is
/// maintained in two.
///
/// ## Deliberately NO continuation claim/outcome here (contract item 4)
///
/// Every caller acts on a row coord has NOT recorded as claimed — a LOCAL guard
/// that fires before step 2's consume claim, or (step 4, D5) a claim whose POST
/// provably never left this host — so none of them may burn a coord-side claim
/// on a dispatch that did not run. The row stays pending on coord — uncancelled, unconsumed, and
/// therefore re-listable — so it can be re-delivered once the local condition
/// clears (the anchor's session exits, threads free up, a cap slot opens), or be
/// cancelled by the operator / takeover path.
///
/// The old `report_spawn_failed` lifecycle post is GONE and must not come back:
/// it polluted the agent-lifecycle channel with fake spawn failures for rows
/// that were merely deferred. The honest signal is the NON-CONSUMING
/// `continuation-deferred` stamp, rate-limited hourly per gate
/// ([`should_post_deferred_stamp`]); without it coord sees a pending row with a
/// null reason, which is the exact shape that stranded 51 continuations for two
/// days. The route is best-effort — it may 404 against an older coord.
///
/// ## CRITICAL: the release is the delivery-stall root fix
///
/// The dispatcher claimed this id BEFORE the guard ran. Without the release a
/// deferral is PERMANENT: the backstop re-lists the row every tick and the
/// in-process dedupe check drops it forever. That is not a theory — it is the
/// measured failure (the primary's 9 boot-drained slots plus
/// `QONTINUI_CONTINUATION_SESSION_CAP=9` stranded 51 continuations over 2 days).
/// It applies verbatim to the thread-pressure deferral, which is why that arm
/// routes through here rather than growing its own tail.
///
/// `reason` is the machine-matchable stamp string, built by one of the
/// constructors in [`post_continuation_deferred`]'s table — never spelled
/// inline. All follow `<class>:<detail>` (`duplicate_anchor:<tid>:work_identity=...`,
/// `thread_pressure:<severity>:<observed>_over_<limit>`,
/// `commit_pressure:<severity>:<observed>_under_<limit>`,
/// `claude_cli_unavailable:<kind>`, `device_drain:<class>`)
/// except `spawn_authorization_<label>`, which predates the grammar. Callers log their own
/// human-readable line first, at the severity their verdict deserves.
async fn defer_continuation_unclaimed(
    consume_target: ConsumeTarget,
    device_id: uuid::Uuid,
    reason: String,
) {
    if let ConsumeTarget::Gate(gate_id, _) = consume_target {
        if should_post_deferred_stamp(gate_id, std::time::Instant::now()) {
            post_continuation_deferred(gate_id, device_id, reason).await;
        }
    }
    release_local_dispatch_claim(consume_target);
}

// =============================================================================
// Spawn readiness before the claim, and seam refusals after an unsent one
// (plan `2026-09-30-a-gate-continuation-is-claimed-before-the-resource-guard-and-the-claude-cli-check`)
// =============================================================================

/// Why the `claude` CLI a continuation would exec is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliFault {
    /// Nothing on the runner's PATH resolved (unix only — a bare name there
    /// means no real CLI was found; the shim dirs and npm's placeholder stub
    /// are skipped by [`resolve_claude_bin`]).
    #[cfg_attr(not(unix), allow(dead_code))]
    NotOnPath,
    /// The resolved absolute path failed the exec seam's predicate.
    Exec(crate::terminal::pane_io::ExecFault),
}

/// The stamp for an unavailable `claude` CLI:
/// `claude_cli_unavailable:<enoent|eacces|not_on_path|errno_N>` — the same
/// head ([`crate::claude_cli_spawn::CLI_UNAVAILABLE_HEAD`]) an exhausted
/// headless spawn retry reports, so the runner has one word for it.
fn claude_cli_unavailable_stamp_reason(fault: CliFault) -> String {
    let detail = match fault {
        CliFault::NotOnPath => "not_on_path".to_string(),
        CliFault::Exec(exec) => exec.wire(),
    };
    format!("{}{detail}", crate::claude_cli_spawn::CLI_UNAVAILABLE_HEAD)
}

/// Whether the `claude` binary a continuation will exec is launchable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliReadiness {
    /// The resolved absolute path passes the exec seam's predicate.
    Ready,
    /// The resolved absolute path fails it (`ENOENT` / `EACCES` / …).
    Unlaunchable(crate::terminal::pane_io::ExecFault),
    /// [`resolve_claude_bin`] fell back to a bare name. Unix defers on this;
    /// Windows proceeds (the npm-only install shape `resolve_claude_bin`
    /// documents as deliberately falling through — UNKNOWN fails open there).
    Unresolved,
}

/// PURE over the injected exec predicate: is `resolved` launchable?
///
/// Production passes [`crate::terminal::pane_io::probe_launchable`] — the
/// predicate the PTY seam itself applies — over the SAME string the spawn will
/// exec, so the probe and the spawn name one file by construction.
fn claude_cli_readiness(
    resolved: &str,
    probe: &dyn Fn(&std::path::Path) -> Result<(), crate::terminal::pane_io::ExecFault>,
) -> CliReadiness {
    let path = std::path::Path::new(resolved);
    if !path.is_absolute() {
        return CliReadiness::Unresolved;
    }
    match probe(path) {
        Ok(()) => CliReadiness::Ready,
        Err(fault) => CliReadiness::Unlaunchable(fault),
    }
}

/// The `claude` a presentation will exec, and its readiness — PURE over the
/// two strings the resolvers produced, so both arms are unit-testable.
///
/// - **Terminal:** the PTY execs `resolved` itself (an absolute path goes
///   through `access(X_OK)` in `portable-pty`), so that is what is probed.
/// - **Headless:** [`spawn_claude_child`] execs `launchable` —
///   [`launchable_or_bare`] of `resolved`, which answers the bare name for a
///   resolved file that is not executable, so `execvp` keeps searching PATH.
///   When that happened the exec's outcome is decided by a PATH search this
///   probe cannot replicate, so the CLI is not judged ([`CliReadiness::Ready`],
///   i.e. no deferral — the seam still refuses if nothing launches). A bare
///   `resolved` (nothing found at all) is still [`CliReadiness::Unresolved`].
fn presentation_claude_bin(
    presentation: &Presentation,
    resolved: &str,
    launchable: &str,
    probe: &dyn Fn(&std::path::Path) -> Result<(), crate::terminal::pane_io::ExecFault>,
) -> (String, CliReadiness) {
    match presentation {
        Presentation::Terminal => (resolved.to_string(), claude_cli_readiness(resolved, probe)),
        Presentation::Headless => {
            let fell_back = std::path::Path::new(resolved).is_absolute()
                && !std::path::Path::new(launchable).is_absolute();
            let cli = if fell_back {
                CliReadiness::Ready
            } else {
                claude_cli_readiness(launchable, probe)
            };
            (launchable.to_string(), cli)
        }
    }
}

/// The CLI half of the pre-claim readiness, given the continuation's
/// requested `harness`. A continuation that names ANY harness never execs
/// `claude` on this path: an `{"acp": id}` one runs its ACP agent, and an
/// unreadable one is refused by the harness resolution right after the claim.
/// Judging the `claude` CLI for either would defer work that does not need it
/// — re-listed and deferred again on every poll while `claude` is missing.
fn cli_readiness_for_harness(
    harness: Option<&HarnessRequest>,
    claude_cli: CliReadiness,
) -> CliReadiness {
    match harness {
        None => claude_cli,
        Some(_) => CliReadiness::Ready,
    }
}

/// The two local conditions the spawn seam refuses on, read immediately
/// before the consume claim.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpawnReadiness {
    /// The seam's own composed load verdict
    /// ([`crate::resource_guard::probe_for_spawn`] in production).
    resource: crate::resource_guard::SpawnGate,
    /// The resolved CLI's launchability ([`claude_cli_readiness`]).
    cli: CliReadiness,
}

/// A readiness failure: the stamp coord groups on, and the sentence the log
/// carries.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadinessDeferral {
    stamp: String,
    why: String,
}

/// PURE: does `readiness` defer this continuation? Load first (any tripped
/// severity defers — the queue doctrine on [`evaluate_continuation_guard`]),
/// then the CLI.
fn spawn_readiness_deferral(
    readiness: &SpawnReadiness,
    claude_bin: &str,
) -> Option<ReadinessDeferral> {
    if let Some((severity, observation)) = readiness.resource.tripped() {
        return Some(ReadinessDeferral {
            stamp: load_pressure_stamp_reason(severity, observation),
            why: observation.clause(severity),
        });
    }
    match readiness.cli {
        CliReadiness::Ready => None,
        CliReadiness::Unlaunchable(fault) => Some(ReadinessDeferral {
            stamp: claude_cli_unavailable_stamp_reason(CliFault::Exec(fault)),
            why: format!(
                "the claude CLI at {claude_bin} is not launchable ({})",
                fault.wire()
            ),
        }),
        CliReadiness::Unresolved => unresolved_cli_deferral(claude_bin),
    }
}

/// Unix: a bare name means no real CLI resolved on the runner's PATH — defer.
#[cfg(unix)]
fn unresolved_cli_deferral(claude_bin: &str) -> Option<ReadinessDeferral> {
    Some(ReadinessDeferral {
        stamp: claude_cli_unavailable_stamp_reason(CliFault::NotOnPath),
        why: format!("no claude CLI resolved on the runner's PATH (fell back to `{claude_bin}`)"),
    })
}

/// Windows: a bare name is the npm-only install shape — proceed unchanged.
#[cfg(not(unix))]
fn unresolved_cli_deferral(_claude_bin: &str) -> Option<ReadinessDeferral> {
    None
}

/// What [`claim_if_spawn_ready`] decided.
#[derive(Debug, PartialEq, Eq)]
enum PreClaim {
    /// Not ready: deferred UNCLAIMED — the stamp is posted and the local
    /// dispatch claim released. The caller returns without spawning.
    Deferred { stamp: String },
    /// Ready (or the legacy path, which is never checked). `decision` is
    /// coord's answer to the consume claim for a [`ConsumeTarget::Gate`], and
    /// `None` for the targets that post no claim.
    Ready { decision: Option<SpawnDecision> },
    /// This runner has begun to stop: nothing is claimed or stamped, and the
    /// local dispatch claim is released
    /// ([`stopping::leave_for_the_next_runner`]). The caller returns without
    /// spawning.
    Stopping,
}

/// The step-1b-to-step-2 transition of [`run_gate_continuation_inner`]: check
/// spawn readiness, and only then post the consume CLAIM.
///
/// Why here: a gate continuation that is claimed and then refused at the spawn
/// seam is recorded `spawn_failed` — the claim is what burns it (coord finding
/// `baf7fd74`). The two seam refusals (the resource guard, an unlaunchable
/// `claude`) are LOCAL conditions, so like every other local guard they are
/// checked BEFORE the claim and defer UNCLAIMED, stamped, through
/// [`defer_continuation_unclaimed`]. This is the latest point that is still
/// before the claim, so the check-to-claim gap is as small as it can be — it
/// narrows the race with the seam, it does not remove it (see
/// [`failed_spawn_disposition`] for the residual).
///
/// Skipped for [`ConsumeTarget::None`]: the legacy path has no re-delivery,
/// so a deferral there would be a silent drop.
///
/// The LAST look before the claim is whether this runner is stopping, and it
/// holds for every target: a claimed row is not delivered again, and a start
/// that begins now would end with the process.
///
/// `post_claim` is the claim poster and `defer_unclaimed` the deferral poster;
/// production passes [`post_continuation_claim`] and
/// [`defer_continuation_unclaimed`] in ONE statement, so a unit test drives
/// this fn — and counts both posters — rather than a re-implementation of it.
async fn claim_if_spawn_ready<C, Fut, D, DFut>(
    consume_target: ConsumeTarget,
    claude_bin: &str,
    readiness: SpawnReadiness,
    post_claim: C,
    defer_unclaimed: D,
) -> PreClaim
where
    C: FnOnce(uuid::Uuid) -> Fut,
    Fut: std::future::Future<Output = SpawnDecision>,
    D: FnOnce(String) -> DFut,
    DFut: std::future::Future<Output = ()>,
{
    if !matches!(consume_target, ConsumeTarget::None) {
        if let Some(deferral) = spawn_readiness_deferral(&readiness, claude_bin) {
            warn!(
                "agent_runtime: gate-continuation deferred before its claim: {} — row left \
                 pending, re-delivered once it clears (stamp={}, claude_bin={claude_bin}, \
                 consume_target={consume_target:?})",
                deferral.why, deferral.stamp
            );
            defer_unclaimed(deferral.stamp.clone()).await;
            return PreClaim::Deferred {
                stamp: deferral.stamp,
            };
        }
    }
    if stopping::runner_stopping() {
        stopping::leave_for_the_next_runner(consume_target);
        return PreClaim::Stopping;
    }
    let decision = match consume_target {
        ConsumeTarget::Gate(gate_id, _) => Some(post_claim(gate_id).await),
        ConsumeTarget::Dispatch(_) | ConsumeTarget::None => None,
    };
    PreClaim::Ready { decision }
}

/// A spawn-seam refusal an unattended continuation may RETRY, carried through
/// `anyhow` beside the seam's unchanged message and found with `downcast_ref`
/// — never by grepping the detail string, which is a wire value coord's
/// re-drive classifier reads and is not reworded.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SpawnRefusal {
    /// `admit_spawn`'s CRITICAL refusal at the PTY seam.
    ResourceGuard {
        severity: &'static str,
        observation: crate::resource_guard::GateObservation,
    },
    /// The `claude` binary failed the exec seam's predicate after the spawn
    /// failed: a PTY spawn of it, or a headless spawn of it.
    ClaudeCliUnlaunchable {
        path: String,
        fault: crate::terminal::pane_io::ExecFault,
    },
    /// This runner began to stop: the start was given up while it waited, or
    /// the stop ended its terminal before a turn was recorded
    /// ([`stopping::refusal`]).
    RunnerStopping,
}

impl std::fmt::Display for SpawnRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnRefusal::ResourceGuard {
                severity,
                observation,
            } => write!(
                f,
                "resource guard refusal: {}",
                observation.clause(severity)
            ),
            SpawnRefusal::ClaudeCliUnlaunchable { path, fault } => {
                write!(
                    f,
                    "claude CLI at {path} is not launchable ({})",
                    fault.wire()
                )
            }
            SpawnRefusal::RunnerStopping => f.write_str("this runner is stopping"),
        }
    }
}

impl std::error::Error for SpawnRefusal {}

impl SpawnRefusal {
    /// The typed refusal behind a PTY seam cause. A program failure counts
    /// only when the program IS the claude binary this spawn exec'd.
    fn from_seam_cause(
        cause: crate::terminal::spawn_refusal::SpawnSeamCause,
        claude_bin: &str,
    ) -> Option<Self> {
        use crate::terminal::spawn_refusal::SpawnSeamCause;
        match cause {
            SpawnSeamCause::ResourceGuard {
                severity,
                observation,
            } => Some(SpawnRefusal::ResourceGuard {
                severity,
                observation,
            }),
            SpawnSeamCause::ProgramUnlaunchable { program, fault } => (program == claude_bin)
                .then_some(SpawnRefusal::ClaudeCliUnlaunchable {
                    path: program,
                    fault,
                }),
        }
    }

    /// The deferred-stamp reason for this refusal (D3's vocabulary).
    fn stamp_reason(&self) -> String {
        match self {
            SpawnRefusal::ResourceGuard {
                severity,
                observation,
            } => load_pressure_stamp_reason(severity, observation),
            SpawnRefusal::ClaudeCliUnlaunchable { fault, .. } => {
                claude_cli_unavailable_stamp_reason(CliFault::Exec(*fault))
            }
            SpawnRefusal::RunnerStopping => stopping::RUNNER_STOPPING_STAMP.to_string(),
        }
    }
}

/// A spawn error carrying the seam's text and, when there is one, its typed
/// [`SpawnRefusal`]. Its `Display` is the text ALONE and it has no `source`,
/// so `{e}` and `{e:#}` both print exactly what the untyped error printed —
/// the `spawn_failed` detail, the scheduler's failure record and every log
/// line are unchanged. The refusal is read with `downcast_ref::<SeamError>`.
#[derive(Debug)]
struct SeamError {
    message: String,
    refusal: Option<SpawnRefusal>,
}

impl std::fmt::Display for SeamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SeamError {}

/// The spawn error an `Err` presentation returns (see [`SeamError`]).
fn seam_error(message: String, refusal: Option<SpawnRefusal>) -> anyhow::Error {
    anyhow::Error::new(SeamError { message, refusal })
}

/// The typed refusal a spawn error carries, if any.
fn spawn_refusal_of(error: &anyhow::Error) -> Option<&SpawnRefusal> {
    error
        .downcast_ref::<SeamError>()
        .and_then(|e| e.refusal.as_ref())
}

/// The error a failed PTY create of the continuation's `claude` returns: the
/// seam's text verbatim, with its typed cause mapped to a [`SpawnRefusal`]
/// when the cause concerns this spawn's own claude binary. The one
/// constructor [`run_continuation_terminal`] uses, so a test drives the same.
fn pty_spawn_error(
    message: String,
    cause: Option<crate::terminal::spawn_refusal::SpawnSeamCause>,
    claude_bin: &str,
) -> anyhow::Error {
    let refusal = cause.and_then(|cause| SpawnRefusal::from_seam_cause(cause, claude_bin));
    seam_error(message, refusal)
}

/// The error a failed headless `claude` spawn returns: the retry's own text
/// ([`crate::claude_cli_spawn::CliSpawnFailure::describe`]), with a
/// [`SpawnRefusal`] underneath when the binary itself fails the exec seam's
/// predicate (an absolute path only — `ENOENT` from a missing `workdir` must
/// not read as a missing CLI). The one constructor [`spawn_claude_child`]
/// uses, so a test drives the same.
fn headless_spawn_error(
    bin: &str,
    workdir: &str,
    failure: &crate::claude_cli_spawn::CliSpawnFailure,
) -> anyhow::Error {
    let refusal = crate::terminal::spawn_refusal::exec_failure_cause(
        Some(bin),
        &crate::terminal::pane_io::probe_launchable,
    )
    .and_then(|cause| SpawnRefusal::from_seam_cause(cause, bin));
    seam_error(failure.describe(bin, workdir), refusal)
}

/// What step 4 records for a gate continuation whose spawn failed.
#[derive(Debug, PartialEq, Eq)]
enum FailedSpawnDisposition {
    /// Defer UNCLAIMED with this stamp: the claim never reached coord and the
    /// seam refused for a retriable, local reason.
    DeferUnclaimed(String),
    /// Post `spawn_failed` as ever.
    PostSpawnFailed,
}

/// PURE: step 4's decision for a failed gate-continuation spawn (D5).
///
/// The measured population (finding `baf7fd74`) went stale AFTER the claim —
/// 24 s to ~10 min of post-claim work — so a pre-claim check alone catches
/// almost none of it. What those rows share is that their claim POST failed
/// before reaching coord (`error sending request`), took
/// `SpawnDespiteClaimError`, spawned, and met the seam's refusal; the burn was
/// the `spawn_failed` OUTCOME post, not the claim. So when the claim provably
/// never left this host ([`ClaimSent::NotSent`]) and the error carries a
/// [`SpawnRefusal`], the row is deferred unclaimed instead. Every other
/// combination — an accepted claim (`None`), a claim that may have landed
/// ([`ClaimSent::Unknown`]), or an unrelated failure — keeps today's
/// `spawn_failed`.
fn failed_spawn_disposition(
    errored_claim: Option<ClaimSent>,
    error: &anyhow::Error,
) -> FailedSpawnDisposition {
    if errored_claim != Some(ClaimSent::NotSent) {
        return FailedSpawnDisposition::PostSpawnFailed;
    }
    match spawn_refusal_of(error) {
        Some(refusal) => FailedSpawnDisposition::DeferUnclaimed(refusal.stamp_reason()),
        None => FailedSpawnDisposition::PostSpawnFailed,
    }
}

/// Step 4 for a gate continuation whose spawn FAILED: decide
/// ([`failed_spawn_disposition`]) and act, through the injected posters.
///
/// `post_spawn_failed(detail)` is the `spawn_failed` outcome poster and
/// `defer_unclaimed(stamp)` the unclaimed-deferral poster; production passes
/// [`post_spawn_outcome`] and [`defer_continuation_unclaimed`] in ONE
/// statement, so the wiring from disposition to poster is what the unit test
/// drives — not a re-implementation of a match arm. Returns the disposition
/// so the caller can report a deferral as `Ok` (it is not a failure).
///
/// On `DeferUnclaimed` the cleanup matches the pre-claim deferral's: the
/// worktree context and the anchor reservation were moved into the
/// presentation fn and handed back (the unspawned tree removed) on its `Err`,
/// so a re-delivery re-acquires both.
async fn settle_failed_gate_spawn<P, PFut, D, DFut>(
    gate_id: uuid::Uuid,
    errored_claim: Option<ClaimSent>,
    error: &anyhow::Error,
    post_spawn_failed: P,
    defer_unclaimed: D,
) -> FailedSpawnDisposition
where
    P: FnOnce(String) -> PFut,
    PFut: std::future::Future<Output = ()>,
    D: FnOnce(String) -> DFut,
    DFut: std::future::Future<Output = ()>,
{
    let disposition = failed_spawn_disposition(errored_claim, error);
    match &disposition {
        FailedSpawnDisposition::DeferUnclaimed(stamp) => {
            // D5: the claim never reached coord and the seam refused for a
            // retriable local reason, so the row is still pending and
            // unconsumed there — defer it UNCLAIMED rather than post the
            // `spawn_failed` that would burn it.
            warn!(
                "agent_runtime: gate-continuation refused at the spawn seam after a claim \
                 that never reached coord — deferring UNCLAIMED instead of posting \
                 spawn_failed, row left pending for re-delivery: {} (stamp={stamp}, \
                 gate_id={gate_id})",
                first_line(&error.to_string())
            );
            defer_unclaimed(stamp.clone()).await;
        }
        FailedSpawnDisposition::PostSpawnFailed => {
            post_spawn_failed(first_line(&error.to_string())).await;
        }
    }
    disposition
}

/// Record a CLAIMED gate's failed start with the posters production uses. ONE
/// wiring statement (D5) for every step after the claim: the decision and both
/// posters live in [`settle_failed_gate_spawn`], which the unit test drives.
/// `true`: the gate was deferred unclaimed, which is not a failure.
async fn record_failed_gate_start(
    gate_id: uuid::Uuid,
    consume_target: ConsumeTarget,
    device_id: uuid::Uuid,
    errored_claim: Option<ClaimSent>,
    error: &anyhow::Error,
    dispatched_at: Option<String>,
    claim_confirmed: bool,
) -> bool {
    let disposition = settle_failed_gate_spawn(
        gate_id,
        errored_claim,
        error,
        |detail| {
            post_spawn_outcome(
                gate_id,
                device_id,
                ContinuationOutcome::SpawnFailed,
                Some(detail),
                None,
                dispatched_at,
                claim_confirmed,
            )
        },
        |stamp| defer_continuation_unclaimed(consume_target, device_id, stamp),
    )
    .await;
    matches!(disposition, FailedSpawnDisposition::DeferUnclaimed(_))
}

/// Spawn the run task for a gate continuation WITHOUT the coord claim/outcome
/// handshake (the legacy no-`gate_id` path). Unlike the agent-spawn path, the
/// device-local resources (worktree, claim, JWT) are NOT supplied by coord —
/// they are acquired inside [`run_gate_continuation_inner`].
///
/// Reached only from [`dispatch_gate_continuation`]'s legacy branch (a coord
/// that omits `gate_id`): no `dispatched_gate_ids` dedupe-by-id, no claim, no
/// outcome. The #469 local guards still run inside the run fn.
fn spawn_gate_continuation_task(payload: GateContinuationPayload, device_id: uuid::Uuid) {
    info!(
        "agent_runtime: gate-continuation received (legacy, no gate_id) target_device_id={} \
         presentation={:?} repos={} anchor_key={:?}",
        payload.target_device_id,
        payload.presentation,
        payload.repos.len(),
        payload.anchor_key,
    );
    tokio::spawn(async move {
        if let Err(e) =
            run_gate_continuation_inner(payload, device_id, ConsumeTarget::None, None).await
        {
            error!("agent_runtime: run_gate_continuation (legacy) failed: {e:#}");
        }
    });
}

/// End-to-end run of one continuation (gate OR work-unit dispatch), with the
/// coord ack handshake selected by `consume_target`:
///
/// 0. `target_device_id` sanity check.
/// 1. Local guards (anchor_key dedup, then the memory and thread load lanes)
///    — run FIRST so a locally-rejected dispatch never burns a coord-side claim
///    (contract item 4), and so a machine already short of memory or threads
///    never pays a `git worktree add` before being told to wait.
/// 2. **CLAIM** ([`ConsumeTarget::Gate`] only): POST the consume CLAIM and AWAIT
///    it. `409 cancelled` → log INFO + SKIP the spawn entirely; network/other
///    error → WARN + PROCEED. The work-unit path has no claim-before-spawn (the
///    scheduler CAS is the dispatch authority), so this is skipped for it.
/// 3. Acquire a device-local worktree (+ claim heartbeat) and dispatch on
///    `presentation` (terminal / headless) to produce the REAL spawn result.
/// 4. **ACK** — [`ConsumeTarget::Gate`]: POST the typed `spawned`/`spawn_failed`
///    OUTCOME. [`ConsumeTarget::Dispatch`]: POST the idempotent unit consume only
///    on a SUCCESSFUL handle (a failed spawn stays un-consumed → re-listed next
///    reconnect). Both best-effort, 5s timeout.
///
/// [`ConsumeTarget::None`] is the legacy path: steps 2 and 4 are skipped.
///
/// `admission` is step 1's guard verdict when the caller already took it
/// ([`dispatch_gate_continuation`] takes it synchronously, in the pass's
/// precedence order, through [`admit_continuation`]); `None` takes it here.
async fn run_gate_continuation_inner(
    payload: GateContinuationPayload,
    device_id: uuid::Uuid,
    consume_target: ConsumeTarget,
    admission: Option<(ContinuationGuard, AnchorReservation)>,
) -> anyhow::Result<()> {
    info!(
        "agent_runtime: continuation dispatch target_device_id={} presentation={:?} \
         repos={} anchor_key={:?} consume_target={consume_target:?}",
        payload.target_device_id,
        payload.presentation,
        payload.repos.len(),
        payload.anchor_key,
    );

    // Defensive: coord's WS pattern filter is device-scoped, but a frame that
    // somehow targets another device must not run here.
    if payload.target_device_id != device_id {
        debug!(
            "agent_runtime: gate-continuation target_device_id={} != local {device_id}; ignoring",
            payload.target_device_id
        );
        // Local skip, row left pending on coord → release the in-process claim
        // (invariant: claimed only while in-flight or after the consume claim).
        release_local_dispatch_claim(consume_target);
        return Ok(());
    }

    // Step 0b: is the runtime this presentation needs in place yet? A terminal
    // continuation delivered while `.setup()` is still running (the boot replay
    // of the pending backlog) is deferred UNCLAIMED — like every local guard
    // below, it must not burn a coord-side claim, because a claimed
    // continuation whose spawn then fails is never re-driven. Placed before the
    // guards so anchor dedupe runs against the real terminal registry once it
    // exists. `Absent` (no runtime long past boot) proceeds unchanged.
    //
    // A delivery through `dispatch_gate_continuation` has already read this
    // predicate (and Step 0's) in `admit_continuation_in_order`, and took no
    // admission when either holds; the check here is still the one that
    // defers, so the row is left pending exactly as before.
    if continuation_runtime_booting(&payload.presentation, consume_target) {
        let runtime_age = continuation_runtime_age();
        // Log-only, deliberately NO `continuation-deferred` stamp: that stamp is
        // rate-limited to one per gate per hour (`should_post_deferred_stamp`),
        // so a boot-minute stamp would mask the next real reason (a
        // `thread_pressure:` or `commit_pressure:` deferral) for an hour. This condition
        // clears in seconds and re-delivers itself. The legacy no-`gate_id`
        // path (`ConsumeTarget::None`) is excluded above: it has no re-delivery,
        // so a deferral there would be a silent drop.
        warn!(
            "agent_runtime: gate-continuation deferred: presentation runtime still booting \
             ({}s after the continuation runtime started) — re-delivered once setup completes \
             (anchor_key={:?})",
            runtime_age.as_secs(),
            payload.anchor_key
        );
        release_local_dispatch_claim(consume_target);
        return Ok(());
    }

    // Step 1: the local guards (P3 anchor_key dedup + the memory and thread
    // load lanes) BEFORE any coord claim or worktree acquire — a dispatch a
    // local guard would reject must NOT burn a coord-side claim (contract item
    // 4), and must not leave a directory behind either: `resource_guard`'s
    // `precheck_spawn` gives the same argument for the same placement, since a
    // refusal issued after `git worktree add` plus a coord claim leaks one of
    // each on EVERY refusal — and a load deferral is, by design, the verdict
    // that repeats.
    //
    // `gate_id` dedup (#450, the `dispatched_gate_ids` set, already applied in
    // the dispatcher) collapses a SAME gate delivered twice; this catches the
    // residual cases it can't — a re-cleared gate (new `gate_id`, same
    // `anchor_key`), and a machine short of memory or OS threads. The dedup is
    // evaluated against sessions that are STILL running; liveness is tested
    // against the `TerminalManager`, and with no Tauri runtime the registry is
    // empty so that lane is a no-op (the unit-test / headless-only context). The
    // load lanes need no registry at all — they read the machine and the
    // process — so they still have an opinion in a headless context.
    //
    // A `Proceed` leaves the anchor RESERVED in the registry (Phase 4 of plan
    // `2026-09-13-one-landed-pr-dispatches-its-follow-up-to-two-sessions-through-two-gate-anchors`):
    // `reservation` carries it from here, and dropping it on ANY exit below —
    // the authorization refusal, the two consume-claim skips (and a
    // `SpawnDespiteClaimError` that proceeds, so it does NOT release), a
    // worktree failure, a presentation fn's early return — gives the anchor
    // back. The
    // two spawn successes disarm it explicitly inside the presentation fns.
    let (guard_verdict, reservation) = match admission {
        Some(admitted) => admitted,
        None => admit_continuation(&payload),
    };
    match guard_verdict {
        ContinuationGuard::Proceed => {}
        ContinuationGuard::DuplicateAnchor(holder) => {
            match &holder {
                AnchorHolder::Live(existing_terminal_id) => {
                    info!(
                        "agent_runtime: gate-continuation deduped by anchor_key={:?} — a live \
                         continuation session (terminal_id={existing_terminal_id}) already \
                         exists; skipping double-spawn",
                        payload.anchor_key
                    );
                    // Best-effort: bring the existing docked tab to focus so the
                    // operator sees the live continuation rather than nothing
                    // happening.
                    focus_existing_continuation(existing_terminal_id);
                }
                AnchorHolder::Reserved => {
                    // Two different holders reach this arm and the row does
                    // not say which: a dispatch that passed the guard and has
                    // not spawned yet, and — since the account-migration hop
                    // began carrying an owned permit across its respawn — a
                    // session mid-migration. Naming only the first would be
                    // factually wrong for the second, so name both.
                    info!(
                        "agent_runtime: gate-continuation deduped by anchor_key={:?} — this \
                         anchor is reserved by another holder (an in-flight dispatch that has \
                         not spawned yet, or a session mid-account-migration); skipping \
                         double-spawn, the row stays pending for re-delivery",
                        payload.anchor_key
                    );
                }
            }
            // The holder of the anchor (the live session, or the dispatch about
            // to spawn one) owns its own claim+outcome; the deduped gate stays
            // pending on coord (its work IS that session) until cancelled or it
            // expires. Once the anchor's session exits or marks itself finished —
            // or the reservation is released without a spawn — a re-delivery of this same gate_id must
            // be able to dispatch, which is what the release inside
            // `defer_continuation_unclaimed` buys.
            defer_continuation_unclaimed(
                consume_target,
                device_id,
                duplicate_anchor_stamp_reason(&holder, payload.work_identity.as_deref()),
            )
            .await;
            return Ok(());
        }
        ContinuationGuard::LoadPressure {
            severity,
            observation,
        } => {
            // The machine is short of memory or threads. The deferred
            // continuation stays pending on coord and the periodic backstop poll
            // (`spawn_continuation_backstop_poll`, always armed) re-fetches it
            // within one interval — plus the capacity-freed exit hook fires the
            // moment a live continuation's PTY exits, which is also the moment
            // its memory and threads go back. So this deferral self-heals on
            // exactly the event that relieves the pressure. A deferral caused
            // only by PROJECTED cost (admitted continuations not yet running,
            // `ContinuationRegistry::reserved_spawns`) has no such event: the
            // units settle when those sessions register, which triggers no
            // re-poll, so it waits for the backstop interval.
            //
            // Both the WARN and the CRITICAL verdict land here, unlike
            // `resource_guard::admit_spawn`, which refuses only at CRITICAL —
            // see `evaluate_continuation_guard`'s doc for why a queued dispatch
            // gets back-pressured a band earlier than a human's own terminal.
            warn!(
                "agent_runtime: gate-continuation deferred under machine load: {} \
                 — re-delivered by the next poll (anchor_key={:?})",
                observation.clause(severity),
                payload.anchor_key
            );
            crate::pressure_stop::record_observation(
                crate::pressure_stop::StopKind::DeferredContinuation,
                severity,
                crate::pressure_stop::WhatClass::GateContinuation,
                &observation,
                // The guard judges a reading charged with admitted,
                // not-yet-running spawns, and the verdict does not carry the
                // pending count: say the number may be a projection.
                serde_json::json!({"observed_may_be_projection": true}),
            );
            // The stamp reason names the lane and the REAL numbers, in the
            // `<class>:<detail>` shape coord-side grouping keys on:
            // `thread_pressure:warn:300_over_256` or
            // `commit_pressure:warn:<free>_under_<floor>`.
            defer_continuation_unclaimed(
                consume_target,
                device_id,
                load_pressure_stamp_reason(severity, &observation),
            )
            .await;
            return Ok(());
        }
    }

    // Step 1b: agent-registry spawn authorization (plan
    // `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c, served clause
    // `agent-spawn-authorization`). Placed with the other LOCAL guards and
    // BEFORE step 2's coord claim, for the same reason they are: a dispatch
    // this gate refuses must NOT burn a coord-side claim (contract item 4). If
    // it ran after the claim, a refusal would consume the gate row at coord,
    // leave it un-re-listable, and strand the work permanently the moment the
    // user opts in.
    //
    // `dispatch_gate_continuation` already checked at the delivery seam; this
    // is the backstop for any re-entry that reaches the inner run directly.
    // Both read the same TTL cache, so the second check costs no round-trip.
    // On refusal: release the in-process claim and post NO lifecycle
    // spawn-failure — an authorization refusal is a standing decision, not a
    // spawn fault, and the load-deferral precedent above is explicit that fake
    // spawn failures pollute the lifecycle channel.
    let authz = crate::agent_authorization::authorize_spawn(
        None,
        crate::agent_authorization::SpawnPath::StandingContinuation,
        continuation_drain_admission_for(consume_target),
    )
    .await;
    if let Some(class) = authz.drain_class() {
        // Coord's device drain (plan `2026-09-13-drained-runner-never-reaches-idle`):
        // the same leave-pending deferral as a load deferral — the backstop poll
        // re-delivers the row once the drain lifts.
        warn!(
            "agent_runtime: gate-continuation deferred: {} (anchor_key={:?})",
            authz
                .reason()
                .unwrap_or("deferred by the coord device drain"),
            payload.anchor_key
        );
        defer_continuation_unclaimed(consume_target, device_id, drain_stamp_reason(class)).await;
        return Ok(());
    }
    if !authz.allows_spawn() {
        warn!(
            "agent_runtime: gate-continuation refused by the agent registry ({}): {} \
             (anchor_key={:?})",
            authz.label(),
            authz.reason().unwrap_or("no reason recorded"),
            payload.anchor_key
        );
        release_local_dispatch_claim(consume_target);
        return Ok(());
    }

    // Step 1c: the `claude` binary this continuation will exec, resolved ONCE
    // and threaded to the spawn, so the readiness probe below and the spawn
    // name the same file by construction. Resolved in the RUNNER's env, which
    // has no per-terminal shim dir (see `resolve_claude_bin`). spawn_blocking:
    // it stats PATH entries.
    let (resolved_bin, launchable_bin) = spawn_blocking_tracked(|| {
        let resolved = resolve_claude_bin();
        let launchable = launchable_or_bare(resolved.clone());
        (resolved, launchable)
    })
    .await
    .unwrap_or_else(|_| (claude_bin_path(), claude_bin_path()));
    let (claude_bin, cli_readiness) = presentation_claude_bin(
        &payload.presentation,
        &resolved_bin,
        &launchable_bin,
        &crate::terminal::pane_io::probe_launchable,
    );
    let cli_readiness = cli_readiness_for_harness(payload.harness.as_ref(), cli_readiness);

    // Step 1c + 2: spawn readiness, then CLAIM-before-spawn (only with a
    // gate_id / coord configured). The claim is posted AFTER every local guard
    // passes and AWAITED — its result decides whether to spawn. This closes the
    // poll→cancel→spawn race: if a cancel landed between the poll and now,
    // coord returns 409 cancelled and we skip the spawn.
    //
    // ONE wiring statement for the readiness-then-claim transition, driven by
    // its unit tests through the same fn. The resource verdict is the seam's
    // own (`probe_for_spawn`) and the CLI verdict is the seam's own predicate
    // over the exact string the spawn will exec (plan
    // `2026-09-30-a-gate-continuation-is-claimed-before-the-resource-guard-and-the-claude-cli-check`).
    let resource = crate::resource_guard::probe_for_spawn();
    let decision = match claim_if_spawn_ready(
        consume_target,
        &claude_bin,
        SpawnReadiness {
            resource: resource.clone(),
            cli: cli_readiness,
        },
        |gate_id| post_continuation_claim(gate_id, device_id),
        |stamp| defer_continuation_unclaimed(consume_target, device_id, stamp),
    )
    .await
    {
        PreClaim::Deferred { .. } => {
            // A LOAD deferral is a pressure stop like step 1's, so it reaches
            // coord's pressure-stop ledger. Recorded here, at the production
            // call site, rather than inside `claim_if_spawn_ready`, whose unit
            // tests drive tripped lanes. A CLI deferral is not a load stop.
            if let Some((severity, observation)) = resource.tripped() {
                crate::pressure_stop::record_observation(
                    crate::pressure_stop::StopKind::DeferredContinuation,
                    severity,
                    crate::pressure_stop::WhatClass::GateContinuation,
                    observation,
                    serde_json::json!({"pre_claim": true}),
                );
            }
            return Ok(());
        }
        PreClaim::Ready { decision } => decision,
        PreClaim::Stopping => return Ok(()),
    };
    // How far an ERRORED claim provably got — step 4 reads it (D5). `None` for
    // an accepted claim and for the targets that post none.
    let errored_claim = decision
        .as_ref()
        .and_then(SpawnDecision::errored_claim_sent);
    // `claim_confirmed` carries coord's 200 to step 4: a failed `spawn_failed`
    // is durably retried only on a CONFIRMED claim (see
    // `continuation_outcome_outbox::durable_retry_applies`).
    let mut claim_confirmed = false;
    if let (ConsumeTarget::Gate(gate_id, _), Some(decision)) = (consume_target, decision.as_ref()) {
        // ONE wiring statement. Every per-decision behaviour — which skip
        // releases the local claim, which decision proceeds, and what each
        // logs — lives in `settle_claim_decision`, which the unit test drives
        // for all variants. The old shape spread it across match arms
        // here, where deleting the superseded arm's release call broke no test
        // and stranded the loser's gate id for the process lifetime.
        //
        // The drain deferral is the one outcome whose side effect cannot live
        // in that fn: `defer_continuation_unclaimed` is async and posts to
        // coord, while `settle_claim_decision` is pure-sync and unit-driven.
        // So the DECISION (log + whether the claim is settled here) stays
        // there and only the await lands at this call site.
        claim_confirmed = *decision == SpawnDecision::Spawn;
        match settle_claim_decision(decision, consume_target, gate_id) {
            ClaimOutcome::Spawn => {
                // The PTY exit fallback knows only the gate id; let it name
                // the same dispatch episode this run was claimed under. A
                // poll that named none FORGETS an earlier claim's episode, so
                // this run's fallback cannot post under a stale one.
                crate::session::continuation_outcome_outbox::remember_episode(
                    gate_id,
                    payload.dispatched_at.as_deref(),
                );
            }
            ClaimOutcome::Skip => return Ok(()),
            ClaimOutcome::DeferUnclaimed(class) => {
                defer_continuation_unclaimed(consume_target, device_id, drain_stamp_reason(class))
                    .await;
                return Ok(());
            }
        }
    }
    run_claimed_continuation(
        payload,
        device_id,
        consume_target,
        claude_bin,
        reservation,
        errored_claim,
        claim_confirmed,
    )
    .await
}

/// Steps 2b to 4 of [`run_gate_continuation_inner`]: everything after the claim
/// (a work-unit dispatch and the legacy frame post none).
///
/// From here a local "not now" is no longer free: a claimed gate is not
/// delivered again. So a runner that begins to stop ENDS a start that still
/// waits, and records it in a form coord starts again ([`stopping`]). Two steps
/// are interruptible, each on its own: the worktree acquire, which posts an
/// outcome of its own when it fails, and the presentation, until its terminal
/// or process is created. A start given up in either step is recorded once.
async fn run_claimed_continuation(
    payload: GateContinuationPayload,
    device_id: uuid::Uuid,
    consume_target: ConsumeTarget,
    claude_bin: String,
    reservation: AnchorReservation,
    errored_claim: Option<ClaimSent>,
    claim_confirmed: bool,
) -> anyhow::Result<()> {
    // Step 2b: which harness this continuation runs under. Resolved AFTER the
    // claim (a refusal below is a recorded `spawn_failed`, and an outcome can
    // only be posted against a claimed gate) and BEFORE the worktree acquire, so
    // a refusal costs no tree. No `harness` key = Claude, untouched. An unknown
    // or unlaunchable agent id, an unreadable `harness`, or an ACP harness on a
    // terminal presentation is REFUSED — never a spawn of the wrong harness.
    let acp_agent = {
        let harness = payload.harness.clone();
        let presentation = payload.presentation;
        let resolved = spawn_blocking_tracked(move || {
            acp_continuation::resolve_harness_request(
                harness.as_ref(),
                presentation,
                &crate::settings::get_ai_settings().acp_agents,
                crate::acp_session::resolve_program,
            )
        })
        .await;
        match resolved {
            Ok(Ok(agent)) => agent,
            Ok(Err(refusal)) => {
                let detail = refusal.detail();
                warn!(
                    "agent_runtime: gate-continuation refused: {detail} (anchor_key={:?})",
                    payload.anchor_key
                );
                if let ConsumeTarget::Gate(gate_id, _) = consume_target {
                    post_spawn_outcome(
                        gate_id,
                        device_id,
                        ContinuationOutcome::SpawnFailed,
                        Some(first_line(&detail)),
                        None,
                        payload.dispatched_at.clone(),
                        claim_confirmed,
                    )
                    .await;
                }
                return Err(anyhow::anyhow!(detail));
            }
            Err(join) => {
                // The resolver panicked or the pool is gone: UNKNOWN, so refuse
                // rather than guess a harness.
                let detail = format!("harness_unresolvable: {join}");
                if let ConsumeTarget::Gate(gate_id, _) = consume_target {
                    post_spawn_outcome(
                        gate_id,
                        device_id,
                        ContinuationOutcome::SpawnFailed,
                        Some(first_line(&detail)),
                        None,
                        payload.dispatched_at.clone(),
                        claim_confirmed,
                    )
                    .await;
                }
                return Err(anyhow::anyhow!(detail));
            }
        }
    };

    // Step 3: acquire a device-local worktree (+ claim heartbeat). The `ctx`
    // owns the claim heartbeat task. For the HEADLESS path it stays bound here
    // so its heartbeat runs for the whole subprocess and the claim releases on
    // drop at function exit. For the TERMINAL path ownership is MOVED into the
    // terminal session (see below), so the heartbeat lives for the visible
    // session's lifetime and releases when the operator closes the terminal —
    // the visible session keeps the SAME claim bookkeeping the headless path
    // has. `None` (worktree mode off / acquire declined) → the verified
    // fallback cwd, or a refusal when the repo has no checkout here.
    let intent = payload
        .anchor_key
        .as_deref()
        .map(|a| format!("gate-continuation:{a}"))
        .unwrap_or_else(|| "gate-continuation".to_string());

    // The Claude session id this continuation will run under, minted HERE —
    // after the consume claim and before the worktree allocate — and pinned on
    // both presentations (`--session-id`). Plan
    // `2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state`
    // Phase 4.
    //
    // It is also the allocate's `agent_session_id`, which keys the worktree
    // claims' owner token (`machine:session`, plan
    // 2026-06-06-session-scoped-multi-repo-workspace-coordination Phase 1b) AND
    // binds the allocated `agent_worktrees` rows to the session that actually
    // works in them. This replaced a UUIDv5 synthesized from
    // `(device, anchor_key)`. That id was stable across retries so a re-acquire
    // could renew its claim, but it named no session: coord stamped it on the
    // rows and minted an `agent_sessions` row for it, an attribution that joined
    // nothing. The renewal it bought is moot. Every allocate mints a fresh
    // agent_id, the per-directory worktree claim is keyed on that agent's own
    // path, and the anchor guard above never lets two same-anchor continuations
    // run at once.
    //
    // Minted after the claim on purpose: a skipped or deferred claim mints
    // nothing, and an acquire failure binds nothing. Accepted gap: a spawn
    // failure (or a headless child that does not exit cleanly) AFTER a
    // successful acquire leaves the runner's own allocation naming an id that
    // never ran a session — the allocate already carried it. The outcome post
    // and the dispatch-allocation report below do NOT bind it in that case.
    // The same holds for a terminal start that needed a local never-started
    // retry: the retry runs under a fresh id (see [`run_continuation_terminal`]),
    // which the outcome and the report bind, while the runner's own allocation
    // keeps naming the first attempt's id.
    //
    // One fresh id per dispatch, because the CLI refuses to reuse one. That
    // also gives a coord RE-DELIVERY (`retry.attempt > 0`) its own claim
    // discriminator, so closing the crashed attempt's still-open tab cannot
    // release a claim the re-delivered session holds.
    let pinned_session_id = uuid::Uuid::new_v4();

    let progress = stopping::StartProgress::default();
    let acquired = stopping::until_stopping(
        stopping::runner_stopping,
        &progress,
        acquire_continuation_workdir(
            &payload.repos,
            &intent,
            Some(pinned_session_id),
            ContinuationAcquirePolicy::for_target(consume_target),
        ),
    )
    .await;
    let ContinuationWorkdir {
        workdir,
        ctx,
        agent_id,
        no_worktree_cause,
    } = match acquired {
        Some(Ok(w)) => w,
        // Given up: this runner is stopping. Recorded at once, with no removal
        // and no lifecycle post in front of it, because the process ends within
        // seconds. A unit records nothing: un-consumed, coord lists it again.
        None => {
            let e = stopping::given_up(
                consume_target,
                "the runner began to stop before this start had a worktree",
            );
            if let ConsumeTarget::Gate(gate_id, _) = consume_target {
                if record_failed_gate_start(
                    gate_id,
                    consume_target,
                    device_id,
                    errored_claim,
                    &e,
                    payload.dispatched_at.clone(),
                    claim_confirmed,
                )
                .await
                {
                    return Ok(());
                }
            }
            return Err(e);
        }
        Some(Err(e)) => {
            warn!("agent_runtime: continuation worktree acquisition failed: {e:#}");
            // The gate claim was already posted (step 2): record the honest
            // outcome so coord doesn't show a perpetually-pending continuation.
            // The work-unit path does NOT ack on failure — leaving the dispatch
            // un-consumed re-lists it on the next reconnect (at-least-once).
            if let ConsumeTarget::Gate(gate_id, _) = consume_target {
                post_spawn_outcome(
                    gate_id,
                    device_id,
                    ContinuationOutcome::SpawnFailed,
                    Some(first_line(&continuation_acquire_failure_detail(
                        &e.to_string(),
                    ))),
                    None,
                    payload.dispatched_at.clone(),
                    claim_confirmed,
                )
                .await;
            }
            return Err(e);
        }
    };

    // Step 3 (dispatch) + Step 4 (outcome): dispatch on presentation, then POST
    // the honest outcome sourced from the REAL spawn result. The presentation
    // fns return `Ok(_)` once the terminal/subprocess is actually created and
    // running (`spawned`) and `Err(_)` on a spawn failure (`spawn_failed`).
    // `result` carries, on `Ok`, the session id worth BINDING on coord's
    // placeholder row: `Some(<the id that started>)` for a live session — the
    // pinned id, or a terminal never-started retry's fresh id — `None` for
    // a headless child that did not exit cleanly (not bound). The mapping is
    // the pure [`presentation_bindable_session`].
    //
    // `exited_terminal` is the terminal arm's other `Ok` fact: a session that
    // STARTED and had already exited by its start verdict, whose exit path is
    // fired below only after `spawned` is posted.
    let mut exited_terminal: Option<String> = None;
    // The terminal arm's third `Ok` fact: a stalled pane whose close did not
    // complete and whose child may still run, so no start was observed and
    // none may be denied — no gate outcome is posted, no session bound, no
    // dispatch acked, and the hold is kept (bounded).
    let mut unobserved: Option<UnobservedStart> = None;
    // Set when the headless arm already posted `spawned` and its own verdict (an
    // ACP run, or a child this runner lost): Step 4 must not post a second
    // `spawned` over it.
    let mut arm_reported = false;
    let presented = stopping::until_stopping(stopping::runner_stopping, &progress, async {
        match payload.presentation {
            Presentation::Terminal => {
                info!("agent_runtime: gate-continuation presentation=terminal agent_id={agent_id}");
                let res = run_continuation_terminal(
                    agent_id,
                    &workdir,
                    &payload,
                    device_id,
                    claude_bin.clone(),
                    ctx,
                    reservation,
                    pinned_session_id,
                    no_worktree_cause.as_deref(),
                    &progress,
                )
                .await;
                let res = res.map(|start| {
                    exited_terminal = start.exited_terminal;
                    unobserved = start.unobserved;
                    start.session_id
                });
                presentation_bindable_session(PresentationResult::Terminal(res), pinned_session_id)
            }
            Presentation::Headless => {
                info!("agent_runtime: gate-continuation presentation=headless agent_id={agent_id}");
                // `ctx` is held until this `.await` resolves (the subprocess exits),
                // matching the agent-spawn path's heartbeat-then-release lifecycle.
                // Phase 1b, the headless half of the brief seam. This arm reaches
                // `spawn_claude_child`, which renders the runner briefing into the
                // child's ENV rather than into `--append-system-prompt`, so there
                // is no system-prompt argv to extend here. The brief therefore
                // rides on the PROMPT — byte-for-byte how coord itself delivers a
                // registrant's `hint` (appended to `initial_prompt` after a blank
                // line), so the two halves of one brief arrive the same way.
                let headless_prompt = compose_continuation_headless_full_prompt(
                    &payload.initial_prompt,
                    payload.brief.as_ref(),
                    ctx.as_ref().map_or(&[][..], |c| c.sibling_notes.as_slice()),
                    &workdir,
                    no_worktree_cause.as_deref(),
                );
                // The gate this continuation reports its outcome against: a real
                // gate row only (a work-unit dispatch has none).
                let gate_identity = reportable_gate_id(&payload).map(|gate_id| {
                    crate::commands::terminal::GateIdentity {
                        gate_id,
                        consuming_device_id: device_id,
                    }
                });
                let started_gate = match consume_target {
                    ConsumeTarget::Gate(gate_id, _) => Some(StartedGate {
                        gate_id,
                        device_id,
                        dispatched_at: payload.dispatched_at.clone(),
                        claim_confirmed,
                    }),
                    ConsumeTarget::Dispatch(_) | ConsumeTarget::None => None,
                };
                let harness = match acp_agent.as_ref() {
                    None => HeadlessHarness::ClaudeCli,
                    Some(agent) => acp_continuation::select_headless_harness(
                        Some(agent),
                        &workdir,
                        acp_continuation::acp_launch_env(agent, gate_identity).await,
                    ),
                };
                let res = match harness {
                    // The headless fn returns only after the child EXITS. It
                    // records a gate's `spawned` itself as soon as the child
                    // exists, so a runner that stops meanwhile leaves no claimed
                    // gate without an outcome. Step 4 posts `spawned` again at
                    // exit: only then is it known whether the session id may be
                    // bound. A unit is acknowledged at exit, as ever.
                    HeadlessHarness::ClaudeCli => {
                        run_continuation_headless(
                            agent_id,
                            &workdir,
                            &headless_prompt,
                            &claude_bin,
                            reservation,
                            pinned_session_id,
                            ctx,
                            &payload.launch,
                            &progress,
                            started_gate,
                        )
                        .await
                    }
                    // The ACP arm posts `spawned` itself at SESSION START (an ACP
                    // agent does not exit at `end_turn`, so "at exit" would be
                    // never) and its own verdict at the end.
                    HeadlessHarness::Acp(launch) => {
                        acp_continuation::run_continuation_acp(
                            acp_continuation::AcpArm {
                                agent_id,
                                workdir: workdir.clone(),
                                prompt: headless_prompt.clone(),
                                acp_id: acp_agent
                                    .as_ref()
                                    .map(|a| a.id.clone())
                                    .unwrap_or_default(),
                                launch,
                                gate: gate_identity,
                                progress: progress.clone(),
                            },
                            reservation,
                            ctx,
                        )
                        .await
                    }
                };
                arm_reported = headless_arm_reported(&res);
                presentation_bindable_session(PresentationResult::Headless(res), pinned_session_id)
            }
        }
    })
    .await;
    // Given up before anything of it ran: a failed start with a typed cause,
    // which Step 4 records like any other.
    let result: anyhow::Result<Option<uuid::Uuid>> = presented.unwrap_or_else(|| {
        Err(stopping::given_up(
            consume_target,
            "the runner began to stop while this start had no terminal and no process",
        ))
    });

    // coord's own dispatch-time allocation for this continuation (its
    // `dispatch_source` rows) learns the session too. The runner's allocation
    // above was already bound at allocate time. Same rule as the outcome's
    // id binding: only a BINDABLE session is reported — a headless child that
    // did not exit cleanly is not bound.
    let outcome_withheld = unobserved.is_some();
    if let Some(session) = bindable_session(&result).filter(|_| !outcome_withheld) {
        if let Some(dispatch_agent) = continuation_dispatch_allocation(&payload, agent_id) {
            tokio::spawn(report_session_launched(dispatch_agent, session));
        }
    }

    // Step 4: ack (best-effort) from the actual result, per consume target.
    match consume_target {
        // The arm posted `spawned` at the start and its own verdict at the end;
        // posting `spawned` again over a `work_unreported` is refused.
        ConsumeTarget::Gate(gate_id, _) if arm_reported => {
            // The arm posts under its own identity and never reads the episode
            // book; drop the entry so it does not linger.
            crate::session::continuation_outcome_outbox::take_episode(gate_id);
        }
        ConsumeTarget::Gate(gate_id, _) => {
            // A headless child has already exited here and has no PTY exit
            // hook, so nothing will read the episode remembered for it.
            if payload.presentation == Presentation::Headless {
                crate::session::continuation_outcome_outbox::take_episode(gate_id);
            }
            match gate_step4_action(&result, outcome_withheld) {
                GateStep4::Post(resolution) => {
                    post_spawn_outcome(
                        gate_id,
                        device_id,
                        resolution.outcome,
                        resolution.detail,
                        resolution.claude_code_session_id,
                        payload.dispatched_at.clone(),
                        claim_confirmed,
                    )
                    .await
                }
                // A seam refusal after a claim that never reached coord is
                // deferred unclaimed, which is not a failure, so it returns `Ok`.
                GateStep4::Settle(e) => {
                    if record_failed_gate_start(
                        gate_id,
                        consume_target,
                        device_id,
                        errored_claim,
                        e,
                        payload.dispatched_at.clone(),
                        claim_confirmed,
                    )
                    .await
                    {
                        return Ok(());
                    }
                }
                GateStep4::Withhold => error!(
                    "agent_runtime: gate={gate_id} continuation outcome WITHHELD — the stalled \
                     pane's close did not complete and its child may still run; neither spawned \
                     nor spawn_failed is posted while the hold lasts"
                ),
            }
        }
        // Work-unit dispatch: a single idempotent consume ack, ONLY on success.
        // A failed spawn is deliberately left un-consumed so coord re-lists the
        // dispatch on the next reconnect (at-least-once).
        ConsumeTarget::Dispatch(dispatch_id) => {
            if dispatch_consume_ack(&result, outcome_withheld) {
                post_unit_dispatch_consumed(dispatch_id, device_id).await;
            } else if outcome_withheld {
                info!(
                    "agent_runtime: unit-dispatch dispatch_id={dispatch_id} start unobserved — \
                     NOT acking consume yet; the unobserved hold settles it (consumed if its \
                     transcript appears, its claim released if not)"
                );
            } else {
                warn!(
                    "agent_runtime: unit-dispatch dispatch_id={dispatch_id} spawn failed — \
                     NOT acking consume (will be re-listed on next reconnect)"
                );
            }
        }
        ConsumeTarget::None => {}
    }
    // A terminal session that STARTED and had already exited by its start
    // verdict ended before it was registered, so its PTY exit hook posted
    // nothing. Fire the exit path only NOW, after `spawned` was posted above:
    // coord takes `spawned → work_unreported` but refuses `spawned` over a
    // `work_unreported` that raced ahead of it. The exit path deregisters the
    // entry and posts the fallback, which a session's own report outranks.
    if let Some(hold) = unobserved {
        let (gate, dispatch) = match consume_target {
            ConsumeTarget::Gate(gate_id, _) => (Some(gate_id), None),
            ConsumeTarget::Dispatch(dispatch_id) => (None, Some(dispatch_id)),
            ConsumeTarget::None => (None, None),
        };
        // A registered pane's gate is the registry exit path's: with no
        // dispatch to settle, there is nothing for a hold task to do.
        let needs_task = matches!(hold, UnobservedStart::Held { .. }) || dispatch.is_some();
        if needs_task {
            let session = bindable_session(&result);
            // The hold settles the same dispatch episode the claim was made
            // under, so its late outcome carries the same episode facts.
            let dispatched_at = payload.dispatched_at.clone();
            tokio::spawn(async move {
                let (_end, effects) = run_unobserved_hold(
                    hold,
                    gate.is_some(),
                    dispatch.is_some(),
                    CONTINUATION_UNOBSERVED_HOLD_BOUND,
                    CONTINUATION_UNOBSERVED_HOLD_POLL,
                    read_continuation_child,
                )
                .await;
                for effect in effects {
                    match (effect, gate, dispatch) {
                        (HoldEffect::Gate(outcome, detail), Some(gate_id), _) => {
                            let sid = (outcome == ContinuationOutcome::Spawned)
                                .then(|| session.map(|s| s.to_string()))
                                .flatten();
                            post_spawn_outcome(
                                gate_id,
                                device_id,
                                outcome,
                                detail,
                                sid,
                                dispatched_at.clone(),
                                claim_confirmed,
                            )
                            .await;
                        }
                        (
                            HoldEffect::GateWorkUnreported {
                                detail,
                                terminal_id,
                            },
                            Some(gate_id),
                            _,
                        ) => {
                            // Only a `Held` (never-registered) pane reaches
                            // here, and it names the episode it was claimed
                            // under — the one captured above, never the book's
                            // current entry, which a newer claim of the same
                            // gate may have replaced during the hold.
                            let exited = ExitedGate {
                                gate_id,
                                dispatched_at: dispatched_at.clone(),
                            };
                            post_work_unreported_fallback(exited, device_id, &terminal_id, detail)
                                .await;
                        }
                        (HoldEffect::ConsumeDispatch, _, Some(dispatch_id)) => {
                            post_unit_dispatch_consumed(dispatch_id, device_id).await;
                        }
                        (HoldEffect::ReleaseDispatch, _, Some(dispatch_id)) => {
                            info!(
                                "agent_runtime: unobserved unit-dispatch dispatch_id={dispatch_id} \
                                 never started; its in-process claim is released so coord's \
                                 re-list dispatches it again"
                            );
                            release_dispatch_dispatch(dispatch_id);
                        }
                        _ => {}
                    }
                }
            });
        }
    }
    if let Some(exited_terminal_id) = &exited_terminal {
        notify_continuation_terminal_exit(
            exited_terminal_id,
            tokio::runtime::Handle::try_current().ok().as_ref(),
            None,
        );
    }
    result.map(|_bindable_session| ())
}

/// The Step-4 outcome post a presentation result maps to: which token, which
/// detail, and which pinned Claude session id rides along.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpawnResolution {
    outcome: ContinuationOutcome,
    detail: Option<String>,
    claude_code_session_id: Option<String>,
}

/// Pure map from the presentation result to the Step-4 outcome post. `Ok` is
/// `spawned` carrying the bindable session id (if any); `Err` is `spawn_failed`
/// with the first error line and never an id.
fn spawn_resolution_outcome(result: &anyhow::Result<Option<uuid::Uuid>>) -> SpawnResolution {
    match result {
        Ok(_) => SpawnResolution {
            outcome: ContinuationOutcome::Spawned,
            detail: None,
            claude_code_session_id: bindable_session(result).map(|id| id.to_string()),
        },
        Err(e) => SpawnResolution {
            outcome: ContinuationOutcome::SpawnFailed,
            detail: Some(first_line(&e.to_string())),
            claude_code_session_id: None,
        },
    }
}

/// What a presentation fn returned, before it is reduced to a bindable id.
enum PresentationResult {
    /// `Ok` carries the session id the terminal STARTED under (see
    /// [`TerminalStart::session_id`]).
    Terminal(anyhow::Result<uuid::Uuid>),
    Headless(anyhow::Result<HeadlessExit>),
}

/// Step 3's pure reduction: a presentation result plus the id pinned for it
/// (the same id the worktree allocate carried) → the session id coord may
/// bind. Terminal `Ok` binds the id that STARTED (the pinned id unless a
/// never-started retry minted a fresh one); headless binds the pinned id only
/// on a clean exit; any `Err` passes through as a spawn failure.
fn presentation_bindable_session(
    result: PresentationResult,
    pinned_session_id: uuid::Uuid,
) -> anyhow::Result<Option<uuid::Uuid>> {
    match result {
        PresentationResult::Terminal(r) => r.map(Some),
        PresentationResult::Headless(r) => {
            r.map(|exit| headless_bindable_session(exit, pinned_session_id))
        }
    }
}

/// The session id a presentation result lets coord BIND (both the `spawned`
/// outcome's `claude_code_session_id` and the dispatch-allocation session
/// report): `Some` only for a live/clean session, never for a failed spawn or a
/// headless child that exited non-zero.
fn bindable_session(result: &anyhow::Result<Option<uuid::Uuid>>) -> Option<uuid::Uuid> {
    result.as_ref().ok().copied().flatten()
}

/// How a headless continuation child ended, as far as binding its session goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadlessExit {
    /// Exit code 0 — a session that ran; its pinned id is bindable.
    Clean,
    /// A non-zero exit — the child did not exit cleanly; it still counts as
    /// `spawned`, but its id is NOT bound on coord.
    NonZero,
    /// The run was an ACP agent's (`HeadlessHarness`). The arm posted `spawned`
    /// at session start and its own verdict at the end, so Step 4 posts nothing,
    /// and there is no Claude session id to bind: the agent minted its own.
    Acp,
    /// The child ran for a gate that was told `spawned`, and then this runner
    /// lost it: waiting for it failed. The arm has posted
    /// `work_unreported`, because coord refuses a `spawn_failed` after a
    /// `spawned`. Step 4 posts nothing and binds nothing.
    Lost,
}

/// Has the headless arm already posted the gate's final record itself?
fn headless_arm_reported(run: &anyhow::Result<HeadlessExit>) -> bool {
    matches!(run, Ok(HeadlessExit::Acp | HeadlessExit::Lost))
}

/// The session id the `spawned` outcome may bind for a headless child.
fn headless_bindable_session(exit: HeadlessExit, pinned: uuid::Uuid) -> Option<uuid::Uuid> {
    match exit {
        HeadlessExit::Clean => Some(pinned),
        HeadlessExit::NonZero | HeadlessExit::Acp | HeadlessExit::Lost => None,
    }
}

/// Build the gate-continuation `claude` spawn argv. Pure for unit-testing:
/// every flag — including the pre-pinned `--session-id` — MUST precede the
/// trailing positional prompt arg, or the CLI eats it as prompt text.
///
/// `add_dir_args` must be ATTACHED-form `--add-dir=<path>` tokens (what
/// [`crate::agent_worktree::isolated_edit::claude_add_dir_args`] emits).
/// The space-separated pair form is FORBIDDEN here: `--add-dir` is variadic
/// (`<directories...>`), so in pair form the dir list would consume the
/// trailing positional prompt as a bogus extra directory and the spawned
/// session would idle at an empty REPL — the 2026-06-12 multi-repo
/// gate-continuation incident (single-repo continuations were immune only
/// because their `add_dir_args` is empty).
///
/// A `--` end-of-options terminator additionally separates the flags from
/// the prompt (emitted unconditionally, even with no `--add-dir`): it is a
/// second, independent cutoff for the variadic list AND keeps a prompt that
/// happens to start with `-` from being parsed as a flag. The combined
/// `--add-dir=<dir> -- "<prompt>"` shape is live-verified against the CLI.
// (pub(crate): also composed by `looping_agent_supervisor` — the Tier-0
// looping-agent spawn reuses this exact argv recipe.)
pub(crate) fn build_continuation_claude_command(
    claude_bin: String,
    pinned_session_id: &str,
    // The display name for `claude --name` (the same string the tab is titled
    // with). `None` ⇒ no `--name`, today's argv. Sanitised by the launch seam.
    session_name: Option<&str>,
    add_dir_args: Vec<String>,
    prompt: String,
    // The system-prompt carrier: the composed `--append-system-prompt-file`
    // (briefing + policy body) or the inline `--append-system-prompt` briefing,
    // from [`crate::session::spawn_prompt::resolve_system_prompt_carrier`].
    // ONE carrier, never both flags — Claude Code refuses the pair.
    system_prompt: Option<crate::session::spawn_prompt::SystemPromptCarrier>,
    // The `--settings <path>` pair delivering the runner's bundled Claude hook
    // block, from
    // [`crate::session::claude_hook::direct_spawn_settings_args`]. Empty ⇒ no
    // hooks for this session (the fail-open arm, and what tests pass).
    //
    // Passed in rather than resolved here ON PURPOSE: it makes every call site
    // state whether its spawn is a direct exec that needs the flag spelled out,
    // and it keeps this builder pure so the argv-shape regressions below assert
    // against a fixed vector instead of whatever is on the machine's disk.
    hook_settings_args: Vec<String>,
    launch_cfg: &crate::session::launch_spec::LaunchConfig,
    // The model family coord decided for this spawn (`launch_model`, validated
    // by [`LaunchFrame::resolve`]). Bound into `LaunchSpec.model`, which
    // renders exactly one `--model` and drops any template `--model`, in
    // either the `--model <m>` or the attached `--model=<m>` spelling. `None`
    // keeps the template / account default — today's argv.
    launch_model: Option<String>,
    // The reasoning effort coord decided for this spawn (`launch_effort`),
    // bound into `LaunchSpec.effort`: one `--effort`, any template `--effort`
    // dropped. `None` keeps the template / account default.
    launch_effort: Option<String>,
) -> Vec<String> {
    use crate::session::launch_spec::{render_argv, LaunchSpec, PermissionMode};

    // `extra_required` is the caller-authoritative, verbatim tail — never
    // reordered or deduped by the seam. It carries, IN ORDER:
    //
    //  - the system-prompt carrier: the canonical runner-context briefing,
    //    either composed with the tenant's policy body into ONE
    //    `--append-system-prompt-file <path>` or, when no composed file is
    //    available, inline as `--append-system-prompt <sp>`. Never both: Claude
    //    Code refuses the pair and would not start. Autonomous spawns exec
    //    `claude` directly (no shell wrapping), so unlike interactive panes they
    //    never pick up the shell-integration wrapper's briefing; injecting it
    //    here gives fleet/gate-continuation sessions the same capability +
    //    guardrail context an operator's pane gets.
    //  - the `--settings <hook file>` pair, for the SAME reason and from the
    //    same blind spot: the identity shim is what appends it for a hand-typed
    //    `claude`, and a direct exec has no shim in the chain, so an autonomous
    //    session got NO `SessionStart`/`PreCompact`/`Stop` hook at all —
    //    including the `SessionStart` policy injection that
    //    `QONTINUI_POLICY_INJECTION` now defaults to ON. One value, not
    //    variadic, so unlike `--add-dir` it cannot swallow the trailing prompt;
    //    it still sits ahead of the `--` with everything else.
    //  - the attached-form `--add-dir=<sibling>` tokens.
    //  - the `--` end-of-options terminator immediately before the trailing
    //    positional prompt.
    //
    // Everything sits BEFORE the `--`, so the trailing-positional-prompt
    // discipline the regression tests below guard is preserved. `spec.permission`
    // (DangerouslySkip) and `spec.session_id` (the pinned id) are emitted ahead
    // of this tail by the seam, and the operator's launch template layers in
    // between — with no operator config the output is byte-identical to the
    // historical hand-built argv.
    let mut extra_required = Vec::with_capacity(add_dir_args.len() + hook_settings_args.len() + 4);
    if let Some(carrier) = system_prompt {
        extra_required.extend(carrier.argv());
    }
    extra_required.extend(hook_settings_args);
    extra_required.extend(add_dir_args);
    extra_required.push("--".to_string());
    extra_required.push(prompt);

    let spec = LaunchSpec {
        permission: PermissionMode::DangerouslySkip,
        session_id: Some(pinned_session_id.to_string()),
        name: session_name.map(str::to_string),
        model: launch_model,
        effort: launch_effort,
        extra_required,
        ..Default::default()
    };
    // The command-line budget (finding 5ee03a46): every caller here is a direct
    // `CreateProcessW` exec on Windows, where a command line past 32767 UTF-16
    // units fails the spawn with os error 206 before `claude` runs. A trailing
    // prompt (the Merge Shepherd's ~27 KB playbook) or an inline system prompt
    // that would cross the budget is moved to a file; an argv within budget is
    // returned byte for byte, so every ordinary spawn keeps its shape.
    crate::session::spawn_prompt::fit_argv_to_command_line(render_argv(
        &spec,
        launch_cfg,
        &claude_bin,
    ))
}

/// Run a gate continuation as a VISIBLE terminal session (Decision 1/2/3).
///
/// Opens a pop-out terminal window and creates a terminal session whose PTY
/// child IS the `claude` CLI launched with the prompt as a positional argv
/// (`claude "<prompt>"`). The prompt is therefore visible in scrollback and the
/// session behaves identically to the operator launching it — no PTY-readiness
/// race, no shell wrapping, and (critically) the session is INTERACTIVE so an
/// `AskUserQuestion` inside it is answerable. We deliberately do NOT use
/// `--print`: that flag is single-shot/non-interactive and would defeat the
/// plan's acceptance (operator interaction inside the spawned session).
///
/// The pre-acquired isolated-edit `ctx` (its claim heartbeat) is MOVED into the
/// terminal session via [`crate::commands::terminal::create_terminal_session_backend`]
/// so the heartbeat lives for the visible session's lifetime and releases on
/// close — the same claim bookkeeping the headless path holds.
///
/// Lifecycle posts: `spawn-complete` once the session has STARTED (see
/// [`await_continuation_start`] — a created PTY is not a started session);
/// `spawn-failed` on ANY failure along the way (no Tauri app handle, missing
/// managed state, window/session creation error, or a session that never
/// started in [`CONTINUATION_START_MAX_ATTEMPTS`] attempts). `Ok(_)` therefore
/// means "started", which is what the caller's `spawned` outcome claims; the
/// [`TerminalStart`] names the session id that started and, when it had
/// ALREADY exited by its verdict, the terminal whose exit path the caller fires
/// once `spawned` is posted (see the tail of [`run_claimed_continuation`]).
async fn run_continuation_terminal(
    agent_id: uuid::Uuid,
    workdir: &str,
    payload: &GateContinuationPayload,
    // The CONSUMING device — the id this runner POSTed the continuation-consume
    // claim under. coord's outcome UPDATE carries
    // `AND continuation_consumed_by = $3`, so this is the id the spawned session
    // must present to write its own work outcome; it is injected into the PTY as
    // `QONTINUI_GATE_DEVICE_ID` and reused by the exit fallback.
    device_id: uuid::Uuid,
    // The `claude` binary the caller resolved and probed before its claim — the
    // first attempt execs exactly this, so the probe and the exec name one file.
    // A never-started retry re-resolves (the CLI may have moved mid-reinstall).
    claude_bin: String,
    ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    // The anchor reservation the guard left behind. Every early `Err` below
    // drops it, which releases the anchor; the `Ok` arm hands it to the
    // registry once the live entry exists.
    reservation: AnchorReservation,
    // The Claude session id to pin on the FIRST start attempt, minted by the
    // caller before the worktree allocate so the allocation is bound to it (see
    // `run_claimed_continuation`). A never-started retry pins a fresh id
    // instead; the id that actually started is returned.
    pinned_session_id: uuid::Uuid,
    // Why the worktree acquire failed, when this continuation is running in the
    // fallback cwd because of it; `None` when a worktree was acquired or none
    // was intended. Becomes the runner's note in the system prompt.
    no_worktree_cause: Option<&str>,
    // Marked while an attempt's terminal is created and watched, and taken back
    // between attempts: only a start with no terminal is ended by a stop.
    progress: &stopping::StartProgress,
) -> anyhow::Result<TerminalStart> {
    use std::sync::Arc;

    // The one place the overloaded `gate_id` slot is disambiguated for this
    // spawn: `Some` only for a genuine gate continuation (a work-unit DAG
    // dispatch has no `coord.gates` row). Drives BOTH producers — the env
    // injection below and the PTY-exit fallback via the registry entry.
    let reportable_gate = reportable_gate_id(payload);

    // NOTE: agent-registry spawn authorization for this path is enforced in
    // `run_gate_continuation_inner` (step 1b), alongside the other local
    // guards and BEFORE the coord consume claim. It deliberately does NOT run
    // here: by this point the claim has been taken, so a refusal would consume
    // the gate row at coord and strand the work. Do not add a check here.

    // Reach the managed Tauri state from this backend task via the process-
    // global AppHandle (set in main.rs::setup). If the runner has no Tauri
    // runtime (headless/unit-test context) we cannot open a window — report
    // spawn-failed and bail rather than silently dropping the continuation.
    let app = match crate::tauri_app_handle::current() {
        Some(a) => a,
        None => {
            let reason = "no Tauri AppHandle (runner has no webview runtime) — \
                          cannot open a visible terminal";
            warn!("agent_runtime: gate-continuation terminal: {reason}");
            // No create was attempted: no child ran in the tree.
            remove_unspawned_continuation(ctx, false, reason).await;
            report_spawn_failed(agent_id, reason, None, 0, None).await;
            return Err(anyhow::anyhow!(reason));
        }
    };

    use tauri::Manager;
    let terminal_manager = match app.try_state::<Arc<crate::terminal::TerminalManager>>() {
        Some(s) => s.inner().clone(),
        None => {
            let reason = "TerminalManager state not managed — cannot create terminal session";
            warn!("agent_runtime: gate-continuation terminal: {reason}");
            remove_unspawned_continuation(ctx, false, reason).await;
            report_spawn_failed(agent_id, reason, None, 0, None).await;
            return Err(anyhow::anyhow!(reason));
        }
    };
    let session_registry = match app.try_state::<Arc<crate::session::SessionRegistry>>() {
        Some(s) => s.inner().clone(),
        None => {
            let reason = "SessionRegistry state not managed — cannot register terminal session";
            warn!("agent_runtime: gate-continuation terminal: {reason}");
            remove_unspawned_continuation(ctx, false, reason).await;
            report_spawn_failed(agent_id, reason, None, 0, None).await;
            return Err(anyhow::anyhow!(reason));
        }
    };

    // The continuation lands DOCKED in the MAIN window's terminal grid (a visible
    // tab the operator actually sees) rather than an invisible pop-out window. The
    // session create below does NOT assign a window, so it renders on `main`. We
    // deliberately do not call `open_terminal_window` here — a pop-out is invisible
    // to the operator and would otherwise require a reassignment step.

    // Title: prefer the anchor_key, else a generic gate-continuation label.
    let spawn_name = payload
        .session_name
        .as_deref()
        .and_then(crate::session::launch_spec::sanitize_session_name);
    let title = spawn_name.clone().unwrap_or_else(|| {
        payload
            .anchor_key
            .clone()
            .unwrap_or_else(|| "Gate continuation".to_string())
    });

    // Resolve `claude` to an ABSOLUTE launchable path, same as the
    // condition-check terminal and for the same reason: this spawns via the
    // identical direct-PTY/CreateProcessW backend, so a bare "claude" would
    // resolve to the extensionless identity-shim script and fail with os
    // error 193 (see `resolve_claude_bin` doc comment). The prompt is the
    // trailing positional arg — interactive form, NOT `--print` (see the fn
    // doc: interactivity is required). Inject `--dangerously-skip-permissions`
    // (same as the worker-tab spawn path) so the continuation /implement-plan
    // session does not stall on interactive Bash permission prompts — an
    // unattended gate continuation has no operator to answer them. Resolved by
    // the caller (step 1c), before its spawn-readiness probe and claim.
    let mut claude_bin = claude_bin;
    // Phase 2c — `--add-dir=<sibling>` (attached form — see the
    // build_continuation_claude_command doc) for each non-cwd worktree of this
    // continuation's context so the launched `claude` can edit sibling repos
    // that materialized on disk but aren't the process cwd. Flags MUST precede
    // the trailing positional prompt arg. Empty for single-repo continuations.
    let add_dir_args = ctx
        .as_ref()
        .map(|c| c.claude_add_dir_args())
        .unwrap_or_default();
    // Account selection: pin the most-available (token-bearing) account so the
    // continuation does not spawn under a quota-exhausted default and die
    // instantly (the bug: continuations spawned under the runner's boot account
    // even when it was out of tokens). The resolved dir is threaded to the PTY
    // as `CLAUDE_CONFIG_DIR` via `capture_hint.config_dir` (consumed by
    // `create_terminal_session_backend`) AND resolves the per-account operator
    // launch template for the shared launch seam below. Resolved BEFORE the argv
    // build so its per-account command can layer in. The account is this
    // spawn's OWN pick (`resolve_account_for_spawn`), never the shared resolved
    // dir read back after it.
    let crate::ai_provider::ResolvedSpawnAccount {
        dir: selected_config_dir,
        source: config_dir_source,
        ..
    } = resolve_account_for_spawn(None).await;
    // The `--add-dir` siblings as the launch names them, for the stall report's
    // per-sibling trust readings.
    let add_dirs: Vec<String> = add_dir_args
        .iter()
        .filter_map(|a| a.strip_prefix("--add-dir=").map(str::to_string))
        .collect();

    // Compose the spawn argv through the shared launch seam so the operator's
    // global + per-account launch flags layer onto the required autonomous
    // flags (see build_continuation_claude_command). With no operator config
    // the argv is byte-identical to the historical hand-built vector.
    //
    // The argv itself is built AFTER coord-mcp provisioning below, because it
    // carries the runner-context briefing and that briefing's memory clause is
    // gated on the per-session provisioning OUTCOME (plan
    // `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`).
    let launch_cfg =
        crate::session::launch_spec::LaunchConfig::from_settings(selected_config_dir.as_deref());

    // First repo (if any) is the session's intent_repo for coord attribution.
    let intent_repo = payload.repos.first().cloned();

    // Fail loud, not a 401 zombie: `None` here means no credential-valid account
    // was resolved, so `CLAUDE_CONFIG_DIR` would be left unset and the PTY would
    // inherit the ambient default. That is only safe if the ambient default
    // itself has live credentials; otherwise the continuation would spawn a
    // `claude` that immediately dies with `401 ... Please run /login`, leaving a
    // dead terminal the operator can't diagnose. Abort with an actionable
    // reason so coord/the operator sees WHY instead of a blank 401 pane.
    if selected_config_dir.is_none()
        && !crate::ai_provider::oauth_refresh::default_location_has_valid_credentials()
    {
        let instance = crate::instance::instance_name().unwrap_or_else(|| "primary".to_string());
        let reason = format!(
            "no authenticated Claude account on this runner — run /login (instance={instance})"
        );
        warn!("agent_runtime: gate-continuation terminal aborted — {reason}");
        remove_unspawned_continuation(ctx, false, &reason).await;
        report_spawn_failed(agent_id, &reason, None, 0, None).await;
        return Err(anyhow::anyhow!(reason));
    }

    // The start-verdict loop (2026-10-01, merytshost: three continuations whose
    // PTY printed `exec: claude: not found` and exited in under 100 ms, each
    // then reported as `work_unreported` — "ran and said nothing" — when the
    // runner's own lifecycle store recorded them `never-started`). A PTY that
    // was CREATED is not a session that STARTED, and coord's outcome contract
    // makes the difference irreversible: once `spawned` is posted the only
    // legal next write is a `work_*` token (`spawned → spawn_failed` is
    // refused), and nothing re-delivers a claimed continuation. So the
    // `spawned` verdict is withheld until [`await_continuation_start`] has
    // seen the session start, a never-started attempt is retried locally
    // (bounded by [`CONTINUATION_START_MAX_ATTEMPTS`]), and only an
    // exhausted retry surfaces as an `Err` — which the caller posts as the
    // FIRST outcome, `spawn_failed: <detail>`, the token gate_doctor flags at
    // once.
    let mut ctx = ctx;
    let mut attempt: u32 = 1;
    // coord's launch decision, validated and logged once for every attempt
    // below. The model binds into `LaunchSpec.model`, the effort into
    // `LaunchSpec.effort`.
    let launch = payload.launch.resolve();
    launch.log(
        LaunchSeam::Terminal,
        &format!("gate continuation agent={agent_id}"),
    );
    loop {
        // Pre-pin the Claude session id (#548 Phase 1): the registry records
        // synchronously at spawn instead of mtime-guessing from transcripts.
        // Attempt 1 runs under the caller's id — the one the worktree allocate
        // carried. A never-started retry gets a fresh id: the dead pane stays
        // visible under the old one and its coord session row was just closed,
        // so the id is never reused (the CLI also refuses a reused id).
        let attempt_session_id = continuation_attempt_session_id(attempt, pinned_session_id);
        let pinned_session_id = attempt_session_id.to_string();

        // Durable lifecycle capture: this backend path never fires the frontend
        // `terminal_session_record_open`, so without a hint a restart loses the
        // continuation. `config_dir` is now the SELECTED account dir (above): it
        // both sets `CLAUDE_CONFIG_DIR` for the spawn AND keeps restore consistent
        // (`buildResumeCmd` resumes under the same dir). `None` (single-account /
        // Manual default) keeps the prior behavior. RISK note: the id resolver
        // scans config dirs first-hit-wins, but worktree paths are
        // per-continuation-unique, so cross-account binding stays low-probability.
        // Page placement: the continuation lands on its KIND's page
        // (`post-merge-<n>`, `impl-<n>`, `fixer-<n>`, …; see
        // `terminal::spawn_pages`), opening the next page of that kind when the
        // current one is full. A page's load is `terminal::page_placement`'s
        // (live terminals plus the rows a boot restore is about to bring back).
        // The page id is persisted in the durable record, so a restart re-lands
        // the session on the same page. The placement is a reservation until the
        // create below returns.
        let placement = crate::terminal::spawn_pages::place(
            crate::terminal::spawn_pages::SpawnGroup::classify(
                spawn_name.as_deref(),
                Some(payload.initial_prompt.as_str()),
            ),
            || {
                crate::terminal::page_placement::page_loads(
                    &terminal_manager,
                    crate::terminal::page_placement::lifecycle_store(&app).as_deref(),
                )
            },
        );
        let target_page = placement.page_id().to_string();

        let mut capture_hint = crate::commands::terminal::SessionCaptureHint {
            config_dir: selected_config_dir.clone(),
            working_dir: workdir.to_string(),
            title: title.clone(),
            spawn_name: spawn_name.clone(),
            page_id: Some(target_page.clone()),
            // Matches the `--session-id` in the spawn argv → synchronous record.
            claude_session_id: Some(pinned_session_id.clone()),
            zone_index: None,
            // Autonomous gate continuation → pin the agent git identity on the PTY.
            inject_agent_git_identity: true,
            // The AUTHORITATIVE producer's wiring: tell the session which gate it is
            // (`QONTINUI_GATE_ID`) and which device claimed the continuation
            // (`QONTINUI_GATE_DEVICE_ID`), so a session-close skill can POST
            // `work_completed` / `work_abandoned` — the only honest answer to "did
            // the work happen?", which the runner itself cannot observe. `None` for
            // a work-unit dispatch: nothing injected, and the session correctly
            // reads the absent variables as "no gate to report to".
            gate_identity: reportable_gate.map(|gate_id| crate::commands::terminal::GateIdentity {
                gate_id,
                consuming_device_id: device_id,
            }),
            // A gate continuation is NEW work, not the continuation of a coord
            // session row — no parent. The row is still keyed by the id this
            // session runs under, so its own `coord_report_status` resolves it.
            coord_lineage: Some(
                crate::commands::terminal::CoordSessionLineage::for_pinned_session(
                    &pinned_session_id,
                ),
            ),
            // Settled below, from the SAME carrier the argv is built from.
            policy_delivery: None,
            spawn_origin: continuation_spawn_origin(payload),
        };

        // Provision `.mcp.json` so this continuation can reach coord coordination
        // tools (`coord_register_gate` over /mcp) and `coord-acting-bearer.sh` for
        // the operator-scoped write surface — closing the reach gap where gate
        // continuations (a primary place follow-up gates get registered) had no
        // coord identity and fell back to the operator-bearer stopgap. Uses the
        // runner's own device JWT; guarded against non-verifying bearers + clobber.
        // Device-JWT sessions get the loopback live-token PROXY shape, so the
        // ACTUALLY-BOUND API port must come from the managed AppState. Phase 3a:
        // when AppState isn't reachable we pass `None` (fail-closed) rather than the
        // env-default 9876 — that default is wrong on secondary/temp runners and
        // writes a dead-but-valid-looking proxy config (the F1 root cause).
        // Provisioning then refuses the device-path write + drops a degraded
        // breadcrumb instead of pointing the session at a port nothing serves.
        let bound_port = app
            .try_state::<Arc<crate::commands::AppState>>()
            .map(|s| crate::mcp::types::runner_api_port(s.inner()));
        let coord_mcp =
            crate::coord_mcp::provision_coord_mcp_for_session_off_worker(workdir, bound_port, None)
                .await;
        // What `<workdir>/.claude/` serves, for the briefing's `[served-corpus: …]`
        // header line. Bounded, off the runtime worker, fail-soft to UNKNOWN.
        let served = crate::served_corpus::probe_async(workdir).await;

        // The argv, built HERE rather than beside `launch_cfg` above: the briefing
        // it carries gates its memory clause on `coord_mcp`, which the call
        // immediately above is what decides. Only the RENDER moved — provisioning
        // still runs exactly where it did, after the account-credential abort, so no
        // aborted continuation gains a `.mcp.json` it never had before.
        //
        // Phase 1b: the generic runner context PLUS coord's dispatch-time brief.
        // This is the TERMINAL presentation arm; the HEADLESS arm is the other half
        // of the same seam and composes the brief into its prompt in
        // `run_claimed_continuation` (it has no `--append-system-prompt` seam of
        // its own). A brief appended at only one of them reaches only one spawn
        // path. The briefing is then composed with the tenant's cached policy body
        // into one `--append-system-prompt-file` when that cache exists (plan
        // `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`), and
        // stays inline otherwise. WHOSE body: the tenant a new session in
        // `workdir` resolves to (plan
        // `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
        // Design §6) — a stated tenant only; anything else composes no body.
        let policy_tenant =
            crate::mcp::policy_tenant::new_session_policy_tenant(std::path::Path::new(workdir))
                .await;
        let prompt_carrier = crate::session::spawn_prompt::resolve_system_prompt_carrier(
            Some(compose_continuation_terminal_system_prompt(
                crate::terminal::runner_context(
                    crate::terminal::spawn_seam_api_port(),
                    coord_mcp,
                    &served,
                ),
                payload.brief.as_ref(),
                ctx.as_ref().map_or(&[][..], |c| c.sibling_notes.as_slice()),
                workdir,
                no_worktree_cause,
            )),
            policy_tenant,
        );
        // The marker the policy hook's route trusts as proof of delivery — taken
        // from the very carrier the argv uses, never recomputed.
        let policy_delivery = prompt_carrier.as_ref().and_then(|c| c.policy_delivery());
        let argv = build_continuation_claude_command(
            claude_bin.clone(),
            &pinned_session_id,
            spawn_name.as_deref(),
            add_dir_args.clone(),
            payload.initial_prompt.clone(),
            prompt_carrier,
            // Direct exec — no identity shim in the chain to append `--settings`,
            // so the hook carrier has to be spelled out here or this session runs
            // with no SessionStart/PreCompact/Stop hook at all. A GATE
            // continuation gets the Stop-armed carrier unless the flag is
            // explicitly `off`: it is the unattended population whose turn end
            // must be checked (plan 2026-10-28-finished-gate-continuations-…).
            crate::session::claude_hook::spawn_settings_args(reportable_gate.is_some()),
            &launch_cfg,
            launch.spec_model(),
            launch.spec_effort(),
        );
        // ...unless an operator template put a replacement prompt in the final
        // argv (the uniform rule, `spawn_prompt::argv_carries_replacement_prompt`).
        capture_hint.policy_delivery =
            crate::session::spawn_prompt::delivery_unless_replacement(policy_delivery, &argv);
        let command = Some(argv);

        // Bundle /vet-plan and /implement-plan into the session cwd so they resolve
        // as project slash commands regardless of the device's ~/.claude. Then do
        // the same for the fleet SKILLS (.claude/skills/<name>/SKILL.md): a device
        // with no qontinui-claude-config checkout has no skills dir at all. Both
        // run on the blocking pool. Each pass joins a registry fetch and polls a
        // `git ls-files` child, and on 2026-10-27 twenty of them ran one after
        // another, each holding a worker (plan
        // 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap, D2).
        {
            let wd = workdir.to_string();
            crate::spawn_off_worker::run_provisioning_off_worker(workdir, move || {
                crate::fleet_commands::provision_fleet_commands_for_session(&wd);
                crate::fleet_skills::provision_fleet_skills_for_session(&wd);
            })
            .await;
        }
        // And the named-subagent defs (embedded floor + checkout overlay). Off
        // the async worker: the ownership probe may run git per destination.
        {
            let wd = workdir.to_string();
            let _ = spawn_blocking_tracked(move || provision_agent_definitions_recorded(&wd)).await;
        }

        // The PTY seam derives workspace trust for the pinned account through the
        // trust gate's SYNC door, which can only read the dial cache. Warm it here,
        // from the one async context on this path, so that decision is made on the
        // tenant's dial rather than on a cold cache (which would withhold the mint
        // and leave an unattended, interactive `claude` facing the trust dialog).
        // BEFORE the gate below: a cold warm can take seconds, and nothing slow may
        // sit between the gate's release and the PTY. A snapshot that ages past its
        // TTL during a hold is still the tenant's answer (`Stale`), not a cold one.
        crate::claude_session::trust_gate::warm_dial().await;

        // Unattended spawn gate (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box,
        // D1): pace this PTY spawn and hold it while the machine reads WARN or
        // CRITICAL — here, after the claim, the worktree and every slow await, so the
        // reading it releases on is the one the PTY opens under. A hold keeps the
        // claimed work; the seam below still refuses at CRITICAL once the load
        // episode's deadline has passed. This continuation holds its coord claim,
        // so it runs through coord's device drain (round-3 review B1): the drain is
        // a dispatch filter, and a drain that arms during the hold is logged, never
        // waited for. Every start attempt is paced, retries included.
        let unattended_slot = crate::unattended_spawn_gate::admit(
            if payload.dispatch_id.is_some() {
                crate::coord_drain_state::SpawnOrigin::UnitContinuation
            } else {
                crate::coord_drain_state::SpawnOrigin::GateContinuation
            },
            "gate-continuation terminal",
            &payload
                .dispatch_id
                .map(|d| format!("dispatch:{d}"))
                .or_else(|| payload.gate_id.map(|g| format!("gate:{g}")))
                .unwrap_or_else(|| pinned_session_id.clone()),
        )
        .await;

        // This launch's preconditions, for a `spawn_stalled` report should the
        // start window end on a live PTY with no transcript. Taken BEFORE the
        // create (whose trust gate may write), like the headless seam's, so the
        // readings answer "would this spawn have faced a trust prompt?" — the
        // cwd's, its primary checkout's, and every `--add-dir` sibling's — and
        // the credential ladder has the window to settle. Report-only.
        // Deliberately AFTER the unattended gate: the readings must describe the
        // tree the PTY opens on, not the one before a hold of up to minutes. It is
        // synchronous (no awaits) but does real file reads — the account config,
        // once per trust reading — and leaves its credential ladder running in the
        // background, so it is the one non-trivial step between release and create.
        let preconditions = SpawnPreconditions::evaluate(
            workdir,
            None,
            selected_config_dir.as_deref(),
            config_dir_source.as_str(),
        )
        .with_add_dirs(&add_dirs);

        progress.begun();
        // The create is SYNCHRONOUS (ConPTY open, `CreateProcess`, coord row
        // registration). One was measured at 38 s on 2026-10-27. So it runs on the
        // blocking pool instead of holding an async worker for that whole time
        // (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap,
        // D2). Everything it needs is moved in: the managers are `Arc` clones and
        // the `AppHandle` is a handle clone. (Boot resume, account migration and
        // the respawn receiver keep their create inline for cancel safety; see
        // `resume_door.rs`.)
        let result = {
            let (tm, sr, app, title, workdir) = (
                terminal_manager.clone(),
                session_registry.clone(),
                app.clone(),
                title.clone(),
                workdir.to_string(),
            );
            let (slug, topic, repo, isolated) = (
                payload.anchor_key.clone(),
                payload.anchor_key.clone(),
                intent_repo.clone(),
                ctx.take(),
            );
            crate::spawn_off_worker::run_terminal_create_off_worker(move || {
                crate::commands::terminal::create_tracked_terminal_session_backend(
                    &tm,
                    &sr,
                    app,
                    title,
                    workdir,
                    slug,
                    topic,
                    repo,
                    command,
                    isolated,
                    capture_hint,
                    Some(target_page),
                    // UNATTENDED spawn — resource_override: false, i.e. this path
                    // RESPECTS the critical floor. A gate continuation is brand-new
                    // autonomous work with nobody at the keyboard to answer a
                    // dialog, and it is exactly the class of spawn that piled
                    // `claude` + `rustc` onto an already-starved box on the night
                    // of the incident. Refusing here is NOT a silent
                    // forever-refusal: the `Err` arm below calls
                    // `report_spawn_failed`, so coord learns the continuation did
                    // not start and can re-dispatch it once the box breathes — the
                    // same defer-don't-reject posture `ci_node::admission` takes
                    // for CI work.
                    false,
                )
            })
            .await
        };
        // The terminal is listed by the manager now (or the create failed), so the
        // reservation would only double-count it.
        placement.release();

        let (terminal_id, coord_session_id) = match result {
            Ok(created) => created,
            Err(e) => {
                // The seam's typed cause (resource guard / unlaunchable
                // program), kept for step 4's D5 decision before the failure
                // is taken apart below.
                let seam_cause = e.failure.cause.clone();
                // The failed create hands the context back unparked. Its tree is
                // removed before the report — once, under this continuation's
                // own post, whose `agent_id` is the context's — when the
                // typed failure says no child started AND this is the first
                // attempt; see [`continuation_create_failure_handoff`].
                let (ctx_back, child_started, message) =
                    continuation_create_failure_handoff(e, attempt);
                // The PTY seam returns text, so a trust-gate refusal arrives as the
                // gate's own `spawn_blocked …` string rather than as the typed
                // `SpawnBlocked` the headless funnel downcasts. Classify it by its
                // prefix — the same device the resource guard uses — so the
                // lifecycle post says `blocked` for a spawn that never started a
                // child, instead of `exited`, and carries the refusal verbatim
                // (it names the failing conjuncts) rather than wrapped as a create
                // failure.
                let (reason, phase) = classify_pty_spawn_error(&message);
                remove_unspawned_continuation(ctx_back, child_started, &reason).await;
                // No PTY opened (the seam's CRITICAL refusal after a
                // `hold_deadline` release among the causes): give the gate's slot
                // back, so the next unattended spawn is not paced behind it.
                unattended_slot.refund();
                report_spawn_failed_in_phase(agent_id, &reason, None, 0, None, phase).await;
                return Err(pty_spawn_error(message, seam_cause, &claude_bin));
            }
        };

        // Withhold the verdict until the session has demonstrably started (its
        // pinned transcript exists), has outlived the start window, or has died
        // without starting. See [`await_continuation_start`].
        //
        // A live PTY with no transcript past the window is NOT a start (plan
        // `2026-11-27-runner-spawned-continuations-park-on-claude-code-worktree-trust-prompt`,
        // Phase 2). Known-absent and output-quiet, the runner has closed its
        // own pane and the verdict is `Stalled`, handled below on the
        // never-started path; on an UNKNOWN location, or a pane still
        // producing output at the ceiling, the pane stays open and the verdict
        // is `Started`. Either way the stall is reported first. What each
        // verdict does next — and where its context goes — is
        // [`continuation_attempt_step`].
        let transcripts =
            continuation_transcripts(selected_config_dir.as_deref(), workdir, &pinned_session_id);
        let settled = await_continuation_start(&terminal_manager, &terminal_id, &transcripts).await;
        if let Some(stalled) = &settled.stalled {
            let (silent, pid, facts) = terminal_stall_report(stalled, settled.close);
            report_spawn_stalled(agent_id, &preconditions, silent, pid, Some(facts)).await;
        }
        let step = continuation_attempt_step(settled, attempt, &terminal_manager, &terminal_id);
        // A launch that recorded no turn (retry or exhausted): a pane that died
        // within ~100 ms can exit before its coord session id was set, so its
        // exit hook never closed the coord row. Close it here (idempotent if
        // the hook did).
        if matches!(
            step,
            AttemptStep::Retry { .. } | AttemptStep::Exhausted { .. }
        ) {
            if let Some(coord_id) = coord_session_id {
                if let Err(e) = session_registry.close_by_id(coord_id) {
                    debug!(
                        "agent_runtime: never-started continuation coord session \
                         {coord_id} close: {e}"
                    );
                }
            }
        }
        match step {
            AttemptStep::NotRetried { reason, ctx: held } => {
                // The operator closed the pane inside the window (its close
                // already released the claim, and reopening what the operator
                // closed would be wrong), or the runner's own close of a
                // stalled pane did not complete. Neither is retried, and a
                // context still held goes to the remover, which keeps the tree.
                warn!("agent_runtime: gate-continuation terminal_id={terminal_id}: {reason}");
                remove_unspawned_continuation(held, true, &reason).await;
                report_spawn_failed(agent_id, &reason, None, attempt.saturating_sub(1), None).await;
                // door-scan: keep(post-child) the pane ran a child; its close released the claim, or a held context went to the remover above
                return Err(anyhow::anyhow!(reason));
            }
            AttemptStep::Retry {
                detail,
                ctx: inherited,
            } => {
                // A launch that recorded no turn — a PTY that died without a
                // transcript, or a live, quiet one the runner closed — cannot
                // have done work, so the bounded retry cannot duplicate any.
                warn!(
                    "agent_runtime: gate-continuation terminal_id={terminal_id} never started \
                     (attempt {attempt}/{CONTINUATION_START_MAX_ATTEMPTS}): {detail} — \
                     retrying in {}s",
                    CONTINUATION_START_RETRY_DELAY.as_secs()
                );
                // The retry inherits the worktree claim: taken back off the dead
                // pane (which is left visible, and not killed: its pid is gone,
                // and a kill aimed at a dead pid can land on a reused one), or
                // taken off the stalled pane before the runner closed it.
                ctx = inherited;
                attempt += 1;
                // Nothing of this start runs now: a stop may end it here.
                progress.waiting();
                tokio::time::sleep(CONTINUATION_START_RETRY_DELAY).await;
                // Re-resolve: the first resolution may itself have run
                // inside the reinstall window and fallen back to the bare
                // name.
                claude_bin = spawn_blocking_tracked(resolve_claude_bin)
                    .await
                    .unwrap_or_else(|_| claude_bin_path());
                // door-scan: keep(retry) the context, taken back off the dead or closed pane, carries into the next attempt
                continue;
            }
            AttemptStep::Exhausted {
                reason,
                exit_code,
                ctx: held,
            } => {
                warn!("agent_runtime: gate-continuation terminal_id={terminal_id} {reason}");
                // A stalled final attempt's context was taken off the pane the
                // runner closed, so it is held here rather than parked on a pane:
                // the remover keeps the tree (a child ran in it) and logs that.
                // A never-started attempt's context is still parked on its dead
                // pane, and this is `None`.
                remove_unspawned_continuation(held, true, &reason).await;
                report_spawn_failed(
                    agent_id,
                    &reason,
                    exit_code.map(i64::from),
                    attempt.saturating_sub(1),
                    None,
                )
                .await;
                // `reservation` drops on this return and releases the anchor.
                // door-scan: keep(post-child) never-started attempts ran a child in this tree; a never-started context is parked on its pane, a stalled one went to the remover above
                return Err(anyhow::anyhow!(reason));
            }
            AttemptStep::HeldUnknown {
                reason,
                ctx: held,
                pane_live,
                child,
            } => {
                // The runner's close of a stalled pane did not complete and its
                // child may still be running. Post neither `spawned` (no start
                // was observed) nor `spawn_failed` (something may be running);
                // the stall was reported above as `close_outcome: unknown_held`.
                // The hold is LOUD and BOUNDED: see [`hold_unobserved_start`].
                error!(
                    "agent_runtime: gate-continuation terminal_id={terminal_id} gate={:?} \
                     anchor={:?} child={child:?}: {reason} — its anchor and claim are HELD, no \
                     outcome posted, until the child exits or {}s pass",
                    reportable_gate,
                    payload.anchor_key,
                    CONTINUATION_UNOBSERVED_HOLD_BOUND.as_secs()
                );
                let unobserved = unobserved_start_hold(
                    &terminal_manager,
                    reservation,
                    &terminal_id,
                    reportable_gate,
                    pane_live,
                    held,
                    child,
                    &transcripts,
                );
                // door-scan: keep(handed-back) a live pane holds the context and the registry the anchor; otherwise both ride in the returned hold
                return Ok(TerminalStart {
                    session_id: attempt_session_id,
                    exited_terminal: None,
                    unobserved: Some(unobserved),
                });
            }
            AttemptStep::LetGo => {
                // Started, as far as this runner will ever know: the stop let
                // the pane go to its holder, where the session lives on and
                // reports its own result. Returned at once, because `spawned`
                // has to be recorded in the seconds this process has left: no
                // registration, focus event or lifecycle post for a pane this
                // runner no longer holds.
                info!(
                    "agent_runtime: gate-continuation terminal_id={terminal_id} was let go to its \
                     holder by this runner's stop before its first turn was seen; it lives on \
                     and counts as started"
                );
                // door-scan: keep(spawned) the session lives on in its tree
                return Ok(TerminalStart {
                    session_id: attempt_session_id,
                    exited_terminal: None,
                    unobserved: None,
                });
            }
            AttemptStep::EndedByStop => {
                // The stop ended the pane and no turn was recorded, so none can
                // follow and starting again repeats no work.
                warn!(
                    "agent_runtime: gate-continuation terminal_id={terminal_id} was ended by this \
                     runner's stop before its first turn"
                );
                // door-scan: keep(post-child) the pane ran a child, so its tree is kept
                return Err(stopping::refusal(
                    "the runner's stop ended this session's terminal before its first turn",
                ));
            }
            AttemptStep::Started {
                pty_alive,
                ctx: held,
            } => {
                // Register in the live continuation-session registry so P3 (dedup by
                // anchor_key) sees this session as live until
                // its PTY exits (reaped lazily by the guard's liveness prune).
                // `reportable_gate` (not `payload.gate_id`) so the PTY-exit fallback
                // never posts an outcome against a work-unit `dispatch_id`.
                // The hand-over inserts the live entry and gives the permit
                // back under ONE lock acquisition, so no same-anchor dispatch can
                // observe the anchor held by neither — and the permit is consumed,
                // so nothing of this dispatch's can touch the anchor again.
                reservation.handed_to_registry(terminal_id.clone(), reportable_gate, None);
                // A context is held here only when a transcript appeared across
                // the runner's own close of a stalled pane: the session started
                // and is gone. Its tree ran a child, so the remover keeps it.
                remove_unspawned_continuation(
                    held,
                    true,
                    "the stalled pane's session started across the runner's close",
                )
                .await;
                // A session that STARTED and has already exited (at the verdict,
                // or in the instant between the verdict and the hand-over above)
                // ended before it was registered, so its PTY exit hook found
                // nothing and posted nothing. The CALLER fires the exit path for
                // it after posting `spawned` — see this fn's doc. If the hook is
                // merely running late, whichever deregisters first reports and
                // the other is a no-op.
                let exited =
                    stopping::started_has_ended(&terminal_manager, &terminal_id, pty_alive);
                // The session is intentionally left on `main` (docked, visible) — no
                // pop-out window was opened, so there is nothing to reassign it to.
                info!(
                    "agent_runtime: gate-continuation terminal session started \
                 terminal_id={terminal_id} coord_session={coord_session_id:?} \
                 agent_id={agent_id} attempt={attempt}"
                );
                // Surface the freshly-created continuation to the operator: emit a
                // `terminal-focus-request` so the frontend (a) switches the main view
                // to the Terminal panel and (b) selects this tab. Without this the tab
                // is appended off-screen / un-selected and the operator sees nothing.
                // SCOPED to the MAIN window (`emit_to`, NOT bare `emit`) so a pop-out
                // window is not yanked to this tab — `terminal-created` is a global
                // broadcast, but a focus action must target only `main`.
                emit_terminal_focus_request(&app, &terminal_id, continuation_spawn_origin(payload));
                report_spawn_complete(agent_id, None, Some("gate continuation (terminal)"), None)
                    .await;
                // door-scan: keep(spawned) the started session holds the context
                return Ok(TerminalStart {
                    session_id: attempt_session_id,
                    exited_terminal: exited.then_some(terminal_id),
                    unobserved: None,
                });
            }
        }
    }
}

/// The Claude session id a terminal continuation's start `attempt` (1-based)
/// runs under: the caller's pinned id on attempt 1, a fresh one on every
/// never-started retry.
fn continuation_attempt_session_id(attempt: u32, pinned: uuid::Uuid) -> uuid::Uuid {
    if attempt <= 1 {
        pinned
    } else {
        uuid::Uuid::new_v4()
    }
}

/// The door name a gate continuation's removal logs under.
const CONTINUATION_DOOR: &str = "gate continuation";

/// Remove a gate continuation's fresh tree after a spawn that failed with
/// `reason`, when no child ran in it (plan
/// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
/// Phase 3). Awaited BEFORE the caller's own spawn-failed post, which is the
/// allocation's one report — the context's `agent_id` is the continuation's —
/// so this removes and never reports. `child_started == true` keeps every
/// tree (logged). `None` (no worktree acquired) does nothing and returns
/// `None`; otherwise the removal's report is returned, which a door may
/// ignore — the removal has already logged every tree's outcome.
async fn remove_unspawned_continuation(
    ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    child_started: bool,
    reason: &str,
) -> Option<crate::agent_worktree::remove_unspawned::RemovalReport> {
    match ctx {
        Some(ctx) => Some(
            ctx.remove_unspawned_unreported(CONTINUATION_DOOR, child_started, reason)
                .await,
        ),
        None => None,
    }
}

/// What a terminal continuation's failed create hands the remover: the
/// context it handed in (returned unparked), whether a child may have run in
/// the tree, and the failure text.
///
/// `child_started` is the typed failure's flag, OR'd with "this is not the
/// first attempt": a retry runs only after a never-started attempt's PTY child
/// ran in this same tree (its context was taken back off the dead pane), so
/// the tree is no longer one no child ever ran in, whatever the retry's own
/// create says.
fn continuation_create_failure_handoff(
    failure: crate::commands::terminal::BackendSpawnFailure,
    attempt: u32,
) -> (
    Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    bool,
    String,
) {
    let child_started = failure.failure.child_started || attempt > 1;
    (
        failure.isolated_ctx.map(|c| *c),
        child_started,
        failure.failure.message,
    )
}

/// What a terminal continuation that STARTED reports back to its caller.
struct TerminalStart {
    /// The Claude session id the started attempt runs under: the caller's
    /// pinned id when the first attempt started, a fresh one after a
    /// never-started retry. This is the id coord may bind.
    session_id: uuid::Uuid,
    /// `Some(terminal_id)` for a session that started and had ALREADY exited by
    /// its verdict: the caller fires the exit path for it once `spawned` is
    /// posted. `None` is a session still running and registered.
    exited_terminal: Option<String>,
    /// `Some` when the start was NOT observed and the child may still be
    /// running (a stalled pane whose close did not complete): the caller posts
    /// no gate outcome, binds no session, acks no dispatch, and keeps the hold.
    unobserved: Option<UnobservedStart>,
}

/// How long a continuation whose start was never observed — a stalled pane
/// whose close did not complete, with its child possibly still running — may
/// hold its anchor and worktree claim with no outcome posted. Past it the hold
/// is released with an error line: a slot held forever by a process nobody
/// can observe is worse than a possible re-dispatch the operator was told of.
/// Two hours outlasts any first turn, and the process table is polled every
/// [`CONTINUATION_UNOBSERVED_HOLD_POLL`] so a child that exits ends it sooner.
const CONTINUATION_UNOBSERVED_HOLD_BOUND: Duration = Duration::from_secs(2 * 60 * 60);
/// How often an unobserved hold re-reads its child's pid.
const CONTINUATION_UNOBSERVED_HOLD_POLL: Duration = Duration::from_secs(5);

/// What carries an unobserved continuation's hold.
// Built once on a rare path and moved, never copied in bulk: boxing `Held`
// would buy nothing.
#[allow(clippy::large_enum_variant)]
enum UnobservedStart {
    /// The pane is still held and alive: the live registry holds the anchor
    /// and the pane its context; the pane's exit path reports the gate
    /// outcome. A work-unit dispatch is settled by [`run_unobserved_hold`]
    /// only once the PANE is gone (never while it is alive), by the
    /// transcript rule of [`unobserved_hold_effects`].
    Registered {
        child: Option<crate::process_capture::process_tree::PidWithSpawnedAt>,
        transcripts: ContinuationTranscripts,
        terminal_manager: std::sync::Arc<crate::terminal::TerminalManager>,
        terminal_id: String,
    },
    /// The pane is gone but the child may run: the reservation and context
    /// are held HERE until [`run_unobserved_hold`] ends, which then re-reads
    /// `transcripts` to decide what to report.
    Held {
        reservation: AnchorReservation,
        ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
        child: Option<crate::process_capture::process_tree::PidWithSpawnedAt>,
        transcripts: ContinuationTranscripts,
        terminal_id: String,
    },
}

/// Settle an unobserved start's hold: a live pane goes to the registry
/// (`handed_to_registry`, so dedup sees the anchor held and its exit path
/// reports); a gone pane keeps the reservation and context in the returned
/// [`UnobservedStart::Held`], released by nothing but its owner.
#[allow(clippy::too_many_arguments)]
fn unobserved_start_hold(
    terminal_manager: &std::sync::Arc<crate::terminal::TerminalManager>,
    reservation: AnchorReservation,
    terminal_id: &str,
    gate: Option<uuid::Uuid>,
    pane_live: bool,
    ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    child: Option<crate::process_capture::process_tree::PidWithSpawnedAt>,
    transcripts: &ContinuationTranscripts,
) -> UnobservedStart {
    if pane_live {
        reservation.handed_to_registry(terminal_id.to_string(), gate, None);
        // A live pane holds its own context; anything still here goes back.
        if let Some(c) = ctx {
            if let Some(pane) = terminal_manager.get(terminal_id) {
                pane.set_isolated_edit_ctx(c);
            }
        }
        return UnobservedStart::Registered {
            child,
            transcripts: transcripts.clone(),
            terminal_manager: std::sync::Arc::clone(terminal_manager),
            terminal_id: terminal_id.to_string(),
        };
    }
    UnobservedStart::Held {
        reservation,
        ctx,
        child,
        transcripts: transcripts.clone(),
        terminal_id: terminal_id.to_string(),
    }
}

/// How an unobserved hold ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnobservedHoldEnd {
    /// The child is affirmatively gone (see [`ChildReading`]).
    ChildExited,
    /// The bound passed with the child alive or unknown.
    BoundReached,
}

/// One reading of a held child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChildReading {
    /// Alive as itself, or not readable as anything else (unknown counts as
    /// alive: a hold is never ended on a guess).
    Alive,
    /// Affirmatively gone: no such process (`ESRCH`, or Windows'
    /// invalid-parameter on open, or an exit code).
    Dead,
    /// Present but not proven to be the child: a zombie, a different start
    /// time (a reused pid) — or a failed read, which looks the same. Ends a
    /// hold only after [`CONTINUATION_CHILD_SUSPECT_READS`] in a row, so one
    /// transient read failure cannot end it.
    Suspect,
}

/// Consecutive [`ChildReading::Suspect`] readings that end a hold: a zombie or
/// a reused pid reads suspect every time, while a transient read failure does
/// not repeat three polls running.
const CONTINUATION_CHILD_SUSPECT_READS: u32 = 3;

/// Read a held child. Alive AS ITSELF
/// ([`crate::process_capture::health::is_tracked_alive`], pid plus the
/// creation time read before the close) is `Alive`; otherwise affirmatively
/// absent is `Dead`, and anything else `Suspect`. `is_tracked_alive` itself is
/// unchanged: it answers `false` on a read failure, which its reaper callers
/// rely on, and that `false` is exactly why it alone cannot end a hold.
fn read_continuation_child(
    child: crate::process_capture::process_tree::PidWithSpawnedAt,
) -> ChildReading {
    if crate::process_capture::health::is_tracked_alive(
        child,
        crate::process_capture::health::proc_boot_time(),
    ) {
        return ChildReading::Alive;
    }
    if continuation_pid_proven_absent(child.pid) {
        ChildReading::Dead
    } else {
        ChildReading::Suspect
    }
}

/// Whether the OS affirmatively says no process has `pid` (never a read error).
#[cfg(unix)]
fn continuation_pid_proven_absent(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 delivers nothing; it only asks whether `pid` exists.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Whether the OS affirmatively says no process has `pid` (never a read error).
#[cfg(windows)]
fn continuation_pid_proven_absent(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    // SAFETY: OpenProcess takes no pointers; a non-null handle is queried with
    // the access asked for and closed once.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return GetLastError() == ERROR_INVALID_PARAMETER;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(handle, &mut code as *mut u32);
        CloseHandle(handle);
        ok != 0 && code != STILL_ACTIVE
    }
}

/// Whether the OS affirmatively says no process has `pid`: never, where it
/// cannot be asked.
#[cfg(not(any(unix, windows)))]
fn continuation_pid_proven_absent(_pid: u32) -> bool {
    false
}

/// A reader for a held child that may be unknown: an unknown child reads
/// `Alive`, so it can only wait out the bound.
fn continuation_child_reader(
    child: Option<crate::process_capture::process_tree::PidWithSpawnedAt>,
) -> impl FnMut() -> ChildReading {
    move || child.map_or(ChildReading::Alive, read_continuation_child)
}

/// Wait out an unobserved hold: until `read` says `Dead`, or `Suspect`
/// [`CONTINUATION_CHILD_SUSPECT_READS`] times in a row, or `bound` passes.
async fn hold_unobserved_start(
    bound: Duration,
    poll: Duration,
    mut read: impl FnMut() -> ChildReading,
) -> UnobservedHoldEnd {
    let begun = std::time::Instant::now();
    let mut suspect = 0u32;
    loop {
        match read() {
            ChildReading::Dead => return UnobservedHoldEnd::ChildExited,
            ChildReading::Suspect => {
                suspect += 1;
                if suspect >= CONTINUATION_CHILD_SUSPECT_READS {
                    return UnobservedHoldEnd::ChildExited;
                }
            }
            ChildReading::Alive => suspect = 0,
        }
        if begun.elapsed() >= bound {
            return UnobservedHoldEnd::BoundReached;
        }
        tokio::time::sleep(poll.min(bound.saturating_sub(begun.elapsed()))).await;
    }
}

/// One thing an ended hold does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HoldEffect {
    /// Post this outcome to the gate (`spawned` carries the session id).
    Gate(ContinuationOutcome, Option<String>),
    /// Post the gate's `work_unreported` exit fallback with this detail
    /// ([`work_unreported_detail`]'s `exit=<class> …` grammar), for the pane
    /// `terminal_id`.
    GateWorkUnreported { detail: String, terminal_id: String },
    /// The session started: ack the work-unit dispatch consumed and KEEP its
    /// in-process claim, so the unit is not dispatched a second time.
    ConsumeDispatch,
    /// It never started: release the dispatch's in-process claim, so coord's
    /// re-list (it was never acked) dispatches it again.
    ReleaseDispatch,
}

/// What an ended hold does, by how it ended and whether a transcript exists
/// NOW (re-read at the end: a child whose pane was removed may have run whole
/// turns). A transcript is a start. For a gate (`gate`: the hold posts the
/// gate's outcome): `spawned`, then — the child having exited without its own
/// report reaching us — the `work_unreported` fallback with
/// `unreported_detail`; absent at exit, `spawn_failed`; absent at the bound,
/// nothing. For a work-unit dispatch: a start is consumed, anything else
/// released.
fn unobserved_hold_effects(
    end: UnobservedHoldEnd,
    started: bool,
    gate: bool,
    dispatch: bool,
    unreported_detail: &str,
    terminal_id: &str,
) -> Vec<HoldEffect> {
    let mut effects = Vec::new();
    if gate {
        match (end, started) {
            (UnobservedHoldEnd::ChildExited, true) => {
                effects.push(HoldEffect::Gate(ContinuationOutcome::Spawned, None));
                effects.push(HoldEffect::GateWorkUnreported {
                    detail: unreported_detail.to_string(),
                    terminal_id: terminal_id.to_string(),
                });
            }
            (UnobservedHoldEnd::ChildExited, false) => effects.push(HoldEffect::Gate(
                ContinuationOutcome::SpawnFailed,
                Some(
                    "never started — no transcript, the runner's close of the stalled pane did \
                     not complete, and its process has since exited"
                        .to_string(),
                ),
            )),
            (UnobservedHoldEnd::BoundReached, true) => {
                effects.push(HoldEffect::Gate(ContinuationOutcome::Spawned, None));
            }
            (UnobservedHoldEnd::BoundReached, false) => {}
        }
    }
    if dispatch {
        effects.push(if started {
            HoldEffect::ConsumeDispatch
        } else {
            HoldEffect::ReleaseDispatch
        });
    }
    effects
}

/// Run an unobserved start's hold to its end and decide what it does.
///
/// - `Held`: waits on the child (bounded by `bound`), releases its reservation
///   and context, and returns [`unobserved_hold_effects`] for the gate
///   (`gate`) and/or the work-unit dispatch (`dispatch`).
/// - `Registered`: waits while the PANE is alive (never releasing under a live
///   pane), then on the child; only a dispatch is settled here — the gate is
///   the registry exit path's.
async fn run_unobserved_hold(
    hold: UnobservedStart,
    gate: bool,
    dispatch: bool,
    bound: Duration,
    poll: Duration,
    read_child: impl Fn(crate::process_capture::process_tree::PidWithSpawnedAt) -> ChildReading,
) -> (UnobservedHoldEnd, Vec<HoldEffect>) {
    let begun = std::time::Instant::now();
    match hold {
        UnobservedStart::Registered {
            child,
            transcripts,
            terminal_manager,
            terminal_id,
        } => {
            // Phase 1, unbounded: the pane is live and visible and the
            // registry holds its anchor, so nothing is settled under it.
            hold_unobserved_start(Duration::MAX, poll, || {
                if terminal_manager
                    .get(&terminal_id)
                    .is_some_and(|s| s.is_alive())
                {
                    ChildReading::Alive
                } else {
                    ChildReading::Dead
                }
            })
            .await;
            // Phase 2, bounded by the same `bound` as `Held`: the pane is gone,
            // and a child that lingers (or a pid read on liveness alone) must
            // not pin the dispatch claim forever. A child with no recorded
            // identity reads differently: Dead here, so the hold ends as soon
            // as the pane does, where `Held` reads it Alive and waits out the
            // bound.
            let end = hold_unobserved_start(bound, poll, || {
                child.map_or(ChildReading::Dead, &read_child)
            })
            .await;
            let started = transcripts.read() == TranscriptRead::Present;
            info!(
                "agent_runtime: unobserved registered continuation terminal_id={terminal_id} \
                 settled ({end:?}, transcript present: {started}) after its pane ended"
            );
            (
                end,
                unobserved_hold_effects(end, started, false, dispatch, "", &terminal_id),
            )
        }
        UnobservedStart::Held {
            reservation,
            ctx,
            child,
            transcripts,
            terminal_id,
        } => {
            let end = hold_unobserved_start(bound, poll, || {
                child.map_or(ChildReading::Alive, &read_child)
            })
            .await;
            let started = transcripts.read() == TranscriptRead::Present;
            // Both ends release the claim and the anchor.
            drop(ctx);
            drop(reservation);
            match end {
                UnobservedHoldEnd::ChildExited => warn!(
                    "agent_runtime: unobserved continuation terminal_id={terminal_id} \
                     child={child:?} exited (transcript present: {started}); its hold is released"
                ),
                UnobservedHoldEnd::BoundReached => error!(
                    "agent_runtime: unobserved continuation terminal_id={terminal_id} \
                     child={child:?} still not proven exited after {}s (transcript present: \
                     {started}); its hold is RELEASED",
                    bound.as_secs()
                ),
            }
            let detail = work_unreported_detail(None, begun.elapsed(), &terminal_id);
            (
                end,
                unobserved_hold_effects(end, started, gate, dispatch, &detail, &terminal_id),
            )
        }
    }
}

/// What an unobserved CONDITION CHECK reports when its hold ends: the run
/// errored only when its child exited with no transcript (the same rule as
/// [`unobserved_hold_effects`]); a transcript means the session started and
/// owns its own report, and at the bound nothing is claimed.
fn unobserved_condition_check_failure(end: UnobservedHoldEnd, started: bool) -> Option<String> {
    (end == UnobservedHoldEnd::ChildExited && !started).then(|| {
        "condition-check never started — no transcript, the runner's close of the stalled \
         pane did not complete, and its process has since exited"
            .to_string()
    })
}

/// Hold an unobserved condition check: `held` (its secrets registration) is
/// kept through the whole hold and only then handed to `release` (which
/// releases it at the pane's exit, so a pane still alive keeps scrubbing);
/// returns how it ended and the failure to report, if any.
async fn run_unobserved_condition_check<S>(
    held: S,
    release: impl FnOnce(S),
    transcripts: &ContinuationTranscripts,
    bound: Duration,
    poll: Duration,
    read: impl FnMut() -> ChildReading,
) -> (UnobservedHoldEnd, Option<String>) {
    let end = hold_unobserved_start(bound, poll, read).await;
    let started = transcripts.read() == TranscriptRead::Present;
    release(held);
    (end, unobserved_condition_check_failure(end, started))
}

/// What Step 4 does for a gate continuation. While a start is unobserved and
/// its child may be running, it posts nothing ([`GateStep4::Withhold`]).
/// Otherwise a success posts its resolution, and a failure goes to
/// `settle_failed_gate_spawn` (D5), which decides between `spawn_failed` and
/// deferring the gate unclaimed.
#[derive(Debug)]
enum GateStep4<'a> {
    Post(SpawnResolution),
    Settle(&'a anyhow::Error),
    Withhold,
}

fn gate_step4_action(
    result: &anyhow::Result<Option<uuid::Uuid>>,
    unobserved: bool,
) -> GateStep4<'_> {
    if unobserved {
        return GateStep4::Withhold;
    }
    match result {
        Ok(_) => GateStep4::Post(spawn_resolution_outcome(result)),
        Err(e) => GateStep4::Settle(e),
    }
}

/// Whether Step 4 acks a work-unit dispatch consumed: only on a success whose
/// start was observed, so an unobserved one is re-listed.
fn dispatch_consume_ack(result: &anyhow::Result<Option<uuid::Uuid>>, unobserved: bool) -> bool {
    result.is_ok() && !unobserved
}

/// How many times a gate-continuation terminal is created before a session that
/// never STARTS is given up on and reported `spawn_failed` (1 initial + 2
/// retries).
///
/// Bounded small on purpose: the transient this exists for (a package manager
/// briefly unlinking `claude` mid-reinstall, ~2 s) clears in one retry, and a
/// cause that survives three attempts is not transient and belongs in front of
/// gate_doctor as `spawn_failed`, not in a retry loop.
const CONTINUATION_START_MAX_ATTEMPTS: u32 = 3;

/// Pause between never-started attempts — longer than npm's reify window so a
/// retry does not land inside the same one.
const CONTINUATION_START_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

/// How long [`await_continuation_start`] waits for a start signal before
/// ruling on a still-running PTY. Must exceed the identity shim's own bounded
/// resolve wait (`QONTINUI_SHIM_RESOLVE_WAIT_SECS`, default 10 s) plus
/// `claude`'s own startup, or a shim still waiting out a reinstall would be
/// ruled stalled with nothing yet running.
///
/// Reaching it no longer presumes a start, and a stalled pane may be CLOSED,
/// so the window is no longer the only bar a healthy boot must clear: a close
/// additionally needs [`CONTINUATION_STALL_QUIET`] of output silence (see
/// [`classify_continuation_start`]). 90 s rather than the old 30 s keeps a
/// slow boot on a saturated box (node start, SessionStart hooks) out of the
/// stalled verdict altogether. Nothing on the success path waits for it: a
/// session is `Started` the tick its transcript appears.
const CONTINUATION_START_WINDOW: std::time::Duration = std::time::Duration::from_secs(90);

/// How long a live, transcript-less PTY must have produced NO output bytes
/// before the runner may close it as stalled. A parked first-frame prompt
/// draws once and then sits silent; a booting `claude`, or a pane an operator
/// is typing into by hand, keeps producing bytes. Output ACTIVITY only — a
/// byte count, never what the bytes say — so no screen content decides
/// anything (served claim `perceive-no-screen-read-decides`).
const CONTINUATION_STALL_QUIET: std::time::Duration = std::time::Duration::from_secs(30);

/// The hard ceiling on watching a transcript-less PTY that will not go quiet.
/// At the ceiling it is reported stalled WITHOUT a close (the report-only arm,
/// like an unlocated transcript): something is drawing, and closing a pane
/// whose activity cannot be ruled out would risk ending live work.
const CONTINUATION_STALL_CEILING: std::time::Duration = std::time::Duration::from_secs(300);

/// Poll cadence inside the start window.
const CONTINUATION_START_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// The four bounds of one start watch, named so a test can shrink them
/// together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StartBounds {
    window: std::time::Duration,
    quiet: std::time::Duration,
    ceiling: std::time::Duration,
    poll: std::time::Duration,
}

/// The production bounds.
const CONTINUATION_START_BOUNDS: StartBounds = StartBounds {
    window: CONTINUATION_START_WINDOW,
    quiet: CONTINUATION_STALL_QUIET,
    ceiling: CONTINUATION_STALL_CEILING,
    poll: CONTINUATION_START_POLL,
};

/// What the transcript probe found for the pinned session.
///
/// Three arms, not a bool, because "no file where I looked" means two different
/// things: proof of absence when the probe looked where the pinned account
/// writes, and nothing at all when it does not know where that is. Only the
/// first may close a pane (plan
/// `2026-11-27-runner-spawned-continuations-park-on-claude-code-worktree-trust-prompt`,
/// Phase 2: never close on UNKNOWN).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptRead {
    /// The transcript exists in some probed config dir — `claude` started and
    /// recorded the prompt. The only positive proof of a start.
    Present,
    /// No transcript, and the probe covers the pinned account's projects dir
    /// for this cwd: the session has recorded no turn. Known-absent.
    Absent,
    /// No transcript found, but the probe does not know where this session's
    /// transcript would land (no pinned account, or a project dir name only
    /// Claude Code can compute). UNKNOWN — not absence.
    Unlocated,
}

/// What one tick of the start window observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StartObservation {
    transcript: TranscriptRead,
    /// The PTY child is still running.
    pty_alive: bool,
    /// How long the PTY has produced no output bytes (since the watch began,
    /// when it never has).
    quiet_for: std::time::Duration,
}

/// [`classify_continuation_start`]'s verdict for one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartTick {
    /// Started. `pty_alive` is false when it started and has ALREADY exited.
    Started { pty_alive: bool },
    /// The PTY is gone and no transcript was ever written: nothing ran.
    NeverStarted,
    /// Past the window, a live PTY whose transcript is KNOWN absent has been
    /// output-quiet for the quiet period: a process is running, has recorded
    /// no turn, and is drawing nothing — a launch parked on a first-frame
    /// prompt no one will answer. The one arm that may close the pane.
    Stalled,
    /// Past the window, a live PTY with no transcript where the probe could
    /// look, but the probe does not know where the transcript would land. It
    /// may be parked, or it may be running and writing elsewhere: UNKNOWN.
    /// Reported, never closed.
    StalledUnlocated,
    /// At the ceiling, a live PTY whose transcript is known-absent is STILL
    /// producing output. Reported, never closed.
    StalledActive,
    /// Neither yet — keep watching.
    Pending,
}

/// The pure start-verdict core, unit-tested in isolation. It reads the
/// transcript, the PTY's liveness and how long the PTY has been output-quiet —
/// NOTHING on the screen: what a pane shows never decides a verdict (served
/// claim `perceive-no-screen-read-decides`).
///
/// - A transcript is proof of a start whatever the PTY is doing.
/// - A dead PTY with no transcript is a session that never started. The
///   continuation is an INTERACTIVE `claude` (never `--print`), which does not
///   exit on its own after its prompt, so a PTY gone inside the window with no
///   transcript is a launch that failed (`not found`, a crash, an auth death)
///   — and with no transcript there is no recorded turn, so a retry cannot
///   duplicate work.
/// - A PTY still alive past the window with no transcript is NOT presumed
///   started. Presuming it is what hid the parked gate continuations measured
///   on 2026-11-27: of six stuck sessions, five were gate continuations held
///   behind an "Adding new directory … one you trust?" prompt, never reporting
///   a `work_*` outcome. It is `Stalled`
///   when the transcript is known-absent AND the PTY has been output-quiet for
///   `quiet`; `Pending` while it is still producing output, up to `ceiling`;
///   `StalledActive` at the ceiling; and `StalledUnlocated` when the
///   transcript's location is unknown.
/// - **The double-spawn hazard stays explicit.** A false "never started" on a
///   live session would close and retry it, duplicating its work. A slow first
///   turn is not one: `claude` records the prompt in the transcript before the
///   model answers, so a slow turn is `Started` (an assumption about the CLI,
///   not a measurement — the close re-reads the transcript on both sides, and a
///   transcript that appears across it is reported as a start, never retried).
///   A slow BOOT, or a pane an operator is answering by hand, is still
///   producing output, so it is not quiet and is not closed. And a transcript
///   written to a config dir the probe does not know is the `StalledUnlocated`
///   arm, which is reported and never closed.
fn classify_continuation_start(
    obs: StartObservation,
    elapsed: std::time::Duration,
    bounds: StartBounds,
) -> StartTick {
    match (obs.transcript, obs.pty_alive) {
        (TranscriptRead::Present, pty_alive) => StartTick::Started { pty_alive },
        (_, false) => StartTick::NeverStarted,
        _ if elapsed < bounds.window => StartTick::Pending,
        (TranscriptRead::Unlocated, true) => StartTick::StalledUnlocated,
        (TranscriptRead::Absent, true) if obs.quiet_for >= bounds.quiet => StartTick::Stalled,
        (TranscriptRead::Absent, true) if elapsed < bounds.ceiling => StartTick::Pending,
        (TranscriptRead::Absent, true) => StartTick::StalledActive,
    }
}

/// What a never-started PTY left behind, for the `spawn_failed` detail.
#[derive(Debug, Clone, PartialEq, Eq)]
struct NeverStartedEvidence {
    exit_code: Option<i32>,
    /// Milliseconds from creation to the tick that saw the PTY gone.
    lifetime_ms: u128,
    /// The pane's last non-empty output line, ANSI-stripped.
    last_output: Option<String>,
}

/// Why a stalled start was not closed, or that it was — the same type the
/// `spawn_stalled` body carries as `stall_kind`.
use crate::claude_session::spawn_preconditions::{
    StallCloseOutcome, TerminalStallKind as StallKind,
};

/// What a stalled start left behind: a PTY alive past the window with no
/// transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StalledEvidence {
    /// How long the watch ran before the verdict, with no transcript.
    waited: std::time::Duration,
    /// How long the PTY had produced no output at the verdict.
    quiet_for: std::time::Duration,
    /// The pane's root process id, for the `spawn_stalled` report.
    pid: Option<i64>,
    /// The pane's last non-empty output line, ANSI-stripped. REPORT DETAIL
    /// ONLY — the verdict was decided before this was read, and nothing reads
    /// it to decide anything.
    last_output: Option<String>,
    kind: StallKind,
    /// The child's identity — pid and creation time — read just before the
    /// runner's close (`None` until then, or with no pid): what decides
    /// whether a close that did not return left a `claude` running.
    child: Option<crate::process_capture::process_tree::PidWithSpawnedAt>,
}

impl StalledEvidence {
    /// Whether the transcript was known-absent (every kind but `Unlocated`).
    fn transcript_location_known(&self) -> bool {
        self.kind != StallKind::Unlocated
    }
}

/// The settled start verdict for one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ContinuationStart {
    Started {
        pty_alive: bool,
    },
    NeverStarted(NeverStartedEvidence),
    /// The window ended on a live, output-quiet PTY whose transcript is KNOWN
    /// absent, and the runner closed its own never-started pane
    /// ([`close_stalled_continuation_pane`]). No turn was recorded, so — like
    /// `NeverStarted` — a retry cannot duplicate work.
    Stalled(StalledEvidence),
    /// The runner's close of a stalled pane did not return (its blocking task
    /// panicked), so whether the pane is still up is UNKNOWN. Never retried and
    /// never reported `spawned`: it is reported `spawn_failed`.
    StallCloseUnknown(StalledEvidence),
    /// The manager no longer holds the pane: the operator closed it inside the
    /// window. Not retried (the close released the worktree claim).
    Closed,
    /// This runner's stop let the pane go to its holder before a turn was seen.
    /// It lives on and counts as started ([`stopping::stopping_start`]).
    LetGo,
    /// This runner's stop ended the pane, and no turn had been recorded.
    EndedByStop,
}

/// Where a terminal continuation's pinned transcript may land.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ContinuationTranscripts {
    /// Candidate transcript paths, the pinned account's first.
    paths: Vec<std::path::PathBuf>,
    /// Whether `paths` holds the file the pinned account WILL write for this
    /// cwd, so that its absence proves no turn was recorded. See
    /// [`TranscriptRead`].
    pinned_location_known: bool,
}

impl ContinuationTranscripts {
    fn read(&self) -> TranscriptRead {
        if self.paths.iter().any(|p| p.exists()) {
            TranscriptRead::Present
        } else if self.pinned_location_known {
            TranscriptRead::Absent
        } else {
            TranscriptRead::Unlocated
        }
    }
}

/// The transcript probe for the pinned session: the selected account's config
/// dir first, then every account home on the machine (the same set
/// `create_terminal_session_backend`'s pinned-session verifier probes).
///
/// The pinned location is KNOWN only when the spawn pinned an account (else the
/// child inherits an ambient `CLAUDE_CONFIG_DIR` this probe does not resolve)
/// and every spelling of the cwd it may record under names a computable project
/// dir. The cwd is probed as given AND as its canonical path, because the CLI
/// keys its project dir on the cwd it sees, which on a symlinked path is the
/// resolved one.
fn continuation_transcripts(
    selected_config_dir: Option<&str>,
    workdir: &str,
    pinned_session_id: &str,
) -> ContinuationTranscripts {
    let mut spellings = vec![workdir.to_string()];
    if let Ok(canonical) = std::fs::canonicalize(workdir) {
        // Both verbatim forms: stripping only `\\?\` turns `\\?\UNC\srv\share`
        // into `UNC\srv\share`, a spelling no CLI records.
        let canonical = qontinui_runner_lib::instance_env::strip_verbatim_prefix(&canonical)
            .to_string_lossy()
            .into_owned();
        if canonical.trim_end_matches(['/', '\\']) != workdir.trim_end_matches(['/', '\\']) {
            spellings.push(canonical);
        }
    }
    let pinned_location_known = selected_config_dir.is_some()
        && spellings
            .iter()
            .all(|s| crate::terminal::transcript::project_dir_is_computable(s));
    let paths = selected_config_dir
        .map(std::path::PathBuf::from)
        .into_iter()
        .chain(crate::terminal::transcript::find_transcript_config_dirs(
            &qontinui_runner_lib::cli_profile::claude::PROFILE,
        ))
        .flat_map(|dir| {
            spellings
                .iter()
                .map(|cwd| {
                    crate::terminal::transcript::session_transcript_path(
                        &dir,
                        cwd,
                        pinned_session_id,
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect();
    ContinuationTranscripts {
        paths,
        pinned_location_known,
    }
}

/// A start verdict, settled, plus what the caller must still act on.
struct SettledStart {
    start: ContinuationStart,
    /// The isolated-edit context taken off a stalled pane before the runner
    /// closed it, so a retry inherits the worktree claim instead of the close
    /// releasing it. `None` when no pane was closed or none was parked.
    ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    /// `Some` whenever the watch ended on a live PTY with no transcript —
    /// closed (`start` is [`ContinuationStart::Stalled`]), left open
    /// (`StalledUnlocated` / `StalledActive`: `start` is
    /// `Started { pty_alive: true }`), or a close whose outcome is unknown. The
    /// caller reports it as `spawn_stalled`.
    stalled: Option<StalledEvidence>,
    /// What the runner's close of a stalled pane did
    /// ([`StallCloseOutcome::NotAttempted`] when none was tried). A successful
    /// close beside `Started { pty_alive: false }` means a transcript appeared
    /// ACROSS it: the session started and the runner's close ended it, so
    /// nothing of the session's own will report.
    close: StallCloseOutcome,
}

impl SettledStart {
    fn plain(start: ContinuationStart) -> Self {
        SettledStart {
            start,
            ctx: None,
            stalled: None,
            close: StallCloseOutcome::NotAttempted,
        }
    }

    /// The runner's own close of the pane succeeded.
    fn closed_by_runner(&self) -> bool {
        self.close.closed_by_runner()
    }
}

/// Watch a freshly created continuation PTY until [`classify_continuation_start`]
/// settles under [`CONTINUATION_START_BOUNDS`], and act on a stalled verdict.
///
/// A terminal the manager no longer holds (closed by the operator inside the
/// window) is [`ContinuationStart::Closed`] unless its transcript proves it
/// started — never a never-started launch to retry. Once the manager has begun
/// to stop, "no longer held" says nothing of the kind, and
/// [`stopping::stopping_start`] decides instead.
async fn await_continuation_start(
    terminal_manager: &std::sync::Arc<crate::terminal::TerminalManager>,
    terminal_id: &str,
    transcripts: &ContinuationTranscripts,
) -> SettledStart {
    await_continuation_start_within(
        terminal_manager,
        terminal_id,
        transcripts,
        CONTINUATION_START_BOUNDS,
    )
    .await
}

/// [`await_continuation_start`] over explicit bounds (the seam its tests drive
/// with short ones).
///
/// Output quiet is tracked here, from the pane's monotonic produced-bytes
/// counter ([`crate::terminal::session::TerminalSession::total_bytes_produced`]):
/// the instant the count last moved, sampled each poll. A count, not content.
///
/// - `Stalled`: the runner closes its own pane
///   ([`close_stalled_continuation_pane`]) and the verdict is
///   [`ContinuationStart::Stalled`], which the caller handles on the
///   never-started path.
/// - `StalledUnlocated` / `StalledActive`: the pane is LEFT OPEN and the
///   verdict is `Started { pty_alive: true }` — the floor a process that
///   started is owed when a close cannot be justified — with the stall still
///   returned for the report.
///
/// **While the manager is stopping** the watch closes nothing and reaches no
/// verdict of its own: without a transcript, how the manager stops and what
/// the watch last saw of the pane decide, or nothing does yet and it goes on.
/// The map is read first and the stop second, because `close_all` sets its mode
/// before it empties the map: a pane it took out is never read as "closed by
/// the operator".
async fn await_continuation_start_within(
    terminal_manager: &std::sync::Arc<crate::terminal::TerminalManager>,
    terminal_id: &str,
    transcripts: &ContinuationTranscripts,
    bounds: StartBounds,
) -> SettledStart {
    let begun = std::time::Instant::now();
    let mut last_bytes: Option<u64> = None;
    let mut last_output_at = begun;
    // The pane as this watch last got it from the manager. It still answers
    // after the manager has let it go.
    let mut last_seen: Option<std::sync::Arc<crate::terminal::session::TerminalSession>> = None;
    loop {
        let session = terminal_manager.get(terminal_id);
        let stop = terminal_manager.stop_mode();
        if session.is_some() {
            last_seen.clone_from(&session);
        }
        if let Some(bytes) = session.as_ref().map(|s| s.total_bytes_produced()) {
            if last_bytes.is_some_and(|b| b != bytes) {
                last_output_at = std::time::Instant::now();
            }
            last_bytes = Some(bytes);
        }
        let elapsed = begun.elapsed();
        let obs = StartObservation {
            transcript: transcripts.read(),
            pty_alive: stopping::pane_may_run(session.as_deref(), last_seen.as_deref(), stop),
            quiet_for: last_output_at.elapsed(),
        };
        if obs.transcript != TranscriptRead::Present {
            let pane = last_seen.as_deref().map(stopping::PaneSeen::of);
            match stopping::stopping_start(stop, pane) {
                stopping::StoppingStart::NotStopping => {}
                stopping::StoppingStart::LetGo => {
                    return SettledStart::plain(ContinuationStart::LetGo)
                }
                // Its process is gone, so a transcript either exists by now or
                // never will: one that appeared since this round's reading
                // means the session did start.
                stopping::StoppingStart::Ended => {
                    return SettledStart::plain(if transcripts.read() == TranscriptRead::Present {
                        ContinuationStart::Started { pty_alive: false }
                    } else {
                        ContinuationStart::EndedByStop
                    })
                }
                stopping::StoppingStart::Undecided => {
                    tokio::time::sleep(bounds.poll).await;
                    continue;
                }
            }
        }
        let pane_last_output = || {
            session.as_ref().and_then(|s| {
                last_output_line(&String::from_utf8_lossy(&s.get_scrollback_buffer().0))
            })
        };
        let stalled_evidence = |kind| StalledEvidence {
            waited: elapsed,
            quiet_for: obs.quiet_for,
            pid: session.as_ref().and_then(|s| s.child_pid()).map(i64::from),
            last_output: pane_last_output(),
            kind,
            child: None,
        };
        let report_only = |evidence: StalledEvidence, why: &str| {
            warn!(
                "agent_runtime: continuation terminal_id={terminal_id} is alive with no \
                 transcript after {}s — {why}; reported stalled, the pane is left open",
                elapsed.as_secs()
            );
            SettledStart {
                start: ContinuationStart::Started { pty_alive: true },
                ctx: None,
                stalled: Some(evidence),
                close: StallCloseOutcome::NotAttempted,
            }
        };
        match classify_continuation_start(obs, elapsed, bounds) {
            StartTick::Started { pty_alive } => {
                return SettledStart::plain(ContinuationStart::Started { pty_alive })
            }
            StartTick::NeverStarted if session.is_none() => {
                return SettledStart::plain(ContinuationStart::Closed)
            }
            StartTick::NeverStarted => {
                return SettledStart::plain(ContinuationStart::NeverStarted(
                    NeverStartedEvidence {
                        exit_code: session.as_ref().and_then(|s| s.exit_code()),
                        lifetime_ms: elapsed.as_millis(),
                        last_output: pane_last_output(),
                    },
                ));
            }
            StartTick::Stalled => {
                let evidence = stalled_evidence(StallKind::Quiet);
                drop(session);
                match close_stalled_continuation_pane(
                    terminal_manager,
                    terminal_id,
                    transcripts,
                    evidence,
                    last_bytes,
                )
                .await
                {
                    // The stop began between this round's look and the close,
                    // so "gone" is its doing and no operator's: ask again. The
                    // context goes back onto the pane, which may live on.
                    StalledClose::Settled(settled)
                        if settled.close == StallCloseOutcome::FailedPaneGone
                            && terminal_manager.is_shutting_down() =>
                    {
                        let SettledStart { ctx, .. } = *settled;
                        if let (Some(pane), Some(ctx)) = (&last_seen, ctx) {
                            pane.set_isolated_edit_ctx(ctx);
                        }
                    }
                    StalledClose::Settled(settled) => return *settled,
                    // Output arrived between the verdict's sample and the
                    // close: not quiet after all. Keep watching; the ceiling
                    // still bounds the watch.
                    StalledClose::OutputMoved(bytes) => {
                        last_bytes = Some(bytes);
                        last_output_at = std::time::Instant::now();
                        tokio::time::sleep(bounds.poll).await;
                    }
                }
            }
            StartTick::StalledUnlocated => {
                return report_only(
                    stalled_evidence(StallKind::Unlocated),
                    "the transcript's location is UNKNOWN (never closed on UNKNOWN)",
                );
            }
            StartTick::StalledActive => {
                return report_only(
                    stalled_evidence(StallKind::Active),
                    "it is still producing output at the ceiling (never closed while active)",
                );
            }
            StartTick::Pending => tokio::time::sleep(bounds.poll).await,
        }
    }
}

/// What the runner's blocking close of a stalled pane observed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StalledCloseObservation {
    /// [`crate::terminal::TerminalManager::close`]'s answer.
    closed: Result<(), String>,
    /// The transcript existed right after the close.
    transcript_after: bool,
}

/// The close itself: the runner's own pane close on the terminal id it
/// created — never a kill by process name — and the transcript re-read right
/// after it. Synchronous (tree kill, thread joins, shim-dir removal), so the
/// async caller runs it on the blocking pool.
fn close_stalled_pane_blocking(
    terminal_manager: &crate::terminal::TerminalManager,
    terminal_id: &str,
    transcripts: &ContinuationTranscripts,
) -> StalledCloseObservation {
    let closed = terminal_manager.close(terminal_id);
    StalledCloseObservation {
        closed,
        transcript_after: transcripts.read() == TranscriptRead::Present,
    }
}

/// What [`close_stalled_continuation_pane`] did with a `Stalled` verdict.
enum StalledClose {
    /// The close was attempted (or a transcript made it unnecessary): settled.
    Settled(Box<SettledStart>),
    /// The pane produced output since the verdict's sample (its count now): it
    /// is not quiet, so it was NOT closed and the watch goes on.
    OutputMoved(u64),
}

/// Close a continuation pane the runner spawned whose watch ended `Stalled`
/// (live, output-quiet, transcript KNOWN absent), and settle what that close
/// means ([`settle_stalled_close`]).
///
/// Just before the close the transcript is read once more (present: it
/// started in the last instant, so it is not closed and nothing is reported
/// stalled) and the pane's produced-bytes count is re-sampled against
/// `bytes_at_verdict` (moved: [`StalledClose::OutputMoved`], not closed). The
/// pane's isolated-edit context is taken off it on this async side — never
/// inside the blocking task — so a close task that panics cannot take the
/// context down with it.
async fn close_stalled_continuation_pane(
    terminal_manager: &std::sync::Arc<crate::terminal::TerminalManager>,
    terminal_id: &str,
    transcripts: &ContinuationTranscripts,
    evidence: StalledEvidence,
    bytes_at_verdict: Option<u64>,
) -> StalledClose {
    close_stalled_continuation_pane_with(
        terminal_manager,
        terminal_id,
        transcripts,
        evidence,
        bytes_at_verdict,
        |tm, id, probe| close_stalled_pane_blocking(&tm, &id, &probe),
    )
    .await
}

/// [`close_stalled_continuation_pane`] over an injected blocking close — the
/// seam a test drives with a close that panics.
async fn close_stalled_continuation_pane_with<F>(
    terminal_manager: &std::sync::Arc<crate::terminal::TerminalManager>,
    terminal_id: &str,
    transcripts: &ContinuationTranscripts,
    evidence: StalledEvidence,
    bytes_at_verdict: Option<u64>,
    close: F,
) -> StalledClose
where
    F: FnOnce(
            std::sync::Arc<crate::terminal::TerminalManager>,
            String,
            ContinuationTranscripts,
        ) -> StalledCloseObservation
        + Send
        + 'static,
{
    if transcripts.read() == TranscriptRead::Present {
        return StalledClose::Settled(Box::new(SettledStart::plain(ContinuationStart::Started {
            pty_alive: true,
        })));
    }
    let pane = terminal_manager.get(terminal_id);
    if let Some(now) = pane.as_ref().map(|s| s.total_bytes_produced()) {
        if bytes_at_verdict.is_some_and(|b| b != now) {
            debug!(
                "agent_runtime: stalled continuation terminal_id={terminal_id} produced output \
                 since its verdict; not closed, still watching"
            );
            return StalledClose::OutputMoved(now);
        }
    }
    // The child's pid, read BEFORE the close: the close removes the pane from
    // the manager and marks it dead before it kills anything, so after a close
    // that did not return, the pane says nothing about whether `claude` runs.
    let mut evidence = evidence;
    evidence.pid = pane
        .as_ref()
        .and_then(|s| s.child_pid())
        .map(i64::from)
        .or(evidence.pid);
    // Its creation time with it, so a later liveness read is identity, not a
    // recycled pid. A snapshot that misses the pid records no time, which
    // judges on liveness alone.
    evidence.child = match evidence.pid.and_then(|p| u32::try_from(p).ok()) {
        Some(pid) => Some(stalled_child_identity(pid, terminal_id).await),
        None => None,
    };
    let ctx = pane.and_then(|s| s.take_isolated_edit_ctx());
    let (tm, id, probe) = (
        std::sync::Arc::clone(terminal_manager),
        terminal_id.to_string(),
        transcripts.clone(),
    );
    let observed = match spawn_blocking_tracked(move || close(tm, id, probe)).await {
        Ok(observed) => Some(observed),
        Err(e) => {
            warn!(
                "agent_runtime: stalled continuation terminal_id={terminal_id} close task \
                 failed: {e}"
            );
            None
        }
    };
    let child_alive = match observed {
        Some(_) => None,
        // Alive unless AFFIRMATIVELY gone: a read failure is not a death.
        None => evidence
            .child
            .map(|c| read_continuation_child(c) != ChildReading::Dead),
    };
    StalledClose::Settled(Box::new(settle_stalled_close(
        terminal_manager,
        terminal_id,
        observed,
        ctx,
        evidence,
        child_alive,
    )))
}

/// A stalled child's identity read before the close: its pid with the
/// creation time from a FRESH process snapshot. A stale snapshot, one that
/// misses the pid, or a snapshot task that failed records no creation time —
/// never a possibly reused pid's — so liveness is then judged on the pid alone.
async fn stalled_child_identity(
    pid: u32,
    terminal_id: &str,
) -> crate::process_capture::process_tree::PidWithSpawnedAt {
    let snapshot =
        spawn_blocking_tracked(crate::process_capture::process_table::snapshot_blocking).await;
    match &snapshot {
        Ok(s) if s.stale => debug!(
            "agent_runtime: stalled continuation terminal_id={terminal_id} process snapshot is \
             stale; pid {pid} recorded with no creation time"
        ),
        Err(e) => warn!(
            "agent_runtime: stalled continuation terminal_id={terminal_id} process snapshot task \
             failed: {e}; pid {pid} recorded with no creation time"
        ),
        Ok(_) => {}
    }
    identity_from(pid, snapshot)
}

/// [`stalled_child_identity`]'s pure half: a FRESH snapshot gives the pid its
/// creation time (none when the snapshot misses it); a stale snapshot or a
/// failed snapshot task gives none — never a possibly reused pid's time.
fn identity_from<E>(
    pid: u32,
    snapshot: Result<crate::process_capture::process_tree::ProcessSnapshot, E>,
) -> crate::process_capture::process_tree::PidWithSpawnedAt {
    match snapshot {
        Ok(s) if !s.stale => {
            crate::process_capture::process_tree::PidWithSpawnedAt::from_snapshot(pid, &s)
        }
        _ => crate::process_capture::process_tree::PidWithSpawnedAt {
            pid,
            spawned_at_unix: 0,
            spawned_at_ft: None,
        },
    }
}

/// What a stalled pane's close settles to — pure over the manager's view, so
/// every arm is unit-tested. `observed` is `None` when the close task did not
/// return.
///
/// - closed, transcript still absent: [`ContinuationStart::Stalled`] — never
///   started, retryable;
/// - closed, transcript present AFTER the close: it started and the close
///   ended it — `Started { pty_alive: false }`, so the caller reports a started
///   session whose PTY is gone (`spawned`, then `work_unreported`) and does
///   NOT retry it;
/// - the close erred and the pane is gone: the operator closed it —
///   [`ContinuationStart::Closed`], or `Started` when a transcript proves it
///   started;
/// - the close erred and the pane is STILL held (a poisoned sessions lock):
///   the started floor — a pane the runner could not close is never retried
///   on top of;
/// - the close task did not return: [`ContinuationStart::StallCloseUnknown`],
///   never retried and never `spawned` — `UnknownHeld` unless `child_alive`
///   (the pre-close pid, looked up after) proves the child dead, which is
///   `UnknownGone`.
///
/// In every arm where the pane is still held the context is put BACK on it, so
/// a running `claude` never loses its claim; otherwise it is handed to the
/// caller.
fn settle_stalled_close(
    terminal_manager: &crate::terminal::TerminalManager,
    terminal_id: &str,
    observed: Option<StalledCloseObservation>,
    ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    evidence: StalledEvidence,
    child_alive: Option<bool>,
) -> SettledStart {
    let held = terminal_manager.get(terminal_id);
    let ctx = match (&held, ctx) {
        (Some(pane), Some(c)) => {
            pane.set_isolated_edit_ctx(c);
            None
        }
        (_, c) => c,
    };
    let (start, close) = match observed {
        Some(StalledCloseObservation {
            closed: Ok(()),
            transcript_after: true,
        }) => (
            ContinuationStart::Started { pty_alive: false },
            StallCloseOutcome::ClosedStartedAcross,
        ),
        Some(StalledCloseObservation {
            closed: Ok(()),
            transcript_after: false,
        }) => {
            warn!(
                "agent_runtime: continuation terminal_id={terminal_id} never started — no \
                 transcript after {}s on a live, output-quiet pty; the runner closed its pane",
                evidence.waited.as_secs()
            );
            (
                ContinuationStart::Stalled(evidence.clone()),
                StallCloseOutcome::Closed,
            )
        }
        Some(StalledCloseObservation {
            closed: Err(e),
            transcript_after,
        }) => {
            debug!("agent_runtime: stalled continuation terminal_id={terminal_id} close: {e}");
            let start = match (&held, transcript_after) {
                (pane, true) => ContinuationStart::Started {
                    pty_alive: pane.as_ref().is_some_and(|p| p.is_alive()),
                },
                (Some(pane), false) => ContinuationStart::Started {
                    pty_alive: pane.is_alive(),
                },
                (None, false) => ContinuationStart::Closed,
            };
            let close = if held.is_some() {
                StallCloseOutcome::FailedPaneHeld
            } else {
                StallCloseOutcome::FailedPaneGone
            };
            (start, close)
        }
        // Only a pid PROVEN dead is a child that is not running; alive or
        // unknown, a `claude` may still be in there.
        None => (
            ContinuationStart::StallCloseUnknown(evidence.clone()),
            if child_alive == Some(false) {
                StallCloseOutcome::UnknownGone
            } else {
                StallCloseOutcome::UnknownHeld
            },
        ),
    };
    SettledStart {
        start,
        ctx,
        stalled: Some(evidence),
        close,
    }
}

/// What the gate-continuation terminal does with one attempt's settled start.
/// Every context the attempt holds travels IN the step, so the caller cannot
/// act on a step without deciding where its context goes.
enum AttemptStep {
    /// Retry in a fresh pane, inheriting `ctx` (the context taken off the
    /// stalled pane, or off the dead never-started one).
    Retry {
        detail: String,
        ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    },
    /// Out of attempts on a launch that recorded no turn: post `spawn_failed`
    /// with `reason`; a held `ctx` goes to the remover (a child ran in the tree).
    Exhausted {
        reason: String,
        exit_code: Option<i32>,
        ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    },
    /// Not retried (the operator closed the pane, or a stalled pane's close
    /// outcome is unknown): post `spawn_failed` with `reason`; a held `ctx`
    /// goes to the remover.
    NotRetried {
        reason: String,
        ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    },
    /// The runner's close of a stalled pane did not complete and the pane is
    /// STILL held and alive: a `claude` may be running in it. Not retried, not
    /// released — the reservation goes to the live registry so dedup sees the
    /// anchor held — and neither `spawned` nor `spawn_failed` is posted: the
    /// stall report says what happened, and the pane's exit path reports
    /// whatever follows. Its context was put back on the pane.
    HeldUnknown {
        reason: String,
        /// The context, when the pane that would hold it is gone.
        ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
        /// The pane is still held and alive: the registry (and the pane's own
        /// exit path) can carry the hold. Otherwise nothing can, and the caller
        /// holds the reservation and context itself, bounded.
        pane_live: bool,
        /// The child's identity (pid and creation time), read before the close.
        child: Option<crate::process_capture::process_tree::PidWithSpawnedAt>,
    },
    /// Started: a held `ctx` (only after a transcript appeared across the
    /// runner's own close) goes to the remover.
    Started {
        pty_alive: bool,
        ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    },
    /// This runner's stop let the pane go: it lives on in its holder. Reported
    /// as started, and nothing else is done about it. Its context stayed on the
    /// pane.
    LetGo,
    /// This runner's stop ended the pane before a turn was recorded. Not
    /// retried here; recorded as [`SpawnRefusal::RunnerStopping`]. Its context
    /// ended with the pane.
    EndedByStop,
}

/// The pure per-attempt decision of [`run_continuation_terminal`], unit-tested:
/// which attempts retry, which give up, and where the attempt's context goes.
/// A never-started attempt's context is still parked on its dead pane, so a
/// retry takes it back off; a stalled attempt's was already taken before the
/// runner's close and arrives in `settled.ctx`.
fn continuation_attempt_step(
    settled: SettledStart,
    attempt: u32,
    terminal_manager: &crate::terminal::TerminalManager,
    terminal_id: &str,
) -> AttemptStep {
    let SettledStart {
        start, ctx, close, ..
    } = settled;
    let (detail, exit_code) = match &start {
        ContinuationStart::Started { pty_alive } => {
            return AttemptStep::Started {
                pty_alive: *pty_alive,
                ctx,
            }
        }
        ContinuationStart::Closed => {
            return AttemptStep::NotRetried {
                reason: "continuation pane was closed before the session started".to_string(),
                ctx,
            }
        }
        ContinuationStart::LetGo => return AttemptStep::LetGo,
        ContinuationStart::EndedByStop => return AttemptStep::EndedByStop,
        ContinuationStart::StallCloseUnknown(evidence) => {
            let reason = format!(
                "{}; the runner's close of the pane did not complete, so it is not retried",
                stalled_detail_head(evidence, None)
            );
            // A child that may still be running (its pid alive or unknown)
            // must keep its anchor and claim: releasing either would let coord
            // re-dispatch on top of it. Only a pid proven dead is released.
            if close != StallCloseOutcome::UnknownHeld {
                return AttemptStep::NotRetried { reason, ctx };
            }
            let pane = terminal_manager.get(terminal_id).filter(|s| s.is_alive());
            // A live pane keeps its own context (where the settle put it back).
            let ctx = match (&pane, ctx) {
                (Some(p), Some(c)) => {
                    p.set_isolated_edit_ctx(c);
                    None
                }
                (_, c) => c,
            };
            return AttemptStep::HeldUnknown {
                reason,
                ctx,
                pane_live: pane.is_some(),
                child: evidence.child,
            };
        }
        ContinuationStart::NeverStarted(evidence) => {
            (never_started_detail(evidence), evidence.exit_code)
        }
        ContinuationStart::Stalled(evidence) => (stalled_detail(evidence, None), None),
    };
    if attempt < CONTINUATION_START_MAX_ATTEMPTS {
        let ctx = ctx.or_else(|| {
            terminal_manager
                .get(terminal_id)
                .and_then(|s| s.take_isolated_edit_ctx())
        });
        return AttemptStep::Retry { detail, ctx };
    }
    let reason = match &start {
        ContinuationStart::Stalled(evidence) => stalled_detail(evidence, Some(attempt)),
        _ => format!("never started ({attempt} attempts): {detail}"),
    };
    AttemptStep::Exhausted {
        reason,
        exit_code,
        ctx,
    }
}

/// The condition-check reading of a settled start: `None` when a session
/// started and owns its own report, else the `spawn_failed` reason. A
/// transcript that appeared ACROSS the runner's own close is a session the
/// runner ended — nothing of its own will post the run's report — so it is
/// reported like any other non-start.
fn condition_check_failure_reason(settled: &SettledStart) -> Option<String> {
    if settled.closed_by_runner() && matches!(settled.start, ContinuationStart::Started { .. }) {
        return Some(
            "condition-check pane closed by the runner as stalled; its transcript appeared \
             across the close"
                .to_string(),
        );
    }
    condition_check_never_started_reason(&settled.start)
}

/// A condition check whose stalled pane's close did not complete while its
/// child may still run (`UnknownHeld`): neither started nor failed, so it is
/// not reported at all.
fn condition_check_may_be_running(settled: &SettledStart) -> bool {
    settled.close == StallCloseOutcome::UnknownHeld
}

/// Characters of the pane's last output line kept in a `spawn_failed` detail.
const LAST_OUTPUT_KEEP_CHARS: usize = 100;

/// The last non-empty line of raw pane output, ANSI-stripped, keeping its LAST
/// [`LAST_OUTPUT_KEEP_CHARS`] characters — the cause sits at the END
/// (`…/claude: line 74: exec: claude: not found`), after a long shim path.
fn last_output_line(raw: &str) -> Option<String> {
    let text = crate::terminal::strip_ansi(raw);
    let line = text
        .split(['\n', '\r'])
        .map(str::trim)
        .rev()
        .find(|l| !l.is_empty())?;
    let chars: Vec<char> = line.chars().collect();
    let skip = chars.len().saturating_sub(LAST_OUTPUT_KEEP_CHARS);
    let tail: String = chars.into_iter().skip(skip).collect();
    Some(if skip > 0 { format!("…{tail}") } else { tail })
}

/// One-line `spawn_failed` detail for a never-started attempt. Single-line by
/// construction, and CAUSE FIRST: coord keeps only the first line of a detail
/// and cuts it at 200 chars, so the pane's last line leads and the exit
/// summary, which is the expendable part, trails.
fn never_started_detail(evidence: &NeverStartedEvidence) -> String {
    let code = evidence
        .exit_code
        .map_or_else(|| "unknown".to_string(), |c| c.to_string());
    let summary = format!(
        "pty exited (code {code}) {}ms after spawn, no session transcript",
        evidence.lifetime_ms
    );
    match &evidence.last_output {
        Some(line) => format!("{line} [{summary}]"),
        None => summary,
    }
}

/// One-line `spawn_failed` detail for a stalled attempt the runner closed:
/// `never started — no transcript after <window>`, then the attempt count when
/// given, then the pane's last line. The verdict came from transcript absence
/// on a live PTY; the last line is evidence for the operator only (it is where
/// a trust prompt's text shows), and it trails so coord's 200-char cut keeps
/// the cause.
fn stalled_detail(evidence: &StalledEvidence, attempts: Option<u32>) -> String {
    let mut detail = stalled_detail_head(evidence, attempts);
    detail.push_str(&format!(
        ": pty alive and output-quiet for {}s, the runner closed its pane",
        evidence.quiet_for.as_secs()
    ));
    if let Some(line) = &evidence.last_output {
        detail.push_str(&format!(" [last output: {line}]"));
    }
    detail
}

/// The cause-first head every stalled detail starts with:
/// `never started — no transcript after <waited>s[ (<n> attempts)]`.
fn stalled_detail_head(evidence: &StalledEvidence, attempts: Option<u32>) -> String {
    let mut head = format!(
        "never started — no transcript after {}s",
        evidence.waited.as_secs()
    );
    if let Some(n) = attempts {
        head.push_str(&format!(" ({n} attempts)"));
    }
    head
}

/// The condition-check reading of a start verdict: `None` when the session
/// started (it owns its own report from here), else the `spawn_failed` reason.
///
/// Both non-start arms are reported, unlike the gate path's retry: a closed
/// pane with no transcript is also a session that will never post the run's
/// report, so leaving the row `running` would be the same silence.
fn condition_check_never_started_reason(start: &ContinuationStart) -> Option<String> {
    match start {
        // Let go to its holder by this runner's stop: it lives on and owns its
        // report, like any other started check.
        ContinuationStart::Started { .. } | ContinuationStart::LetGo => None,
        ContinuationStart::Closed => {
            Some("condition-check pane was closed before the session started".to_string())
        }
        ContinuationStart::EndedByStop => Some(format!(
            "condition-check {} the runner's stop ended the check's terminal before its first turn",
            stopping::RUNNER_STOPPING_HEAD
        )),
        ContinuationStart::NeverStarted(evidence) => Some(format!(
            "condition-check never started: {}",
            never_started_detail(evidence)
        )),
        ContinuationStart::Stalled(evidence) => Some(format!(
            "condition-check {}",
            stalled_detail(evidence, None)
        )),
        ContinuationStart::StallCloseUnknown(evidence) => Some(format!(
            "condition-check {}; the runner's close of the pane did not complete",
            stalled_detail_head(evidence, None)
        )),
    }
}

/// The PTY-seam twin of [`classify_spawn_error`]: the terminal spawn surfaces
/// hand back a `String`, so the trust gate's refusal is recognised by its
/// [`crate::claude_session::trust_gate::SPAWN_BLOCKED_REFUSAL_PREFIX`] rather
/// than by downcast. Pure, so the two arms are pinned by a test.
fn classify_pty_spawn_error(e: &str) -> (String, SpawnPhase) {
    if crate::claude_session::trust_gate::is_spawn_blocked_refusal(e) {
        (e.to_string(), SpawnPhase::Blocked)
    } else {
        (
            format!("terminal session create failed: {e}"),
            SpawnPhase::Exited,
        )
    }
}

/// A terminal door's report of a spawn that failed AFTER its worktree was
/// allocated — every `acquire_for_terminal` door, through
/// [`crate::agent_worktree::isolated_edit::IsolatedEditContext::remove_unspawned`],
/// which first removes the fresh tree from disk when no child started and it
/// holds nothing, and then posts this. Coord moves the allocation's rows from
/// `allocated` to `abandoned`, so the allocation stops counting as live. That
/// is a ledger fact: the disk half is the runner's removal, never coord's
/// `abandoned` (plan
/// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`). Best-effort, like every caller of
/// [`report_spawn_failed_in_phase`]: one attempt, and nothing is posted on a
/// runner with no connected coord base. The failure is classified the way the
/// condition-check path classifies a PTY-seam failure
/// ([`classify_pty_spawn_error`]), so a trust-gate block posts as `blocked`.
pub(crate) async fn report_terminal_spawn_failed(agent_id: uuid::Uuid, error: &str) {
    let (reason, phase) = classify_pty_spawn_error(error);
    report_spawn_failed_in_phase(agent_id, &reason, None, 0, None, phase).await;
}

/// Is this condition check meant for this device? coord's WS pattern filter is
/// already device-scoped, so this is usually redundant; an explicit mismatch is
/// honoured and says nothing to coord, because the run belongs to the other
/// device. An absent or unparseable id proceeds (the filter gated delivery).
fn condition_check_is_for(payload: &ConditionCheckPayload, device_id: uuid::Uuid) -> bool {
    let Some(target) = payload.target_device_id.as_deref() else {
        return true;
    };
    match uuid::Uuid::parse_str(target) {
        Ok(t) if t != device_id => {
            debug!(
                "agent_runtime: condition-check target_device_id={t} != local {device_id}; \
                 ignoring"
            );
            false
        }
        Ok(_) => true,
        Err(_) => {
            debug!(
                "agent_runtime: condition-check target_device_id={target} unparseable; proceeding \
                 (device-scoped WS filter already gated delivery)"
            );
            true
        }
    }
}

/// Dispatch a condition-check spawn frame (coord `source: "condition_check"`).
///
/// Parallel to [`dispatch_gate_continuation`] but deliberately simpler: a
/// condition check has NO gate/dispatch id, so there is no in-process dedupe,
/// no coord consume claim, and no outcome ack — the live WS publish plus the
/// visible terminal spawn IS the whole contract. Spawns the terminal on a
/// detached task so a slow spawn never blocks the WS pump.
fn dispatch_condition_check(payload: ConditionCheckPayload, device_id: uuid::Uuid) {
    info!(
        "agent_runtime: condition-check received run_id={} target_url={} presentation={:?} \
         target_device_id={:?}",
        payload.run_id, payload.target_url, payload.presentation, payload.target_device_id,
    );
    if !condition_check_is_for(&payload, device_id) {
        return;
    }
    // Shared with the start, for the report of a start this runner gives up.
    let payload = std::sync::Arc::new(payload);
    tokio::spawn(async move {
        let progress = stopping::StartProgress::default();
        let start = run_condition_check_terminal(payload.clone(), progress.clone());
        if let Some(Err(e)) = stopping::condition_check_step(&payload, &progress, start).await {
            error!(
                "agent_runtime: run_condition_check_terminal (run_id={}) failed: {e:#}",
                payload.run_id
            );
        }
    });
}

// ---------------------------------------------------------------------------
// Condition-check spawn-failure reporting
//
// The gate-continuation path reports a spawn that never happened TWICE — once
// on the agent lifecycle channel (`report_spawn_failed` →
// `POST /agents/{agent_id}/spawn-failed`) and once as the continuation OUTCOME
// (`post_continuation_outcome` → `coord.gates.continuation_consumed_outcome`).
// The condition-check path can do NEITHER of those verbatim: it allocates no
// worktree, so there is no `agent_id` to key an agent-lifecycle post to, and it
// has no gate, so there is no `continuation_consumed_outcome` column to write.
// Both call sites 404/no-op on a condition check by construction.
//
// Its equivalent durable per-dispatch record is `coord.condition_runs`, which
// `conditions::dispatch::dispatch_group_run` inserts as `status='running'`
// before publishing the spawn frame. That module's own comment says a runner
// that never spawns "simply leaves the run in `running` until it ages out" —
// which is exactly the silence plan
// `2026-09-09-continuation-dispatch-fails-silently-three-times-in-four` Phase 1
// exists to close. So the faithful equivalent of `report_spawn_failed` here is
// to drive that row terminal, with the reason, through the run's own report
// route.
// ---------------------------------------------------------------------------

/// Wire body for `POST /coord/condition-runs/{run_id}/report` (coord's
/// `conditions::routes::ReportRequest`). `results` is omitted deliberately: no
/// condition was evaluated, and coord's `derive_status` would read an empty
/// verdict list as `pass`, so the explicit `status` is load-bearing.
#[derive(Debug, Clone, Serialize)]
struct ConditionRunReportBody {
    /// `"error"` — the same terminal status coord's own `insert_error_run` uses
    /// for a dispatch that could not be placed on a device.
    status: &'static str,
    summary: String,
}

/// The literal coord's prompt builder uses to hand the per-run report token to
/// the spawned agent (`qontinui-coord`
/// `crates/coord/src/conditions/prompt.rs`, `build_initial_prompt`).
const CONDITION_REPORT_BEARER_MARKER: &str = "Authorization: Bearer ";

/// Resolve the per-run report token for a condition check.
///
/// Two rungs, in order:
///
/// 1. [`ConditionCheckPayload::report_token`] — the explicit wire field, which
///    coord sends since qontinui-coord#3856. A coord build that predates it
///    sends none, and rung 2 answers.
/// 2. The token coord embedded in `initial_prompt`. The prompt builder writes
///    it as `Authorization: Bearer <token>`, twice — once as a header
///    instruction, once inside the example curl.
///
/// **The prompt is NOT a controlled string, and taking the first marker hit was
/// a defect.** `build_initial_prompt`
/// (`qontinui-coord/crates/coord/src/conditions/prompt.rs`) appends the report
/// block LAST, after two OPERATOR-AUTHORED regions that can each contain the
/// same literal: the pretty-printed `auth_setup` JSON recipe, and the free-text
/// condition list. A first-hit scan on a tenant that stores an API credential in
/// its auth recipe extracts THAT — which then (a) 403s at
/// `post_report`'s `WHERE run_id = $1 AND report_token = $2`, silently
/// re-creating the very failure class this function exists to close, and (b)
/// puts an unrelated customer secret in an `Authorization` header.
///
/// Two defences, both needed:
///
/// * **Shape.** The token is `Uuid::new_v4().simple().to_string()`
///   (`conditions/dispatch.rs`) — EXACTLY 32 lowercase hex characters. Anything
///   else is rejected outright, so a mis-extraction becomes the `None` arm
///   below rather than a wrong POST.
/// * **Position.** Every occurrence is scanned and the LAST shape-valid one
///   wins, because coord appends the report block after the operator regions.
///   A 32-hex string in an auth recipe therefore cannot outrank the real token.
///
/// Returns `None` when neither rung resolves — a coord whose prompt wording
/// moved, or a prompt whose only marker hits are operator text. That is
/// fail-closed: the caller logs the unreported reason rather than POSTing a
/// guess at a credential.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn condition_report_token(payload: &ConditionCheckPayload) -> Option<String> {
    if let Some(explicit) = payload.report_token.as_deref() {
        let explicit = explicit.trim();
        if !explicit.is_empty() {
            return Some(explicit.to_string());
        }
    }
    payload
        .initial_prompt
        .match_indices(CONDITION_REPORT_BEARER_MARKER)
        .filter_map(|(i, _)| {
            let candidate: String = payload.initial_prompt
                [i + CONDITION_REPORT_BEARER_MARKER.len()..]
                .chars()
                .take_while(is_simple_uuid_char)
                .collect();
            // `take_while` stops at the first non-hex char, so a LONGER hex run
            // yields >32 and is rejected too — the length test is exact, not a
            // prefix test.
            (candidate.len() == SIMPLE_UUID_LEN).then_some(candidate)
        })
        // `.last()`, not `.next_back()`: `MatchIndices<'_, &str>` is not a
        // `DoubleEndedIterator`. The bound that fails is `DoubleEndedSearcher`,
        // NOT `ReverseSearcher` — `StrSearcher` does implement the latter,
        // which is exactly what makes `str::rmatch_indices` work, so reaching
        // for that as the fix is a dead end. rustc 1.95 spells it
        // "`StrSearcher<'_, '_>: DoubleEndedSearcher<'_>` which is required by
        // `MatchIndices<'_, &str>: DoubleEndedIterator`". A forward drain to
        // the final element is the same answer over a prompt of this size.
        .last()
}

/// Rendered length of a `Uuid::simple()` — 32 hex characters, no dashes.
const SIMPLE_UUID_LEN: usize = 32;

/// One character of a `Uuid::simple()` rendering: an ASCII digit or a LOWERCASE
/// `a`-`f`. Deliberately narrower than `is_ascii_hexdigit`, which would also
/// accept uppercase; `uuid`'s `simple` formatter emits lowercase only, so
/// admitting uppercase would only widen the set of operator strings that can
/// impersonate a token.
fn is_simple_uuid_char(c: &char) -> bool {
    c.is_ascii_digit() || matches!(c, 'a'..='f')
}

/// Drive this condition run's `coord.condition_runs` row terminal with the
/// reason its session never started.
///
/// Best-effort with a 5s timeout, exactly like [`post_continuation_outcome`]: a
/// failure `warn!`s once and is swallowed, never propagated — a missed report
/// must not turn a spawn failure into a panic on the WS-detached task.
///
/// The route is PUBLIC and the per-run token is the ONLY credential it accepts
/// (coord's `conditions::routes::post_report` matches `(run_id, report_token)`
/// and 403s everything else), so this deliberately does NOT go through
/// `crate::auth::attach_device_auth` the way every other coord POST in this
/// file does.
///
/// The token is SINGLE-SHOT — coord clears it on this UPDATE. That is safe here
/// and only here: every call site is a path on which the session definitively
/// did not spawn, so there is no agent left that could have wanted to report.
/// Never call this after a successful `create_tracked_terminal_session_backend`
/// UNLESS the start verdict ([`await_continuation_start`]) ruled the session
/// never started — then, too, no agent is left that could report.
async fn report_condition_run_failed(payload: &ConditionCheckPayload, summary: String) {
    let Some(base) = connected_coord_base() else {
        return;
    };
    let run_id = match uuid::Uuid::parse_str(&payload.run_id) {
        Ok(id) => id,
        Err(e) => {
            warn!(
                "agent_runtime: condition-check report: run_id={} is not a UUID ({e}) — \
                 cannot address the report route; unreported reason: {summary}",
                payload.run_id
            );
            return;
        }
    };
    let Some(token) = condition_report_token(payload) else {
        warn!(
            "agent_runtime: condition-check report: no per-run report token resolved for \
             run_id={run_id} (absent from the frame AND from the prompt) — coord.condition_runs \
             stays `running`; unreported reason: {summary}"
        );
        return;
    };
    let Some(client) = crate::coord_http::coord_client() else {
        warn!(
            "agent_runtime: condition-check report: no shared coord client run_id={run_id}; \
             unreported reason: {summary}"
        );
        return;
    };
    let url = format!("{base}/coord/condition-runs/{run_id}/report");
    let body = ConditionRunReportBody {
        status: "error",
        summary,
    };
    // coord-tenant-scope(session-noop): the route derives tenant + group from
    // the (run_id, report_token) row it matches, never from this body. Nothing
    // to thread. Terminal.
    //
    // coord-auth-exempt(capability-token): coord's `conditions::routes::post_report`
    // is PUBLIC and matches on `(run_id, report_token)`, 403ing everything else — so
    // the per-run token below is the ONLY credential it accepts. Routing this through
    // `auth::attach_device_auth` would not merely be redundant, it would send a
    // credential the route rejects. See this function's doc comment for why the
    // single-shot token is safe on this path and only this path.
    match client
        .post(&url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(5))
        .json(&body)
        .send()
        .await
    {
        // info!, not warn!: the FAILURE this reports was already warned about at
        // its own call site, so a warn here would log every spawn failure twice
        // and make a successful report indistinguishable from a failed one at a
        // glance. warn! is reserved for the arms below, where the report itself
        // did not land.
        Ok(resp) if resp.status().is_success() => {
            info!(
                "agent_runtime: condition-check report posted run_id={run_id} status=error \
                 summary={}",
                body.summary
            );
        }
        Ok(resp) => warn!(
            "agent_runtime: condition-check report POST run_id={run_id} returned {} \
             (continuing); unreported reason: {}",
            resp.status(),
            body.summary
        ),
        Err(e) => warn!(
            "agent_runtime: condition-check report POST run_id={run_id} failed (continuing): \
             {e:#}; unreported reason: {}",
            body.summary
        ),
    }
}

/// What a condition check does with an authorization verdict that refused its
/// spawn, reporting through `report` (in production
/// [`report_condition_run_failed`]).
///
/// A DRAIN deferral is reported terminal. Coord inserted this run's
/// `coord.condition_runs` row as `running` before it published the frame
/// (`conditions::dispatch::dispatch_group_run` step 3), nothing ages that row
/// out, and the group runs again only at its next `next_run_at` — a manual run
/// never — so an unreported deferral would strand the row `running` for good.
/// The status is `error`: coord's vocabulary here is `running`/`pass`/`fail`/
/// `error` with no skipped or cancelled status, and coord itself records a run
/// it could not place because every capable runner is drained as `error`
/// (`device_or_miss_summary`). The summary names the drain, so the row reads as
/// a deferral rather than a fault. The single-shot report token is safe to spend:
/// no session was started that could have wanted it.
///
/// A registry VETO is deliberately not reported (see the call site).
async fn settle_refused_condition_run<'a, F, Fut>(
    payload: &'a ConditionCheckPayload,
    authz: &crate::agent_authorization::SpawnDecision,
    report: F,
) where
    F: FnOnce(&'a ConditionCheckPayload, String) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    if let Some(class) = authz.drain_class() {
        report(
            payload,
            format!(
                "deferred_by_drain: the runner did not start this check — coord's device drain \
                 reads {} ({}); this run will not execute",
                class.label(),
                class.code()
            ),
        )
        .await;
    }
}

/// The condition check's pre-claim authorization: wait for the drain's boot
/// read (`await_boot`), THEN authorize. Until that read lands the drain reads
/// `Unknown`, which defers every autonomous spawn, and a deferral here is
/// reported `error` ([`settle_refused_condition_run`]), so a frame delivered at
/// boot must be judged against the real state (round-5 review nit 2).
async fn authorize_condition_check<W, WF, A, AF>(
    await_boot: W,
    authorize: A,
) -> crate::agent_authorization::SpawnDecision
where
    W: FnOnce() -> WF,
    WF: std::future::Future<Output = ()>,
    A: FnOnce() -> AF,
    AF: std::future::Future<Output = crate::agent_authorization::SpawnDecision>,
{
    await_boot().await;
    authorize().await
}

/// Run a condition check as a VISIBLE terminal session.
///
/// Mirrors [`run_continuation_terminal`] — opens a docked, operator-visible
/// terminal whose PTY child IS the `claude` CLI launched with the condition
/// prompt as a positional argv (interactive, NOT `--print`) — but drops the
/// gate-specific machinery a condition check does not need:
///
/// - **No worktree isolation.** A condition check drives the UI Bridge and curls
///   a report back; it does not edit code, so it runs from `QONTINUI_ROOT` with
///   no `IsolatedEditContext` / `--add-dir` and no `.mcp.json`/fleet-command
///   provisioning (which would write into the shared canonical checkout).
/// - **No coord ack on the HAPPY path.** There is no gate/dispatch id, so no
///   consume claim and no outcome POST — the WS publish + spawn is the
///   contract, and the spawned agent reports its own verdicts.
/// - **Every FAILING path DOES report** (plan
///   `2026-09-09-continuation-dispatch-fails-silently-three-times-in-four`
///   Phase 1). This function used to return `Err` on six arms with no report at
///   all, so a condition check that never started was not merely unread but
///   unrecorded: its `coord.condition_runs` row sat at `status='running'`
///   forever. Each of those arms now calls [`report_condition_run_failed`],
///   which drives the row terminal with the reason — the closest faithful
///   equivalent of the gate path's `report_spawn_failed`, which cannot be
///   called here (no `agent_id`; see that function's header).
/// - **A registry VETO is not one of those arms and reports nothing**, matching
///   both the gate path's step-1b refusal and coord's own pre-flight. See the
///   comment at that arm for the evidence and for the coord-side gap it leaves
///   open. A drain DEFERRAL at that same arm does report
///   ([`settle_refused_condition_run`]).
/// - **Host git identity.** No autonomous-agent git author is injected (no
///   commits happen), so the PTY keeps the ambient host identity.
///
/// The account-selection fail-loud posture IS kept from the gate path: without a
/// credential-valid account the spawned `claude` would die instantly with a 401,
/// so we abort with an actionable reason instead of leaving a dead pane.
async fn run_condition_check_terminal(
    payload: std::sync::Arc<ConditionCheckPayload>,
    // Marked before the terminal is created: until then a runner that begins
    // to stop ends this start ([`stopping::condition_check_step`]).
    progress: stopping::StartProgress,
) -> anyhow::Result<()> {
    use std::sync::Arc;

    // Agent-registry spawn authorization (plan
    // `2026-07-28-migrate-claude-md-into-qontinui.md` Phase 4c, served clause
    // `agent-spawn-authorization`). A coord-dispatched condition check spawns
    // an AI terminal that outlives the request that scheduled it — the same
    // auto-dispatch class as a gate continuation, so it takes the same
    // standing per-path opt-in. Coord-dispatched, so autonomous under the
    // device drain. A drain deferral is REPORTED terminal: coord recorded this
    // run `running` before it published the frame and nothing ages that row
    // out — a scheduled group runs again only at its next `next_run_at`, a
    // manual run never — so an unreported deferral would strand it (see
    // `settle_refused_condition_run`). A registry veto is not reported (below).
    // The drain's boot read comes first (bounded, as the handoff catch-up and the
    // coord launch path do): until it lands the drain reads `Unknown`, which
    // defers every autonomous spawn, and reporting that deferral would turn the
    // group red for a frame that merely arrived at boot.
    let authz = authorize_condition_check(
        || crate::coord_drain_state::await_boot_read(Duration::from_secs(15)),
        || {
            crate::agent_authorization::authorize_spawn(
                None,
                crate::agent_authorization::SpawnPath::StandingContinuation,
                crate::agent_authorization::DrainAdmission::work(
                    crate::coord_drain_state::SpawnOrigin::CoordDispatch,
                    format!("condition_run:{}", payload.run_id),
                ),
            )
        },
    )
    .await;
    if !authz.allows_spawn() {
        warn!(
            "agent_runtime: condition-check run_id={} NOT spawned — {}: {}",
            payload.run_id,
            authz.label(),
            authz.reason().unwrap_or("no reason recorded")
        );
        // A drain deferral drives the run row terminal; a veto returns untouched.
        settle_refused_condition_run(&payload, &authz, report_condition_run_failed).await;
        // A VETO gets deliberately NO report. A registry veto is a standing POLICY
        // state, not a spawn fault, and both precedents keep it off the RUN record:
        //
        //  * the gate path's own step-1b refusal (this file, the
        //    `StandingContinuation` check in `run_gate_continuation_inner`)
        //    posts no lifecycle spawn-failure because "an authorization refusal
        //    is a standing decision, not a spawn fault" and fake spawn failures
        //    pollute the lifecycle channel;
        //  * coord's pre-flight for this very dispatch
        //    (`conditions::dispatch::dispatch_group_run` step 0) writes no
        //    `condition_runs` row for a veto, because an error row per schedule
        //    tick would be "unbounded, and pin the group red in the dashboard
        //    for as long as the operator leaves the agent off".
        //
        // Read that second precedent precisely: it is "keep it off the run row
        // and put it on the ALERTS surface", NOT "record nothing". The same
        // pre-flight writes a durable operator-visible row —
        // `preflight_vetoing` -> `note_veto` -> `record_spawn_veto`
        // (`spawn_authorization.rs`) INSERTs into `coord.alerts` with
        // `kind = 'spawn_vetoed'` and
        // `alert_key = spawn_vetoed:{tenant_id}:{spawn_kind}` under
        // `ON CONFLICT (alert_key) WHERE resolved_at IS NULL DO NOTHING`, so it
        // is ONE open row per tenant and spawn kind however many ticks fire.
        // Coord's own comment names that deduped row as the durable trace. So
        // this arm matches coord on where a veto must NOT go; it does not yet
        // match coord on where a veto SHOULD go — see the KNOWN GAP below.
        //
        // The dashboard harm is not hypothetical here, it is the DEFAULT case.
        // The two gates key on different rows with OPPOSITE no-row defaults:
        // coord's pre-flight asks `condition_autodispatch` and allows when no
        // row exists (`spawn_authorization::decide`, "legacy default"), while
        // this gate asks `SpawnPath::StandingContinuation`, which is
        // "Default OFF for a fresh user". So on any tenant with no
        // `standing_continuation` row, coord dispatches EVERY scheduled run and
        // this arm refuses every one. Reporting would drive
        // `post_report` -> `stamp_group_status(.., "error", true)` and write
        // `last_status='error'` onto the group card every tick — the app's
        // regression checks rendered as failing because an agent is switched
        // off.
        //
        // A distinct non-failure status was considered and rejected: coord's
        // status vocabulary here is `running`/`pass`/`fail`/`error`, the column
        // is free text with no CHECK, and `stamp_group_status` writes whatever
        // it is given straight onto `condition_groups.last_status` (bumping
        // `last_run_at` with it). Minting a term from the runner side would put
        // an unrecognised value on a surface qontinui-web renders, and would
        // still overwrite a real prior verdict every tick.
        //
        // KNOWN GAP, and it belongs to coord: this leaves the run row at
        // `running`. TWO surfaces exist for "delivered and correctly refused",
        // and a RUNNER-side veto reaches neither:
        //
        //  * `POST /coord/gates/{id}/continuation-deferred` — the gate path's
        //    purpose-built route, which exists precisely so a refusal is
        //    recordable WITHOUT looking like a failure. The condition-run
        //    surface has no equivalent route at all.
        //  * the `spawn_vetoed` alert above — written only by coord's OWN
        //    pre-flight, on coord's own decision. Nothing carries a veto
        //    decided HERE, on the runner, back to that surface.
        //
        // Closing either is a coord change, not a status string invented here.
        //
        // Until then the trace is local and there are two of it: the
        // UNCONDITIONAL `warn!` immediately above, which carries this run's
        // `run_id`, and `agent_authorization::log_verdict`'s own line, which is
        // edge-triggered (full volume when the verdict CHANGES for an
        // (agent, class), `debug!` while it repeats) and so is the weaker of
        // the two for per-run attribution.
        return Ok(());
    }

    // A condition check is inherently operator-visible; there is no headless
    // variant. Log if coord ever asks for headless, then spawn a terminal anyway.
    if payload.presentation != Presentation::Terminal {
        debug!(
            "agent_runtime: condition-check requested presentation={:?}; a condition check has no \
             headless surface — spawning a visible terminal",
            payload.presentation
        );
    }

    // Reach the managed Tauri state via the process-global AppHandle. No webview
    // runtime (headless/unit-test) → cannot open a visible terminal.
    //
    // The heartbeat now advertises `runtime:webview` exactly when this same
    // handle resolves (`fleet.rs`, `webview_runtime_available`), which supplies
    // the vocabulary term a dispatch would need to exclude a device in this
    // state. It does NOT by itself stop the dispatch: `required_capabilities` is
    // entirely caller-supplied, coord derives nothing from `presentation`, and
    // an empty slice is a tautology — so until a registration names the token,
    // every continuation still reaches a headless runner exactly as before, and
    // this arm is the only thing standing between that and silence. It must
    // REPORT, or the run row sits at `running`.
    let app = match crate::tauri_app_handle::current() {
        Some(a) => a,
        None => {
            let reason = "no Tauri AppHandle (runner has no webview runtime) — \
                          cannot open a visible condition-check terminal";
            warn!("agent_runtime: condition-check: {reason}");
            report_condition_run_failed(&payload, format!("spawn_failed: {reason}")).await;
            return Err(anyhow::anyhow!(reason));
        }
    };

    use tauri::Manager;
    let terminal_manager = match app.try_state::<Arc<crate::terminal::TerminalManager>>() {
        Some(s) => s.inner().clone(),
        None => {
            let reason = "TerminalManager state not managed — cannot create terminal session";
            warn!("agent_runtime: condition-check: {reason}");
            report_condition_run_failed(&payload, format!("spawn_failed: {reason}")).await;
            return Err(anyhow::anyhow!(reason));
        }
    };
    let session_registry = match app.try_state::<Arc<crate::session::SessionRegistry>>() {
        Some(s) => s.inner().clone(),
        None => {
            let reason = "SessionRegistry state not managed — cannot register terminal session";
            warn!("agent_runtime: condition-check: {reason}");
            report_condition_run_failed(&payload, format!("spawn_failed: {reason}")).await;
            return Err(anyhow::anyhow!(reason));
        }
    };

    // Title from a short run-id prefix: "Condition check <8 chars>".
    let run_id_short: String = payload.run_id.chars().take(8).collect();
    // `check-<condition name>` when coord supplies one, else the run-id label.
    let spawn_name = payload
        .condition_name
        .as_deref()
        .and_then(|n| crate::session::launch_spec::sanitize_session_name(&format!("check-{n}")));
    let title = spawn_name
        .clone()
        .unwrap_or_else(|| format!("Condition check {run_id_short}"));

    // A condition check does not edit code, so no worktree isolation — run from
    // the workspace root. We intentionally do NOT provision `.mcp.json`/fleet commands
    // here (the gate path writes those into its per-continuation worktree; doing
    // so against the shared canonical root would clobber the operator's files).
    let workdir = match crate::workspace_paths::require_workspace_root() {
        Ok(p) => p.to_string_lossy().to_string(),
        Err(reason) => {
            warn!("agent_runtime: condition-check: {reason}");
            report_condition_run_failed(&payload, format!("spawn_failed: {reason}")).await;
            return Err(anyhow::anyhow!("condition-check: {reason}"));
        }
    };

    // Resolve `claude` to an ABSOLUTE launchable path (not the bare name a
    // shell-wrapped spawn could get away with): this terminal spawns
    // `claude` directly via CreateProcessW, so a bare "claude" would resolve
    // to the extensionless identity-shim script and fail with os error 193.
    // Pinned session id + interactive positional-prompt argv (no `--add-dir`:
    // no sibling worktrees). spawn_blocking: resolve_claude_bin does blocking
    // PATH filesystem stats.
    let claude_bin = spawn_blocking_tracked(resolve_claude_bin)
        .await
        .unwrap_or_else(|_| claude_bin_path());
    let pinned_session_id = uuid::Uuid::new_v4().to_string();

    // Account selection (fail-loud) — identical posture to the gate path so the
    // spawned `claude` never dies instantly under a quota-exhausted default.
    // Resolved BEFORE the argv build so its per-account launch command can layer
    // into the shared launch seam. This spawn's OWN pick, never the shared
    // resolved dir read back after it.
    let selected_config_dir = resolve_account_for_spawn(None).await.dir;
    let launch_cfg =
        crate::session::launch_spec::LaunchConfig::from_settings(selected_config_dir.as_deref());
    // coord's launch decision for this check (`conditions/dispatch.rs`
    // `spawn_frame` stamps the same `launch_*` keys): model via
    // `LaunchSpec.model`, effort via `LaunchSpec.effort`.
    let launch = payload.launch.resolve();
    launch.log(
        LaunchSeam::Terminal,
        &format!("condition check run_id={:?}", payload.run_id),
    );
    // WHOSE policy body: the tenant a new session in `workdir` resolves to (plan
    // `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
    // Design §6). No nonce is provisioned here, so the workdir-keyed decision is
    // the one this seam holds; a stated tenant only, anything else composes no
    // body and the SessionStart route delivers it.
    let policy_tenant =
        crate::mcp::policy_tenant::new_session_policy_tenant(std::path::Path::new(&workdir)).await;
    let prompt_carrier = crate::session::spawn_prompt::resolve_system_prompt_carrier(
        Some(
            // UNKNOWN, and honestly so: this function does NO coord-mcp
            // provisioning of its own — it relies entirely on the downstream PTY
            // identity seam, which decides the outcome long after this argv is
            // built and cannot report back into it. The seam's own render of
            // `QONTINUI_RUNNER_CONTEXT` for the same child DOES carry the settled
            // verdict; this argv copy asserts no liveness rather than guessing one.
            // NOT a brief seam, deliberately — see
            // `compose_continuation_system_prompt`. This is
            // `run_condition_check_terminal`, whose frame is a
            // `ConditionCheckPayload`: a different `source` discriminator, published
            // by a different coord path, carrying no `brief` key at all. The gate
            // continuation's second spawn path is the HEADLESS arm below.
            crate::terminal::runner_context(
                crate::terminal::spawn_seam_api_port(),
                crate::coord_mcp::CoordMcpDelivery::Unknown,
                &crate::served_corpus::probe_async(workdir.as_str()).await,
            ),
        ),
        policy_tenant,
    );
    // Carried to the child env by the capture hint below; from the SAME
    // carrier the argv uses.
    let policy_delivery = prompt_carrier.as_ref().and_then(|c| c.policy_delivery());
    let argv = build_continuation_claude_command(
        claude_bin,
        &pinned_session_id,
        spawn_name.as_deref(),
        Vec::new(),
        payload.initial_prompt.clone(),
        prompt_carrier,
        // Direct exec — no identity shim in the chain to append `--settings`,
        // so the hook carrier has to be spelled out here or this session runs
        // with no SessionStart/PreCompact/Stop hook at all.
        crate::session::claude_hook::direct_spawn_settings_args(),
        &launch_cfg,
        launch.spec_model(),
        launch.spec_effort(),
    );
    // Withheld when an operator template adds a replacement prompt.
    let policy_delivery =
        crate::session::spawn_prompt::delivery_unless_replacement(policy_delivery, &argv);
    let command = Some(argv);

    if selected_config_dir.is_none()
        && !crate::ai_provider::oauth_refresh::default_location_has_valid_credentials()
    {
        let instance = crate::instance::instance_name().unwrap_or_else(|| "primary".to_string());
        let reason = format!(
            "no authenticated Claude account on this runner — run /login (instance={instance})"
        );
        warn!("agent_runtime: condition-check aborted — {reason}");
        report_condition_run_failed(&payload, format!("spawn_failed: {reason}")).await;
        return Err(anyhow::anyhow!(reason));
    }

    // Condition checks share the `checks-<n>` pages (see `terminal::spawn_pages`),
    // under the restore-aware loads of `terminal::page_placement`.
    let placement = crate::terminal::spawn_pages::place(
        crate::terminal::spawn_pages::SpawnGroup::Check,
        || {
            crate::terminal::page_placement::page_loads(
                &terminal_manager,
                crate::terminal::page_placement::lifecycle_store(&app).as_deref(),
            )
        },
    );
    let target_page = placement.page_id().to_string();

    // Kept for the start verdict below: the transcript probe looks in the
    // selected account's config dir first.
    let transcripts =
        continuation_transcripts(selected_config_dir.as_deref(), &workdir, &pinned_session_id);
    let capture_hint = crate::commands::terminal::SessionCaptureHint {
        config_dir: selected_config_dir,
        working_dir: workdir.clone(),
        title: title.clone(),
        spawn_name: spawn_name.clone(),
        page_id: Some(target_page.clone()),
        // Matches the `--session-id` in the spawn argv → synchronous record.
        claude_session_id: Some(pinned_session_id.clone()),
        zone_index: None,
        // A condition check commits nothing → keep the ambient host git identity.
        inject_agent_git_identity: false,
        // A condition check has no gate row (no consume claim, no outcome ack).
        gate_identity: None,
        // No coord parent; the row is keyed by the id this session runs under.
        coord_lineage: Some(
            crate::commands::terminal::CoordSessionLineage::for_pinned_session(&pinned_session_id),
        ),
        // From the SAME carrier the argv above was built from.
        policy_delivery,
        spawn_origin: CONDITION_CHECK_SPAWN_ORIGIN,
    };

    // Same as the gate-continuation terminal: warm the dial so the PTY seam's
    // sync trust gate decides on the tenant's word, not a cold cache — before the
    // gate, so no slow await sits between its release and the PTY.
    crate::claude_session::trust_gate::warm_dial().await;

    // The frame's secrets, held from before the PTY exists so the session's
    // first `type` action can substitute. Every return below drops the
    // registration and releases them; a started session hands it to the
    // PTY-exit watcher (`crate::condition_secrets`, plan
    // 2026-11-06-a-regression-test-run-is-judged-by-what-it-covered-and-a-silent-run-reads-unknown
    // Phase 13).
    let held_secrets =
        crate::condition_secrets::register(&payload.run_id, &payload.target_url, &payload.secrets);

    // Unattended spawn gate (plan 2026-10-28-runner-spawn-bursts-overwhelm-the-box,
    // D1) — the same pace-and-hold the gate-continuation terminal passes. Coord
    // recorded this run `running` before it published the frame, and nothing ages
    // that row out, so a drain that arms while the check waits here does not
    // defer it: it runs through, as a claimed continuation does (round-3 review
    // B1, round-4 W1). The drain admission above is this door's drain read.
    let unattended_slot = crate::unattended_spawn_gate::admit(
        crate::coord_drain_state::SpawnOrigin::CoordDispatch,
        "condition-check terminal",
        &format!("condition_run:{}", payload.run_id),
    )
    .await;

    progress.begun();
    // Synchronous create, run on the blocking pool for the same reason as the
    // gate-continuation site above (plan
    // 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap, D2).
    let result = {
        let (tm, sr, app) = (
            terminal_manager.clone(),
            session_registry.clone(),
            app.clone(),
        );
        crate::spawn_off_worker::run_terminal_create_off_worker(move || {
            crate::commands::terminal::create_tracked_terminal_session_backend(
                &tm,
                &sr,
                app,
                title,
                workdir,
                None, // work_unit_slug — a condition check is not work-unit-scoped
                None, // correlation_topic
                None, // intent_repo — no repo edited
                command,
                None, // isolated_ctx — no worktree acquired
                capture_hint,
                Some(target_page),
                // UNATTENDED spawn — respect the critical floor (see the gate-
                // continuation site above for the full rationale). A condition
                // check is the *cheapest* thing to drop when the box is out of
                // commit: it edits nothing, commits nothing, and coord re-issues
                // the check on its next pass, so a refusal here costs one
                // deferred probe rather than a lost session.
                false,
            )
        })
        .await
    };
    // The terminal is listed by the manager now (or the create failed), so the
    // reservation would only double-count it.
    placement.release();

    match result {
        Ok((terminal_id, coord_session_id)) => {
            info!(
                "agent_runtime: condition-check terminal session created terminal_id={terminal_id} \
                 coord_session={coord_session_id:?} run_id={}",
                payload.run_id
            );
            // Surface it: switch the main view to the Terminal panel + select the
            // tab (scoped to the MAIN window, same as the gate path).
            emit_terminal_focus_request(&app, &terminal_id, CONDITION_CHECK_SPAWN_ORIGIN);
            // A CREATED pty is not a STARTED session (the 2026-10-01 incident the
            // gate path's start verdict exists for: `exec: claude: not found`,
            // pty gone in 73 ms). A condition check that never started has no
            // agent that could ever post its report, so without this its
            // `coord.condition_runs` row stays `running`. Same verdict as the
            // gate path; no local retry — a terminal `error` row is what lets
            // coord's scheduler dispatch the group again on its next pass.
            // A live pane with no transcript past the window is NOT taken for a
            // start: known-absent and output-quiet, the runner has closed its
            // pane and the verdict is `Stalled` (reported below as
            // `spawn_failed`); on an UNKNOWN location or a pane still producing
            // output the pane is left open and the stall is logged. No agent id
            // exists here for a `spawn_stalled` post, so the log line is that
            // record.
            let settled =
                await_continuation_start(&terminal_manager, &terminal_id, &transcripts).await;
            if let Some(stalled) = &settled.stalled {
                warn!(
                    "agent_runtime: condition-check run_id={} terminal_id={terminal_id}: \
                     spawn_stalled — alive with no transcript after {}s (kind {:?}, quiet {}s, \
                     close {:?}, pid {:?})",
                    payload.run_id,
                    stalled.waited.as_secs(),
                    stalled.kind,
                    stalled.quiet_for.as_secs(),
                    settled.close,
                    stalled.pid
                );
            }
            if condition_check_may_be_running(&settled) {
                // The runner's close of a stalled pane did not complete and its
                // child may still run: not reported failed (that would let
                // coord re-dispatch on top of it), the run row is left as it
                // is, and the secrets follow the pane's exit as for a start.
                error!(
                    "agent_runtime: condition-check run_id={} terminal_id={terminal_id}: the \
                     runner's close of the stalled pane did not complete and its child may \
                     still run; NOT reported failed, the run row and its secrets are held \
                     until the child exits or {}s pass",
                    payload.run_id,
                    CONTINUATION_UNOBSERVED_HOLD_BOUND.as_secs()
                );
                // The pane may be gone, and then `release_at_pty_exit` drops the
                // secrets at once while the child may still use them: the hold
                // keeps them until it ends, then the run is reported errored
                // only when the child exited with no transcript.
                let child = settled.stalled.as_ref().and_then(|s| s.child);
                let (transcripts, payload) = (transcripts.clone(), payload.clone());
                let (tm, tid) = (terminal_manager.clone(), terminal_id.clone());
                tokio::spawn(async move {
                    let (end, failure) = run_unobserved_condition_check(
                        held_secrets,
                        |secrets| crate::condition_secrets::release_at_pty_exit(secrets, &tm, &tid),
                        &transcripts,
                        CONTINUATION_UNOBSERVED_HOLD_BOUND,
                        CONTINUATION_UNOBSERVED_HOLD_POLL,
                        continuation_child_reader(child),
                    )
                    .await;
                    match failure {
                        Some(reason) => {
                            report_condition_run_failed(&payload, format!("spawn_failed: {reason}"))
                                .await
                        }
                        None => warn!(
                            "agent_runtime: condition-check run_id={} hold ended ({end:?}); its \
                             secrets now follow the pane's exit",
                            payload.run_id
                        ),
                    }
                });
                return Ok(());
            }
            match condition_check_failure_reason(&settled) {
                None => {
                    crate::condition_secrets::release_at_pty_exit(
                        held_secrets,
                        &terminal_manager,
                        &terminal_id,
                    );
                    Ok(())
                }
                Some(reason) => {
                    // A pane that died within ~100 ms can exit before its coord
                    // session id was set, so its exit hook never closed the
                    // coord row. Close it here (idempotent if the hook did).
                    if let Some(coord_id) = coord_session_id {
                        if let Err(e) = session_registry.close_by_id(coord_id) {
                            debug!(
                                "agent_runtime: never-started condition-check coord session \
                                 {coord_id} close: {e}"
                            );
                        }
                    }
                    warn!(
                        "agent_runtime: condition-check run_id={} terminal_id={terminal_id}: \
                         {reason}",
                        payload.run_id
                    );
                    // No session started, so nothing will type the secrets:
                    // release them before the report's round trip.
                    drop(held_secrets);
                    // Safe to spend the single-shot report token: no session
                    // started, so nothing is left that could have wanted it.
                    report_condition_run_failed(&payload, format!("spawn_failed: {reason}")).await;
                    Err(anyhow::anyhow!(reason))
                }
            }
        }
        Err(e) => {
            // Same classification as the gate-continuation terminal: a
            // trust-gate refusal travels verbatim (it names the failing
            // conjuncts); anything else is the ordinary create failure. The
            // condition-run report has no phase field, so the `spawn_failed:`
            // head stays as the wire contract and the classified reason follows.
            let (reason, _phase) = classify_pty_spawn_error(&e.failure.message);
            let reason = format!("condition-check {reason}");
            warn!("agent_runtime: {reason}");
            // The PTY was never created: release the secrets before the
            // report's round trip.
            drop(held_secrets);
            // No PTY opened (the seam's CRITICAL refusal after a `hold_deadline`
            // release among the causes): give the gate's slot back.
            unattended_slot.refund();
            report_condition_run_failed(&payload, format!("spawn_failed: {reason}")).await;
            Err(anyhow::anyhow!(reason))
        }
    }
}

/// Resolve the working directory for a gate continuation. Returns
/// `(workdir, isolated_edit_ctx, agent_id)`.
///
/// - Worktree mode ON and `acquire` succeeds → the materialized worktree path,
///   the held `IsolatedEditContext` (keeps the claim heartbeat alive), and the
///   coord-allocated agent_id (parsed to a UUID; a fresh UUID if coord returned
///   a non-UUID id, used only for lifecycle correlation).
/// - Worktree mode OFF / acquire declined / `repos` empty → the cwd
///   [`continuation_fallback_workdir`] picks (see its doc for the per-owner
///   order and its `workdir_not_a_checkout` / `no_isolated_worktree`
///   refusals), `None` context, and a fresh correlation UUID.
/// - `Err` also when acquire succeeds but returns no worktrees.
///
/// `no_worktree_cause` is set only when a worktree was intended and the
/// acquire FAILED, so the session can be told its cwd is the fallback.
///
/// `policy.refuse_unisolated_fallback` (gate continuations only) turns an
/// allocate that stayed unavailable through the whole budget into an `Err`
/// headed `worktree_allocate_unavailable:` instead of the fallback.
async fn acquire_continuation_workdir(
    repos: &[String],
    intent: &str,
    agent_session_id: Option<uuid::Uuid>,
    policy: ContinuationAcquirePolicy,
) -> anyhow::Result<ContinuationWorkdir> {
    use crate::agent_worktree::isolated_edit::{acquire, AcquireRequest};

    // Why no worktree came back, carried into a foreign repo's refusal.
    let mut no_worktree_because = String::new();
    // Set only on a FAILED acquire: the cause the session's note carries.
    let mut no_worktree_cause: Option<String> = None;
    if !repos.is_empty() {
        let acquired = acquire(AcquireRequest {
            repos,
            intent: Some(intent),
            declared_overlap_paths: None,
            plan_id: None,
            phase: None,
            // Phase 1b: session-keyed worktree claims for the continuation. The
            // id is the continuation's pinned Claude session (see
            // `run_claimed_continuation`), so the rows coord writes name it.
            agent_session_id,
            // A gate continuation is coord-spawned: no spawn picker chose a
            // tenant, and its session id resolves its own.
            spawn_tenant: None,
            shared_branch: crate::agent_worktree::SharedBranchPolicy::Honor,
            // A coord gate continuation's payload carries no edit siblings yet
            // (plan 2026-10-10-a-session-cannot-declare-the-sibling-it-will-edit-so-the-store-override-hides-its-edits,
            // "Not done here"); such a session uses the mid-session
            // `POST /agent-worktrees/edit-sibling` door.
            edit_siblings: &[],
            // Unattended, no user waiting: retry through intermittent coord
            // failures before taking the workspace-root fallback (plan
            // 2026-10-31-continuation-worktree-acquire-failure-strands-the-allocation-and-tells-the-session-nothing
            // D2/D3).
            transport_retry: policy.transport_retry,
            // A gate continuation names its gate, so coord's intake hold
            // passes the continuation it dispatched here (plan
            // 2026-12-12-merge-train-sessions-take-precedence-over-other-spawns D3).
            continuation_gate_id: policy.continuation_gate_id,
        })
        .await;
        let settled = settle_continuation_acquire(acquired);
        // An isolated GATE continuation whose allocate stayed unavailable for
        // the whole retry budget is REFUSED, never run unisolated in the shared
        // workspace root: the `Err` posts the gate's `spawn_failed`, whose typed
        // head coord re-offers on its bounded schedule (plan
        // `2026-11-26-allocate-under-a-continuation-burst-sends-isolated-continuations-to-the-shared-workspace-root`
        // D2). Gate continuations only: a work-unit dispatch posts no outcome on
        // an `Err` and would wait unbounded for a reconnect, and a legacy
        // (`ConsumeTarget::None`) one is spawned once with no ack, so nothing
        // would ever re-deliver it; both keep the fallback plus the note. Reaching here at all means it asked for
        // isolation: `repos` is non-empty, and with worktree mode off the
        // acquire answers `Ok(None)`.
        if let Some(refusal) = policy
            .refuse_unisolated_fallback
            .then(|| settled.refusal())
            .flatten()
        {
            warn!(
                intent = %intent,
                agent_session_id = ?agent_session_id,
                continuation_target = policy.target,
                "agent_runtime: continuation acquire refused ({refusal}); \
                 refusing the unisolated fallback"
            );
            return Err(anyhow::anyhow!(refusal));
        }
        if let ContinuationAcquire::Failed(cause) | ContinuationAcquire::Unavailable(cause) =
            &settled
        {
            // Names the continuation (its anchor rides on `intent`) and the
            // pinned session id the allocate carried, so a session can join its
            // own fallback to this line instead of inferring it from timing.
            warn!(
                intent = %intent,
                agent_session_id = ?agent_session_id,
                continuation_target = policy.target,
                "agent_runtime: continuation acquire failed (target={}) ({cause}); \
                 taking the fallback cwd",
                policy.target
            );
            no_worktree_cause = Some(cause.clone());
        }
        no_worktree_because = settled.because();
        let ctx = settled.into_context();
        if let Some(ctx) = ctx {
            let workdir = ctx
                .worktrees
                .first()
                .map(|w| w.worktree_path.to_string_lossy().to_string())
                .ok_or_else(|| {
                    anyhow::anyhow!("gate-continuation: acquire returned no worktrees")
                })?;
            // coord's agent_id is canonically a UUID; if it isn't, fall back
            // to a fresh one for lifecycle correlation only.
            let agent_id =
                uuid::Uuid::parse_str(&ctx.agent_id).unwrap_or_else(|_| uuid::Uuid::now_v7());
            return Ok(ContinuationWorkdir {
                workdir,
                ctx: Some(ctx),
                agent_id,
                no_worktree_cause: None,
            });
        }
    }

    // Fallback: the WORKSPACE ROOT.
    //
    // Phase 3 of `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`
    // flips this priority. It used to be "canonical checkout of the first repo,
    // else QONTINUI_ROOT", and both halves of that were wrong:
    //
    // * **Trust.** The workspace root is the directory this fleet's accounts
    //   already vouch for; a canonical checkout beneath it is a SEPARATE trust
    //   key, because the CLI's ancestor walk stops at the git root
    //   (`claude_session::workspace_trust`, "Trust inheritance stops at that git
    //   root", with the measured `D:/qontinui-root` trusted / `.../ui-bridge`
    //   still prompting case). So the root is the highest-confidence cwd and a
    //   checkout is not.
    //
    //   Phase 2 landing in between makes this argument STRONGER, not weaker,
    //   which is worth stating because the naive reading is the opposite. Phase
    //   2 pre-trusts a cwd only when trust can be DERIVED, and BOTH fallbacks
    //   here are non-worktrees, so conjunct 1 fails for both: at any dial
    //   setting above `proceed` neither gets a mint, and whether the target is
    //   ALREADY trusted becomes the only thing that decides. Even at `proceed`,
    //   where the mint still happens, it is best-effort and has four documented
    //   ways to decline (absent config, unparseable config, a Windows sharing
    //   violation, a stale-document abort), so a cwd that needs no mint is
    //   strictly more reliable than one that does.
    //
    // * **Isolation, independent of trust.** A canonical checkout is a SHARED
    //   resource that routinely holds other sessions' uncommitted WIP. Dropping
    //   an autonomous continuation into it is a coordination hazard whatever the
    //   trust state — served policy `git-operations` `shared-checkout-route-
    //   around` is about exactly that tree.
    //
    // This is a DEFAULT, not a pin: the `acquire` arm above already wins
    // whenever worktree mode resolves one, and that is the explicit-cwd path.
    // There is no canonical-checkout last resort: the canonical checkout is
    // resolved from the same workspace root (see `continuation_fallback_workdir`),
    // so it could never answer when the root did not.
    //
    // Extracted into a pure resolver for the reason `headless_continuation_bound_port`
    // right below states: a priority order expressed as a literal at a call site
    // is untestable, and this one is a behaviour change worth pinning.
    //
    // **A continuation never runs where its repo is not** (plan
    // `2026-09-12-continuation-for-a-repo-outside-the-workspace-root-spawns-into-an-empty-directory`,
    // Phase 2). The root is only a sane cwd for a repo checked out UNDER it; a
    // tenant's own repo lives elsewhere, and landing it at the root (or, before
    // the root-first order, in a directory `<root>/<name>` that provisioning then
    // created) reported `spawned` for a session with no repo in reach. So the
    // repo's checkout is VERIFIED first, and a continuation with none is
    // refused here — before coord-mcp or command provisioning can create
    // anything — with the `workdir_not_a_checkout` detail the caller posts as
    // the gate's `spawn_failed` outcome.
    let workdir = continuation_fallback_workdir(
        crate::workspace_paths::require_workspace_root().map_err(|e| e.to_string()),
        repos,
        crate::agent_worktree::canonical_paths::has_foreign_owner,
        crate::agent_worktree::canonical_paths::resolve_checkout,
        &no_worktree_because,
    )
    // Unprefixed: the refusal's detail must START with its stable token.
    .map_err(|e| anyhow::anyhow!(e))?;
    Ok(ContinuationWorkdir {
        workdir,
        ctx: None,
        agent_id: uuid::Uuid::now_v7(),
        no_worktree_cause,
    })
}

/// How [`acquire_continuation_workdir`] treats an acquire that could not get
/// isolation.
#[derive(Debug, Clone, Copy)]
struct ContinuationAcquirePolicy {
    /// The acquire's transport-retry budget.
    transport_retry: std::time::Duration,
    /// Refuse (an `Err` headed `worktree_allocate_unavailable:`) rather than
    /// fall back when the allocate stayed unavailable through the budget. Set
    /// for gate continuations only, whose `Err` posts `spawn_failed` and is
    /// re-offered by coord. A work-unit dispatch posts nothing on an `Err` (it
    /// would wait unbounded for a reconnect), and a legacy
    /// `ConsumeTarget::None` continuation is spawned once with no ack, so
    /// nothing re-delivers it at all: both fall back.
    refuse_unisolated_fallback: bool,
    /// The target's label in the acquire's log lines: `gate`, `work_unit` or
    /// `legacy`.
    target: &'static str,
    /// The gate a gate continuation came from, sent as `continuation_gate_id`
    /// on `/agents/allocate`; `None` for a work-unit dispatch or a legacy
    /// continuation, which omit it.
    continuation_gate_id: Option<uuid::Uuid>,
}

impl ContinuationAcquirePolicy {
    fn for_target(target: ConsumeTarget) -> Self {
        Self {
            transport_retry: crate::agent_worktree::acquire_retry::CONTINUATION_TRANSPORT_RETRY,
            refuse_unisolated_fallback: matches!(target, ConsumeTarget::Gate(..)),
            target: match target {
                ConsumeTarget::Gate(..) => "gate",
                ConsumeTarget::Dispatch(_) => "work_unit",
                ConsumeTarget::None => "legacy",
            },
            continuation_gate_id: match target {
                ConsumeTarget::Gate(gate_id, _) => Some(gate_id),
                ConsumeTarget::Dispatch(_) | ConsumeTarget::None => None,
            },
        }
    }
}

/// The working directory a gate continuation runs in, and what it knows about
/// how it got there.
struct ContinuationWorkdir {
    workdir: String,
    /// The held context when a worktree was materialized (keeps the claim
    /// heartbeat alive).
    ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    /// coord's agent id, or a fresh one for lifecycle correlation only.
    agent_id: uuid::Uuid,
    /// `Some(cause)` only when a worktree was intended and the acquire
    /// failed, so `workdir` is the fallback; the session is told so.
    no_worktree_cause: Option<String>,
}

/// How a continuation's worktree acquire settled (plan 2026-10-31 Phase 2).
/// Discriminated because the two no-worktree arms mean different things to the
/// session: mode-off never intended a worktree, a failure did.
#[derive(Debug, PartialEq, Eq)]
enum ContinuationAcquire<C> {
    Acquired(C),
    /// `Ok(None)`: worktree mode is off or the acquire was declined.
    WorktreeModeOff,
    /// The acquire failed; the error's text.
    Failed(String),
    /// The allocate stayed unavailable through the acquire's whole retry
    /// budget ([`crate::agent_worktree::AllocateError::Unavailable`]); the
    /// error's text. Refused for a gate continuation; any other target falls
    /// back as for `Failed`.
    Unavailable(String),
}

impl<C> ContinuationAcquire<C> {
    /// The cause string carried into a foreign repo's refusal (unchanged).
    fn because(&self) -> String {
        match self {
            ContinuationAcquire::Acquired(_) => String::new(),
            ContinuationAcquire::WorktreeModeOff => {
                "worktree mode is off or the acquire was declined".to_string()
            }
            ContinuationAcquire::Failed(e) | ContinuationAcquire::Unavailable(e) => {
                format!("worktree acquire failed: {e}")
            }
        }
    }

    /// The refusal an isolated GATE continuation posts instead of taking the
    /// fallback cwd (the caller applies it to gate targets only): `worktree_allocate_unavailable: <cause>`, or `None` for
    /// every arm that keeps today's fallback (a held claim, a
    /// `repo_not_registered` that its own retry could not clear, any other
    /// failure, mode off).
    fn refusal(&self) -> Option<String> {
        match self {
            ContinuationAcquire::Unavailable(cause) => Some(format!(
                "{}: {cause}",
                crate::agent_worktree::WORKTREE_ALLOCATE_UNAVAILABLE
            )),
            _ => None,
        }
    }

    fn into_context(self) -> Option<C> {
        match self {
            ContinuationAcquire::Acquired(c) => Some(c),
            _ => None,
        }
    }
}

/// The `spawn_failed` detail posted for a continuation whose cwd could not be
/// acquired. A typed refusal (`workdir_not_a_checkout`, `no_isolated_worktree`,
/// `worktree_allocate_unavailable`) is posted verbatim so its token
/// LEADS the line coord stores (coord keeps the first line, truncated); every
/// other failure keeps its historical prefix.
fn continuation_acquire_failure_detail(err: &str) -> String {
    if err.starts_with(crate::agent_worktree::canonical_paths::WORKDIR_NOT_A_CHECKOUT)
        || err.starts_with(NO_ISOLATED_WORKTREE)
        || err.starts_with(crate::agent_worktree::WORKTREE_ALLOCATE_UNAVAILABLE)
    {
        err.to_string()
    } else {
        format!("worktree acquisition failed: {err}")
    }
}

/// Settle the worktree acquire for a gate continuation: the context when one was
/// materialized, else `Err(why)` — the fallback is taken and `why` is carried
/// into a foreign repo's refusal.
///
/// **A held worktree claim falls through; it never waits** (plan
/// `2026-09-12-continuation-for-a-repo-outside-the-workspace-root-spawns-into-an-empty-directory`,
/// Phase 3). The claim is keyed on the directory a session is given, not on the
/// repo (plan
/// `2026-09-17-the-worktree-claim-is-keyed-on-the-shared-checkout-so-a-second-concurrent-session-of-a-repo-gets-no-worktree`),
/// so a sibling continuation for another PR of the same repo gets its own
/// worktree and no longer lands here; a `Held` now means a genuine conflict on
/// one directory (a `shared_branch` checkout another session holds), whose
/// holder keeps it for its whole terminal session. Waiting would stall this
/// continuation for that long; the fallback keeps a `qontinui/*` repo's
/// root-first order and refuses a foreign repo with a typed reason.
fn settle_continuation_acquire<C>(
    acquired: Result<Option<C>, crate::agent_worktree::AllocateError>,
) -> ContinuationAcquire<C> {
    match acquired {
        Ok(Some(ctx)) => ContinuationAcquire::Acquired(ctx),
        Ok(None) => {
            debug!("agent_runtime: gate-continuation worktree mode off — using the fallback cwd");
            ContinuationAcquire::WorktreeModeOff
        }
        Err(crate::agent_worktree::AllocateError::Unavailable(cause)) => {
            ContinuationAcquire::Unavailable(cause)
        }
        Err(e) => ContinuationAcquire::Failed(e.to_string()),
    }
}

use crate::agent_worktree::NO_ISOLATED_WORKTREE;

/// Pure core of the continuation fallback cwd — reached only when no worktree
/// was acquired.
///
/// - no repos → the workspace root, else `root`'s own error (the shared
///   `WorkspaceRootUnresolved` sentence, which names the next action);
/// - a `qontinui/*` or bare-slug repo → the
///   workspace root (Phase 3 of
///   `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions` — the trusted,
///   non-shared cwd), else `root`'s error. Unverified on
///   purpose: a fork-origin clone or a box holding a subset of the repos must
///   keep working as it did;
/// - a repo with any other owner whose VERIFIED checkout is under the root →
///   the root, as above;
/// - one whose verified checkout is elsewhere, or which has no root to be
///   under → `Err` `no_isolated_worktree` (carrying `root`'s error in the
///   second case).
///   There is no safe cwd left: the checkout itself is a shared tree that may
///   hold a peer's WIP and is not in any managed repo's `.git/info/exclude`
///   roster (so the session's `.mcp.json` nonce and provisioned `.claude/`
///   would land untracked in the operator's repo), and any directory above it
///   is not the operator's to write `.claude/` and `.mcp.json` into — it may be
///   their home directory;
/// - no verified checkout at all → `Err` with the resolver's
///   `workdir_not_a_checkout` detail.
///
/// There is no canonical-checkout fallback for a missing root: the canonical
/// checkout is resolved from the same root (`default_canonical_path` calls
/// `require_workspace_root`), so it could never answer when the root did not.
///
/// Every resolver is INJECTED so the order is asserted against synthetic paths
/// rather than against whatever this machine happens to have on disk.
fn continuation_fallback_workdir<E: std::fmt::Display>(
    root: Result<std::path::PathBuf, String>,
    repos: &[String],
    foreign_owner: impl Fn(&str) -> bool,
    resolve_checkout: impl Fn(&str) -> Result<std::path::PathBuf, E>,
    no_worktree_because: &str,
) -> Result<String, String> {
    let lossy = |p: &std::path::Path| p.to_string_lossy().to_string();
    let Some(repo) = repos.first() else {
        return root.map(|p| lossy(&p));
    };
    if !foreign_owner(repo) {
        return root.map(|p| lossy(&p));
    }
    let checkout = resolve_checkout(repo).map_err(|e| e.to_string())?;
    match root {
        Ok(root) if crate::agent_worktree::canonical_paths::path_is_within(&root, &checkout) => {
            Ok(lossy(&root))
        }
        Ok(_) => Err(format!(
            "{NO_ISOLATED_WORKTREE}: {repo} is checked out outside the workspace root at {}, \
             no worktree was acquired, and a session is not started in that shared \
             checkout; cause: {no_worktree_because}",
            checkout.display()
        )),
        Err(unresolved) => Err(format!(
            "{NO_ISOLATED_WORKTREE}: {repo} is checked out at {}, no worktree was acquired, \
             and a session is not started in that shared checkout; cause: \
             {no_worktree_because}. {unresolved}",
            checkout.display()
        )),
    }
}

/// The `bound_port` argument the headless gate continuation hands to coord-mcp
/// provisioning.
///
/// Exists as its own function (with an INJECTED resolver) because the defect it
/// closes was a hardcoded `None` at the call site: the headless path passed
/// `None` unconditionally, so the device arm of `provision_coord_mcp_with_jwt`
/// hit its unresolvable-port refusal every time and that path never provisioned
/// anything. A literal at a call site is untestable; a resolver seam is not.
fn headless_continuation_bound_port(resolve: impl FnOnce() -> Option<u16>) -> Option<u16> {
    let port = resolve();
    match port {
        Some(p) => info!(
            "agent_runtime: headless gate-continuation: resolved bound API port {p} \
             for coord-mcp provisioning"
        ),
        None => warn!(
            "agent_runtime: headless gate-continuation: bound API port is \
             unresolvable (no managed AppState) — coord-mcp provisioning will \
             fail closed; the session gets a degraded breadcrumb, not a config \
             pointing at a dead port"
        ),
    }
    port
}

/// Which harness a HEADLESS gate continuation runs under, chosen in the headless
/// arm of `run_claimed_continuation` beside [`spawn_claude_child`].
///
/// `ClaudeCli` is the default, so behaviour is unchanged unless a continuation
/// asked for an ACP agent (`harness: {"acp": "<id>"}`). An `Acp` harness paired
/// with `Presentation::Terminal` is refused before it ever gets here
/// ([`acp_continuation::resolve_harness_request`]).
///
/// Phase 4 of plan `2026-11-13-acp-client-lane-for-acp-native-clis` folds this
/// into `CliProfile.structured_lane` once runner PR #1990 lands.
enum HeadlessHarness {
    /// `claude -p` as a tokio child ([`run_continuation_headless`]).
    ClaudeCli,
    /// An ACP-native agent CLI over stdio ([`acp_continuation::run_continuation_acp`]).
    Acp(crate::acp_session::AcpLaunch),
}

/// The claimed gate on which [`run_continuation_headless`] records its child.
struct StartedGate {
    gate_id: uuid::Uuid,
    device_id: uuid::Uuid,
    dispatched_at: Option<String>,
    claim_confirmed: bool,
}

impl StartedGate {
    async fn post(&self, outcome: ContinuationOutcome, detail: Option<String>) {
        post_spawn_outcome(
            self.gate_id,
            self.device_id,
            outcome,
            detail,
            None,
            self.dispatched_at.clone(),
            self.claim_confirmed,
        )
        .await;
    }
}

/// The end of a headless child that ran and that this runner then lost: waiting
/// for it failed with `error`, so how it ended is unknown.
///
/// A gate that was told `spawned` gets `work_unreported: exit=unknown`. That is
/// the one record a coord with the same plan's Phase 4 lets the session's own
/// later report replace; an older coord keeps it. Without a gate the error
/// stands, and an un-acknowledged unit is listed again.
async fn settle_lost_child(
    started_gate: Option<&StartedGate>,
    agent_id: uuid::Uuid,
    after: std::time::Duration,
    error: anyhow::Error,
) -> anyhow::Result<HeadlessExit> {
    let Some(gate) = started_gate else {
        return Err(error);
    };
    warn!(
        "agent_runtime: gate={} agent_id={agent_id} headless child lost, recorded as unreported: \
         {error:#}",
        gate.gate_id
    );
    let detail = format!(
        "exit=unknown code=none after={}s agent={agent_id} reason=child_lost",
        after.as_secs()
    );
    gate.post(ContinuationOutcome::WorkUnreported, Some(detail))
        .await;
    Ok(HeadlessExit::Lost)
}

/// Run a gate continuation as a headless `claude` child (the existing
/// subprocess flow), posting `spawn-complete` on first successful spawn and
/// `spawn-failed` on a non-zero / failed exit. Mirrors the agent-spawn path's
/// lifecycle posts so a continuation is observable on coord the same way.
///
/// `Ok` says how the child ended ([`HeadlessExit`]) so the caller binds the
/// pinned session id on coord only for a child that exited cleanly.
async fn run_continuation_headless(
    agent_id: uuid::Uuid,
    workdir: &str,
    initial_prompt: &str,
    // The `claude` binary the caller resolved and probed before its claim;
    // threaded to `spawn_claude_child` so the probe and the exec name one file.
    claude_bin: &str,
    // The anchor reservation the guard left behind. This path never registers
    // in the continuation registry (headless sessions are outside the P3 live registry), so
    // it is released the moment the child exists; a spawn `Err` drops it.
    reservation: AnchorReservation,
    // The Claude session id to pin (`--session-id`), minted by the caller
    // before the worktree allocate. See `run_claimed_continuation`.
    pinned_session_id: uuid::Uuid,
    // The continuation's worktree context. Held until this fn returns (the
    // subprocess exits), matching the agent-spawn path's heartbeat-then-release
    // lifecycle; handed to the remover when the spawn fails before its child.
    ctx: Option<crate::agent_worktree::isolated_edit::IsolatedEditContext>,
    // The frame's `launch_*` keys, resolved here (as every other launch seam
    // resolves its own payload's) and rendered as `--model` / `--effort` by
    // [`headless_agent_args`].
    launch: &LaunchFrame,
    // Marked directly before the child is spawned: until then a runner that
    // begins to stop ends this start, afterwards it never does.
    progress: &stopping::StartProgress,
    // `Some` for a claimed gate: its `spawned` is posted once the child exists.
    started_gate: Option<StartedGate>,
) -> anyhow::Result<HeadlessExit> {
    let log_path = agent_log_path(agent_id);
    // No account pick here: `spawn_claude_child` takes this spawn's own pick.
    // The same session-cwd provisioning the terminal arm does: the named-subagent
    // defs (embedded floor + checkout overlay), the fleet commands and the fleet
    // skills. Without the defs a headless continuation cannot spawn
    // `code-reviewer`, the agent the pre-PR review gate names (plan
    // 2026-09-02-gate-continuation-sessions-get-no-subagent-definitions, the
    // headless-arm row). On the blocking pool, like the terminal and
    // agent-subprocess arms, and fail-soft: a pass that does not complete leaves
    // the spawn launchable.
    {
        let wd = workdir.to_string();
        crate::spawn_off_worker::run_provisioning_off_worker(workdir, move || {
            provision_agent_definitions_recorded(&wd);
            crate::fleet_commands::provision_fleet_commands_for_session(&wd);
            crate::fleet_skills::provision_fleet_skills_for_session(&wd);
        })
        .await;
    }
    // Provision coord-mcp for the headless session so it receives coord's
    // session-start `instructions` preamble and can call coord_declare_intent —
    // parity with the terminal continuation path.
    //
    // The bearer is the runner's DEVICE JWT, so provisioning takes the device
    // arm and writes the loopback PROXY shape, which needs the ACTUALLY-BOUND
    // API port. Resolve it from managed Tauri state exactly as the terminal
    // continuation does; when no `AppState` is reachable this stays `None` and
    // provisioning fails closed (refuses the write + drops a degraded
    // breadcrumb) rather than emitting a config pointing at the bootstrap
    // default `:9876`, which is dead on any secondary/temp runner.
    let bound_port = headless_continuation_bound_port(crate::coord_mcp::resolve_bound_api_port);
    // Captured, not discarded: this is the per-session verdict the briefing's
    // memory clause is gated on, and provisioning runs before the spawn here so
    // the honest value is available (plan
    // `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`).
    let coord_mcp =
        crate::coord_mcp::provision_coord_mcp_for_session_off_worker(workdir, bound_port, None)
            .await;
    // No per-spawn pin here: a gate continuation carries no account field —
    // `spawn_claude_child`'s own pick is the whole selection.
    let launch = launch.resolve();
    launch.log(
        LaunchSeam::Headless,
        &format!("gate continuation agent={agent_id}"),
    );
    let session_args = headless_agent_args(
        &crate::settings::get_claude_session_permission(),
        &launch,
        pinned_session_args(pinned_session_id),
    );
    progress.begun();
    match spawn_claude_child(
        workdir,
        initial_prompt,
        None,
        coord_mcp,
        &session_args,
        false,
        Some(claude_bin),
    )
    .await
    {
        Ok((mut child, preconditions)) => {
            // The child exists and nothing will register it: give the anchor
            // back now rather than when the subprocess exits, or every later
            // same-anchor dispatch would read `DuplicateAnchor` for its whole
            // lifetime (headless sessions are not P3 live-registry population).
            reservation.release();
            let pid = child.id().map(|p| p as i64);
            // Exempt this headless child from the session-tracking health
            // check for its lifetime — it legitimately has no lifecycle
            // record (no PTY, no capture_hint).
            let health_pid = child.id();
            if let Some(p) = health_pid {
                crate::session::tracking_health::register_headless_claude_pid(p);
            }
            let started_at = std::time::Instant::now();
            if let Some(gate) = &started_gate {
                gate.post(ContinuationOutcome::Spawned, None).await;
            }
            report_spawn_complete(agent_id, pid, Some("gate continuation"), None).await;
            let exit = pump_subprocess(
                agent_id,
                &mut child,
                log_path.as_deref(),
                Some(&preconditions),
            )
            .await;
            if let Some(p) = health_pid {
                crate::session::tracking_health::unregister_headless_claude_pid(p);
            }
            match exit {
                Ok(0) => {
                    info!(
                        "agent_runtime: gate-continuation agent_id={agent_id} exited cleanly \
                         (code=0)"
                    );
                    Ok(HeadlessExit::Clean)
                }
                Ok(code) => {
                    report_spawn_failed(
                        agent_id,
                        &format!("non-zero exit code {code}"),
                        Some(code),
                        0,
                        None,
                    )
                    .await;
                    Ok(HeadlessExit::NonZero)
                }
                Err(e) => {
                    report_spawn_failed(agent_id, &format!("pump failure: {e}"), None, 0, None)
                        .await;
                    // door-scan: keep(post-child) the child ran; its pump failed
                    settle_lost_child(started_gate.as_ref(), agent_id, started_at.elapsed(), e)
                        .await
                }
            }
        }
        Err(e) => {
            // A trust-gate refusal posts its own typed `spawn_blocked` with the
            // derivation, and hands back the typed reason for the lifecycle post.
            let (reason, phase) = classify_spawn_error(agent_id, &e).await;
            // Every `spawn_claude_child` `Err` is pre-child: its refusals and
            // checks run before the spawn, and `spawn_tokio_with_retry` errs
            // only when no attempt produced a child (a spawned child is its
            // `Ok`). So the fresh tree is removed before the one report.
            let _removal = remove_unspawned_continuation(ctx, false, &reason).await;
            #[cfg(test)]
            headless_refusal_tests::observe_removal(_removal.as_ref());
            report_spawn_failed_in_phase(agent_id, &reason, None, 0, None, phase).await;
            Err(e)
        }
    }
}

// =============================================================================
// Subprocess lifecycle
// =============================================================================

// =============================================================================
// Agent credential — minted on fetch, never carried on the bus
// =============================================================================
//
// Plan `2026-09-13-coord-publishes-agent-jwts-on-a-redis-channel-fronted-by-an-unauthenticated-ws-firehose`
// Phase 3. A spawn frame is a NOTIFICATION; the agent's token is minted by
// coord's `POST /agents/:agent_id/credential` door when THIS device asks for
// it, authenticated by the device JWT, single-shot per agent. The token never
// exists until the device it belongs to fetches it, is never at rest in
// Postgres or Redis, and its `exp` clock starts at fetch rather than publish.

/// The credential a coord-dispatched agent runs under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentCredential {
    pub(crate) token: String,
    /// Unix seconds; the bookkeeping `exp` the token slot's refresh loop reads.
    pub(crate) exp: i64,
    /// coord's `jti` for the mint when the door supplied one; `nil` on the
    /// frame-fallback arm, which has none. Bookkeeping only — the proxy sends
    /// the bearer, not the jti.
    pub(crate) jti: uuid::Uuid,
}

/// Wire shape of a 2xx from the credential door — coord's `RefreshResponse`
/// (`tokens.rs`): `{token, agent_id, jti, exp}`. `agent_id` is not read.
#[derive(Debug, Clone, Deserialize)]
struct CredentialResponse {
    token: String,
    exp: i64,
    #[serde(default)]
    jti: Option<uuid::Uuid>,
}

/// What the credential door answered, as the transport saw it — the input
/// [`decide_agent_credential`] classifies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CredentialDoorAnswer {
    /// 2xx with a parseable body.
    Minted {
        token: String,
        exp: i64,
        jti: Option<uuid::Uuid>,
    },
    /// Any non-2xx, with the body so the refusal's code can be named
    /// (`coord_ws::refusal_error_code`: `code`, else `error`): coord's
    /// typed refusals are 409 `already_credentialed`, 403 `device_mismatch`,
    /// 404 `agent_not_found`, 503 `schema_migration_pending`, 401 on a bad
    /// bearer — and a coord that predates the door answers a bare 404 for the
    /// whole route.
    Refused { status: u16, body: String },
    /// No HTTP answer at all: a transport error (refused, reset, timed out).
    /// The ONE transient shape besides 503 — the door may answer in a moment.
    Unreachable(String),
    /// A 2xx whose body did not parse as a mint. SETTLED, not transient: the
    /// door is single-shot per agent and has already spent its mint on this
    /// fetch, so a retry can only 409 — and would then be reported under the
    /// misleading "minted before a restart" hint. `why` is the parse error.
    MalformedMint { status: u16, why: String },
    /// The runner could not ASK: no coord HTTP client, or no connected coord
    /// base. SETTLED — a property of this runner's own configuration, not of
    /// the door's availability, so waiting does not change it.
    Unconfigured(String),
}

/// Where a launch's credential came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialSource {
    /// Minted by the credential door for this fetch.
    Door,
    /// The frame's own `jwt` — the rollout-compatibility arm, see
    /// [`decide_agent_credential`].
    FrameFallback,
}

/// The launch decision [`decide_agent_credential`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CredentialDecision {
    Launch {
        credential: AgentCredential,
        source: CredentialSource,
    },
    /// Do NOT launch a credential-less agent; `reason` is what the TERMINAL
    /// `spawn-failed` report carries. Coord latches the agent failed.
    Refuse { reason: String },
    /// Do NOT launch now, but the cause was TRANSIENT (the door answered 503
    /// or not at all, past the retry budget): `reason` carries the
    /// `deferred_load:` prefix, which coord's spawn-failed handler treats as
    /// RE-OFFERABLE — it abandons the allocation and retires the dispatch
    /// dedup marker so the launch is offered again on a later pass instead
    /// of latching failed for the length of a deploy window or a proxy blip.
    Defer { reason: String },
}

/// Back-off before each RETRY of a transient credential fetch: the first
/// fetch plus up to this many retries, so a coord deploy window
/// (503 `schema_migration_pending`) or a transport blip of a few seconds is
/// ridden out in-process before the launch is deferred back to coord.
const CREDENTIAL_FETCH_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];

/// The TERMINAL `spawn-failed` reason for an operator stop that lands during
/// the credential back-off. Same family as the running-child stop path's
/// `stopped by operator (events.agent.stop_requested)`; deliberately NOT
/// `deferred_load:`-prefixed, because coord re-offers those and a stopped
/// agent must not be minted and launched on the next reconnect.
const STOPPED_DURING_CREDENTIAL_BACKOFF_REASON: &str =
    "stopped by operator (events.agent.stop_requested) during the credential fetch back-off";

/// Whether a door answer is TRANSIENT — the door may well answer differently
/// in a moment — rather than settled. Exactly two shapes: a 503 (coord's
/// `schema_migration_pending`, or any upstream unavailability) and no HTTP
/// answer at all. Every other refusal is a verdict about THIS agent or THIS
/// credential and does not change by waiting.
pub(crate) fn credential_answer_is_transient(answer: &CredentialDoorAnswer) -> bool {
    matches!(
        answer,
        CredentialDoorAnswer::Refused { status: 503, .. } | CredentialDoorAnswer::Unreachable(_)
    )
}

/// Pure retry policy: the delay before retry `attempt + 1` (0-based `attempt`
/// that just produced `answer`), or `None` when the answer is settled or the
/// retry budget is spent — in which case the caller hands the last answer to
/// [`decide_agent_credential`], which defers a transient one.
pub(crate) fn credential_retry_delay(
    answer: &CredentialDoorAnswer,
    attempt: usize,
) -> Option<Duration> {
    if !credential_answer_is_transient(answer) {
        return None;
    }
    CREDENTIAL_FETCH_RETRY_DELAYS.get(attempt).copied()
}

impl CredentialDoorAnswer {
    /// One-line, token-free summary for the log.
    fn summary(&self) -> String {
        match self {
            CredentialDoorAnswer::Minted { .. } => "2xx".to_string(),
            CredentialDoorAnswer::Refused { status, body } => format!(
                "status={status} error={}",
                qontinui_runner_lib::coord_ws::refusal_error_code(body)
                    .as_deref()
                    .unwrap_or("<none>")
            ),
            CredentialDoorAnswer::Unreachable(why) => format!("unreachable: {why}"),
            CredentialDoorAnswer::MalformedMint { status, why } => {
                format!("status={status} unparseable body: {why}")
            }
            CredentialDoorAnswer::Unconfigured(why) => format!("unconfigured: {why}"),
        }
    }
}

/// Longest `<detail>` a `deferred_load:credential_door:` reason carries.
const DEFERRAL_DETAIL_MAX_CHARS: usize = 64;

/// Bound a server-controlled string before it goes on the wire as a reason
/// detail: at most [`DEFERRAL_DETAIL_MAX_CHARS`] chars, and only
/// `[A-Za-z0-9_.-]` — anything else becomes `_`. The 503 body's `error`
/// field is coord's (or any upstream proxy's) to write, so its length and
/// alphabet are not this runner's to trust.
fn sanitize_reason_detail(raw: &str) -> String {
    raw.chars()
        .take(DEFERRAL_DETAIL_MAX_CHARS)
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// The `deferred_load:` reason for a transient credential-door outcome, in
/// the same `deferred_load:<class>:<detail>` no-whitespace shape as
/// [`launch_deferral_reason`]: `deferred_load:credential_door:503_<code>` or
/// `deferred_load:credential_door:unreachable`. The transport detail of an
/// unreachable door is logged beside it, never put on the wire; the 503
/// body's refusal code is server-controlled, so it passes through
/// [`sanitize_reason_detail`] (bounded length, bounded alphabet) first.
/// Only the two transient shapes reach here; every settled answer is a
/// [`CredentialDecision::Refuse`] and never asks for a deferral reason.
fn credential_deferral_reason(answer: &CredentialDoorAnswer) -> String {
    let detail = match answer {
        CredentialDoorAnswer::Refused { status, body } => {
            let code = qontinui_runner_lib::coord_ws::refusal_error_code(body)
                .unwrap_or_else(|| "unavailable".to_string());
            format!("{status}_{}", sanitize_reason_detail(&code))
        }
        CredentialDoorAnswer::Unreachable(_) => "unreachable".to_string(),
        // Settled shapes never defer (`credential_answer_is_transient` is
        // false for them); named rather than wildcarded so a new variant is a
        // compile error here, not a silent "unreachable".
        CredentialDoorAnswer::Minted { .. }
        | CredentialDoorAnswer::MalformedMint { .. }
        | CredentialDoorAnswer::Unconfigured(_) => "unreachable".to_string(),
    };
    format!("{DEFERRED_LOAD_REASON_PREFIX}credential_door:{detail}")
}

/// `POST {base}/agents/{agent_id}/credential`, authenticated with the device
/// JWT. Pure transport — every outcome is a [`CredentialDoorAnswer`] for
/// [`decide_agent_credential`] to classify, so the launch policy is testable
/// without a socket.
async fn fetch_agent_credential(base: &str, agent_id: uuid::Uuid) -> CredentialDoorAnswer {
    let url = format!("{base}/agents/{agent_id}/credential");
    let Some(client) = crate::coord_http::coord_client() else {
        return CredentialDoorAnswer::Unconfigured("no coord HTTP client".to_string());
    };
    // coord-tenant-scope(session-noop): agent_id is a path parameter; coord resolves the agent's device from coord.agent_worktrees and compares it to the bearer's own device_id claim, persisting no tenant. Nothing to thread. Credential: the DEFAULT binding's device JWT via attach_device_auth — the same bearer every lifecycle post presents, and the one the door's device_mismatch check is keyed on.
    let resp = match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => return CredentialDoorAnswer::Unreachable(format!("transport: {e}")),
    };
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return CredentialDoorAnswer::Refused {
            status: status.as_u16(),
            body,
        };
    }
    match serde_json::from_str::<CredentialResponse>(&body) {
        Ok(c) => CredentialDoorAnswer::Minted {
            token: c.token,
            exp: c.exp,
            jti: c.jti,
        },
        Err(e) => CredentialDoorAnswer::MalformedMint {
            status: status.as_u16(),
            why: e.to_string(),
        },
    }
}

/// Pure launch policy: door answer × frame credential → launch or refuse.
///
/// - 2xx with a non-empty token → launch on the DOOR's credential.
/// - **404 without `agent_not_found`, and the frame carries a `jwt`** → launch
///   on the FRAME's credential. ROLLOUT COMPATIBILITY, DELIBERATE: a coord that
///   predates the credential door answers a bare 404 for the whole route while
///   still publishing the token in the frame. **This arm is deleted by the
///   follow-up that drops `jwt`/`jwt_exp` from `LaunchPayload`** (the coord PR
///   that stops publishing the field, gated on the door's per-device fetch
///   count matching the spawn count — plan
///   `2026-09-13-coord-publishes-agent-jwts-on-a-redis-channel-fronted-by-an-unauthenticated-ws-firehose`
///   Phase 3 "Rollout"). A 404 whose body names `agent_not_found` is a NEW
///   coord's typed answer — the door exists and the agent does not — so it
///   never takes this arm.
/// - 503, or no HTTP answer at all (transport failure) → DEFER: the caller
///   has already spent the [`CREDENTIAL_FETCH_RETRY_DELAYS`] budget on it, so
///   the launch is handed back to coord with a `deferred_load:` reason and
///   re-offered later rather than latched failed for the length of a deploy
///   window.
/// - A 2xx whose body did not parse → refuse, terminally: the single-shot
///   mint is SPENT, so neither a retry nor a deferral can recover a token —
///   the reason names "unparseable body" so it is not read as a restart.
/// - No coord HTTP client / no connected coord base → refuse, terminally:
///   the runner's own configuration, which waiting does not change.
/// - Everything else (401/403/409, a typed 404, a 404 with an empty frame
///   `jwt`, a 2xx with an empty token) → refuse, terminally. A
///   credential-less agent is never launched; the reason names the status and
///   coord's refusal code (`code`, else `error`) so the `spawn-failed` row is
///   diagnosable.
pub(crate) fn decide_agent_credential(
    answer: CredentialDoorAnswer,
    frame_jwt: &str,
    frame_jwt_exp: i64,
) -> CredentialDecision {
    use qontinui_runner_lib::coord_ws::refusal_error_code;
    match answer {
        CredentialDoorAnswer::Minted { token, .. } if token.is_empty() => {
            CredentialDecision::Refuse {
                reason: "credential door answered 2xx with an empty token — not launching a \
                         credential-less agent"
                    .to_string(),
            }
        }
        CredentialDoorAnswer::Minted { token, exp, jti } => CredentialDecision::Launch {
            credential: AgentCredential {
                token,
                exp,
                jti: jti.unwrap_or_default(),
            },
            source: CredentialSource::Door,
        },
        CredentialDoorAnswer::Refused { status: 404, body } => {
            let code = refusal_error_code(&body);
            if code.as_deref() == Some("agent_not_found") {
                CredentialDecision::Refuse {
                    reason: "credential door answered 404 agent_not_found — coord does not know \
                             this agent; not launching"
                        .to_string(),
                }
            } else if !frame_jwt.is_empty() {
                // ROLLOUT FALLBACK — deleted with `LaunchPayload::jwt` (see doc).
                CredentialDecision::Launch {
                    credential: AgentCredential {
                        token: frame_jwt.to_string(),
                        exp: frame_jwt_exp,
                        jti: uuid::Uuid::nil(),
                    },
                    source: CredentialSource::FrameFallback,
                }
            } else {
                CredentialDecision::Refuse {
                    reason: format!(
                        "credential door answered 404 (error={}) and the frame carried no \
                         credential — coord predates the door yet publishes no token, or the \
                         route is misrouted; not launching a credential-less agent",
                        code.as_deref().unwrap_or("<none>")
                    ),
                }
            }
        }
        answer @ (CredentialDoorAnswer::Refused { status: 503, .. }
        | CredentialDoorAnswer::Unreachable(_)) => CredentialDecision::Defer {
            reason: credential_deferral_reason(&answer),
        },
        CredentialDoorAnswer::Refused { status, body } => {
            let code = refusal_error_code(&body);
            let hint = match status {
                // In-process duplicates never reach here (`register_launch_stop`
                // bars them), so the realistic 409 is this runner ITSELF before a
                // restart: it fetched, died before `spawn-complete`, and coord
                // re-dispatched the still-`spawning` row on reconnect — the mint
                // is single-shot, so the second fetch is refused.
                409 => {
                    " (this agent's single-shot credential was already minted — typically \
                        by this runner before a restart, since coord re-dispatches \
                        `spawning` rows on reconnect)"
                }
                403 => {
                    " (the agent belongs to a different device than this runner's \
                        credential)"
                }
                401 => " (this runner's device JWT was not accepted)",
                _ => "",
            };
            CredentialDecision::Refuse {
                reason: format!(
                    "credential door refused status={status} error={}{hint} — not launching a \
                     credential-less agent",
                    code.as_deref().unwrap_or("<none>")
                ),
            }
        }
        CredentialDoorAnswer::MalformedMint { status, why } => CredentialDecision::Refuse {
            reason: format!(
                "credential door answered {status} (2xx) with an unparseable body ({why}) — the \
                 single-shot mint is spent and no token was received; not launching a \
                 credential-less agent"
            ),
        },
        CredentialDoorAnswer::Unconfigured(why) => CredentialDecision::Refuse {
            reason: format!(
                "credential door could not be asked ({why}) — this runner's own configuration, \
                 not a door outage; not launching a credential-less agent"
            ),
        },
    }
}

/// Map a coord-delivered LaunchPayload onto the AllocateResult shape the
/// per-agent daemons (agent_pusher / dirty_poller) consume. The daemons'
/// stable contract is AllocateResult (also produced by the isolated_edit
/// path); this keeps spawn_for_agent's signature untouched. The token is the
/// fetched [`AgentCredential`], never the frame's.
fn payload_to_allocate_result(
    payload: &LaunchPayload,
    credential: &AgentCredential,
) -> crate::agent_worktree::AllocateResult {
    use crate::agent_worktree::{AllocateResult, MaterializedWorktree};
    AllocateResult {
        agent_id: payload.agent_id.to_string(),
        worktrees: payload
            .worktrees
            .iter()
            .map(|w| {
                // D3 — a pure mapping; the not-fresh WARN for this row fired in
                // `materialize_worktrees`, before the first act on the sha.
                MaterializedWorktree {
                    repo: w.repo.clone(),
                    branch: w.branch.clone(),
                    parent_sha: w.parent_sha.clone(),
                    worktree_path: std::path::PathBuf::from(&w.worktree_path),
                    push_ref: w
                        .push_ref
                        .clone()
                        .unwrap_or_else(|| crate::agent_worktree::remote_agent_ref(&w.branch)),
                    parent_sha_provenance: w.parent_sha_provenance.clone(),
                }
            })
            .collect(),
        token: credential.token.clone(),
        token_jti: credential.jti, // bookkeeping only; maybe_refresh sends the bearer, not the jti
        token_exp: credential.exp,
        active_claims: Vec::new(), // unread by either daemon
        sibling_notes: Vec::new(), // coord-delivered payloads carry none
    }
}

/// Resolve a spawn's optional [`LaunchPayload::account`] pin into the
/// `CLAUDE_CONFIG_DIR` override the child will run under.
///
/// Pure core, parameterised over the resolver so the FAIL-LOUD contract is
/// unit-testable without the roster / credential / cooldown singletons
/// (mirrors `ai_provider::account_usage::resolve_from`).
///
/// Three outcomes, and the middle one is the whole point:
/// - no pin (`None`, or a blank string — which names no account at all, so it
///   is absence rather than a wrong name) ⇒ `Ok(None)`, today's least-usage
///   rotation runs unchanged;
/// - a pin that does not resolve — off-roster name, or a roster account with no
///   live credentials ⇒ **`Err`**, which the caller turns into a
///   `report_spawn_failed` lifecycle post. It NEVER falls back to rotation: a
///   pinned account that is silently ignored is indistinguishable from one that
///   was honoured, so the operator would have no way to tell which account
///   actually ran;
/// - a pin that resolves ⇒ `Ok(Some(resolved))`, pinned for this child only.
///
/// A rate-limited-but-valid account still resolves (the caller asked for it
/// explicitly); the cooldown rides along on
/// [`crate::ai_provider::ResolvedAccount::cooldown_remaining_secs`] and the
/// caller warns.
pub(crate) fn resolve_spawn_account_with(
    account: Option<&str>,
    resolve: impl FnOnce(
        &str,
    ) -> Result<
        crate::ai_provider::ResolvedAccount,
        crate::ai_provider::AccountSelectError,
    >,
) -> anyhow::Result<Option<crate::ai_provider::ResolvedAccount>> {
    let Some(requested) = account.map(str::trim).filter(|a| !a.is_empty()) else {
        return Ok(None);
    };
    resolve(requested).map(Some).map_err(|e| {
        anyhow::anyhow!(
            "spawn requested account '{requested}' but it cannot be used: {} \
             — refusing to fall back to account rotation (an ignored pin is \
             indistinguishable from an honoured one)",
            e.message()
        )
    })
}

/// Production wiring of [`resolve_spawn_account_with`] against the live roster.
///
/// The ONE seam a caller pinning an account must go through — never
/// [`crate::ai_provider::pick_best_account`], which is the runner's own
/// ROTATION (what it returns is a pick, never a pin, and it publishes nothing
/// in `Manual` mode), and never
/// `switch_claude_account`, which would leak one spawn's account choice into
/// every later spawn on this runner.
pub(crate) fn resolve_spawn_account(
    account: Option<&str>,
) -> anyhow::Result<Option<crate::ai_provider::ResolvedAccount>> {
    resolve_spawn_account_with(account, crate::ai_provider::resolve_requested_account)
}

/// End-to-end run of one agent subprocess:
/// 1. `git worktree add` each allocated worktree.
/// 2. Spawn `claude` CLI in the first worktree with the initial prompt.
/// 3. Start heartbeat + log-forwarder background tasks.
/// 4. Wait for exit; restart up to 3× on crash; report final status.
///
/// `progress` is marked before the first process is created: until then a
/// runner that begins to stop ends this run ([`stopping::launch_step`]).
async fn run_agent_subprocess(
    mut payload: LaunchPayload,
    stop: tokio_util::sync::CancellationToken,
    progress: stopping::StartProgress,
) -> anyhow::Result<()> {
    // Coord emits each worktree's `repo` as a full `owner/name` slug and its
    // `worktree_path` for COORD's OWN host (a Linux `/root/qontinui-root.wt/...`
    // path) — neither is valid on this runner's filesystem. The runner owns its
    // local worktree layout, so rewrite every path to a local, platform-correct
    // one OUTSIDE the project tree:
    // `agent_worktree_root(<canonical>)/<agent_id>/<repo-name>` (a sibling of
    // the project root by default). This is the IDENTICAL resolver Site 2
    // (`agent_worktree::local_worktree_target`) uses, so a worktree
    // materialized here and one allocated via the coord HTTP path land at the
    // same on-disk location.
    let agent_id = payload.agent_id;
    for wt in &mut payload.worktrees {
        // Reuse the canonical-checkout resolver (do NOT re-derive `root/name`).
        // `worktree_source_checkout` is the same door `materialize_worktrees`
        // cuts from, so one row's target root and its source tree come from
        // the same rule. They are two independent LIVE resolutions, though —
        // the settings map is re-read and the filesystem re-probed each time —
        // so a Paths edit or a clone finishing between them can still make
        // them disagree about where the checkout is. Sharing the rule makes
        // them consistent, not verified: only the foreign-owner arm verifies,
        // and a `qontinui/*` or bare slug still takes the layout rule
        // unprobed, which is what #1563 deliberately left byte-for-byte alone.
        match crate::agent_worktree::canonical_paths::worktree_source_checkout(&wt.repo) {
            Ok(canonical) => {
                let repo_name = local_repo_name(&wt.repo);
                wt.worktree_path =
                    crate::agent_worktree::canonical_paths::agent_worktree_root(&canonical)
                        .join(agent_id.to_string())
                        .join(repo_name)
                        .to_string_lossy()
                        .into_owned();
            }
            Err(e) => {
                // Skip rewriting this worktree (keep coord's emitted path) and
                // log — better degraded than a panic. `materialize_worktrees`
                // resolves the same repo through the same door and NORMALLY
                // aborts the spawn there, so the coord-emitted path (a path on
                // COORD's host, per the comment above) usually goes no further.
                // Not a guarantee, and the gaps are worth naming: the two are
                // separate live resolutions, so the second can succeed where
                // this one failed; and even then, a coord-emitted path that
                // happens to EXIST on this host is `continue`d as
                // already-materialized. Either way the path reaches
                // `primary_wt` and the PTY cwd.
                warn!(
                    "agent_runtime: cannot resolve canonical path for repo {:?}: {e}; \
                     leaving coord-emitted worktree_path unchanged — the spawn \
                     normally fails when materialize_worktrees resolves the same repo",
                    wt.repo
                );
            }
        }
    }

    // Phase 4b: the primary worktree's push_ref is the PR/head this spawn works
    // against — thread it into every lifecycle post so coord can key the spawn
    // outcome to a specific PR. The path rewrite above does not touch push_ref,
    // so read it once here and reuse for all of this spawn's reports.
    let primary_push_ref = payload.worktrees.first().and_then(|wt| wt.push_ref.clone());

    // Step 0: resolve the optional per-spawn account pin — BEFORE materializing
    // anything, so an unusable pin costs no worktrees. An unresolvable pin is a
    // terminal spawn failure reported to coord, never a quiet demotion to
    // least-usage rotation (see `resolve_spawn_account_with`).
    let pinned_account = match resolve_spawn_account(payload.account.as_deref()) {
        Ok(a) => a,
        Err(e) => {
            let reason = format!("{e:#}");
            warn!("agent_runtime: agent_id={agent_id} NOT launched — {reason}");
            report_spawn_failed(agent_id, &reason, None, 0, primary_push_ref.as_deref()).await;
            return Err(e);
        }
    };
    if let Some(acct) = &pinned_account {
        info!(
            "agent_runtime: agent_id={agent_id} pinned to Claude account '{}' \
             (config_dir override — account_selection_mode does not apply to this spawn)",
            acct.account_name
        );
        if let Some(secs) = acct.cooldown_remaining_secs {
            warn!(
                "agent_runtime: pinned account '{}' is rate-limited for another {secs}s; \
                 spawning anyway per the explicit pin",
                acct.account_name
            );
        }
    }
    let pinned_account = pinned_account
        .as_ref()
        .map(|a| crate::ai_provider::AccountChoice::Pinned(a.config_dir.clone()));

    // Step 0a: the harness this spawn asks for (`{"acp": "<id>"}`), refused
    // here — before any credential mint or worktree — when this device cannot
    // run it. Never a silent Claude fallback. An agent spawn is always headless.
    let acp_agent = {
        let harness = payload.harness.clone();
        let resolved = spawn_blocking_tracked(move || {
            acp_continuation::resolve_harness_request(
                harness.as_ref(),
                Presentation::Headless,
                &crate::settings::get_ai_settings().acp_agents,
                crate::acp_session::resolve_program,
            )
        })
        .await;
        let refusal = match resolved {
            Ok(Ok(agent)) => Ok(agent),
            Ok(Err(refusal)) => Err(refusal.detail()),
            Err(join) => Err(format!("harness_unresolvable: {join}")),
        };
        match refusal {
            Ok(agent) => agent,
            Err(detail) => {
                warn!("agent_runtime: agent_id={agent_id} NOT launched — {detail}");
                report_spawn_failed(agent_id, &detail, None, 0, primary_push_ref.as_deref()).await;
                return Err(anyhow::anyhow!(detail));
            }
        }
    };

    // Step 0b: mint this agent's credential against coord's credential door —
    // BEFORE materializing anything, so a refused credential costs no
    // worktrees, and before the token slot below is registered, so nothing
    // ever runs on an empty or frame-supplied token. A transient answer (503,
    // no answer) is retried on the bounded `CREDENTIAL_FETCH_RETRY_DELAYS`
    // schedule and, if it persists, DEFERRED back to coord with a
    // `deferred_load:` reason so the launch is re-offered; a settled refusal
    // is reported as a terminal `spawn-failed` in the `blocked` phase (no
    // child ever existed). Either way the launch is skipped here; a
    // credential-less agent is never launched.
    let credential = {
        let mut attempt = 0usize;
        let answer = loop {
            let answer = match connected_coord_base() {
                Some(base) => fetch_agent_credential(&base, agent_id).await,
                None => CredentialDoorAnswer::Unconfigured("no connected coord base".to_string()),
            };
            let Some(delay) = credential_retry_delay(&answer, attempt) else {
                break answer;
            };
            warn!(
                "agent_runtime: agent_id={agent_id}: credential door answered transiently ({}); \
                 retry {} of {} in {}s",
                answer.summary(),
                attempt + 1,
                CREDENTIAL_FETCH_RETRY_DELAYS.len(),
                delay.as_secs()
            );
            // Race the back-off against an operator stop: up to 17 s of sleep
            // plus door timeouts is long enough for a `stop_requested` to
            // arrive. Nothing exists yet to KILL — but the stop still has to
            // be REPORTED: coord's `post_stop` only publishes `stop_requested`
            // and never transitions the agent row, so this runner's report is
            // what settles it. A silent return would leave the row `spawning`
            // forever and coord would re-dispatch it on every reconnect — the
            // stopped agent minted and launched next time (the same trap the
            // registry-refusal arm names). Reported as a plain TERMINAL reason,
            // never `deferred_load:` — a stop must not be re-offered.
            tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    info!(
                        "agent_runtime: stop requested for agent_id={agent_id} during the \
                         credential fetch back-off; abandoning the launch (nothing was \
                         spawned) and reporting it terminal"
                    );
                    report_spawn_failed_in_phase(
                        agent_id,
                        STOPPED_DURING_CREDENTIAL_BACKOFF_REASON,
                        None,
                        0,
                        primary_push_ref.as_deref(),
                        SpawnPhase::Blocked,
                    )
                    .await;
                    return Ok(());
                }
                _ = tokio::time::sleep(delay) => {}
            }
            attempt += 1;
        };
        let answer_summary = answer.summary();
        match decide_agent_credential(answer, &payload.jwt, payload.jwt_exp) {
            CredentialDecision::Launch {
                credential,
                source: CredentialSource::Door,
            } => credential,
            CredentialDecision::Launch {
                credential,
                source: CredentialSource::FrameFallback,
            } => {
                warn!(
                    "agent_runtime: agent_id={agent_id}: coord predates the credential door; \
                     using the frame credential"
                );
                credential
            }
            CredentialDecision::Refuse { reason } => {
                warn!("agent_runtime: agent_id={agent_id} NOT launched — {reason}");
                report_spawn_failed_in_phase(
                    agent_id,
                    &reason,
                    None,
                    0,
                    primary_push_ref.as_deref(),
                    SpawnPhase::Blocked,
                )
                .await;
                return Err(anyhow::anyhow!(reason));
            }
            CredentialDecision::Defer { reason } => {
                warn!(
                    "agent_runtime: agent_id={agent_id} deferred, NOT launched — credential door \
                     still transient after {} retries ({answer_summary}); reporting {reason} so \
                     coord re-offers the launch",
                    CREDENTIAL_FETCH_RETRY_DELAYS.len()
                );
                report_launch_deferral(agent_id, &reason).await;
                return Err(anyhow::anyhow!(reason));
            }
        }
    };

    // Step 1: materialize worktrees. `added_trees` collects exactly the rows
    // THIS call ran `git worktree add` for — never an "already exists" row —
    // so a launch whose every attempt fails before a child can take them back
    // off disk (plan
    // `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`,
    // Phase 3). A failed materialize is pre-child too: the rows added before
    // the failing one are removed before the one report.
    let mut added_trees = Vec::new();
    if let Err(e) = materialize_worktrees(&payload, &mut added_trees).await {
        let reason = format!("worktree materialization failed: {e:#}");
        remove_unspawned_launch_trees(payload.agent_id, added_trees, false, &reason).await;
        report_spawn_failed(
            payload.agent_id,
            &reason,
            None,
            0,
            primary_push_ref.as_deref(),
        )
        .await;
        return Err(e);
    }

    let primary_wt = payload
        .worktrees
        .first()
        // door-scan: keep(nothing-allocated) a payload with no worktrees materialized none
        .ok_or_else(|| anyhow::anyhow!("no worktrees allocated"))?
        .worktree_path
        .clone();

    // Write .mcp.json so the spawned claude process auto-discovers the coord MCP
    // server. The agent runs under a coord-minted agent JWT with a ~4h TTL, and
    // Claude Code's MCP client reads `.mcp.json` exactly once at connect — a
    // STATIC baked bearer silently dies at expiry (the bug this fixes). Instead
    // we register the agent's JWT in a process-global live-token slot and write
    // the per-agent PROXY shape: the loopback `/coord-mcp` route injects THIS
    // agent's own refreshed token per request (never the device token — the
    // scope-elevation trap). The heartbeat loop (below) drives proactive
    // refresh so the slot never expires for a live agent.
    //
    // `coord_mcp` is declared OUTSIDE the block because the (re)spawn loop below
    // reads it: it is the per-session provisioning verdict the spawned child's
    // briefing gates its memory clause on. Assigned on every path through the
    // block, so no seeded default can mask a branch that forgets to set it.
    let coord_mcp;
    // The refreshing per-agent token slot, kept past the block so the
    // clean-exit report can present the agent's OWN credential (see
    // [`exit_report_credential`]).
    let agent_token_slot;
    {
        let slot = std::sync::Arc::new(tokio::sync::RwLock::new(crate::agent_token::TokenSlot {
            token: credential.token.clone(),
            jti: credential.jti,
            // The REAL JWT is untouched (still ~4h valid); only the bookkeeping
            // `exp` is clamped here. In debug / `test-fixtures` builds a test can
            // compress it via QONTINUI_AGENT_JWT_EXP_COMPRESS_SECS so the refresh
            // boundary fires in seconds. In release this is always `credential.exp`.
            exp: compressed_jwt_exp(credential.exp),
            ..Default::default()
        }));
        crate::coord_mcp::register_agent_token(payload.agent_id, slot.clone());
        agent_token_slot = slot.clone();
        // This `match` already discriminates the two per-session outcomes the
        // briefing needs, so it settles `coord_mcp` too rather than leaving the
        // spawn below to re-derive it (plan
        // `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`).
        coord_mcp = match crate::coord_mcp::resolve_bound_api_port() {
            Some(port) => {
                crate::coord_mcp::write_coord_mcp_agent_proxy_config(
                    &primary_wt,
                    port,
                    payload.agent_id,
                );
                crate::coord_mcp::probe_and_breadcrumb_proxy(&primary_wt, port);
                crate::coord_mcp::CoordMcpDelivery::Provisioned
            }
            None => {
                // Fail-closed exactly like the device arm: a bootstrap-default
                // port is dead on a secondary/temp runner, and a dead-but-valid
                // config is worse than an absent one. Drop a 1a breadcrumb so the
                // agent self-routes to /gate.
                warn!(
                    "agent_runtime: refusing to write an agent proxy .mcp.json for \
                     agent_id={} — bound API port unresolvable (no managed AppState)",
                    payload.agent_id
                );
                crate::coord_mcp::write_degraded_breadcrumb(
                    &primary_wt,
                    "bound API port unresolvable — agent proxy config NOT written (would point at a dead port)",
                    crate::coord_mcp::BREADCRUMB_VERDICT_PORT_UNRESOLVABLE,
                    None,
                );
                crate::coord_mcp::CoordMcpDelivery::Unprovisioned
            }
        };

        // Wire the per-agent durability (agent_pusher) + observability (dirty_poller)
        // daemons onto the SAME refreshing token slot in AgentTokenRegistry, so
        // the proxy, heartbeat, pusher, and poller all read one slot (single-slot
        // invariant — agent_token/mod.rs:1). A credential is guaranteed here —
        // Step 0b refused the launch otherwise — so the daemons spawn iff a coord
        // base is configured (dev/no-coord skips), and each daemon self-skips
        // when it has no work (no push targets / no worktrees).
        if let Some(base) = connected_coord_base() {
            let allocate = payload_to_allocate_result(&payload, &credential);
            crate::agent_daemons::spawn_for_agent_with_token(
                &allocate,
                base,
                payload.target_device_id,
                slot.clone(),
            );
        }
    }

    // Provision the session cwd, all of it on the blocking pool: the copies, the
    // registry fetches and the `git ls-files` probes are synchronous and would
    // otherwise hold an async worker (plan
    // 2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap, D2).
    {
        let wd = primary_wt.clone();
        crate::spawn_off_worker::run_provisioning_off_worker(&primary_wt, move || {
            // The named-subagent defs, so the headless `claude` can resolve
            // subagents the spawn prompt references (merge-specialist,
            // repo-auditor, ...). Fail-soft: a copy error here must not abort an
            // otherwise-launchable spawn — the agent just lacks subagents.
            provision_agent_definitions_recorded(&wd);
            // /vet-plan and /implement-plan, so they resolve as project slash
            // commands regardless of the device's ~/.claude.
            crate::fleet_commands::provision_fleet_commands_for_session(&wd);
            // The fleet SKILLS. Unlike the skills, the agent defs above need a
            // resolved workspace root even for their embedded floor. With
            // nothing declared, no runner checkout above the executable and no
            // `<home>/qontinui-root`, that root is the folder holding the main
            // working tree of the checkout this cwd is the top level of (a
            // linked worktree's main checkout, here); otherwise the defs stay
            // absent.
            crate::fleet_skills::provision_fleet_skills_for_session(&wd);
        })
        .await;
    }

    let log_path = agent_log_path(payload.agent_id);

    // Step 2: heartbeat task — runs for the agent's whole life.
    let hb_payload = payload.clone();
    let hb_task = tokio::spawn(async move { run_heartbeat_loop(hb_payload).await });
    let hb_guard = stopping::AbortOnDrop(hb_task.abort_handle());

    // Step 3: subprocess + restart loop.
    let mut restarts = 0u32;
    // Which Claude session each attempt runs under, and whether the dispatch's
    // session has been reported yet (plan
    // `2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state`
    // Phase 4).
    let mut session_pins = SpawnSessionPins::default();
    let mut final_exit_code: Option<i64> = None;
    let mut final_reason: Option<String> = None;
    // The lifecycle phase the terminal `spawn-failed` post reports. `Exited` for
    // every arm that had a child; a trust-gate refusal never started one, and
    // saying `exited` there would tell coord a process ran and stopped.
    let mut final_phase = SpawnPhase::Exited;
    // Whether ANY attempt produced a child. Only a launch where none did may
    // hand its added trees to the remover: a child that ran, even one that
    // exited at once, may have written in them.
    let mut child_ever_started = false;
    // Set by every operator-stop exit (both loop breaks and the ACP `Stopped`
    // arm); [`terminal_report`] reads it so a stop
    // keeps its `spawn-failed` report whatever the last attempt's exit code was.
    let mut stop_requested = false;

    // No account pick before the (re)spawn loop: with no pin, `spawn_claude_child`
    // takes a fresh pick of its own on EVERY attempt, so each respawn draws
    // afresh instead of re-reading a shared resolved dir a sibling may have
    // rewritten. Nothing on this path detects a mid-run rate limit or cools the
    // limited account yet, so a respawn's draw can land on that same account
    // again. A pin is passed to every attempt unchanged and takes no pick at all.

    // coord's launch decision for this spawn, validated once and logged once:
    // every (re)spawn attempt below launches at the same model and effort.
    let launch = payload.launch.resolve();
    launch.log(
        LaunchSeam::Headless,
        &format!("coord agent spawn agent={}", payload.agent_id),
    );

    loop {
        // Stop requested during a restart back-off (or before the first spawn):
        // bail without (re)spawning.
        if stop.is_cancelled() {
            final_reason = Some(if launch_was_superseded(payload.agent_id) {
                COORD_CLOSED_LAUNCH_REASON.to_string()
            } else {
                "stopped by operator before (re)spawn".to_string()
            });
            stop_requested = true;
            // door-scan: keep(loop-exit) the tail after the loop removes the added trees when no child ran
            break;
        }
        // A process of this launch has run and ended, and this runner is
        // stopping: its last exit is the result, a restart would end with us.
        if child_ever_started && stopping::runner_stopping() {
            // door-scan: keep(loop-exit) the tail after the loop removes the added trees when no child ran
            break;
        }
        progress.begun();
        // An ACP spawn runs ONCE under the ACP arm: no Claude session pin, no
        // restart loop (a partially-run agent session is not safely replayable).
        if let Some(agent) = acp_agent.as_ref() {
            // The ACP run starts here and spans the whole agent run, which the
            // readings then see: give its admission's projected-cost unit back
            // now (see `admit_launch`), or it is charged twice until the end.
            settle_launch_spawn_unit(payload.agent_id);
            match acp_continuation::run_agent_spawn_acp(
                payload.agent_id,
                &primary_wt,
                &payload.initial_prompt,
                agent,
                coord_mcp,
                primary_push_ref.as_deref(),
                &stop,
            )
            .await
            {
                acp_continuation::AcpSpawnEnd::Clean => {
                    child_ever_started = true;
                    final_exit_code = Some(0);
                }
                acp_continuation::AcpSpawnEnd::Stopped => {
                    child_ever_started = true;
                    final_reason =
                        Some("stopped by operator (events.agent.stop_requested)".to_string());
                    stop_requested = true;
                }
                acp_continuation::AcpSpawnEnd::Failed {
                    reason,
                    child_started,
                } => {
                    child_ever_started |= child_started;
                    final_reason = Some(reason);
                }
            }
            // door-scan: keep(loop-exit) the tail after the loop removes the added trees when no child ran
            break;
        }
        // Pin this attempt's Claude session id so coord can be told which
        // session the dispatch launched. Minted INSIDE the loop, fresh per
        // attempt: a restart is a new session, and the CLI refuses a reused id.
        let session_args = headless_agent_args(
            &crate::settings::get_claude_session_permission(),
            &launch,
            session_pins.next_attempt(),
        );
        match spawn_claude_child(
            &primary_wt,
            &payload.initial_prompt,
            pinned_account.as_ref(),
            coord_mcp,
            &session_args,
            false,
            None,
        )
        .await
        {
            Ok((mut child, preconditions)) => {
                // The launch has STARTED — worktrees materialised, agent
                // process spawned — for the first time: settle coord's
                // launch-ledger `consumed` ack now, and never earlier (see
                // [`ack_launch_started`]). Detached, so the child's stdout pump
                // is never held behind the ack's bounded retry.
                if !child_ever_started {
                    // Running now, so the readings see it: its admission's
                    // projected-cost unit is given back (see `admit_launch`).
                    settle_launch_spawn_unit(payload.agent_id);
                    tokio::spawn(ack_launch_started(payload.agent_id));
                }
                child_ever_started = true;
                let pid = child.id().map(|p| p as i64);
                // Exempt this headless child from the session-tracking health
                // check for its lifetime — WS agent spawns legitimately have
                // no lifecycle record (no PTY, no capture_hint BY DESIGN).
                let health_pid = child.id();
                if let Some(p) = health_pid {
                    crate::session::tracking_health::register_headless_claude_pid(p);
                }
                // First successful spawn = post spawn-complete with pid.
                // The FIRST SUCCESSFUL spawn's session is the dispatch's session,
                // even when earlier attempts failed to start. coord binds the
                // earliest report and never rebinds, so later restarts are not
                // reported. Sent off the spawn path, so the child's stdout pump
                // is never held behind a coord round trip.
                if let Some(session) = session_pins.take_first_success() {
                    tokio::spawn(report_session_launched(payload.agent_id, session));
                }
                if restarts == 0 {
                    let superseded = report_spawn_complete(
                        payload.agent_id,
                        pid,
                        None,
                        primary_push_ref.as_deref(),
                    )
                    .await;
                    if superseded {
                        // Cancels `stop`: the select below kills the child and
                        // breaks without a restart, as for a coord stop.
                        note_launch_superseded(
                            payload.agent_id,
                            "spawn-complete answered 409 superseded",
                        );
                    }
                } else {
                    info!(
                        "agent_runtime: restart {restarts} succeeded agent_id={}",
                        payload.agent_id
                    );
                }
                // Race the subprocess pump against an operator stop. On stop we
                // let the pump future drop (releasing &mut child), then kill the
                // child and break WITHOUT restarting.
                let mut pump_exit = None;
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => {}
                    e = pump_subprocess(
                        payload.agent_id,
                        &mut child,
                        log_path.as_deref(),
                        Some(&preconditions),
                    ) => {
                        pump_exit = Some(e);
                    }
                }
                let exit = match pump_exit {
                    Some(e) => e,
                    None => {
                        info!(
                            "agent_runtime: stop requested for agent_id={}; terminating \
                             subprocess (no restart)",
                            payload.agent_id
                        );
                        let _ = child.kill().await;
                        if let Some(p) = health_pid {
                            crate::session::tracking_health::unregister_headless_claude_pid(p);
                        }
                        final_reason = Some(if launch_was_superseded(payload.agent_id) {
                            COORD_CLOSED_LAUNCH_REASON.to_string()
                        } else {
                            "stopped by operator (events.agent.stop_requested)".to_string()
                        });
                        stop_requested = true;
                        // door-scan: keep(loop-exit) the tail after the loop removes the added trees when no child ran
                        break;
                    }
                };
                if let Some(p) = health_pid {
                    crate::session::tracking_health::unregister_headless_claude_pid(p);
                }
                match exit {
                    Ok(0) => {
                        info!(
                            "agent_runtime: agent_id={} exited cleanly (code=0); not restarting",
                            payload.agent_id
                        );
                        final_exit_code = Some(0);
                        // door-scan: keep(loop-exit) the tail after the loop removes the added trees when no child ran
                        break;
                    }
                    Ok(code) => {
                        warn!(
                            "agent_runtime: agent_id={} exited with code {code} restarts={}",
                            payload.agent_id, restarts,
                        );
                        final_exit_code = Some(code);
                        final_reason = Some(format!("non-zero exit code {code}"));
                    }
                    Err(e) => {
                        warn!(
                            "agent_runtime: agent_id={} pump failed: {e:#}",
                            payload.agent_id
                        );
                        final_reason = Some(format!("pump failure: {e}"));
                    }
                }
            }
            Err(e) => {
                warn!(
                    "agent_runtime: spawn_claude_child failed agent_id={} attempt={}: {e:#}",
                    payload.agent_id, restarts
                );
                let (reason, phase) = classify_spawn_error(payload.agent_id, &e).await;
                let blocked = matches!(phase, SpawnPhase::Blocked);
                final_reason = Some(reason);
                final_phase = phase;
                if blocked {
                    // A trust-gate refusal is DETERMINISTIC — the conjuncts and
                    // the dial do not change between two attempts two seconds
                    // apart, so retrying would only re-post the same refusal
                    // `MAX_RESTARTS` times. Break straight to the terminal
                    // lifecycle post.
                    // door-scan: keep(loop-exit) the tail after the loop removes the added trees when no child ran
                    break;
                }
                if !child_ever_started {
                    // Nothing of this launch runs: a stop may end the back-off.
                    progress.waiting();
                }
            }
        }

        restarts += 1;
        if restarts >= MAX_RESTARTS {
            // door-scan: keep(loop-exit) the tail after the loop removes the added trees when no child ran
            break;
        }
        // Brief back-off between restarts.
        tokio::time::sleep(Duration::from_secs(2u64.pow(restarts.min(3)))).await;
    }

    drop(hb_guard);

    // A supersede can also land asynchronously (the consumed-ack settle or the
    // spool drain) after the child already exited 0, without ever cancelling
    // the loop's stop token. Treat it as a stop so a launch coord superseded is
    // never reported as a clean exit — the failure tail below reads the same
    // flag.
    let stopped_or_superseded = stop_requested || launch_was_superseded(payload.agent_id);
    if let Some(body) = clean_exit_report(
        final_exit_code,
        stopped_or_superseded,
        final_phase,
        restarts,
        primary_push_ref.as_deref(),
    ) {
        // A clean exit is REPORTED, not left silent: `spawn-complete` only
        // said the child started, so without this coord cannot tell a fixer
        // that finished from one that is still running (plan
        // `2026-10-21-a-silent-red-main-fixer-is-unobservable-and-its-page-has-no-consumer`
        // Phase 4). The token read is a local RwLock, and the POST itself is
        // spawned, so the report never delays or fails this loop.
        let credential = {
            let slot = agent_token_slot.read().await;
            exit_report_credential(
                &slot.token,
                slot.is_rejected(),
                slot.ttl_secs(chrono::Utc::now().timestamp()) <= 0,
            )
        };
        tokio::spawn(report_spawn_exited(payload.agent_id, body, credential));
        // door-scan: keep(post-child) a child ran and exited cleanly
        return Ok(());
    }

    let final_reason = final_reason
        .as_deref()
        .unwrap_or("subprocess exited with no recorded reason");
    // Before the one report, so the ledger agrees with the disk. Every
    // `spawn_claude_child` `Err` is pre-child (see `run_continuation_headless`),
    // so a launch none of whose attempts produced a child left its added trees
    // holding nothing but the runner's provisioning.
    remove_unspawned_launch_trees(
        payload.agent_id,
        // A superseded launch's trees are removed as a refused launch's are
        // (the remover still keeps any tree with a commit or dirty work).
        launch_trees_to_remove(
            added_trees,
            child_ever_started && !launch_was_superseded(payload.agent_id),
        ),
        false,
        final_reason,
    )
    .await;
    report_spawn_failed_in_phase(
        payload.agent_id,
        final_reason,
        final_exit_code,
        restarts,
        primary_push_ref.as_deref(),
        final_phase,
    )
    .await;
    Ok(())
}

/// The trees a failed coord-dispatched launch hands to the remover: every row
/// it added when no attempt produced a child, else none — a child that ran may
/// have written in them, and the launch's report is then the whole answer.
fn launch_trees_to_remove(
    added: Vec<crate::agent_worktree::remove_unspawned::UnspawnedBase>,
    child_ever_started: bool,
) -> Vec<crate::agent_worktree::remove_unspawned::UnspawnedBase> {
    if child_ever_started {
        Vec::new()
    } else {
        added
    }
}

/// Remove the trees a coord-dispatched launch added, after it failed with
/// `reason` before any child ran — the context-less door of plan
/// `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`
/// (D2), through the free core. Reports nothing: the launch posts its own
/// spawn-failed for `agent_id` right after. The agent's pusher and dirty
/// poller are stopped first, so neither touches a tree being removed (the
/// run's teardown stops them again, idempotently).
async fn remove_unspawned_launch_trees(
    agent_id: uuid::Uuid,
    added: Vec<crate::agent_worktree::remove_unspawned::UnspawnedBase>,
    child_started: bool,
    reason: &str,
) {
    if added.is_empty() {
        return;
    }
    crate::agent_daemons::stop_for_agent(agent_id);
    crate::agent_worktree::remove_unspawned::remove_unspawned_trees(
        &agent_id.to_string(),
        added,
        child_started,
        &format!("coord agent launch: {reason}"),
    )
    .await;
}

/// `git worktree add` each allocated worktree from the primary checkout
/// [`crate::agent_worktree::canonical_paths::worktree_source_checkout`] resolves
/// for its repo — under `QONTINUI_ROOT` for a `qontinui/*` or bare slug, and
/// wherever the operator keeps it for anyone else's. That resolver raises the
/// unresolved-workspace-root error itself, so this no longer pre-checks it.
///
/// Every row this call actually adds is pushed onto `added` as a
/// [`TreeProvenance::FreshWorktree`](crate::agent_worktree::remove_unspawned::TreeProvenance)
/// base, as it is added — so a failure on a later row still leaves the caller
/// the earlier ones. A row whose path already exists is skipped and never
/// pushed: that tree is not this call's.
async fn materialize_worktrees(
    payload: &LaunchPayload,
    added: &mut Vec<crate::agent_worktree::remove_unspawned::UnspawnedBase>,
) -> anyhow::Result<()> {
    // D3/D6 — the first act on a coord-delivered row is the `git worktree add`
    // below, so say here, once per row and before it, when coord did not
    // vouch for the sha. The sha is then used exactly as served (D6: no
    // client-side fast-forward — `fs_observer` diffs against it).
    for wt in &payload.worktrees {
        wt.parent_sha_provenance
            .warn_if_not_fresh(&wt.repo, &wt.parent_sha);
    }
    // Resolve EVERY row's source checkout before materializing ANY of them.
    // This function has no unwind — the caller reports `spawn_failed` and
    // returns — so a failure on row 2 strands row 1's worktree AND the branch
    // `git worktree add -b` created in the operator's primary checkout. Coord
    // DID allocate (the payload carries its agent id and per-row branch and
    // parent sha); what no row names is the LOCAL directory, because the
    // rewrite loop above replaced coord's `worktree_path` with this host's. The allocate path
    // resolves up front for the same reason; its call site says
    // "Resolve every row's checkout and target BEFORE any claim or disk write."
    // (`agent_worktree/mod.rs`, above `plan_worktree_rows`).
    //
    // This closes the RESOLUTION arm only, which is the arm this change would
    // otherwise have widened: the strict resolver refuses a foreign repo it
    // cannot verify, a far more reachable per-row failure than the
    // `!exists()` check that used to be the only one. The `git worktree add`
    // below can still fail on row 2 and leave row 1 behind — pre-existing, and
    // not made worse here, but not fixed either.
    let mut planned = Vec::with_capacity(payload.worktrees.len());
    for wt in &payload.worktrees {
        // The tree this row's branch is cut from. Resolved through the shared
        // door rather than `root.join(local_repo_name(..))`: that hand-rolled
        // flat rule consulted neither `paths.repo_checkouts` nor the owner-root
        // convention, so on a box whose workspace root holds a same-named
        // checkout of ANOTHER owner's repo it cut the agent's branch off the
        // wrong repository and reported the right one. Post-merge follow-up to
        // qontinui-runner#1563, which closed that hazard on the allocate path
        // and not here.
        let repo_root = crate::agent_worktree::canonical_paths::worktree_source_checkout(&wt.repo)
            .map_err(|e| anyhow::anyhow!("primary repo {} not resolved: {e}", wt.repo))?;
        if !repo_root.exists() {
            return Err(anyhow::anyhow!(
                "primary repo {} not found at {}",
                wt.repo,
                repo_root.display()
            ));
        }
        planned.push((wt, repo_root));
    }
    // Iterate the PAIRS, not two collections zipped: a `zip` silently stops at
    // the shorter side, so a future `continue` added to the pass above would
    // drop the tail rows with no error and no log — and if row 0 were the one
    // dropped, the `primary_wt` its caller binds from `worktrees[0]` would be
    // a path nothing ever created, which is the spawned-into-nothing shape
    // this plan exists to close.
    add_planned_worktrees(planned, added).await
}

/// The `git worktree add -b` half of [`materialize_worktrees`], over rows whose
/// source checkout is already resolved. Pushes each added row onto `added`.
async fn add_planned_worktrees(
    planned: Vec<(&AllocatedWorktree, PathBuf)>,
    added: &mut Vec<crate::agent_worktree::remove_unspawned::UnspawnedBase>,
) -> anyhow::Result<()> {
    for (wt, repo_root) in planned {
        let wt_path = Path::new(&wt.worktree_path);
        if wt_path.exists() {
            info!(
                "agent_runtime: worktree path {} already exists; skipping add",
                wt.worktree_path
            );
            continue;
        }
        ensure_parent_commit(&repo_root, &wt.repo, &wt.parent_sha).await;
        let out = crate::process_helpers::tokio_no_window("git")
            .args([
                "-C",
                repo_root
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("repo_root not UTF-8"))?,
                "worktree",
                "add",
                wt_path
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("worktree path not UTF-8"))?,
                "-b",
                &wt.branch,
                &wt.parent_sha,
            ])
            .output()
            .await?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(anyhow::anyhow!(
                "git worktree add failed for {}: {}",
                wt.repo,
                err.trim()
            ));
        }
        info!(
            "agent_runtime: materialized worktree {} at {}",
            wt.repo, wt.worktree_path
        );
        added.push(crate::agent_worktree::remove_unspawned::UnspawnedBase {
            worktree_path: wt_path.to_path_buf(),
            parent_sha: wt.parent_sha.clone(),
            provenance: crate::agent_worktree::remove_unspawned::TreeProvenance::FreshWorktree {
                canonical: repo_root,
            },
        });
    }
    Ok(())
}

/// How long [`ensure_parent_commit`] waits for its one `git fetch` before
/// giving up and letting `git worktree add` report the absent commit.
const PARENT_FETCH_TIMEOUT: Duration = Duration::from_secs(120);

/// Make sure the coord-served `parent_sha` is a commit in `repo_root` before
/// `git worktree add` cuts a branch from it, fetching it ONCE from `origin`
/// when it is absent.
///
/// coord serves the parent from its own mirror of the repo's default branch,
/// which is routinely ahead of a box's primary checkout: nothing else on the
/// launch path fetches, so a checkout that has not been pulled since that
/// commit landed refused every launch with `fatal: invalid reference: <sha>`
/// (coord finding `5ee03a46`: seven of seven admission-stall responders on one
/// device, and `pending_launches.rs` records the same refusal as 12 of 21
/// launch failures in an earlier census). The allocate path and the sibling
/// store already fetch an absent commit this way (`ensure_stacked_parent`,
/// `sibling_store::ensure_commit`); this is the launch path's twin.
///
/// Best effort by contract: a failed or timed-out fetch is logged and the
/// caller's `git worktree add` then fails with git's own message, exactly as
/// before, so this can only turn a failure into a success, never the reverse.
/// The fetch names the sha alone (no refspec), so it creates no branch or tag
/// (it does rewrite `FETCH_HEAD`). A sha that is not hex is never handed to
/// git as an argument. On a timeout only `git` itself is killed; a transport
/// child it started ends with its connection.
async fn ensure_parent_commit(repo_root: &Path, repo: &str, parent_sha: &str) {
    let Some(root) = repo_root.to_str() else {
        return;
    };
    if parent_sha.is_empty() || !parent_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return;
    }
    let probe = format!("{parent_sha}^{{commit}}");
    let present = |out: std::io::Result<std::process::Output>| {
        out.map(|o| o.status.success()).unwrap_or(false)
    };
    let has_commit = present(
        crate::process_helpers::tokio_no_window("git")
            .args(["-C", root, "cat-file", "-e", &probe])
            .output()
            .await,
    );
    if has_commit {
        return;
    }
    info!(
        "agent_runtime: parent {parent_sha} of {repo} is absent from {}; fetching it from origin \
         before the worktree add",
        repo_root.display()
    );
    let mut fetch = crate::process_helpers::tokio_no_window("git");
    fetch
        .args(["-C", root, "fetch", "--no-tags", "origin", parent_sha])
        .kill_on_drop(true);
    match tokio::time::timeout(PARENT_FETCH_TIMEOUT, fetch.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            info!("agent_runtime: fetched parent {parent_sha} of {repo}");
        }
        Ok(Ok(out)) => warn!(
            "agent_runtime: fetch of parent {parent_sha} of {repo} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Ok(Err(e)) => {
            warn!("agent_runtime: fetch of parent {parent_sha} of {repo} did not run: {e}")
        }
        Err(_) => warn!(
            "agent_runtime: fetch of parent {parent_sha} of {repo} timed out after {}s",
            PARENT_FETCH_TIMEOUT.as_secs()
        ),
    }
}

/// Provision the named-subagent definitions (`.claude/agents/*.md`) into a
/// freshly-materialized agent worktree so headless `claude` (cwd = the
/// worktree) can resolve the subagents an auto-spawned review prompt references
/// (e.g. "Invoke the `merge-specialist` subagent").
///
/// Without this, a spawned agent worktree is a bare `git worktree add` with no
/// `.claude/agents/` dir; `claude` cannot resolve the named subagent → the
/// review never runs → coord ages the PR out as `specialist_timeout`. This
/// affects ALL auto-spawned agents (merge-specialist, repo-auditor, ...).
///
/// Source: `<qontinui_root>/qontinui-claude-config/.claude/agents/*.md`. We
/// COPY (not symlink) — this runs on Windows where symlink creation needs
/// privilege/dev-mode; a copy is robust cross-platform. We copy ONLY the agent
/// `*.md` defs, NOT the whole `.claude` tree (avoid pulling in settings/hooks/
/// mcp that could alter spawn behavior).
///
/// Fail-soft: if the source dir is missing we `warn` and return a report — the
/// agent then simply lacks subagents (same as before this fix; no regression). The
/// fleet-portability follow-up is to BUNDLE these defs into the runner binary
/// (`include_str!`) so non-operator devices without a `qontinui-claude-config`
/// checkout still get them; this copy-from-checkout path unblocks the current
/// operator fleet.
///
/// Returns a [`ProvisionReport`] for the CHECKOUT layer (`agent_definitions`).
/// With no root resolved, the embedded floor (`fleet_agents`) and the retirement
/// pass still run — only the checkout overlay needs a root — and the
/// `agent_definitions` row is a [`capability_manifest::Rung::Unresolved`] whose
/// detail renders the typed `WorkspaceRootUnresolved` followed by which copy the
/// floor left serving. It returns a report, never an error, and the spawn still
/// proceeds.
///
/// `resolved` is the root as this session sees it
/// ([`crate::workspace_paths::session_workspace_root`]), so a session opened on
/// a checkout reaches the embedded floor even when nothing is declared. Passed
/// in so a test can drive either arm without touching the process-wide
/// resolver or depending on where its binary sits.
fn provision_agent_definitions(
    resolved: qontinui_types::paths::WorkspaceRoot,
    worktree_cwd: &str,
) -> ProvisionReport {
    let rejected = resolved.rejected;
    if let (Some(rejected), true) = (rejected, resolved.root.is_some()) {
        warn!(
            "agent_runtime: {} — continuing with the next resolution rung",
            rejected.describe()
        );
    }
    info!(
        "agent_runtime: agent-def provisioning for {worktree_cwd} resolved the workspace root \
         as {}",
        resolved.kind.wire()
    );
    let kind = resolved.kind;
    let report = match resolved.require() {
        Ok(root) => provision_agent_definitions_from_root(&root, worktree_cwd),
        // No root: the embedded floor still runs (only the qontinui-claude-config
        // overlay needs a root), so a published-install session outside any
        // checkout gets the built-in subagents exactly as it gets the built-in
        // commands and skills. The row's detail is the typed error's render.
        Err(unresolved) => {
            warn!(
                "agent_runtime: {unresolved} Writing the embedded subagent definitions into \
                 {worktree_cwd} without the qontinui-claude-config overlay ({})",
                unresolved.detail()
            );
            provision_agent_definitions_layers(
                Err(unresolved),
                worktree_cwd,
                crate::fleet_agents::RETIRED_AGENTS,
            )
        }
    };
    with_workspace_root_kind(report, kind)
}

/// Append which rung resolved the workspace root (`WorkspaceRootKind::wire`) to
/// the `agent_definitions` row's detail, so a reader of the row — the provision
/// probe's caller above all — can tell a `session_repo_parent` pass from a
/// `declared` one without a second resolution.
fn with_workspace_root_kind(
    mut report: ProvisionReport,
    kind: qontinui_types::paths::WorkspaceRootKind,
) -> ProvisionReport {
    let stamp = format!("workspace_root_kind: {}", kind.wire());
    report.detail = Some(match report.detail.take() {
        Some(detail) => format!("{detail}; {stamp}"),
        None => stamp,
    });
    report
}

/// The retirement pass on its own, the [`crate::provision_guard::KeepDecisions`]
/// decided over the retired names alone. Test-only: every production arm now
/// runs the pass from [`provision_agent_definitions_layers`], after the floor;
/// this isolates [`crate::fleet_agents::remove_retired_agents`]'s own behaviour.
#[cfg(test)]
fn retire_agent_definitions(worktree_cwd: &str, retired: &[&str], report: &mut ProvisionReport) {
    let workdir = Path::new(worktree_cwd);
    let dst_dir = workdir.join(".claude").join("agents");
    if !dst_dir.is_dir() {
        return;
    }
    let tracked = crate::provision_guard::TrackedPaths::probe(&dst_dir);
    let names = crate::fleet_agents::retired_agent_names(retired);
    let keep = crate::provision_guard::KeepDecisions::decide(
        &tracked,
        &dst_dir,
        names.iter().map(String::as_str),
    );
    crate::fleet_agents::remove_retired_agents(workdir, &keep, retired, report);
}

/// Provision the named-subagent defs into `workdir` and RECORD both layers'
/// session-ledger rows — [`provision_agent_definitions`]'s `agent_definitions`
/// report here, and the embedded `fleet_agents` floor from inside
/// [`provision_agent_definitions_from_root`].
///
/// Extracted from the spawn path so the capability-manifest provision probe
/// (`POST /capability-manifest/provision-probe`, plan
/// `2026-09-20-published-runner-parity-count-comes-from-a-run-not-from-reports`
/// Phase 5, Fork B) drives the SAME function the real spawn drives rather than
/// a copy of it. A second call path that can drift from the real one is the
/// cost Fork B accepted only on that condition — so there is exactly one body,
/// and both callers are one line.
///
/// Fail-soft, unchanged from the spawn path it came from: an errored pass still
/// leaves a ROW, because an errored pass that leaves no record is the invisible
/// degradation the ledger exists to end.
///
/// Returns the `agent_definitions` report it recorded -- ONE entry. The embedded
/// `fleet_agents` floor is recorded from inside
/// [`provision_agent_definitions_from_root`], which does not hand it back, so it
/// is observable on the next manifest read rather than in this value. The spawn
/// path ignores the return entirely.
pub(crate) fn provision_agent_definitions_recorded(workdir: &str) -> Vec<ProvisionReport> {
    provision_agent_definitions_recorded_with(
        workdir,
        crate::workspace_paths::session_workspace_root,
    )
}

/// [`provision_agent_definitions_recorded`] with the root resolver injected, so a
/// test can show the workdir is what the resolver is asked about, and so the
/// capability-manifest provision probe can resolve for a caller-named
/// `session_repo` while writing into its own scratch directory.
pub(crate) fn provision_agent_definitions_recorded_with(
    workdir: &str,
    resolve: impl FnOnce(&Path) -> qontinui_types::paths::WorkspaceRoot,
) -> Vec<ProvisionReport> {
    let report = provision_agent_definitions(resolve(Path::new(workdir)), workdir);
    let echo = report.clone();
    capability_manifest::record_provision(workdir, report);
    vec![echo]
}

/// The `agent_definitions` row's statement when the qontinui-claude-config
/// overlay is absent: which copy, if any, the embedded floor left serving.
///
/// `SiblingCheckoutAbsent`'s two arms cover two of the four cases. A floor that
/// only KEPT definitions the repository tracks left the repository's own copies
/// serving, not the built-in one. A floor whose write failed left a fault local
/// to this folder, not a capability this installation lacks. Each gets its own
/// sentence under the same headline. "Unsupported" is left for a floor with
/// nothing to write.
fn overlay_absent_statement(
    written: usize,
    kept: usize,
    write_failure: Option<&str>,
    dst_dir: &Path,
) -> String {
    use qontinui_types::paths::{SiblingCheckoutAbsent, SiblingFallback};
    const SIBLING: &str = "qontinui-claude-config";
    let headline = format!(
        "{} ({SIBLING}).",
        qontinui_types::refusal::RefusalCode::SiblingCheckoutAbsent.headline()
    );
    let failure = write_failure
        .map(|e| {
            format!(
                " Writing the built-in copy into {} failed: {e}.",
                dst_dir.display()
            )
        })
        .unwrap_or_default();
    if written > 0 {
        let absent = SiblingCheckoutAbsent::new(SIBLING, SiblingFallback::EmbeddedCopy);
        format!(
            "{absent} Embedded default(s) written: {written}; existing definition(s) kept: \
             {kept}.{failure}"
        )
    } else if kept > 0 {
        format!(
            "{headline} The {kept} existing agent definition(s) on disk (tracked, or possibly \
             tracked, by this repository, or not written by this runner) were kept, and \
             serve the capability in place of the copy built into the application.{failure}"
        )
    } else if !failure.is_empty() {
        format!(
            "{headline} The application has a built-in copy of this capability, but it is \
             not on disk here.{failure}"
        )
    } else {
        SiblingCheckoutAbsent::new(SIBLING, SiblingFallback::Unsupported).to_string()
    }
}

/// Core of [`provision_agent_definitions`] with the qontinui-root passed in
/// explicitly (so tests can drive it deterministically without mutating the
/// process-global `QONTINUI_ROOT` env). See that wrapper for full rationale.
///
/// Reports BOTH layers: the returned [`ProvisionReport`] is the checkout overlay
/// (`agent_definitions`), and the embedded floor's own report (`fleet_agents`)
/// is recorded into the session ledger from here, because this is the only
/// caller that can see it. The retirement pass runs last and records its
/// removals on the returned report.
fn provision_agent_definitions_from_root(root: &Path, worktree_cwd: &str) -> ProvisionReport {
    provision_agent_definitions_retiring(root, worktree_cwd, crate::fleet_agents::RETIRED_AGENTS)
}

/// [`provision_agent_definitions_from_root`] with the retired-definition table
/// passed in, so a test can retire a body whose blob it computed itself instead
/// of depending on the content of a blob this binary no longer carries.
fn provision_agent_definitions_retiring(
    root: &Path,
    worktree_cwd: &str,
    retired: &[&str],
) -> ProvisionReport {
    provision_agent_definitions_layers(Ok(root), worktree_cwd, retired)
}

/// Both layers and the retirement pass. `overlay_root` is the workspace root the
/// qontinui-claude-config overlay is read from, or the typed reason there is
/// none — in which case the embedded floor and the retirement pass still run and
/// the `agent_definitions` row's detail renders that reason.
fn provision_agent_definitions_layers(
    overlay_root: Result<&Path, qontinui_types::paths::WorkspaceRootUnresolved>,
    worktree_cwd: &str,
    retired: &[&str],
) -> ProvisionReport {
    let src_dir = overlay_root.map(|root| {
        root.join("qontinui-claude-config")
            .join(".claude")
            .join("agents")
    });
    let dst_dir = Path::new(worktree_cwd).join(".claude").join("agents");

    // TRACKED DESTINATIONS ARE KEPT, in both layers below. Decided ONCE, before
    // either writes, so the UNKNOWN arm keys on what was on disk before this
    // pass (see `provision_guard::KeepDecisions`). In a qontinui-claude-config
    // worktree `.claude/agents/*.md` is tracked content: the floor wrote this
    // binary's render over it and the overlay wrote the PRIMARY checkout's copy
    // (a different commit) over it, which left every such worktree dirty and fed
    // the wip-custody snapshots a stream of junk refs. Same guard, same probe, as
    // `fleet_commands` and `fleet_skills`.
    //
    // The directory is created BEFORE the probe (the floor below creates it
    // anyway): a probe of a missing directory answers "nothing tracked", so a
    // checkout that versions `.claude/agents` but had the whole directory
    // deleted would otherwise read as unversioned — the same order
    // `fleet_commands` and `fleet_skills` use. Fail-soft: an error here leaves
    // the probe's own fail-soft answer.
    let _ = std::fs::create_dir_all(&dst_dir);
    let mut written_names = crate::fleet_agents::embedded_agent_names();
    if let Ok(Ok(entries)) = src_dir.as_deref().map(std::fs::read_dir) {
        written_names.extend(
            entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
                .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())),
        );
    }
    // Versioned iff the repo tracks a definition a layer would WRITE (an
    // embedded or overlay name), never merely "anything under .claude/agents":
    // qontinui-forge and its siblings track a repo-local clone-implementer.md
    // and must still receive code-reviewer and the rest (provision_guard).
    // The roster is what a commit of the repo can add: the embedded names, and
    // the overlay names the overlay's SOURCE checkout tracks. An untracked
    // local `.md` in that checkout is a path no commit will deliver, so it is
    // outside the roster and is written even in a versioned checkout. When the
    // source probe cannot answer inside a repository, every overlay name stays
    // in the roster: withholding is the safe side, since writing an
    // upstream-added one is exactly the fast-forward wedge. The cost, stated:
    // that wider roster also decides versioning, so a checkout tracking only a
    // repo-local agent whose name collides with an untracked overlay file reads
    // as versioned while the source probe is UNKNOWN, and withholds its absent
    // embedded agents for that pass.
    // With no overlay root there are no overlay names, so the roster is the
    // embedded names alone.
    let overlay_tracked = src_dir
        .as_deref()
        .ok()
        .map(crate::provision_guard::TrackedPaths::probe);
    let embedded_names = crate::fleet_agents::embedded_agent_names();
    let tracked = crate::provision_guard::TrackedPaths::probe(&dst_dir).versioning(
        written_names
            .iter()
            .filter(|n| {
                embedded_names.contains(n)
                    || overlay_tracked.as_ref().is_some_and(|t| {
                        t.is_unknown_in_repo() || t.contains(Path::new(n.as_str()))
                    })
            })
            .map(PathBuf::from),
    );
    let mut candidates = written_names;
    // Retired names are candidates too, so a retired copy the repository tracks
    // is kept by the retirement pass below exactly as the layers keep theirs.
    candidates.extend(crate::fleet_agents::retired_agent_names(retired));
    let mut keep = crate::provision_guard::KeepDecisions::decide(
        &tracked,
        &dst_dir,
        candidates.iter().map(String::as_str),
    );
    // AN OPERATOR'S UNTRACKED FILE IS KEPT TOO, in both layers. The tracked-file
    // guard keeps only what a repository tracks, so an operator-authored
    // `~/.claude/agents/code-reviewer.md` (a terminal opened at `$HOME`) or a
    // gitignored `.claude/agents/*.md` at a bundled or overlay name used to be
    // replaced silently. Decided here, once, before either layer writes, so the
    // floor's refresh cannot turn an overlay copy into "ours" or the reverse:
    // an existing destination is written only when its bytes are a copy this
    // runner ships or shipped (`fleet_agents::foreign_destination_reason`), and
    // never through a symlink. Retired names are the retirement pass's to judge
    // by blob, as before. When the overlay source IS the destination, matching
    // it proves nothing, so the source arm is withheld there.
    let retired_names = crate::fleet_agents::retired_agent_names(retired);
    let overlay_src = src_dir
        .as_deref()
        .ok()
        .filter(|src| src.is_dir() && !same_directory(src, &dst_dir));
    for name in candidates.iter().filter(|n| !retired_names.contains(n)) {
        if keep.reason(name).is_some() {
            continue;
        }
        if let Some(reason) = crate::fleet_agents::foreign_destination_reason(
            &dst_dir.join(name),
            name,
            overlay_src,
            retired,
        ) {
            keep.keep_also(name, reason);
        }
    }

    // FLOOR FIRST: write the defs bundled into this binary, so a device with no
    // qontinui-claude-config checkout gets a working subagent set instead of
    // none. This is the fleet-portability follow-up this function's docstring
    // has named since it was written; see `crate::fleet_agents`.
    //
    // Deliberately NOT fatal: if the embedded write fails we warn and continue
    // to the checkout overlay, because a checkout present on this device is a
    // complete answer on its own.
    //
    // Both layers name what they WROTE and what they DISOWNED (kept as a
    // person's file), relative to `dst_dir`, for the exclude pass at the end.
    let mut written: Vec<PathBuf> = Vec::new();
    let mut disowned: Vec<PathBuf> = Vec::new();
    let embedded_report = match crate::fleet_agents::provision_fleet_agents_into(
        &dst_dir,
        &keep,
        &mut written,
        &mut disowned,
    ) {
        Ok(report) => report,
        Err(e) => {
            warn!(
                "agent_runtime: embedded agent-def write into {} failed; using checkout only: {e}",
                dst_dir.display()
            );
            let mut report = ProvisionReport::new(
                "fleet_agents",
                crate::fleet_agents::embedded_agent_count(),
                capability_manifest::Rung::Unresolved,
            )
            .with_destination(dst_dir.display().to_string());
            report.skip(
                dst_dir.display().to_string(),
                capability_manifest::SkipReason::WriteFailed(e.to_string()),
            );
            report
        }
    };
    let embedded = embedded_report.written;
    // What the floor left on disk, for the overlay-absent statement below.
    let kept = embedded_report
        .skipped
        .iter()
        .filter(|s| {
            matches!(
                s.reason,
                capability_manifest::SkipReason::GitTracked
                    | capability_manifest::SkipReason::ProbeUnknownInRepo
                    | capability_manifest::SkipReason::OperatorAuthored(_)
            )
        })
        .count();
    let write_failure = embedded_report
        .skipped
        .iter()
        .find_map(|s| match &s.reason {
            capability_manifest::SkipReason::WriteFailed(e) => Some(e.clone()),
            _ => None,
        });
    capability_manifest::record_provision(worktree_cwd, embedded_report);

    // CHECKOUT WINS: the operator's live copies are overlaid on top, so editing
    // qontinui-claude-config/.claude/agents behaves as before, except that a
    // retired definition is never overlaid.
    // An overlay that errored still gets the retirement pass below, so its
    // error becomes an errored report rather than an early return.
    let floor = FloorOutcome {
        written: embedded,
        kept,
        write_failure: write_failure.as_deref(),
    };
    let overlaid = match src_dir.as_deref() {
        Ok(src_dir) => overlay_checkout_agent_definitions(
            src_dir,
            &dst_dir,
            &keep,
            &candidates,
            floor,
            retired,
            &mut written,
            &mut disowned,
        ),
        // No root: no overlay to read. The row states why (the typed error) and
        // which copy the floor left serving.
        Err(unresolved) => Ok(ProvisionReport::unresolved(
            "agent_definitions",
            0,
            dst_dir.display().to_string(),
            format!(
                "{unresolved} {}",
                overlay_absent_statement(floor.written, floor.kept, floor.write_failure, &dst_dir)
            ),
        )
        .with_destination(dst_dir.display().to_string())),
    };
    let mut report = match overlaid {
        Ok(report) => report,
        Err(e) => {
            warn!("agent_runtime: agent-def checkout overlay errored (continuing): {e:#}");
            let mut report = ProvisionReport::new(
                "agent_definitions",
                0,
                capability_manifest::Rung::Unresolved,
            )
            .with_destination(dst_dir.display().to_string());
            report.skip(
                dst_dir.display().to_string(),
                capability_manifest::SkipReason::WriteFailed(format!("{e:#}")),
            );
            report
        }
    };

    // RETIRED LAST. A definition this binary retired stopped shipping when its
    // file left the bundle, but a copy an older binary or a checkout overlay
    // wrote is still on disk, so it is removed here when its blob is one the
    // definition shipped as. Neither layer writes a retired name (none is
    // bundled, and the overlay skips them), so the pass judges only copies that
    // were already on disk. It runs whether the checkout answered, was absent
    // or errored, because a device with no
    // checkout is exactly where an older binary's embedded copy sits (the
    // no-root arm reaches this same pass). `keep`
    // was decided before either layer wrote, so a tracked copy stays.
    crate::fleet_agents::remove_retired_agents(
        Path::new(worktree_cwd),
        &keep,
        retired,
        &mut report,
    );
    // A retired copy the pass KEPT because somebody edited it, or because it
    // could not be read (so nothing shows it is the runner's), is disowned like
    // a layer's operator-authored keep: a line an earlier pass wrote for it,
    // before the definition was retired, must not keep hiding it. A shipped
    // copy kept for any other reason (tracked, behind a symlink, a failed
    // removal) is still the runner's own or the repository's.
    disowned.extend(
        report
            .retained_retired
            .iter()
            .filter(|r| {
                matches!(
                    r.reason,
                    capability_manifest::RetainedReason::LocallyModified(_)
                        | capability_manifest::RetainedReason::ReadFailed(_)
                )
            })
            .map(|r| PathBuf::from(&r.unit)),
    );

    // EXCLUDED LAST: what either layer wrote is kept out of the checkout's
    // `git status`, one anchored line per definition (never a blanket
    // `.claude/agents/` line: a repository may author agents of its own), and
    // the block's stale lines are pruned. It runs after the retirement pass, so
    // a definition removed above loses its line in this same pass (its path is
    // now absent). `tracked` is the probe both layers' keep decisions were
    // taken from, before either wrote. Best-effort, as for commands and skills:
    // it never fails the spawn.
    crate::provision_exclude::exclude_written_paths(
        "fleet_agents",
        &dst_dir,
        &written,
        &disowned,
        &tracked,
    );
    report
}

/// What the embedded floor left on disk, for the overlay-absent statement.
#[derive(Clone, Copy)]
struct FloorOutcome<'a> {
    /// Definitions the floor wrote.
    written: usize,
    /// Definitions it kept as found on disk: the destination is, or may be,
    /// tracked, or it is an operator's file (or a symlink) this runner did not
    /// write.
    kept: usize,
    /// The first write failure it hit, if any.
    write_failure: Option<&'a str>,
}

/// The checkout overlay of [`provision_agent_definitions_retiring`]: copy every
/// `*.md` from `src_dir` (the operator's qontinui-claude-config agents) into
/// `dst_dir` over the embedded floor, except the definitions `keep` keeps and
/// every name `retired` lists: a checkout that still holds a retired definition
/// (stale, or on a branch that edited it) must not hand it to a session, so it is
/// skipped and named in the report's detail. `floor` is what the embedded floor
/// left on disk. No checkout dir is not an error: it is the `unresolved` report
/// whose statement ([`overlay_absent_statement`]) says what the floor left
/// serving.
///
/// `decided` is the candidate list `keep` was computed over. The overlay walks
/// `src_dir` again, so a definition that appeared there since has no decision;
/// such a name gets the same [`crate::fleet_agents::foreign_destination_reason`]
/// check here, before its copy, so no name reaches the write unchecked.
///
/// Every file name it copies is pushed onto `written`, and every name it keeps
/// because a person owns the file there (an `OperatorAuthored` keep: foreign,
/// edited or uninspectable, or a symlink) onto `disowned`, as one-component
/// paths relative to `dst_dir`, exactly as
/// [`crate::fleet_agents::provision_fleet_agents_into`] does. A retired name, a
/// tracked or root-versioned keep, a destination served in place and a failed
/// copy are in neither. An early return or `Err` leaves what was pushed so far.
fn overlay_checkout_agent_definitions(
    src_dir: &Path,
    dst_dir: &Path,
    keep: &crate::provision_guard::KeepDecisions,
    decided: &[String],
    floor: FloorOutcome<'_>,
    retired: &[&str],
    written: &mut Vec<PathBuf>,
    disowned: &mut Vec<PathBuf>,
) -> anyhow::Result<ProvisionReport> {
    let embedded = floor.written;
    let retired_names = crate::fleet_agents::retired_agent_names(retired);
    let mut not_overlaid = Vec::new();
    if !src_dir.is_dir() {
        warn!(
            "agent_runtime: no claude-config agents dir at {}; keeping the \
             {embedded} embedded subagent def(s) already provisioned into {}",
            src_dir.display(),
            dst_dir.display()
        );
        return Ok(ProvisionReport::unresolved(
            "agent_definitions",
            0,
            src_dir.display().to_string(),
            overlay_absent_statement(embedded, floor.kept, floor.write_failure, dst_dir),
        )
        .with_destination(dst_dir.display().to_string()));
    }
    // NEVER OVERLAY A DIRECTORY ONTO ITSELF. When the session cwd IS the
    // qontinui-claude-config checkout, or a workspace root whose `.claude` is a
    // symlink into it, `src_dir` and `dst_dir` name one directory, and
    // `std::fs::copy(a, a)` opens the destination with truncation before it
    // reads the source — every overlaid definition would become a 0-byte file.
    // The checkout's own files are already what the session resolves, so there
    // is nothing to copy; the row says so instead of claiming writes.
    if same_directory(src_dir, dst_dir) {
        info!(
            "agent_runtime: agent-def overlay skipped — source {} is the destination {} \
             itself; the checkout's own definitions are served in place",
            src_dir.display(),
            dst_dir.display()
        );
        // The checkout DID answer: its definitions are what the session
        // resolves, read where they stand. So the rung is the checkout's, with
        // nothing to write and nothing expected, rather than `unresolved`.
        return Ok(ProvisionReport::new(
            "agent_definitions",
            0,
            capability_manifest::Rung::OperatorCheckout,
        )
        .with_destination(dst_dir.display().to_string())
        .with_detail(format!(
            "served in place: the destination is the overlay checkout itself ({}), so \
             nothing was copied (a copy onto itself would truncate the definitions)",
            src_dir.display()
        )));
    }
    std::fs::create_dir_all(dst_dir).map_err(|e| {
        anyhow::anyhow!(
            "create {} for agent-def provisioning: {e}",
            dst_dir.display()
        )
    })?;
    // The checkout roster is only knowable by walking it, so `expected` is
    // filled in below rather than up front.
    let mut report = ProvisionReport::new(
        "agent_definitions",
        0,
        capability_manifest::Rung::OperatorCheckout,
    )
    .with_destination(dst_dir.display().to_string());
    let mut copied = 0usize;
    let mut served_in_place = 0usize;
    for entry in std::fs::read_dir(src_dir)
        .map_err(|e| anyhow::anyhow!("read agents dir {}: {e}", src_dir.display()))?
    {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warn!("agent_runtime: skipping unreadable agents entry: {e}");
                report.expected += 1;
                report.skip(
                    "<unreadable directory entry>",
                    capability_manifest::SkipReason::WriteFailed(e.to_string()),
                );
                continue;
            }
        };
        let path = entry.path();
        // Only the agent-def `*.md` files; ignore subdirs and other files.
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let Some(name) = path.file_name() else {
            continue;
        };
        let unit = name.to_string_lossy().into_owned();
        // A RETIRED definition is never delivered, even by a checkout that still
        // holds it (a stale primary, or one standing on a branch that edited it):
        // the retirement pass then judges only copies that were already there.
        if retired_names.contains(&unit) {
            info!(
                "agent_runtime: not overlaying retired {} from the checkout",
                path.display()
            );
            not_overlaid.push(unit);
            continue;
        }
        let dst = dst_dir.join(name);
        report.expected += 1;
        if let Some(reason) = keep.reason(&unit) {
            info!(
                "agent_runtime: keeping {} as it is on disk — {}",
                dst.display(),
                reason.describe()
            );
            if matches!(reason, capability_manifest::SkipReason::OperatorAuthored(_)) {
                disowned.push(PathBuf::from(name));
            }
            report.skip(unit, reason.clone());
            continue;
        }
        // A name the keep decisions never saw (it appeared in the checkout
        // after they were computed) is judged here, exactly as they would have.
        if !decided.contains(&unit) {
            if let Some(reason) =
                crate::fleet_agents::foreign_destination_reason(&dst, &unit, Some(src_dir), retired)
            {
                info!(
                    "agent_runtime: keeping {} as it is on disk — {}",
                    dst.display(),
                    reason.describe()
                );
                disowned.push(PathBuf::from(name));
                report.skip(unit, reason);
                continue;
            }
        }
        // Never copy THROUGH a symlink: `fs::copy` follows it and would replace
        // whatever it points at (its own source included). `keep` already holds
        // a symlink decided before the floor ran; this re-check is per write.
        if crate::fleet_agents::is_symlink(&dst) {
            let reason = crate::fleet_agents::symlink_destination_reason(&dst);
            info!(
                "agent_runtime: not overlaying onto {} — {}",
                dst.display(),
                reason.describe()
            );
            disowned.push(PathBuf::from(name));
            report.skip(unit, reason);
            continue;
        }
        // Per file as well as per directory: a destination that is a hard link
        // to its own source would be truncated by the copy too.
        if same_file(&path, &dst) {
            info!(
                "agent_runtime: not overlaying {} onto {} — they are the same file",
                path.display(),
                dst.display()
            );
            report.skip(unit, capability_manifest::SkipReason::ServedInPlace);
            served_in_place += 1;
            continue;
        }
        // Idempotent and ATOMIC: the source's bytes go to a temporary file
        // beside the destination, renamed over it, so a link that appeared
        // since the checks above is replaced as an entry, never written
        // through, and the destination is never seen half-written.
        let copied_one = std::fs::read(&path).and_then(|bytes| {
            let perms = std::fs::metadata(&path).ok().map(|m| m.permissions());
            crate::fleet_agents::write_atomically(&dst, &bytes, perms)
        });
        if let Err(e) = copied_one {
            warn!(
                "agent_runtime: failed to copy agent def {} -> {}: {e}",
                path.display(),
                dst.display()
            );
            report.skip(
                name.to_string_lossy().into_owned(),
                capability_manifest::SkipReason::WriteFailed(e.to_string()),
            );
            continue;
        }
        report.record_written();
        written.push(PathBuf::from(name));
        copied += 1;
    }
    info!(
        "agent_runtime: overlaid {copied} checkout subagent def(s) onto {embedded} embedded default(s) in {}",
        dst_dir.display()
    );
    let mut detail = format!(
        "overlaid onto {embedded} embedded default(s) from {}",
        src_dir.display()
    );
    if !not_overlaid.is_empty() {
        not_overlaid.sort();
        detail.push_str(&format!(
            "; not overlaid (retired): {}",
            not_overlaid.join(", ")
        ));
    }
    report = report.with_detail(detail);
    if report.written == 0 && served_in_place == 0 {
        // The checkout was present but supplied nothing usable — `unresolved`
        // rather than `operator_checkout`, which would claim it answered. A
        // unit served in place IS the checkout answering (the session reads
        // its own source file), so it keeps the checkout rung.
        report.set_rung(capability_manifest::Rung::Unresolved);
    }
    Ok(report)
}

/// True when `a` and `b` name the same existing directory, through any
/// symlink. See [`same_fs_object`]. A path that does not exist is never "the
/// same" as one that does.
fn same_directory(a: &Path, b: &Path) -> bool {
    same_fs_object(a, b)
}

/// True when `a` and `b` resolve to the same existing file (symlink or hard
/// link included). See [`same_fs_object`].
fn same_file(a: &Path, b: &Path) -> bool {
    same_fs_object(a, b)
}

/// One filesystem object behind both paths, on every platform: the `same-file`
/// crate compares device + inode on unix and volume serial + file index on
/// Windows (directories included), so a hard link, a bind mount or a path
/// `canonicalize` spells differently still matches. The canonical-path compare
/// is the fallback when either handle cannot be opened.
fn same_fs_object(a: &Path, b: &Path) -> bool {
    if let Ok(same) = same_file::is_same_file(a, b) {
        return same;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// The workspace root holding the runner's canonical checkouts.
///
/// One of the four byte-similar copies collapsed in Phase 2 of
/// `2026-08-04-remove-hardcoded-machine-paths-from-product-code`; its
/// `D:/qontinui-root` Windows arm shipped the author's machine layout inside an
/// open-source binary. [`crate::workspace_paths`] is now the single door.
pub(crate) fn qontinui_root_dir() -> Option<PathBuf> {
    crate::workspace_paths::workspace_root()
}

/// The local primary-checkout directory NAME for a coord repo slug. Coord uses
/// `owner/name` slugs (e.g. `qontinui/qontinui-runner`); the runner's primary
/// checkouts live at `<QONTINUI_ROOT>/<name>`. A bare name passes through.
pub(crate) fn local_repo_name(repo: &str) -> &str {
    repo.rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(repo)
}

/// Resolve the git author/committer identity used for AUTONOMOUS agent commits
/// (headless workers + gate continuations), so they no longer land under the
/// ambient host placeholder — a cloud runner whose global git config was an
/// unconfigured `x <x@x>` stub produced commits authored by `x <x@x>`.
///
/// Resolution (first usable value wins, independently for name and email):
///   1. `QONTINUI_AGENT_GIT_NAME` / `QONTINUI_AGENT_GIT_EMAIL` — the per-runner
///      OWNER override. Set these in a shared/cloud runner's env to attribute
///      its autonomous commits to whoever owns that runner.
///   2. The host's EXPLICIT `git config user.name` / `user.email`. On a dev-box
///      runner this is the operator's real identity, so autonomous commits
///      attribute to them with zero config. Placeholders (`x`, `x@x`, empty)
///      are rejected.
///   3. A clearly-marked default: `Qontinui Agent <agent@qontinui.dev>`.
///
/// Committer is still rewritten to `qontinui-coord` when coord rebase-lands the
/// PR; this controls the AUTHOR (and the pre-land committer). Cached: resolved
/// once per process (boot-time host config / env).
pub(crate) fn autonomous_git_identity() -> (String, String) {
    static CACHE: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let (host_name, host_email) = host_git_identity();
            pick_autonomous_git_identity(
                std::env::var("QONTINUI_AGENT_GIT_NAME").ok(),
                std::env::var("QONTINUI_AGENT_GIT_EMAIL").ok(),
                host_name,
                host_email,
            )
        })
        .clone()
}

/// The author + committer env pairs that pin a spawned agent process's git
/// identity. Applied to autonomous spawns ONLY (this process and its children),
/// so the operator's own git config is never mutated.
pub(crate) fn agent_git_identity_env() -> Vec<(String, String)> {
    let (name, email) = autonomous_git_identity();
    vec![
        ("GIT_AUTHOR_NAME".to_string(), name.clone()),
        ("GIT_AUTHOR_EMAIL".to_string(), email.clone()),
        ("GIT_COMMITTER_NAME".to_string(), name),
        ("GIT_COMMITTER_EMAIL".to_string(), email),
    ]
}

/// Best-effort read of the host's EXPLICITLY-configured git identity. `git
/// config --get` prints nothing when a key is unset (git's implicit
/// `user@host` value is never stored), so a `Some` here means a human
/// deliberately configured it.
///
/// Prefers the EFFECTIVE value (local|global), but when that resolves to the
/// `x`/`x@x` placeholder — some runner clones carry a stub LOCAL `user.email`
/// that shadows a real GLOBAL one — it falls back to the GLOBAL value so a dev
/// box still attributes autonomous commits to its owner with zero config.
fn host_git_identity() -> (Option<String>, Option<String>) {
    fn get(args: &[&str]) -> Option<String> {
        // Bounded: runs per autonomous commit. `git config --get` blocks on a
        // held config lock like any other git command.
        let mut cmd = crate::process_helpers::no_window("git");
        cmd.args(args);
        let crate::process_helpers::ProbeOutcome::Captured(stdout) =
            crate::process_helpers::run_probe(
                cmd,
                std::time::Duration::from_secs(20),
                "agent_runtime: git config --get",
            )
        else {
            return None;
        };
        String::from_utf8(stdout)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
    // A placeholder effective value is treated as "no usable identity" so the
    // global fallback gets a chance (the `clean()` in the pure resolver also
    // rejects it — this just lets the global tier win over a stub local).
    fn real(v: Option<String>) -> Option<String> {
        v.filter(|s| !s.eq_ignore_ascii_case("x") && s != "x@x")
    }
    let name = real(get(&["config", "--get", "user.name"]))
        .or_else(|| get(&["config", "--global", "--get", "user.name"]));
    let email = real(get(&["config", "--get", "user.email"]))
        .or_else(|| get(&["config", "--global", "--get", "user.email"]));
    (name, email)
}

/// Pure identity selection (testable). Rejects empty/placeholder values so the
/// `x <x@x>` stub can never win.
fn pick_autonomous_git_identity(
    env_name: Option<String>,
    env_email: Option<String>,
    host_name: Option<String>,
    host_email: Option<String>,
) -> (String, String) {
    fn clean(v: Option<String>) -> Option<String> {
        v.map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("x") && s != "x@x")
    }
    let name = clean(env_name)
        .or_else(|| clean(host_name))
        .unwrap_or_else(|| "Qontinui Agent".to_string());
    let email = clean(env_email)
        .or_else(|| clean(host_email))
        .unwrap_or_else(|| "agent@qontinui.dev".to_string());
    (name, email)
}

/// The final env mutations applied to a headless `claude -p` child before it
/// is spawned: the runner-context marker + API port, then the credential scrub.
///
/// **Runner-context marker + API port — PTY parity for the HEADLESS seam.**
/// `QONTINUI_RUNNER_CONTEXT` is the fleet's canonical "am I inside the runner?"
/// predicate, but before plan
/// `2026-08-07-runner-context-visibility-and-session-env-secret-hygiene` only
/// the PTY path set it (`terminal/session.rs`). A headless `claude -p` worker
/// therefore read the predicate as EMPTY while running inside the runner — a
/// false negative that made every consumer of it wrong on this path.
///
/// Why an env var rather than a probe: identity must be answerable without a
/// `/health` round trip (the port may be busy, wedged, or slow — a doomed IPv6
/// connect alone has been measured at ~2s on this fleet), and the marker
/// survives a runner restart because the child keeps the env it was spawned
/// with.
///
/// Rendered from `crate::terminal::runner_context` — the SINGLE source of
/// truth, the same call the three PTY callers make (`agent_runtime.rs`
/// continuation + fleet spawns, `looping_agent_supervisor.rs`) — so the
/// headless and PTY seams cannot drift. See the contract docs on that function
/// (`terminal/mod.rs`) for the briefing's attributable-source marker and its
/// fleet-gated clause.
///
/// Note this seam only EXPORTS the briefing; a direct-exec `claude` sources no
/// shell integration, so whether it also reaches the model depends on the
/// caller's `--append-system-prompt` argv (see
/// `build_continuation_claude_command`). The env var is what makes the
/// predicate answerable either way.
///
/// **The credential scrub is last.** Same control as the PTY seam in
/// `terminal/session.rs`, single-sourced name list — see
/// `crate::terminal::CREDENTIAL_VALUE_ENV_VARS` for why the runner is the
/// chokepoint and why `JWT|KEY|TOKEN|SECRET` redaction misses these. Nothing in
/// [`spawn_claude_child`] sets env after this call, so the strip is
/// last-write-wins by construction.
///
/// Extracted from [`spawn_claude_child`] because that function spawns a real
/// process and cannot run in a unit test — with the scrub inlined there,
/// deleting it reddened nothing.
pub(crate) fn finalize_headless_child_env(
    cmd: &mut tokio::process::Command,
    coord_mcp: crate::coord_mcp::CoordMcpDelivery,
    // What the child's `<workdir>/.claude/` serves — measured by the caller,
    // for the same reason `coord_mcp` is: it needs I/O `runner_context` forbids.
    served: &crate::served_corpus::ServedCorpus,
) {
    // The coord-mcp outcome is the OPPOSITE case to the port below, and both
    // rules point the same way: ship the value only the right frame knows. The
    // per-session provisioning verdict is decided by the caller (each headless
    // path provisions before it spawns), cannot be re-derived here without the
    // I/O `runner_context` forbids, and re-deriving it from a runner-level
    // property is the measured defect plan
    // `2026-08-21-memory-clause-liveness-gate-is-coarser-than-the-session`
    // closes. So it is a parameter; the port is not.
    //
    // Resolved HERE, not passed in. The port is the one value this seam ships
    // that a call site can get wrong invisibly, and `spawn_claude_child` — the
    // only production caller — did: it passed `mcp::types::get_mcp_api_port()`,
    // the bootstrap default, while `run_continuation_headless` one frame up
    // resolved the ACTUALLY-BOUND port for the same child's `.mcp.json`. A
    // parameter is exactly what made that divergence untestable, and it is the
    // same reason the rest of this function was extracted in the first place.
    // The PTY seam has always resolved its own; now neither can drift.
    let runner_api_port = crate::terminal::spawn_seam_api_port();
    cmd.env(
        "QONTINUI_RUNNER_CONTEXT",
        crate::terminal::runner_context(runner_api_port, coord_mcp, served),
    );
    cmd.env("QONTINUI_RUNNER_API_PORT", runner_api_port.to_string());

    // Full non-interactive git credential posture — all three prompt layers,
    // every host. Applied HERE rather than inline in `spawn_claude_child`
    // (where it lived, untestable, since P7) for the same reason the rest of
    // this function was extracted: a posture nothing asserts is a posture that
    // silently regresses. See `credential_helper::non_interactive_git_env`.
    crate::credential_helper::apply_non_interactive_git_env_tokio(cmd);
    crate::terminal::apply_python_utf8_default_tokio(cmd);

    // The same base PATH the PTY plane composes from: the runner's own entries,
    // then the user's toolchain dirs (plan
    // 2026-11-12-runner-hosted-linux-session-has-no-cargo-on-path, Phase 1).
    // Before it, a headless child inherited the systemd unit's PATH verbatim,
    // with no `~/.cargo/bin`. A runner with no PATH leaves the child's alone.
    if let Some(base) = crate::terminal::child_path::child_base_path() {
        cmd.env(
            "PATH",
            crate::terminal::child_path::compose_child_path(Some(&base), &[]),
        );
    }

    crate::terminal::scrub_credential_env_tokio(cmd);
}

/// The account ONE spawn runs under, resolved once: the caller's
/// [`AccountChoice`](crate::ai_provider::AccountChoice) when it carried one,
/// else a fresh [`pick_best_account`](crate::ai_provider::pick_best_account) of
/// this spawn's OWN, carried as `AccountChoice::Picked` — through the one
/// resolver, `get_effective_config_dir_for`.
///
/// The seam every agent-runtime spawn path takes its account from
/// ([`spawn_claude_child`] on every call and respawn, the terminal gate
/// continuation, the condition check, the looping agent). None of them reads
/// the shared `RESOLVED_CONFIG_DIR` back after a pick: under `WeightedRandom` a
/// concurrent sibling's pick can rewrite it in between, which is what made a
/// burst of spawns concentrate on one account.
pub(crate) async fn resolve_account_for_spawn(
    caller: Option<crate::ai_provider::AccountChoice>,
) -> crate::ai_provider::ResolvedSpawnAccount {
    resolve_account_for_spawn_with(caller, crate::ai_provider::pick_best_account).await
}

/// [`resolve_account_for_spawn`] with the pick injected, so a test can race a
/// sibling's draw between this spawn's pick and its resolution. The pick and
/// resolution run on the blocking pool (the selector reads settings and
/// cooldown state).
async fn resolve_account_for_spawn_with<P>(
    caller: Option<crate::ai_provider::AccountChoice>,
    pick: P,
) -> crate::ai_provider::ResolvedSpawnAccount
where
    P: FnOnce() -> Option<String> + Send + 'static,
{
    let cli = crate::settings::get_ai_settings().claude_cli;
    let fallback = (cli.clone(), caller.clone());
    match spawn_blocking_tracked(move || {
        crate::ai_provider::resolve_spawn_account_choice(&cli, caller, pick)
    })
    .await
    {
        Ok(resolved) => resolved,
        Err(e) => {
            // The pick panicked or was cancelled: resolve the caller's choice
            // alone (no pick), which never reads the shared global either.
            warn!("agent_runtime: account pick did not complete ({e}); resolving without it");
            let (cli, choice) = fallback;
            let (dir, source) =
                crate::ai_provider::get_effective_config_dir_for(&cli, choice.as_ref());
            crate::ai_provider::ResolvedSpawnAccount {
                choice,
                dir,
                source,
            }
        }
    }
}

/// Spawn `claude` CLI as a tokio child. `initial_prompt` is piped to
/// stdin. stdout/stderr are inherited as pipes so the caller can stream
/// them.
///
/// Returns the child **and** this spawn's typed
/// [`SpawnPreconditions`](crate::claude_session::spawn_preconditions::SpawnPreconditions),
/// so `pump_subprocess` can attribute a stalled spawn to the account and cwd it
/// was actually computed for.
///
/// **This function ACTS on the trust verdict** (Phases 2 + 4 of the same plan):
/// [`crate::claude_session::trust_gate`] derives the pre-accept from the three
/// conjuncts instead of minting it, and at a conservative dial setting a spawn
/// whose trust cannot be derived returns [`SpawnBlocked`] rather than starting a
/// child that will hang on a dialog no one can answer.
pub(crate) async fn spawn_claude_child(
    workdir: &str,
    initial_prompt: &str,
    // The caller's account choice for this spawn: a PIN (`LaunchPayload::account`,
    // already validated by `resolve_spawn_account`), or `None` — in which case
    // this function takes a fresh pick of its OWN on every call, respawn
    // attempts included (see `resolve_account_for_spawn`).
    account: Option<&crate::ai_provider::AccountChoice>,
    // What THIS session's coord-mcp provisioning did, decided by the caller
    // before it got here (every caller provisions immediately above its spawn).
    // Threaded through to `finalize_headless_child_env`, which renders the
    // briefing whose memory clause it gates.
    coord_mcp: crate::coord_mcp::CoordMcpDelivery,
    // Extra `claude` CLI flags, verbatim and in order, placed before the env
    // finalize. The agent-runtime callers pass the permission posture and the
    // session pin ([`headless_agent_args`]); their child reads the prompt from
    // stdin. The scheduler's RemoteAgent launch (`crate::scheduler_remote_agent`)
    // passes `-p`, `--max-turns`, `--model`, its own permission flags and
    // `--allowedTools`, which is what makes its child a bounded single-shot run
    // whose exit is the completion signal.
    extra_args: &[String],
    // Make the child the leader of its OWN process group (Unix; a no-op on
    // Windows, where the caller attaches a job object after the spawn via
    // `ChildTreeGuard::attach_armed_tokio`). A caller that will KILL the
    // child on a deadline needs this, or the kill reaches `claude` alone and
    // leaves its `bash`/`git`/MCP descendants running with nobody watching.
    // The agent-runtime callers pass `false`: their children are never killed
    // on a timer and a separate group would take them out of the runner's own
    // signal delivery.
    own_process_group: bool,
    // The `claude` binary to exec, when the caller already resolved (and
    // probed) one — the gate continuation does, before its claim, so the probe
    // and the exec name one file. `None` resolves here as before.
    bin_override: Option<&str>,
) -> anyhow::Result<(Child, SpawnPreconditions)> {
    // A model gateway that cannot be resolved (invalid, or its state unknown)
    // refuses the spawn outright rather than starting a session that can only
    // fail — or worse, reach a vendor (`crate::model_gateway`, review H2).
    if let Some(refusal) = crate::model_gateway::spawn_refusal() {
        anyhow::bail!(refusal);
    }
    // Resolved to an absolute path through the same PATH walk the PTY seams
    // use, so a failure names the real file. Falls back to the bare name when
    // nothing resolves; the spawn below retries either way (plan
    // `2026-10-03-runner-claude-spawn-fails-enoent-during-cli-auto-update`).
    let bin = match bin_override {
        Some(bin) => launchable_or_bare(bin.to_string()),
        None => spawn_blocking_tracked(|| launchable_or_bare(resolve_claude_bin()))
            .await
            .unwrap_or_else(|_| claude_bin_path()),
    };

    // ONE account resolution, feeding all three consumers below: the
    // precondition verdict, the trust pre-accept, and the `CLAUDE_CONFIG_DIR`
    // pin. It used to be resolved twice — `get_effective_config_dir(..).or(
    // override)` for the pre-accept and a second override-aware resolution
    // for the pin. The two are equal by construction (an override wins in both),
    // but a verdict computed against a SECOND resolution is precisely the silent
    // no-op this phase exists to remove: it would make the log claim trust for
    // an account the child never runs under. One resolution cannot drift.
    //
    // With no caller pin this spawn takes its OWN pick here, on every call —
    // so every respawn attempt draws afresh (nothing here cools an account a
    // mid-run rate limit hit, so the draw may repeat it) — and resolves it as
    // `AccountChoice::Picked`. It never
    // reads the shared `RESOLVED_CONFIG_DIR`, which a concurrent sibling's pick
    // may have rewritten since (plan
    // `2026-11-05-a-spawn-takes-its-own-account-pick-not-the-shared-resolved-dir`).
    let crate::ai_provider::ResolvedSpawnAccount {
        choice: account_choice,
        dir: resolved_config_dir,
        source: config_dir_source,
    } = resolve_account_for_spawn(account.cloned()).await;

    // Phase 1 of `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`:
    // the pre-spawn verdicts, computed for the account this spawn RESOLVED.
    //
    // Taken BEFORE the pre-accept write below, deliberately. Taken after, the
    // trust verdict would read `trusted` on every spawn by construction and
    // answer nothing; taken here it answers "would this spawn have faced the
    // dialog?", which is the observable. Report-only — the pre-accept and the
    // spawn both proceed exactly as before.
    let preconditions = SpawnPreconditions::evaluate(
        workdir,
        account_choice
            .as_ref()
            .and_then(crate::ai_provider::AccountChoice::pin),
        resolved_config_dir.as_deref(),
        config_dir_source.as_str(),
    );

    let mut cmd = crate::process_helpers::tokio_no_window(&bin);
    if own_process_group {
        crate::process_helpers::ChildTreeGuard::arm_tokio(&mut cmd);
    }
    cmd.args(extra_args)
        .current_dir(workdir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Account selection: pin CLAUDE_CONFIG_DIR to the selected (token-bearing)
    // account instead of inheriting the process-ambient default. Without this a
    // continuation/worker `claude` spawns under whatever account the runner
    // booted with (e.g. a quota-exhausted one) and dies instantly. The dir is
    // this spawn's own resolution above — its pin, else its own pick (already
    // credential-validated) — never the shared resolved dir.
    //
    // `None` means no credential-valid account resolved → leaving the env unset
    // would inherit the ambient default. That is only safe if the ambient
    // default itself has live credentials; otherwise the spawn is a 401 zombie.
    // Fail loud with an actionable reason (the callers turn this `Err` into a
    // `report_spawn_failed` lifecycle post) rather than starting a dead `claude`.
    //
    // A caller PIN (`AccountChoice::Pinned` — `LaunchPayload::account`,
    // already validated against the roster + its credentials by
    // `resolve_spawn_account`) wins over `account_selection_mode` entirely, for
    // this child only, and takes no pick — nothing global is mutated, so a
    // sibling session on the same box is unaffected.
    let pinned_config_dir: Option<String> = match resolved_config_dir.as_deref() {
        Some(dir) => {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
            Some(dir.to_string())
        }
        None => {
            if !crate::ai_provider::oauth_refresh::default_location_has_valid_credentials() {
                let instance =
                    crate::instance::instance_name().unwrap_or_else(|| "primary".to_string());
                return Err(anyhow::anyhow!(
                    "no authenticated Claude account on this runner — run /login (instance={instance})"
                ));
            }
            // None + ambient default has live creds → inherit it (single-account
            // / unset-CLAUDE_CONFIG_DIR default — unchanged behavior).
            None
        }
    };

    // Phases 2 + 4 of `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`:
    // DERIVE the workspace-trust pre-accept instead of minting it, at a strength
    // the tenant's `implement_tier` dial sets.
    //
    // This replaces the unconditional `ensure_workspace_trusted` that used to sit
    // above. That call returned `Trusted` — i.e. it WROTE — precisely when the
    // flag was absent or `false`, so its normal path created trust for a
    // directory nobody had vouched for. The gate writes only when all three
    // conjuncts hold (coord-allocated target, parent repo ALREADY trusted for
    // this account, the write landing on the config dir the child will read) and
    // otherwise withholds or refuses, per the dial.
    //
    // `child_config_dir` is read back off the pin that was JUST applied to `cmd`,
    // not off `resolved_config_dir` again: conjunct 3 is only a real check if its
    // two sides come from genuinely different places, and re-reading one value
    // twice would make it vacuous.
    let trust_gate = crate::claude_session::trust_gate::pre_accept_for_spawn(
        workdir,
        preconditions.trust_verdict(),
        resolved_config_dir.as_deref(),
        pinned_config_dir.as_deref(),
    )
    .await;
    if let Some(refusal) = trust_gate.decision.refusal() {
        // Fail closed: never a spawn that will hang on a dialog no one can
        // answer, and never an ambient trust grant to get around it. The callers
        // downcast this to `SpawnBlocked` and post `report_spawn_blocked`, which
        // carries the whole derivation.
        return Err(anyhow::Error::new(SpawnBlocked {
            report: trust_gate,
            refusal,
        }));
    }

    // Pin the autonomous-agent git author/committer for this headless worker so
    // its commits land with a meaningful name/email instead of the ambient host
    // placeholder (`x <x@x>`). Scoped to this child process — the operator's own
    // git config is untouched.
    for (k, v) in agent_git_identity_env() {
        cmd.env(k, v);
    }
    // The non-interactive git credential posture moved INTO
    // `finalize_headless_child_env` (below) so it is unit-testable and cannot
    // drift from the PTY seam.
    // Runner-context marker + API port, then the credential scrub — the LAST
    // env mutations before the spawn. Extracted so the production call site is
    // unit-testable; see the function's doc comment.
    let served = crate::served_corpus::probe_async(workdir).await;
    finalize_headless_child_env(&mut cmd, coord_mcp, &served);
    // `-p` / `--print` means "single-shot prompt mode" for Claude Code
    // CLI; not all versions support stdin-as-prompt cleanly, so we send
    // the prompt over stdin AND close stdin after.
    // A transient launch failure (the CLI mid-reinstall by its own npm
    // auto-updater) is retried with a bounded back-off before it is reported.
    // Every headless caller gets that here: the scheduler, the agent loop and
    // the headless continuation.
    let mut child =
        crate::claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, Some(Path::new(workdir)))
            .await
            .map_err(|f| headless_spawn_error(&bin, workdir, &f))?;
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = initial_prompt.to_string();
        tokio::spawn(async move {
            let body = if prompt.ends_with('\n') {
                prompt
            } else {
                format!("{prompt}\n")
            };
            if let Err(e) = stdin.write_all(body.as_bytes()).await {
                debug!("agent_runtime: stdin write failed: {e}");
            }
            // Drop stdin to signal EOF.
            drop(stdin);
        });
    }
    Ok((child, preconditions))
}

/// Pump stdout + stderr to the per-agent log file AND POST each line to
/// `/agents/:agent_id/log` (Phase 5 endpoint). Returns the child's exit
/// code on clean exit; Err on pump failure.
///
/// `preconditions` arms the **stall watch**: this is the one place a child's
/// first output is observable, so it is where "produced no output within a
/// bounded window" can be decided. The watch reports and does nothing else — it
/// never kills, signals or alters the child, and a `None` here simply means the
/// caller has no verdicts to attribute a stall to.
async fn pump_subprocess(
    agent_id: uuid::Uuid,
    child: &mut Child,
    log_path: Option<&Path>,
    preconditions: Option<&SpawnPreconditions>,
) -> anyhow::Result<i64> {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // Flipped by whichever stream produces a line first. `Relaxed` is right: the
    // only consumer is a timer that reads it once, long after any ordering
    // question could matter.
    let saw_output = Arc::new(AtomicBool::new(false));
    let stall_task = preconditions.and_then(|pre| {
        let window = crate::claude_session::spawn_preconditions::stall_window()?;
        let pre = pre.clone();
        let flag = saw_output.clone();
        let pid = child.id().map(|p| p as i64);
        Some(tokio::spawn(async move {
            tokio::time::sleep(window).await;
            if flag.load(Ordering::Relaxed) {
                return;
            }
            report_spawn_stalled(agent_id, &pre, window, pid, None).await;
        }))
    });

    // Lazy-create the per-agent log file.
    if let Some(p) = log_path {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    let log_file = log_path.and_then(|p| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .ok()
            .map(|f| Arc::new(Mutex::new(f)))
    });

    // Shared queue for log-forwarder retry on coord failure.
    let queue: Arc<Mutex<VecDeque<LogLine>>> = Arc::new(Mutex::new(VecDeque::new()));

    let q_out = queue.clone();
    let f_out = log_file.clone();
    let seen_out = saw_output.clone();
    let out_task = tokio::spawn(async move {
        if let Some(stream) = stdout {
            forward_stream("stdout", stream, agent_id, q_out, f_out, seen_out).await;
        }
    });

    let q_err = queue.clone();
    let f_err = log_file.clone();
    let seen_err = saw_output.clone();
    let err_task = tokio::spawn(async move {
        if let Some(stream) = stderr {
            forward_stream("stderr", stream, agent_id, q_err, f_err, seen_err).await;
        }
    });

    // Periodic flusher: every 5s, drain the queue to coord.
    let q_flush = queue.clone();
    let flush_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            flush_log_queue(agent_id, &q_flush).await;
        }
    });

    let status = child.wait().await?;
    let _ = out_task.await;
    let _ = err_task.await;
    flush_task.abort();
    // The watch is a timer, not a supervisor: once the child is gone there is
    // nothing left to be stalled about, whether or not the window had expired.
    if let Some(t) = stall_task {
        t.abort();
    }
    // One final flush after the child exits.
    flush_log_queue(agent_id, &queue).await;
    Ok(status.code().map(|c| c as i64).unwrap_or(-1))
}

async fn forward_stream<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    stream_name: &'static str,
    reader: R,
    agent_id: uuid::Uuid,
    queue: Arc<Mutex<VecDeque<LogLine>>>,
    log_file: Option<Arc<Mutex<std::fs::File>>>,
    saw_output: Arc<AtomicBool>,
) {
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        // The stall watch's ONLY input. Set before anything that can fail or
        // block, so a child that spoke is never reported silent because its log
        // forwarding was slow.
        saw_output.store(true, Ordering::Relaxed);
        let log = LogLine {
            stream: stream_name.to_string(),
            line: line.clone(),
            at: chrono::Utc::now(),
        };
        // Append to local log file (best-effort).
        if let Some(f) = &log_file {
            use std::io::Write;
            let mut guard = f.lock().await;
            let _ = writeln!(&mut *guard, "[{stream_name}] {line}");
        }
        // Try-immediate POST to coord; on failure, enqueue.
        if !post_log_line(agent_id, &log).await {
            let mut q = queue.lock().await;
            if q.len() >= LOG_FLUSH_QUEUE_CAP {
                q.pop_front();
            }
            q.push_back(log);
        }
    }
}

async fn flush_log_queue(agent_id: uuid::Uuid, queue: &Arc<Mutex<VecDeque<LogLine>>>) {
    let mut q = queue.lock().await;
    while let Some(log) = q.pop_front() {
        if !post_log_line(agent_id, &log).await {
            // Put it back at the head and stop trying for this flush.
            q.push_front(log);
            return;
        }
    }
}

async fn post_log_line(agent_id: uuid::Uuid, line: &LogLine) -> bool {
    let Some(base) = connected_coord_base() else {
        return false;
    };
    let url = format!("{base}/agents/{agent_id}/log");
    let Some(client) = crate::coord_http::coord_client() else {
        return false;
    };
    // coord-tenant-scope(session-noop): agent_id is the fn's first parameter, but coord's agent_logs::post_log takes NO auth extractor and resolves the tenant with resolve_tenant_from_agent_id (SELECT tenant_id FROM coord.agent_worktrees WHERE agent_id=$1). The bearer is never read, so no slot choice can move this row -- its correctness is entirely downstream of the /agents/allocate body, which Phase 5 now populates. Terminal.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(3))
        .json(line)
        .send()
        .await
    {
        Ok(resp) => resp.status().is_success(),
        Err(_) => false,
    }
}

async fn run_heartbeat_loop(payload: LaunchPayload) {
    let mut tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if let Err(e) = heartbeat_once(&payload).await {
            warn!(
                "agent_runtime: heartbeat agent_id={} failed: {e:#}",
                payload.agent_id
            );
        }
        // Proactively refresh the agent's coord-mcp proxy token (OQ4). The 30s
        // tick ≪ the 30-min refresh margin, so the per-agent registry JWT
        // is renewed well before its 4h TTL — independent of coord-mcp call
        // activity. Coord's /agents/:id/refresh-token rejects an ALREADY-expired
        // token, so a live agent must never let it lapse; the request-path
        // refresh alone is insufficient for an idle agent. Best-effort: a
        // refresh failure (maybe_refresh logs + returns Ok) never breaks the
        // heartbeat loop.
        if let Some(slot) = crate::coord_mcp::lookup_agent_token(payload.agent_id) {
            if let Some(base) = connected_coord_base() {
                let _ =
                    crate::agent_token::maybe_refresh(&slot, &base, payload.agent_id, "agent_mcp")
                        .await;
            }
        }
    }
}

async fn heartbeat_once(payload: &LaunchPayload) -> anyhow::Result<()> {
    let base = connected_coord_base().ok_or_else(|| anyhow::anyhow!("no coord_url"))?;
    // Phase 5 — this is NOT a device heartbeat: it renews the spawned agent's
    // `phase` claim, a row coord stamps with a tenant. Both halves of D1's rule
    // apply, so the owning session supplies the declared `tenant_id` AND the
    // bearer slot. `payload.agent_session_id` is coord's id for the agent's
    // session and is only a registry id when this runner started it, so the
    // common answer here is `Unresolved`. The body then declares no tenant,
    // and the request still presents the default slot as DEVICE proof through
    // `claim_auth` on every device shape (plan
    // `2026-10-15-main-merge-claims-are-takeable-by-any-caller` Phase 4a, D4:
    // at the claim doors a paired-device bearer proves the device, not the
    // tenant).
    let scope = crate::session::session_tenant_scope(payload.agent_session_id);
    let body = ClaimHeartbeat {
        kind: "phase".to_string(),
        resource_key: payload.claim_token.clone(),
        machine_id: payload.target_device_id.to_string(),
        ttl_seconds: 3600,
        tenant_id: scope.declared_tenant(),
    };
    let client = crate::coord_http::coord_client()
        .ok_or_else(|| anyhow::anyhow!("no shared coord client"))?;
    let resp = crate::claim_auth::attach_claim_auth(
        client.post(format!("{base}/claims/heartbeat")),
        scope,
    )
    .timeout(Duration::from_secs(5))
    .json(&body)
    .send()
    .await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!(
            "claims heartbeat returned {}",
            resp.status()
        ));
    }
    Ok(())
}

/// The `claude` CLI flags that pin a HEADLESS child's session id, so the
/// runner knows the id before the child writes anything. The terminal seam
/// pins the same flag through `build_continuation_claude_command`; this is
/// the headless twin, passed as `spawn_claude_child`'s `extra_args`. The id
/// must be fresh for each spawn attempt, because the CLI refuses to reuse one.
fn pinned_session_args(session_id: uuid::Uuid) -> Vec<String> {
    vec!["--session-id".to_string(), session_id.to_string()]
}

/// The `extra_args` an agent-runtime HEADLESS child is spawned with: the
/// operator's session permission posture rendered over the autonomous default
/// ([`PermissionMode::DangerouslySkip`]), then the session pin.
///
/// The terminal seam has carried `--dangerously-skip-permissions` since #459
/// (`build_continuation_claude_command`), but the headless twin passed only the
/// session pin, so its child ran in Claude Code's `default` mode. A headless
/// child cannot answer a prompt, so every tool call outside a pre-approved
/// allow list came back "This command requires approval" and the session gave
/// up: merge-shepherd and PR-fix dispatches could not run `gh`, `git` or a
/// coord-mcp tool. `permission` is passed in, not read here, so the argv shape
/// is testable against a fixed setting; an `AllowList` posture renders
/// `--permission-mode dontAsk --allowedTools …` exactly as on the terminal seam.
///
/// The scheduler's RemoteAgent launch does NOT go through here: it passes its
/// own bounded `-p --allowedTools` set to [`spawn_claude_child`].
///
/// `launch` is coord's validated launch decision for this spawn
/// ([`LaunchFrame::resolve`]): its `--model <family>` / `--effort <level>`
/// follow the permission posture, each only when coord resolved it, so a
/// frame with nothing decided renders exactly the argv it always did. A
/// headless child has no launch template, so nothing else can carry either
/// flag and neither is ever emitted twice (plan
/// `2026-11-15-operator-sets-spawn-model-and-effort-per-spawn-type` V7).
///
/// [`PermissionMode::DangerouslySkip`]: crate::session::launch_spec::PermissionMode::DangerouslySkip
fn headless_agent_args(
    permission: &crate::session::launch_spec::SessionPermissionSetting,
    launch: &AppliedLaunch,
    session_args: Vec<String>,
) -> Vec<String> {
    use crate::session::launch_spec::PermissionMode;
    let mut args = permission.apply(PermissionMode::DangerouslySkip).render();
    args.extend(launch.headless_args());
    args.extend(session_args);
    args
}

/// The Claude session ids of one launch's spawn attempts.
///
/// [`Self::next_attempt`] mints a FRESH id for every attempt, because a restart
/// is a new session and the CLI refuses to reuse an id.
/// [`Self::take_first_success`] hands back the id of the first attempt that
/// actually spawned, exactly once. That is the session coord binds the
/// dispatch to, whether or not earlier attempts failed to start.
#[derive(Debug, Default)]
struct SpawnSessionPins {
    current: Option<uuid::Uuid>,
    reported: bool,
}

impl SpawnSessionPins {
    /// Mint the next attempt's session id and return its `claude` flags.
    fn next_attempt(&mut self) -> Vec<String> {
        let id = uuid::Uuid::new_v4();
        self.current = Some(id);
        pinned_session_args(id)
    }

    /// The current attempt's id, the first time a spawn succeeds; `None` after.
    fn take_first_success(&mut self) -> Option<uuid::Uuid> {
        if self.reported {
            return None;
        }
        let id = self.current?;
        self.reported = true;
        Some(id)
    }
}

#[derive(Debug, Clone, Serialize)]
struct SessionReportBody {
    claude_session_id: uuid::Uuid,
}

/// Tell coord which Claude session this runner launched for `agent_id`.
///
/// Plan `2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state`
/// Phase 4. A coord-dispatched allocation is made before its session exists,
/// so its `agent_worktrees` rows carry no session. The runner pins the session
/// id at spawn (`--session-id`) and is the only party that knows it. coord
/// verifies that the credential speaks for the allocation, records the report,
/// and binds the rows once the session's own `agent_sessions` row exists on
/// this device. Nothing is bound on the report alone.
///
/// Best-effort, like every lifecycle POST here: the spawn has already
/// happened, and an undelivered report costs attribution, never work. A
/// `404`/`405` from a coord that predates the route is debug-level.
async fn report_session_launched(agent_id: uuid::Uuid, claude_session_id: uuid::Uuid) {
    let Some(base) = connected_coord_base() else {
        return;
    };
    let Some(client) = crate::coord_http::coord_client() else {
        return;
    };
    let url = format!("{base}/agents/{agent_id}/session");
    // coord-tenant-scope(session-noop): agent_id is a parameter and sits in the
    // path; coord resolves the tenant from the allocation's own rows and
    // verifies the DEFAULT binding's device JWT speaks for that allocation
    // (`spawn_admission::reporter_owns_allocation`). Like spawn-complete, there
    // is no tenant for a credential choice to move. Terminal.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(&SessionReportBody { claude_session_id })
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            debug!(
                "agent_runtime: session report posted agent_id={agent_id} \
                 claude_session_id={claude_session_id}"
            );
        }
        Ok(resp) if resp.status() == 404 || resp.status() == 405 => {
            debug!(
                "agent_runtime: coord has no session-report route yet ({}) for \
                 agent_id={agent_id}",
                resp.status()
            );
        }
        Ok(resp) => warn!(
            "agent_runtime: session report agent_id={agent_id} \
             claude_session_id={claude_session_id} returned {}",
            resp.status()
        ),
        Err(e) => warn!("agent_runtime: session report agent_id={agent_id} failed: {e:#}"),
    }
}

/// The coord-side dispatch allocation a continuation's session should be
/// reported against: coord's `allocation.agent_id`, unless it is the very
/// allocation this runner already bound at allocate time (`own_agent_id`).
fn continuation_dispatch_allocation(
    payload: &GateContinuationPayload,
    own_agent_id: uuid::Uuid,
) -> Option<uuid::Uuid> {
    payload
        .allocation
        .as_ref()
        .map(|a| a.agent_id)
        .filter(|id| *id != own_agent_id)
}

/// Which terminal lifecycle POST the subprocess loop sends once it stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalReport {
    /// `POST /agents/:id/spawn-exited` — the child exited 0 on its own.
    SpawnExited,
    /// `POST /agents/:id/spawn-failed` in the loop's recorded phase — a
    /// non-zero exit, a pump or spawn failure, a trust-gate block, or an
    /// operator stop.
    SpawnFailed,
}

/// The terminal-report decision of the agent subprocess loop, kept pure so
/// every arm is unit-tested.
///
/// Only a clean exit (code 0) that was neither stopped nor blocked reports
/// `spawn-exited`; every other ending keeps the `spawn-failed` report it has
/// always sent. A stop or a block is checked first so that neither can ever be
/// reported as a clean exit, even if a later change let an exit code of 0
/// coexist with either.
fn terminal_report(
    final_exit_code: Option<i64>,
    stop_requested: bool,
    final_phase: SpawnPhase,
) -> TerminalReport {
    if stop_requested || final_phase == SpawnPhase::Blocked {
        return TerminalReport::SpawnFailed;
    }
    if final_exit_code == Some(0) {
        TerminalReport::SpawnExited
    } else {
        TerminalReport::SpawnFailed
    }
}

/// The `spawn-exited` body the subprocess loop sends, or `None` when it must
/// fall through to its unchanged `spawn-failed` report.
///
/// The whole decide-and-build step of the clean-exit arm, kept pure so the call
/// site is covered: the loop only spawns what this returns.
fn clean_exit_report(
    final_exit_code: Option<i64>,
    stop_requested: bool,
    final_phase: SpawnPhase,
    restarts: u32,
    push_ref: Option<&str>,
) -> Option<SpawnExitedBody> {
    if terminal_report(final_exit_code, stop_requested, final_phase) != TerminalReport::SpawnExited
    {
        return None;
    }
    Some(SpawnExitedBody {
        exit_code: 0,
        restarts,
        push_ref: push_ref.map(str::to_string),
    })
}

/// Body of `POST /agents/:id/spawn-exited`. `push_ref` is omitted, not sent as
/// `null`, when the spawn carried none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SpawnExitedBody {
    exit_code: i64,
    restarts: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    push_ref: Option<String>,
}

/// The credential a `spawn-exited` report presents.
///
/// `Debug` is hand-written so a JWT never reaches a log line.
#[derive(Clone, PartialEq, Eq)]
enum ExitReportCredential {
    /// The agent's own coord JWT. coord's reporter check
    /// (`credential_speaks_for_allocation`) accepts it when the JWT's
    /// `device_id` is one of the allocation's devices — which holds for the
    /// device this runner launched the agent on, whichever tenant binding is
    /// this device's default.
    Agent(String),
    /// The default binding's device JWT — verified only when that binding is
    /// one of the allocation's paired devices.
    Device,
}

impl std::fmt::Debug for ExitReportCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Agent(_) => f.write_str("Agent(<redacted>)"),
            Self::Device => f.write_str("Device"),
        }
    }
}

/// Prefer the agent's own token; fall back to the device token when the agent
/// token is empty, latched rejected by coord, or past the slot's expiry.
///
/// The red-main evidence reader ignores an exit row whose reporter is not
/// verified, so on a device whose DEFAULT binding is not the allocation's
/// paired device, a device-token report would leave the exit looking silent.
/// A token coord has rejected, or one past expiry, would fail the reporter
/// check outright, so the device token is the better of two imperfect choices.
/// `expired` comes from the slot's bookkeeping `exp`, which in a release build
/// is the JWT's own; a debug-build compression of it only moves the choice to
/// the device token, never to a dead bearer.
fn exit_report_credential(
    agent_token: &str,
    rejected: bool,
    expired: bool,
) -> ExitReportCredential {
    let token = agent_token.trim();
    if token.is_empty() || rejected || expired {
        ExitReportCredential::Device
    } else {
        ExitReportCredential::Agent(token.to_string())
    }
}

/// What one `spawn-exited` response means for the reporter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitReportResponse {
    Delivered,
    /// A transient refusal coord marked `retryable: true`: retry once.
    RetryOnce,
    /// `404`/`405` before any `spawn-exited` was delivered by this process: a
    /// coord predating the route. Logged once at info.
    RouteAbsent,
    /// `404` after a delivery in this process proved the route exists: the
    /// agent is unknown to coord. Logged at warn.
    UnknownAgent,
    Failed,
}

/// Classify a `spawn-exited` response. `route_seen` is whether this process has
/// already had one delivered, which is what separates an absent route from an
/// unknown agent — both answer `404`.
fn classify_exit_report_response(
    status: u16,
    retryable: bool,
    route_seen: bool,
) -> ExitReportResponse {
    match status {
        200..=299 => ExitReportResponse::Delivered,
        503 if retryable => ExitReportResponse::RetryOnce,
        404 if route_seen => ExitReportResponse::UnknownAgent,
        404 | 405 => ExitReportResponse::RouteAbsent,
        _ => ExitReportResponse::Failed,
    }
}

/// The delay before the single retry of a `retryable` 503.
const SPAWN_EXITED_RETRY_DELAY: Duration = Duration::from_secs(3);

/// Set once the first `404`/`405` from a coord without the `spawn-exited`
/// route has been logged, so an older coord costs one info line per process.
static SPAWN_EXITED_ROUTE_ABSENT_LOGGED: AtomicBool = AtomicBool::new(false);

/// Set once coord has accepted a `spawn-exited` in this process, so a later
/// `404` reads as an unknown agent rather than an absent route.
static SPAWN_EXITED_ROUTE_SEEN: AtomicBool = AtomicBool::new(false);

/// One `spawn-exited` request, carrying `credential`.
fn spawn_exited_request(
    client: &reqwest::Client,
    url: &str,
    credential: &ExitReportCredential,
) -> reqwest::RequestBuilder {
    match credential {
        ExitReportCredential::Agent(token) => {
            // coord-auth-exempt(agent-jwt): presents the per-agent coord JWT of
            // the agent whose exit this reports. coord's reporter check
            // (`credential_speaks_for_allocation`) accepts it when its
            // `device_id` is one of the allocation's devices, as this launching
            // device is; the default binding's device JWT matches only when that
            // binding is the allocation's device.
            client.post(url).bearer_auth(token)
        }
        ExitReportCredential::Device => {
            // coord-tenant-scope(session-noop): agent_id sits in the path; coord
            // resolves and persists the tenant from agent_id server-side, and
            // verifies the reporter as spawn-failed does; nothing to thread
            // from here. Terminal.
            crate::auth::attach_device_auth(client.post(url))
        }
    }
}

/// Tell coord that `agent_id`'s child exited cleanly (code 0).
///
/// Same client and 5 s timeout as [`report_spawn_complete`], best-effort: the
/// agent loop has already finished, so an undelivered report costs coord's
/// visibility, never work. A `503` coord marks `retryable` is retried once
/// after [`SPAWN_EXITED_RETRY_DELAY`]. A `404`/`405` from a coord that predates
/// the route is logged once at info and dropped; a `404` after this process
/// has had a report delivered means coord does not know the agent, and is
/// logged at warn.
async fn report_spawn_exited(
    agent_id: uuid::Uuid,
    body: SpawnExitedBody,
    credential: ExitReportCredential,
) {
    let Some(base) = connected_coord_base() else {
        return;
    };
    let Some(client) = crate::coord_http::coord_client() else {
        return;
    };
    let url = format!("{base}/agents/{agent_id}/spawn-exited");
    let credential_kind = match credential {
        ExitReportCredential::Agent(_) => "agent",
        ExitReportCredential::Device => "device",
    };
    for attempt in 0..2u8 {
        let resp = match spawn_exited_request(client, &url, &credential)
            .timeout(Duration::from_secs(5))
            .json(&body)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                warn!("agent_runtime: spawn-exited POST agent_id={agent_id} failed: {e:#}");
                return;
            }
        };
        let status = resp.status();
        let reply: Option<serde_json::Value> = if status.is_success() || status.as_u16() == 503 {
            resp.json::<serde_json::Value>().await.ok()
        } else {
            None
        };
        let retryable = reply
            .as_ref()
            .and_then(|v| v.get("retryable"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let route_seen = SPAWN_EXITED_ROUTE_SEEN.load(Ordering::Relaxed);
        match classify_exit_report_response(status.as_u16(), retryable, route_seen) {
            ExitReportResponse::Delivered => {
                SPAWN_EXITED_ROUTE_SEEN.store(true, Ordering::Relaxed);
                let verified = reply
                    .as_ref()
                    .and_then(|v| v.get("reporter_device_verified"))
                    .and_then(serde_json::Value::as_bool);
                if verified == Some(false) {
                    warn!(
                        "agent_runtime: spawn-exited for agent_id={agent_id} was recorded \
                         reporter_device_verified=false (credential={credential_kind}) — \
                         coord's red-main evidence ignores unverified rows, so this clean \
                         exit may still read as silent"
                    );
                } else {
                    info!(
                        "agent_runtime: spawn-exited posted agent_id={agent_id} restarts={} \
                         credential={credential_kind} reporter_device_verified={}",
                        body.restarts,
                        verified.map_or("unknown", |v| if v { "true" } else { "false" })
                    );
                }
                return;
            }
            ExitReportResponse::RetryOnce if attempt == 0 => {
                info!(
                    "agent_runtime: spawn-exited agent_id={agent_id} got a retryable 503; \
                     retrying once in {}s",
                    SPAWN_EXITED_RETRY_DELAY.as_secs()
                );
                tokio::time::sleep(SPAWN_EXITED_RETRY_DELAY).await;
            }
            ExitReportResponse::RouteAbsent => {
                if !SPAWN_EXITED_ROUTE_ABSENT_LOGGED.swap(true, Ordering::Relaxed) {
                    info!(
                        "agent_runtime: coord answered {status} to spawn-exited for \
                         agent_id={agent_id} — a coord predating the route, or an unknown \
                         agent; clean exits may not be reported to it (logged once)"
                    );
                }
                return;
            }
            ExitReportResponse::UnknownAgent => {
                warn!(
                    "agent_runtime: coord answered 404 to spawn-exited for agent_id={agent_id} \
                     although the route answered earlier in this process — coord does not \
                     know this agent"
                );
                return;
            }
            ExitReportResponse::RetryOnce | ExitReportResponse::Failed => {
                warn!(
                    "agent_runtime: spawn-exited POST agent_id={agent_id} returned {status} \
                     (attempt {})",
                    attempt + 1
                );
                return;
            }
        }
    }
}

/// Returns `true` only when coord answered `409 {"error":"superseded"}`: it had
/// already read this launch as not started, superseded it and revoked its
/// tokens ([`spawn_complete_superseded`]). The coord-launch caller then stops
/// the agent ([`note_launch_superseded`]); the gate-continuation callers have
/// no launch ledger row and ignore it.
async fn report_spawn_complete(
    agent_id: uuid::Uuid,
    pid: Option<i64>,
    note: Option<&str>,
    push_ref: Option<&str>,
) -> bool {
    let Some(base) = connected_coord_base() else {
        return false;
    };
    let (phase, pr_context) = if spawn_outcome_enrichment_enabled() {
        (
            Some(SpawnPhase::Launched),
            SpawnPrContext::from_push_ref(push_ref),
        )
    } else {
        (None, SpawnPrContext::default())
    };
    let body = SpawnCompleteBody {
        pid,
        note: note.map(|s| s.to_string()),
        phase,
        pr_context,
    };
    let url = format!("{base}/agents/{agent_id}/spawn-complete");
    let Some(client) = crate::coord_http::coord_client() else {
        return false;
    };
    // coord-tenant-scope(session-noop): agent_id is a parameter; spawn-complete only flips agent_worktrees.status by agent_id, persists no tenant and takes no auth extractor. Nothing to thread. Terminal.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            info!("agent_runtime: spawn-complete posted agent_id={agent_id}");
            false
        }
        Ok(resp) => {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            warn!("agent_runtime: spawn-complete POST agent_id={agent_id} returned {status}");
            spawn_complete_superseded(status.as_u16(), &body)
        }
        Err(e) => {
            warn!("agent_runtime: spawn-complete POST agent_id={agent_id} failed: {e:#}");
            false
        }
    }
}

/// Is this `spawn-complete` answer coord's supersession of the launch —
/// exactly `409` with `{"error":"superseded"}`? Any other 409 (or body) is not.
fn spawn_complete_superseded(status: u16, body: &str) -> bool {
    status == 409
        && serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .is_some_and(|v| v.get("error").and_then(|e| e.as_str()) == Some("superseded"))
}

/// What a terminal continuation's stall reports: `(silent, pid, facts)` for
/// [`report_spawn_stalled`]. `silent` is how long the PTY has been
/// output-QUIET, never how long the runner waited — a pane chattering at the
/// ceiling waited 300 s and was silent for a moment; the wait rides in the
/// facts as `waited`.
fn terminal_stall_report(
    stalled: &StalledEvidence,
    close: StallCloseOutcome,
) -> (
    Duration,
    Option<i64>,
    crate::claude_session::spawn_preconditions::TerminalStallFacts,
) {
    (
        stalled.quiet_for,
        stalled.pid,
        crate::claude_session::spawn_preconditions::TerminalStallFacts {
            transcript_location_known: stalled.transcript_location_known(),
            waited: stalled.waited,
            stall_kind: stalled.kind,
            close_outcome: close,
        },
    )
}

/// The body [`report_spawn_stalled`] logs and posts (pure, so its fields are
/// unit-tested).
fn spawn_stalled_body(
    preconditions: &SpawnPreconditions,
    silent: Duration,
    pid: Option<i64>,
    terminal: Option<crate::claude_session::spawn_preconditions::TerminalStallFacts>,
) -> SpawnStalledBody {
    SpawnStalledBody::new(preconditions, silent, pid).with_terminal_facts(terminal)
}

/// Report a spawn that did not start inside the bounded window — a headless
/// child that produced **no output at all**, or a terminal continuation alive
/// with no transcript — carrying the cwd, the account config dir, the
/// preconditions and, for a multi-repo launch, every `--add-dir` sibling's
/// trust readings.
///
/// Phase 1 of `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`. Two
/// deliberate properties:
///
/// * **The report itself does not act.** No kill, no signal, no restart, no
///   change to the child. `pane_closed` states what the CALLER already did: a
///   gate continuation whose transcript was known-absent has had its pane
///   closed by the runner (plan
///   `2026-11-27-runner-spawned-continuations-park-on-claude-code-worktree-trust-prompt`,
///   Phase 2), and the log line says so rather than claiming the child is
///   untouched; `close_outcome` names the other arms (report-only, a failed
///   close on a pane still held, a close whose task never returned).
/// * **`silent` is output-quiet time, never the wait.** The headless child was
///   silent for its whole window; a terminal stall passes `quiet_for` and the
///   wait rides separately as `waited_secs`, so a pane still chattering at the
///   ceiling never claims a 300 s silence.
/// * **The `warn!` is the deliverable, not the POST.** A local structured log
///   line answers the question on any box, including one with no coord. The POST
///   is best-effort on top: coord may not have learned this route yet, so a
///   `404`/`405` is debug-level — a route that does not exist is not a fault
///   here, and must not read as one.
///
/// Gated by [`spawn_outcome_enrichment_enabled`] for the POST only, matching the
/// clean-revert idiom the other two lifecycle reporters use.
async fn report_spawn_stalled(
    agent_id: uuid::Uuid,
    preconditions: &SpawnPreconditions,
    silent: Duration,
    pid: Option<i64>,
    terminal: Option<crate::claude_session::spawn_preconditions::TerminalStallFacts>,
) {
    let body = spawn_stalled_body(preconditions, silent, pid, terminal);
    let action = match terminal.map(|t| t.close_outcome) {
        Some(StallCloseOutcome::Closed | StallCloseOutcome::ClosedStartedAcross) => {
            "the runner closed its never-started pane (no transcript where the pinned account \
             writes it, and no output for the quiet period)"
        }
        Some(StallCloseOutcome::UnknownHeld) => {
            "the runner's close of the pane did not complete and its child may still run; the \
             anchor and claim are held and no spawned/spawn_failed outcome is posted"
        }
        Some(StallCloseOutcome::UnknownGone) => {
            "the runner's close of the pane did not complete and its child is gone; reported \
             spawn_failed"
        }
        Some(StallCloseOutcome::FailedPaneHeld) => {
            "the runner's close of the pane failed; the pane is still running"
        }
        _ => "reported only, the child is untouched",
    };
    warn!(
        agent_id = %agent_id,
        silent_secs = body.silent_secs,
        pid = ?pid,
        cwd = %body.preconditions.cwd,
        project_key = body.preconditions.project_key.as_deref().unwrap_or("<underivable>"),
        account_config_dir = body.preconditions.account_config_dir.as_deref().unwrap_or("<ambient>"),
        config_dir_source = %body.preconditions.config_dir_source,
        trust = body.preconditions.trust.label(),
        trust_detail = ?body.preconditions.trust,
        explicit_trust = body
            .preconditions
            .explicit_trust
            .as_ref()
            .map_or("<not a linked worktree>", |e| e.verdict.label()),
        explicit_trust_detail = ?body.preconditions.explicit_trust,
        add_dir_trust = ?body.preconditions.add_dir_trust,
        pane_closed = ?body.pane_closed,
        transcript_location_known = ?body.transcript_location_known,
        waited_secs = ?body.waited_secs,
        stall_kind = ?body.stall_kind,
        close_outcome = ?body.close_outcome,
        credential = ?body.preconditions.credential,
        action,
        "agent_runtime: spawn_stalled — the child has not started inside the window"
    );

    if !spawn_outcome_enrichment_enabled() {
        return;
    }
    let Some(base) = connected_coord_base() else {
        return;
    };
    let url = format!("{base}/agents/{agent_id}/spawn-stalled");
    let Some(client) = crate::coord_http::coord_client() else {
        return;
    };
    // coord-tenant-scope(session-noop): agent_id is the fn's first parameter and
    // sits in the path; like its `spawn-complete` / `spawn-failed` siblings this
    // route keys the row by agent_id and persists no tenant, so there is nothing
    // for a credential choice to move. Terminal.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            debug!("agent_runtime: spawn-stalled posted agent_id={agent_id}");
        }
        Ok(resp) if resp.status() == 404 || resp.status() == 405 => {
            debug!(
                "agent_runtime: coord has no spawn-stalled route yet ({}); the local \
                 warn! above is the record",
                resp.status()
            );
        }
        Ok(resp) => {
            warn!(
                "agent_runtime: spawn-stalled POST agent_id={agent_id} returned {}",
                resp.status()
            );
        }
        Err(e) => warn!("agent_runtime: spawn-stalled POST agent_id={agent_id} failed: {e:#}"),
    }
}

/// Report a spawn REFUSED by the trust gate, with the full derivation attached.
///
/// Phase 2 of `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions`. Same
/// two properties as [`report_spawn_stalled`], for the same reasons:
///
/// * **The `warn!` is the deliverable, not the POST.** The derivation must be
///   readable on a box with no coord — a security control's audit trail cannot
///   depend on the network.
/// * The POST is best-effort. coord may not have learned this route, so a
///   `404`/`405` is debug-level.
///
/// Called IN ADDITION to `report_spawn_failed`, not instead of it: the existing
/// lifecycle contract says a spawn that did not start posts `spawn-failed`, and
/// silently changing which status a refusal produces would make it invisible to
/// every shipped reader.
async fn report_spawn_blocked(agent_id: uuid::Uuid, blocked: &SpawnBlocked) {
    let body = SpawnBlockedBody {
        phase: "spawn_blocked",
        reason: blocked.refusal.clone(),
        gate: blocked.report.clone(),
    };
    warn!(
        agent_id = %agent_id,
        cwd = %body.gate.cwd,
        project_key = body.gate.project_key.as_deref().unwrap_or("<underivable>"),
        parent_repo = body.gate.parent_repo.as_deref().unwrap_or("<none>"),
        account_config_file = body.gate.account_config_file.as_deref().unwrap_or("<none>"),
        decision = body.gate.decision.label(),
        rule = body.gate.decision.rule(),
        dial = ?body.gate.dial,
        posture = ?body.gate.posture,
        derivation = %body.gate.conjuncts.derivation(),
        "agent_runtime: spawn_blocked — workspace trust could not be DERIVED for this target \
         and the tenant's autonomy dial forbids minting it; no child was started and no trust \
         was written"
    );

    if !spawn_outcome_enrichment_enabled() {
        return;
    }
    let Some(base) = connected_coord_base() else {
        return;
    };
    let url = format!("{base}/agents/{agent_id}/spawn-blocked");
    let Some(client) = crate::coord_http::coord_client() else {
        return;
    };
    // coord-tenant-scope(session-noop): `agent_id` is the fn's first parameter
    // and sits in the path; like its `spawn-complete` / `spawn-failed` /
    // `spawn-stalled` siblings this route keys the row by agent_id and persists
    // no tenant, so there is nothing for a credential choice to move. Terminal.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(&body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            debug!("agent_runtime: spawn-blocked posted agent_id={agent_id}");
        }
        Ok(resp) if resp.status() == 404 || resp.status() == 405 => {
            debug!(
                "agent_runtime: coord has no spawn-blocked route yet ({}); the local warn! \
                 above is the record",
                resp.status()
            );
        }
        Ok(resp) => {
            warn!(
                "agent_runtime: spawn-blocked POST agent_id={agent_id} returned {}",
                resp.status()
            );
        }
        Err(e) => warn!("agent_runtime: spawn-blocked POST agent_id={agent_id} failed: {e:#}"),
    }
}

/// Post the typed `spawn_blocked` status when `e` carries one. Returns the
/// reason a caller should hand to `report_spawn_failed` — the gate's own typed
/// refusal when it blocked, and the ordinary `spawn failure: …` text otherwise.
///
/// One helper because there are two spawn funnels and a refusal must be reported
/// identically from both; a per-call-site `downcast_ref` is exactly the kind of
/// literal that drifts.
async fn classify_spawn_error(agent_id: uuid::Uuid, e: &anyhow::Error) -> (String, SpawnPhase) {
    match e.downcast_ref::<SpawnBlocked>() {
        Some(blocked) => {
            report_spawn_blocked(agent_id, blocked).await;
            (blocked.refusal.clone(), SpawnPhase::Blocked)
        }
        None => (format!("spawn failure: {e}"), SpawnPhase::Exited),
    }
}

async fn report_spawn_failed(
    agent_id: uuid::Uuid,
    reason: &str,
    exit_code: Option<i64>,
    restarts_attempted: u32,
    push_ref: Option<&str>,
) {
    report_spawn_failed_in_phase(
        agent_id,
        reason,
        exit_code,
        restarts_attempted,
        push_ref,
        SpawnPhase::Exited,
    )
    .await
}

/// [`report_spawn_failed`] with the lifecycle `phase` stated rather than
/// assumed.
///
/// The default arm assumes [`SpawnPhase::Exited`], which is true for every
/// caller that had a child. A trust-gate refusal never started one, and
/// reporting it as `exited` would tell coord a process ran and stopped — so that
/// one call site says [`SpawnPhase::Blocked`] instead.
///
/// One live attempt; a report that does not reach coord is spooled to the
/// session outbox for the `CoordSync` drain to replay (see
/// [`settle_spawn_failed_report`]), so a transient outage no longer leaves
/// coord counting the allocation in flight until its horizon.
async fn report_spawn_failed_in_phase(
    agent_id: uuid::Uuid,
    reason: &str,
    exit_code: Option<i64>,
    restarts_attempted: u32,
    push_ref: Option<&str>,
    spawn_phase: SpawnPhase,
) {
    let body = spawn_failed_body(reason, exit_code, restarts_attempted, push_ref, spawn_phase);
    let spool = crate::session::closeout_spool::global();
    settle_spawn_failed_report(
        agent_id,
        &body,
        1,
        launch_deferral_retry_delay,
        || post_spawn_failed(agent_id, &body),
        spool.as_deref(),
    )
    .await;
}

/// What one `spawn-failed` POST attempt achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnReportOutcome {
    /// coord accepted it (2xx).
    Delivered,
    /// coord answered with a client error (4xx): re-sending the same body
    /// cannot succeed, so it is not retried.
    Rejected,
    /// Nothing reached coord or coord failed transiently: no connected base,
    /// no HTTP client, a transport error, or a 5xx.
    Undelivered,
}

/// The `spawn-failed` request body — built once per report, so every live
/// attempt and the spooled replay send the same bytes.
fn spawn_failed_body(
    reason: &str,
    exit_code: Option<i64>,
    restarts_attempted: u32,
    push_ref: Option<&str>,
    spawn_phase: SpawnPhase,
) -> SpawnFailedBody {
    let (phase, pr_context) = if spawn_outcome_enrichment_enabled() {
        (Some(spawn_phase), SpawnPrContext::from_push_ref(push_ref))
    } else {
        (None, SpawnPrContext::default())
    };
    SpawnFailedBody {
        reason: reason.to_string(),
        exit_code,
        restarts_attempted: Some(restarts_attempted),
        phase,
        pr_context,
    }
}

/// One `spawn-failed` POST. Every non-delivery is logged at warn, including the
/// two arms that used to return silently (no coord base, no client).
async fn post_spawn_failed(agent_id: uuid::Uuid, body: &SpawnFailedBody) -> SpawnReportOutcome {
    let reason = body.reason.as_str();
    let Some(base) = connected_coord_base() else {
        warn!(
            "agent_runtime: spawn-failed NOT posted agent_id={agent_id} — no connected coord \
             base; reason={reason}"
        );
        return SpawnReportOutcome::Undelivered;
    };
    let url = format!("{base}/agents/{agent_id}/spawn-failed");
    let Some(client) = crate::coord_http::coord_client() else {
        warn!(
            "agent_runtime: spawn-failed NOT posted agent_id={agent_id} — no coord HTTP client; \
             reason={reason}"
        );
        return SpawnReportOutcome::Undelivered;
    };
    // coord-tenant-scope(session-noop): agent_id is a parameter; spawn-failed persists no tenant. Nothing to thread. Terminal.
    // Credential: the runner sends attach_device_auth, i.e. the DEFAULT binding's device JWT — the agent token in
    // LaunchPayload.jwt is not used on this path. coord (agents_spawn.rs post_spawn_failed / spawn_failed_for_reporter)
    // never 401s; it decides whether the reporter is VERIFIED (spawn_admission::reporter_owns_allocation: a PAIRED device
    // token naming one of the allocation's devices, or the agent's own token). A verified report sets status=abandoned
    // (and, for a `deferred_load:` reason, retires the dedup marker); an unverified one only abandons an allocation still
    // `allocated`, never an `active` session, and still answers 200. So a credential change that stops this JWT being a
    // paired token for the allocation's device silently downgrades the report. Any 4xx (e.g. coord's 404 for an unknown
    // agent) is classed Rejected below and not retried.
    match crate::auth::attach_device_auth(client.post(&url))
        .timeout(Duration::from_secs(5))
        .json(body)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            warn!("agent_runtime: spawn-failed posted agent_id={agent_id} reason={reason}");
            SpawnReportOutcome::Delivered
        }
        Ok(resp) => {
            let status = resp.status();
            warn!("agent_runtime: spawn-failed POST agent_id={agent_id} returned {status}");
            if status.is_client_error() {
                SpawnReportOutcome::Rejected
            } else {
                SpawnReportOutcome::Undelivered
            }
        }
        Err(e) => {
            // The FULL source chain, tagged by the one runner classifier
            // (`outbound_net::failure_kind`): `[timeout]` (reqwest's timer OR
            // an OS connect timeout in the chain), `[connect]`, `[dns]`,
            // `[tls]`, `[body]` or `[other]`:
            // reqwest's own Display is only "error sending request for url
            // (…)", which on 2026-11-14 hid whether 296 failures on spaceship
            // were timeouts (plan
            // `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
            // Phase 6 step 1).
            warn!(
                "agent_runtime: spawn-failed POST agent_id={agent_id} failed: {}",
                crate::session::coord_sync::transport_error(&e)
            );
            SpawnReportOutcome::Undelivered
        }
    }
}

/// Maximum POST attempts for a launch's `deferred_load:` report. Bounded on
/// purpose: an unreported deferral leaves coord counting the allocation as
/// in-flight until its own horizon, but an unbounded retry would park a task
/// per deferred launch on a box that is, by definition, already loaded.
const LAUNCH_DEFERRAL_REPORT_ATTEMPTS: u32 = 3;

/// Backoff before retry `attempt + 1` (0-based `attempt` that just failed):
/// 2s, then 4s.
fn launch_deferral_retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(2u64 << attempt.min(4))
}

/// Whether a report with this outcome should be re-sent.
fn launch_deferral_should_retry(outcome: SpawnReportOutcome) -> bool {
    outcome == SpawnReportOutcome::Undelivered
}

/// Report a load-deferred launch to coord, with a bounded retry, spooling it
/// durably when every attempt is undelivered. Phase `blocked`: the launch was
/// refused before any child existed.
async fn report_launch_deferral(agent_id: uuid::Uuid, reason: &str) {
    let body = spawn_failed_body(reason, None, 0, None, SpawnPhase::Blocked);
    let spool = crate::session::closeout_spool::global();
    settle_spawn_failed_report(
        agent_id,
        &body,
        LAUNCH_DEFERRAL_REPORT_ATTEMPTS,
        launch_deferral_retry_delay,
        || post_spawn_failed(agent_id, &body),
        spool.as_deref(),
    )
    .await;
}

/// What finally became of one `spawn-failed` report.
#[derive(Debug, Clone)]
enum ReportSettlement {
    /// coord took it (2xx).
    Delivered,
    /// coord refused it (4xx) — its verdict; never spooled.
    Rejected,
    /// Undelivered after every live attempt, and written to the session outbox
    /// for the `CoordSync` drain to replay.
    Spooled(crate::session::closeout_spool::Spooled),
    /// Undelivered and NOT durably kept: no spool is installed (a headless
    /// harness) or the outbox write failed. Logged at warn as lost.
    Lost,
}

/// Post one report up to `attempts` times (retrying only the undelivered
/// class, with `retry_delay` between attempts), then settle it: a report still
/// UNDELIVERED is spooled to the session outbox ([`crate::session::spawn_report_spool`])
/// so the `CoordSync` drain replays it under the device credential. A 4xx is
/// coord's verdict and stays one — it is never spooled.
///
/// Plan `2026-11-14-coord-spawn-admission-uses-the-runners-own-launch-ceiling`
/// Phase 6 (D6): before this, a deferral undelivered after its 3 attempts was
/// logged and dropped, and coord counted the allocation in flight for 7200 s.
async fn settle_spawn_failed_report<P, Fut>(
    agent_id: uuid::Uuid,
    body: &SpawnFailedBody,
    attempts: u32,
    retry_delay: fn(u32) -> Duration,
    mut post: P,
    spool: Option<&crate::session::closeout_spool::CloseoutSpool>,
) -> ReportSettlement
where
    P: FnMut() -> Fut,
    Fut: std::future::Future<Output = SpawnReportOutcome>,
{
    let mut outcome = SpawnReportOutcome::Undelivered;
    for attempt in 0..attempts {
        outcome = post().await;
        if !launch_deferral_should_retry(outcome) {
            break;
        }
        if attempt + 1 < attempts {
            tokio::time::sleep(retry_delay(attempt)).await;
        }
    }
    match outcome {
        SpawnReportOutcome::Delivered => ReportSettlement::Delivered,
        SpawnReportOutcome::Rejected => ReportSettlement::Rejected,
        SpawnReportOutcome::Undelivered => {
            spool_undelivered_report(agent_id, body, attempts, spool)
        }
    }
}

/// The undelivered arm of [`settle_spawn_failed_report`].
fn spool_undelivered_report(
    agent_id: uuid::Uuid,
    body: &SpawnFailedBody,
    attempts: u32,
    spool: Option<&crate::session::closeout_spool::CloseoutSpool>,
) -> ReportSettlement {
    let reason = body.reason.as_str();
    let Some(spool) = spool else {
        warn!(
            "agent_runtime: spawn-failed for agent_id={agent_id} NOT delivered after {attempts} \
             attempt(s) and NO durable spool is installed — LOST; coord keeps counting the \
             allocation in-flight until its own horizon; reason={reason}"
        );
        return ReportSettlement::Lost;
    };
    let written = serde_json::to_value(body)
        .map_err(std::io::Error::other)
        .and_then(|json| {
            crate::session::spawn_report_spool::spool_spawn_failed(spool, agent_id, &json)
        });
    match written {
        Ok(spooled) => {
            warn!(
                "agent_runtime: spawn-failed for agent_id={agent_id} NOT delivered after \
                 {attempts} attempt(s) — spooled to the session outbox (lane {}, seq {}); the \
                 coord drain replays it; reason={reason}",
                spooled.session_id, spooled.seq
            );
            ReportSettlement::Spooled(spooled)
        }
        Err(e) => {
            warn!(
                "agent_runtime: spawn-failed for agent_id={agent_id} NOT delivered after \
                 {attempts} attempt(s) and the outbox spool FAILED ({e}) — LOST; coord keeps \
                 counting the allocation in-flight until its own horizon; reason={reason}"
            );
            ReportSettlement::Lost
        }
    }
}

// =============================================================================
// Tests
// =============================================================================

#[cfg(test)]
mod tests;

/// Plan `2026-09-13-drained-runner-never-reaches-idle`, Phase 3: the claim
/// error arm honours the device drain.
#[cfg(test)]
mod drain_claim_tests;

/// Plan `2026-09-13-drained-runner-never-reaches-idle`, review round 1: a coord
/// launch deferred by the drain is held and released, never reported failed,
/// and a replayed delivery cannot start a second copy.
#[cfg(test)]
mod launch_hold_tests;

/// Review N1/H2 wiring: `spawn_claude_child` refuses while the model gateway is
/// unresolved (a reset settings file with the sticky marker present). Goes red
/// if the `spawn_refusal` check is removed from the spawn path.
#[cfg(test)]
mod gateway_spawn_refusal_tests;

/// Plan `2026-11-13-spawn-refused-tree-followups` Phase 2: the headless
/// continuation's gateway refusal, driven end to end through the remover.
#[cfg(test)]
mod headless_refusal_tests;
#[cfg(test)]
mod pre_claim_readiness_tests;

/// Plan `2027-01-01-a-stopping-runner-reports-living-gate-continuations-as-ended`:
/// what a stopping runner keeps, reports and no longer starts.
#[cfg(test)]
mod stopping_tests;

/// Plan `2026-11-26-runner-provisioned-subagent-definitions-dirty-every-tree-they-are-written-into`
/// Phase 1: the subagent-definitions pass excludes what it writes from
/// `git status`, in a file of its own so an arming proof can isolate it.
#[cfg(test)]
mod agent_defs_exclude_tests;

/// Plan `2026-11-08-a-spawn-refused-after-its-worktree-allocation-leaves-the-tree-on-disk`
/// Phase 3: what the gate-continuation and coord-launch doors hand the remover.
#[cfg(test)]
mod unspawned_door_tests;

// The `agent_runtime` half of plan
// `2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume`
// Phase 2: the outcome post's wiring to the durable store, driven through the
// [`OutcomeDoor`] seam against the shared raw-TCP fake coord.
#[cfg(test)]
mod outcome_wiring_tests;

// Arming tests for plan
// 2026-10-29-a-gate-continuation-spawned-through-a-claim-error-never-records-its-consume,
// Phase 2. Each enters where the population enters — the claim post a
// delivered continuation makes, and the work-outcome fallback an ended
// continuation fires — against a raw-TCP coord configured the way production
// finds one (`COORD_HTTP_URL`). Written so they compile against the pre-change
// runtime too.
#[cfg(test)]
mod continuation_consume_arming;

/// Plan `2026-11-05-a-spawn-takes-its-own-account-pick-not-the-shared-resolved-dir`
/// Phase 2: the account seam `spawn_claude_child` (and the terminal spawn
/// paths) take their account from.
#[cfg(test)]
mod spawn_account_tests;
