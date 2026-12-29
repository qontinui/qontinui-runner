//! Approach-D Conductor/Engine — Phase 6 coord-gated phase boundaries + the
//! Digital-Twin `DriftVerdict` verify.
//!
//! Contract refs: `D:/qontinui-root/qontinui-dev-notes/plans/2026-06-13-terminal-orchestration-handoff-contract.md`
//! §6 (coord durable checkpoints).
//!
//! ## What Phase 6 adds
//!
//! Earlier phases drive the subtask DAG purely off the durable ledger. Phase 6
//! lets a subtask's dispatch be GATED on an **observable external condition**
//! that coord already watches first-class (CI is green, a PR is merged, a deploy
//! is healthy), and lets a VERIFY subtask surface the Digital-Twin `DriftVerdict`.
//!
//! The control surface is the `expected_output` string a planner/elaborator
//! wrote on the subtask. [`classify_gate`] is a PURE function mapping that string
//! to an optional [`GatePredicateSpec`]; when it matches, the reconciler registers
//! a coord gate (via [`CoordGateClient`]) and HOLDS the subtask `Submitted` —
//! annotated as blocked-on-gate via the durable `gate_id`/`gate_status` columns —
//! until the gate clears (dispatch) or fails (fail the subtask). The gate ROW is
//! the durable record, so a restart re-attaches by re-reading the columns; no
//! re-registration.
//!
//! ## Coord client reuse (no hand-rolled auth)
//!
//! [`LiveCoordGateClient`] reuses [`crate::coord_mcp`] for EVERY coord call:
//! - register → `POST <coord>/mcp` JSON-RPC `tools/call coord_register_gate`
//!   authenticated with the runner's live **device** JWT (the same EdDSA token
//!   the coord `/mcp` relay presents). The device-authed `coord_register_gate`
//!   tool resolves the tenant + `registered_by` server-side from the JWT claims —
//!   we NEVER pass a tenant.
//! - poll → `POST <coord>/mcp` JSON-RPC `tools/call coord_gate_inspect` with the
//!   gate's own id — the SAME door, credential and tenant resolution as the
//!   register above. Anything but a verdict coord sent and this build
//!   understands is a TYPED [`CoordGateError`] the reconciler records on the
//!   subtask, so a failing poll is visible per-subtask instead of being written
//!   back as a coord verdict of `open`.
//!
//!   It used to scan `GET <coord>/coord/gates?limit=500` and match `gate_id`
//!   client-side. Three things were wrong with that at once, and the by-id read
//!   closes all three: the route rides coord's `TenantId` extractor, which
//!   resolves only an operator Cognito context and answers a DEVICE JWT `403
//!   tenant_not_resolved` (`api/gate_routes.rs`, which is why
//!   `GET /coord/agent-gates` exists); its body is a `{gates, …}` ENVELOPE, not
//!   the bare array the scan indexed, so a 200 matched nothing; and a gate past
//!   the 500-row cap read as "not listed yet" either way.
//! - drift verdict → `POST <coord>/mcp` JSON-RPC `tools/call <twin tool>`, one of
//!   the tools whose answer carries a drift class ([`drift_subspace_tool`]). We
//!   read class, coverage and age ([`interpret_drift_payload`]); an answer that
//!   settles nothing is a typed error here too, neither drift nor its absence.
//!
//! Every live call is best-effort with short timeouts: coord may be unreachable,
//! and a coord outage must never crash or wedge a run (contract §6 — coord is a
//! durable checkpoint, not a hard dependency).

use async_trait::async_trait;
use serde_json::json;
use std::time::Duration;
use tracing::{info, warn};

// ============================================================================
// Gate predicate spec (the classifier's output — a runner-local shape that maps
// 1:1 onto coord's `GatePredicate` JSON `{kind, ...}`)
// ============================================================================

/// The kinds of observable external condition a subtask's `expected_output` can
/// gate dispatch on. Mirrors the relevant subset of coord's `gates::GatePredicate`
/// (`ci_green` / `pr_merged` / `deploy_healthy`). DriftVerdict is NOT here — it is
/// a verify-phase READ ([`DriftClass`]), not a dispatch gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatePredicateSpec {
    /// Gate clears when CI is green for `head_sha` on `repo`. Maps to coord
    /// `{"kind":"ci_green","repo":..,"head_sha":..}`.
    CiGreen { repo: String, head_sha: String },
    /// Gate clears when `pr_number` is merged on `repo`. Maps to coord
    /// `{"kind":"pr_merged","repo":..,"pr_number":..}`.
    PrMerged { repo: String, pr_number: i64 },
    /// Gate clears when `service` is healthy AND serving `expected_rev`. Maps to
    /// coord `{"kind":"deploy_healthy","service":..,"expected_rev":..}`.
    DeployHealthy {
        service: String,
        expected_rev: String,
    },
}

impl GatePredicateSpec {
    /// The coord `GatePredicate` JSON (`#[serde(tag="kind", rename_all="snake_case")]`)
    /// this spec maps to — the exact `predicate` argument `coord_register_gate`
    /// expects. The runner does NOT depend on the coord crate, so the predicate
    /// is built as untyped JSON here (coord re-validates it on register).
    ///
    /// `repo`/`resource_key` anchoring: coord's `register_gate_core` requires
    /// EXACTLY ONE anchor — `(claim_kind+resource_key)` or `(plan_id+phase_name)`.
    /// A conductor gate has neither a plan row nor a coord claim, so we anchor it
    /// on a `file_glob`-style claim whose `resource_key` is a synthetic, unique
    /// run/task key (it pins the gate to this subtask without colliding with any
    /// real claim). See [`Self::anchor_resource_key`].
    pub fn predicate_json(&self) -> serde_json::Value {
        match self {
            GatePredicateSpec::CiGreen { repo, head_sha } => json!({
                "kind": "ci_green",
                "repo": repo,
                "head_sha": head_sha,
            }),
            GatePredicateSpec::PrMerged { repo, pr_number } => json!({
                "kind": "pr_merged",
                "repo": repo,
                // coord's PrMerged.pr_number is i32; classify caps to i32 range.
                "pr_number": *pr_number,
            }),
            GatePredicateSpec::DeployHealthy {
                service,
                expected_rev,
            } => json!({
                "kind": "deploy_healthy",
                "service": service,
                "expected_rev": expected_rev,
            }),
        }
    }

    /// A short, stable label for logs.
    pub fn kind_label(&self) -> &'static str {
        match self {
            GatePredicateSpec::CiGreen { .. } => "ci_green",
            GatePredicateSpec::PrMerged { .. } => "pr_merged",
            GatePredicateSpec::DeployHealthy { .. } => "deploy_healthy",
        }
    }
}

/// The synthetic claim anchor `resource_key` for a conductor gate. Unique per
/// `(run_id, task_id)` so coord pins the gate to exactly this subtask and a
/// re-register (idempotent retry) maps to the same anchor.
pub fn anchor_resource_key(run_id: uuid::Uuid, task_id: &str) -> String {
    format!("orchestration:{run_id}:{task_id}")
}

/// The coord claim kind a conductor gate anchors on. `file_glob` is a real coord
/// claim kind, and our synthetic `resource_key` namespace (`orchestration:…`)
/// cannot collide with a repo file-glob, so the anchor is well-formed without
/// inventing a new coord claim kind.
pub const GATE_CLAIM_KIND: &str = "file_glob";

// ============================================================================
// Gate status (coord verdict, normalized) + drift class
// ============================================================================

/// A coord gate's verdict as the reconciler treats it. There is no `Unknown`
/// variant: EVERY way of not getting a verdict the runner understands — no
/// credential, a dead transport, a non-2xx, a missing `verdict` field, a token
/// coord added that this build does not know — is a typed [`CoordGateError`]
/// instead, so it is recorded on the row, retried, and counted toward the stall
/// fingerprint.
///
/// The variant was deleted rather than narrowed because `Unknown` persisted as
/// `gate_status = "open"` — a coord verdict coord never gave — and an `open`
/// row is EXCLUDED from the fingerprint as legitimate waiting, so every path
/// that reached `Unknown` produced a subtask that waited forever with nothing
/// surfaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateStatus {
    /// Gate is registered and its condition has not yet been met → stay blocked.
    Open,
    /// Gate's condition is met → unblock + dispatch.
    Cleared,
    /// The gate will never clear — its condition failed terminally (CI red, PR
    /// closed-unmerged), or the gate itself was `withdrawn` / found
    /// `misconfigured` → fail the subtask. All three are the same fact for the
    /// reconciler: this subtask's external pre-condition can no longer be
    /// established, so waiting on it is waiting forever.
    Failed,
}

impl GateStatus {
    /// Parse coord's `verdict` token. Coord's own vocabulary is
    /// `open | cleared | failed | misconfigured | withdrawn` (the validated set
    /// in `list_gates_core`'s verdict filter); anything else is a token this
    /// build does not understand, which is NOT a verdict and must not be
    /// guessed at.
    pub fn from_verdict(s: &str) -> Result<GateStatus, CoordGateError> {
        match s.trim().to_ascii_lowercase().as_str() {
            "open" => Ok(GateStatus::Open),
            "cleared" => Ok(GateStatus::Cleared),
            "failed" | "withdrawn" | "misconfigured" => Ok(GateStatus::Failed),
            other => Err(CoordGateError::Failed(format!(
                "coord_gate: unrecognised gate verdict {other:?} — refusing to guess \
                 (an unknown verdict is not `open`)"
            ))),
        }
    }

    /// The durable `gate_status` column token to persist.
    pub fn as_column(self) -> &'static str {
        match self {
            GateStatus::Open => "open",
            GateStatus::Cleared => "cleared",
            GateStatus::Failed => "failed",
        }
    }
}

/// The durable `orchestration.subtasks.gate_status` token for a subtask the
/// runner could not register or poll a gate for because it cannot reach coord
/// at all — no device credential (unpaired runner) or the transport failed
/// before coord answered. It is NOT a coord verdict (coord never says it), so
/// it is a separate constant rather than a [`GateStatus`] variant: the column
/// records the runner-side block, the reconciler retries the call every tick,
/// and the row counts toward the run's stall fingerprint (contract §3.5's
/// exclusion covers a gate coord is genuinely holding open, not one the runner
/// cannot even ask about). It means "blocked: coord unreachable".
pub const GATE_STATUS_COORD_UNREACHABLE: &str = "coord_unreachable";

/// The durable `orchestration.subtasks.gate_status` token for a subtask whose
/// call REACHED coord and brought no answer about the row — a refused or failed
/// tool, a malformed payload, a drift answer that settles nothing
/// ([`interpret_drift_payload`]).
/// Coord is reachable, so [`GATE_STATUS_COORD_UNREACHABLE`] would be a lie (it
/// points an operator at pairing); but the runner has no answer about this row
/// either, so it is NOT the legitimate "coord is holding this gate open" wait.
/// The reconciler therefore treats the two tokens alike — retried every tick,
/// not counted as progress, and INCLUDED in the stall fingerprint — with one
/// exception: a drift verify that gets THIS one is asked about again after a
/// pause, fails by itself when it keeps getting it (`verdict_overdue` in the
/// conductor) and is left out of the fingerprint. A sub-space coord cannot judge
/// is a fact about the row, and an unreachable coord is one about the runner. It means
/// "blocked: no answer from coord".
///
/// Without it a permanently-failing register/poll was invisible: the retry
/// counted as progress, the row was excluded from the fingerprint, and the run
/// polled forever while `runs.status` read `running`.
pub const GATE_STATUS_COORD_ERROR: &str = "coord_error";

/// Every `gate_status` token meaning "the runner has no coord answer for this
/// row". Not coord verdicts — `open`/`cleared`/`failed` are those.
pub const GATE_STATUS_COORD_BLOCKS: [&str; 2] =
    [GATE_STATUS_COORD_UNREACHABLE, GATE_STATUS_COORD_ERROR];

/// Typed failure of a coord gate call. The reconciler branches on the variant,
/// and EVERY one is persisted on the subtask as a visible block:
/// [`Unreachable`](CoordGateError::Unreachable) as
/// [`GATE_STATUS_COORD_UNREACHABLE`], the others, where coord did answer, as
/// [`GATE_STATUS_COORD_ERROR`]. The variant decides which sentence the operator
/// reads ("pair this runner" vs "coord gave no answer"), never whether the
/// block is surfaced at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordGateError {
    /// The runner cannot talk to coord: it holds no device JWT (unpaired), or
    /// the HTTP transport failed before coord answered (connect / timeout).
    /// Nothing about the gate itself is known.
    Unreachable(String),
    /// Coord answered that this runner may not call the tool. Retried all the same:
    /// coord also says so while it cannot look up whose device is asking.
    Refused(String),
    /// Coord answered, and either the call failed (non-2xx, JSON-RPC error, the
    /// tool's own error, malformed payload) or the answer holds no verdict this
    /// build can act on. Coord is reachable; the call is retried.
    Failed(String),
}

impl CoordGateError {
    pub fn is_unreachable(&self) -> bool {
        matches!(self, CoordGateError::Unreachable(_))
    }
}

impl std::fmt::Display for CoordGateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CoordGateError::Unreachable(detail) => write!(f, "coord unreachable: {detail}"),
            CoordGateError::Refused(detail) | CoordGateError::Failed(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for CoordGateError {}

/// What a twin answer says about drift, normalized to the only distinction the
/// verify phase needs.
///
/// There is no `Unknown` variant, for the reason [`GateStatus`] has none: an
/// answer that settles neither is not a verdict, and [`interpret_drift_payload`]
/// fails it typed instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftClass {
    /// Coord looked and saw no drift.
    NoDrift,
    /// Coord saw drift → remediation needed.
    Drift {
        /// The worst class it saw, the one the ledger records.
        class: String,
        /// All it saw, for whoever has to act on it: every drifting surface or
        /// invariant with its class, or the class alone where the answer has neither.
        seen: String,
    },
}

/// How bad a drift class is, `0` meaning no drift, so that the worst of several
/// can be named. The order is coord's own (`CanonicalDriftClass::severity_rank`
/// in its `twin_verdict.rs`); `config` answers in words of its own (`drift_class`
/// in its `config_observation_watcher.rs`), placed here beside their equals.
///
/// `None` is a class that settles nothing: coord's `unknown`, and every token
/// this build does not know. A class coord adds later is then a visible error
/// instead of a guess.
fn drift_severity(class: &str) -> Option<u8> {
    Some(match class {
        "none" | "ok" => 0,
        "benign_add" | "orphaned-env" => 1,
        "pending" | "in_place" | "missing-env" | "flag-mismatch" => 2,
        "active_negation" | "divergent" | "missing-secret-grant" => 3,
        _ => return None,
    })
}

/// The oldest reading that says anything about now, in seconds: coord's own fidelity
/// run counts an older one as blind (`BOUND_SECS` in its `twin_fidelity_watcher.rs`).
pub const MAX_DRIFT_READING_AGE_SECS: i64 = 3_600;

/// Read a twin tool's answer as a verdict on `subspace` — the pure half of
/// [`CoordGateClient::drift_verdict`].
///
/// The class stands at the top of the answer, or once in each entry of
/// `surfaces` (`health`, `release`). `client_telemetry` has one at the top that
/// leaves out what coord could not read, so all its `invariants` are read instead.
/// Any drift coord saw is drift, and the worst class is the one named. "No drift"
/// needs every part to say so AFTER LOOKING, at any coverage above 0: a class that
/// settles nothing, "no drift" with no coverage, an answer without a class and an
/// empty list are all errors. Taken for drift, such an answer sent workers to
/// remediate something nobody had seen; taken for its absence, it would pass the
/// verify.
///
/// Coord can answer from its last observation, which can be from before the work that
/// the verify is about. A part older than `max_age_secs` settles nothing either,
/// whatever its class.
///
/// The error names the classes and surfaces that settle nothing, with coord's
/// `unknown_reason`, and leaves the rest of the answer out: it can be large, and
/// the error is logged and stored on the row.
fn interpret_drift_payload(
    subspace: &str,
    payload: &serde_json::Value,
    max_age_secs: i64,
) -> Result<DriftClass, CoordGateError> {
    let parts: Vec<(String, &serde_json::Value)> =
        match payload.get("surfaces").and_then(|s| s.as_array()) {
            Some(surfaces) if payload.get("drift_class").is_none() => surfaces
                .iter()
                .map(|part| {
                    // `release` has several entries of one surface, told apart by the target.
                    let name = ["surface", "target"]
                        .iter()
                        .filter_map(|key| part.pointer(&format!("/components/{key}"))?.as_str())
                        .map(|name| format!("{name} "))
                        .collect();
                    (name, part)
                })
                .collect(),
            // Only the key that an invariant also has at the top says its name. One
            // that only the list has counts without a name.
            _ if payload.get("invariants").is_some() => {
                let mut parts: Vec<(String, &serde_json::Value)> = payload
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(_, part)| part.get("drift_class").is_some())
                    .map(|(name, part)| (format!("{name} "), part))
                    .collect();
                for part in payload["invariants"].as_array().into_iter().flatten() {
                    if !parts.iter().any(|(_, named)| *named == part) {
                        parts.push((String::new(), part));
                    }
                }
                parts
            }
            _ => vec![(String::new(), payload)],
        };
    let mut worst: Option<(u8, String)> = None;
    let mut seen: Vec<String> = Vec::new();
    let mut open: Vec<String> = Vec::new();
    for (name, part) in &parts {
        let class = part
            .get("drift_class")
            .and_then(|c| c.as_str())
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let looked = part
            .get("coverage")
            .and_then(|c| c.as_f64())
            .is_some_and(|c| c > 0.0);
        // What coord looked at just now comes without an age. So do two things that it
        // renews by itself: the copy of the repository that `deps` compares with (every
        // two minutes) and the alerts behind `fleet` and `nats` in `health`. `schema`
        // states the age of its copy, and `config` one for its secrets only. The age at
        // the top of `route_serving` is its worst host's, and those of the other hosts
        // are not read. Coord keeps the last two from devices.
        let age = [
            "/staleness_seconds",
            "/components/declared_mirror_fetch_age_secs",
            "/secret_staleness/staleness_seconds",
        ]
        .iter()
        .filter_map(|at| part.pointer(at)?.as_i64())
        .max()
        .unwrap_or(0);
        match drift_severity(&class) {
            Some(_) if age > max_age_secs => {
                open.push(format!("{name}class `{class}` from {age}s ago"));
            }
            Some(0) if looked => {}
            Some(0) => open.push(format!("{name}class `{class}` with no coverage")),
            Some(rank) => {
                seen.push(format!("{name}`{class}`"));
                if worst.as_ref().is_none_or(|(w, _)| rank > *w) {
                    worst = Some((rank, class));
                }
            }
            None if class.is_empty() => open.push(format!("{name}no drift class")),
            None => open.push(format!("{name}class `{class}`")),
        }
    }
    if let Some((_, class)) = worst {
        return Ok(DriftClass::Drift {
            class,
            seen: seen.join(", "),
        });
    }
    if parts.is_empty() {
        open.push("it lists nothing".to_string());
    }
    if open.is_empty() {
        return Ok(DriftClass::NoDrift);
    }
    let reason = payload
        .get("unknown_reason")
        .and_then(|r| r.as_str())
        .map(|r| format!(" ({r})"))
        .unwrap_or_default();
    Err(CoordGateError::Failed(format!(
        "coord's answer settles nothing about the twin sub-space `{subspace}`: {}{reason}",
        open.join(", ")
    )))
}

// ============================================================================
// expected_output → gate-predicate classifier (PURE — unit-tested)
// ============================================================================

/// Classify a subtask's `expected_output` into an optional dispatch gate.
///
/// Pattern rules (case-insensitive substring matching on the natural-language
/// `expected_output` a planner/elaborator writes, `ci` and `pr` as words only):
/// - mentions **CI being green** (`ci`, `CIs`, `cicd` or `circleci` + `green`, or
///   `cigreen`) → [`GatePredicateSpec::CiGreen`].
/// - mentions a **PR being merged** (`pr`, `prs`, `pr12` or `pull request` +
///   `merge`, or `prmerged`, `mergedpr`) → [`GatePredicateSpec::PrMerged`].
/// - mentions a **deploy being healthy** (`deploy` + `health`) →
///   [`GatePredicateSpec::DeployHealthy`].
/// - otherwise → `None` (dispatch normally; the Phase-3 behavior).
///
/// The DriftVerdict verify pattern is handled separately by [`classify_drift_verify`]
/// — it is a verify-phase READ, not a dispatch gate, so it is NOT returned here. Nor is
/// anything else that says "no drift": the row's own work has to show that.
///
/// ### How the predicate's concrete fields are filled
///
/// `expected_output` is free text, so the classifier extracts what it can and
/// fills the rest with a per-subtask default so the gate is well-formed:
/// - `repo` is taken from the subtask `repo` (passed in) when set, else parsed
///   from a `repo=<name>` / `repo:<name>` token in the text, else the literal
///   `"unknown"` (coord will keep the gate open — a wrong repo never spuriously
///   clears; CI-green requires matching check rows).
/// - `head_sha` / `pr_number` / `expected_rev` are parsed from `sha=`, `#<n>` /
///   `pr=<n>`, `rev=` tokens when present, else conservative defaults
///   (`"HEAD"` / `0` / `"HEAD"`) that coord cannot match → the gate stays open
///   until the real condition is observed against the right anchor. This is the
///   FAIL-CLOSED posture: a vaguely-specified gate never clears prematurely.
///
/// A real planner emits structured tokens (the contract recommends
/// `expected_output: "CI green on repo=qontinui-web sha=<sha>"`); the parser
/// reads those. The point of the classifier is the trigger + predicate KIND; the
/// concrete anchor is best-effort over the text + the subtask's own `repo`.
pub fn classify_gate(expected_output: &str, repo: Option<&str>) -> Option<GatePredicateSpec> {
    let lower = expected_output.to_ascii_lowercase();

    // DriftVerdict is a verify READ, never a dispatch gate — exclude it here even
    // if the text also mentions a gate keyword (the verify path owns it). A row that has
    // to show "no drift" in something else has work to do first, and behind a gate that
    // work would not start.
    if is_drift_verify(&lower) || lower.contains("no drift") {
        return None;
    }

    let resolved_repo = repo
        .map(|r| r.to_string())
        .or_else(|| parse_kv_token(expected_output, "repo"))
        .unwrap_or_else(|| "unknown".to_string());

    // The letters of "CI" and "PR" stand in many other words ("specific",
    // "production"), and a row that waits for a gate that nobody meant never starts.
    let has_word = |is: fn(&str) -> bool| words(&lower).any(is);

    // CI green.
    let mentions_ci = has_word(|word| matches!(word, "ci" | "cicd" | "circleci"))
        // Several of them. "CIS" is a security standard.
        || words(expected_output).any(|word| word == "CIs");
    if has_word(|word| word == "cigreen") || (mentions_ci && lower.contains("green")) {
        let head_sha = parse_kv_token(expected_output, "sha")
            .or_else(|| parse_kv_token(expected_output, "head_sha"))
            .unwrap_or_else(|| "HEAD".to_string());
        return Some(GatePredicateSpec::CiGreen {
            repo: resolved_repo,
            head_sha,
        });
    }

    // PR merged.
    let mentions_pr = lower.contains("pull request")
        || has_word(|word| {
            word == "mergedpr"
                || word.strip_prefix("pr").is_some_and(|rest| {
                    matches!(rest, "s" | "merged") || rest.bytes().all(|b| b.is_ascii_digit())
                })
        });
    if mentions_pr && lower.contains("merge") {
        let pr_number = parse_pr_number(expected_output).unwrap_or(0);
        return Some(GatePredicateSpec::PrMerged {
            repo: resolved_repo,
            pr_number,
        });
    }

    // Deploy healthy.
    if lower.contains("deploy") && (lower.contains("health") || lower.contains("healthy")) {
        let service = parse_kv_token(expected_output, "service").unwrap_or(resolved_repo);
        let expected_rev = parse_kv_token(expected_output, "rev")
            .or_else(|| parse_kv_token(expected_output, "expected_rev"))
            .or_else(|| parse_kv_token(expected_output, "sha"))
            .unwrap_or_else(|| "HEAD".to_string());
        return Some(GatePredicateSpec::DeployHealthy {
            service,
            expected_rev,
        });
    }

    None
}

/// The words of a text: runs of ASCII digits and of letters that have an upper and a lower
/// case. "Prüfen" is one, and in "CI全部green" the "CI" is one.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_digit() || c.is_lowercase() || c.is_uppercase()))
        .filter(|word| !word.is_empty())
}

/// `true` when `expected_output` asks for the Digital-Twin DriftVerdict verify. It has to do
/// so by name: `DriftVerdict`, "drift verdict", "the digital twin's verdict", or "no drift"
/// together with "digital twin" or with a sub-space ([`named_drift_subspace`]). Used by the
/// reconciler's verify path; case-insensitive.
///
/// The list is short on purpose. A row that is taken for a check by mistake can fail,
/// however good its work is: work on the digital twin's page, say, or "no drift" in a
/// lockfile or between a script and its twin. A check that is missed completes on its
/// worker's report, as every other row does.
///
/// The planner is not told of the check: coord answers no device outside the system
/// tenant, so for every other tenant a row that asks for it fails. A plan gets one
/// only when a row of it is worded like that.
pub fn classify_drift_verify(expected_output: &str) -> bool {
    is_drift_verify(&expected_output.to_ascii_lowercase())
}

fn is_drift_verify(lower: &str) -> bool {
    let names = [
        "driftverdict",
        "drift verdict",
        "digital twin verdict",
        "digital twin's verdict",
        "verdict of the digital twin",
    ];
    // With a hyphen or an underscore it is another name: `drift-verdict.md` is a file, and
    // `drift_verdict` a function.
    let prose = lower.replace('\u{2019}', "'");
    let said = one_spelling(lower);
    names.iter().any(|name| prose.contains(name))
        || (lower.contains("no drift")
            && (said.contains(" digital twin ")
                || said.contains(" drift verdict ")
                || named_drift_subspace(lower).is_some()))
}

/// The twin sub-space that a drift verify names. It is the id in a `subspace=<id>` token, or
/// else in a `twin=<id>` token, whether this build knows it or not, or else a known one right
/// beside the word: "sub-space: deps", "the deps sub-space". `None` when it names none: the
/// verify then reads the fleet-wide [`DEFAULT_DRIFT_SUBSPACE`], as a check only.
///
/// Other words name none, such as "no drift for schema". The ids are common words, so a row
/// can say one of something else ("ready for release"), and the verify would then judge, or
/// have repaired, what nobody asked about.
pub(super) fn named_drift_subspace(expected_output: &str) -> Option<String> {
    let lower = expected_output.to_ascii_lowercase();
    // What a sentence puts around the token is no part of it.
    let bare = |s: &str| {
        s.trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_string()
    };
    let token = |key: &str| {
        lower.split_whitespace().find_map(|token| {
            let (k, id) = token.split_once('=').or_else(|| token.split_once(':'))?;
            let same = bare(k).replace(['_', '-'], "") == key;
            Some(bare(id)).filter(|id| same && !id.is_empty())
        })
    };
    token("subspace")
        .or_else(|| token("twin"))
        .or_else(|| subspace_beside_the_word(&one_spelling(&lower)))
}

/// The first sub-space of [`DRIFT_SUBSPACE_TOOLS`] that stands right before or behind the
/// word "subspace" in `said` ([`one_spelling`]).
fn subspace_beside_the_word(said: &str) -> Option<String> {
    let mut named = Vec::new();
    for (id, _) in DRIFT_SUBSPACE_TOOLS {
        let name = id.replace('_', " ");
        for phrase in [format!(" {name} subspace "), format!(" subspace {name} ")] {
            if let Some(at) = said.find(&phrase) {
                // Of two at the same place the longer one: `infra_health`, not `infra`.
                named.push((at, std::cmp::Reverse(id.len()), id));
            }
        }
    }
    named.into_iter().min().map(|(_, _, id)| id.to_string())
}

/// A lower-case text in one spelling: its words with one blank between two. `DigitalTwin`
/// reads "digital twin", and "sub-space" "subspace". A comma and its like stay, so that no
/// name is made of two clauses.
fn one_spelling(lower: &str) -> String {
    let clause = |clause: &str| words(clause).collect::<Vec<_>>().join(" ");
    let said: Vec<String> = lower.split([',', ';', '.']).map(clause).collect();
    format!(" {} ", said.join(" , "))
        .replace(" digitaltwin ", " digital twin ")
        .replace(" sub space ", " subspace ")
}

/// Parse a `key=value` or `key:value` token (whitespace-delimited) out of free
/// text, case-insensitive on the key. Returns the value with surrounding
/// quotes/punctuation trimmed. `None` when the key is absent.
fn parse_kv_token(text: &str, key: &str) -> Option<String> {
    let key_l = key.to_ascii_lowercase();
    for tok in text.split_whitespace() {
        let (k, sep_rest) = if let Some(rest) = tok.split_once('=') {
            (rest.0, rest.1)
        } else if let Some(rest) = tok.split_once(':') {
            (rest.0, rest.1)
        } else {
            continue;
        };
        if k.to_ascii_lowercase() == key_l {
            let v = sep_rest.trim_matches(|c: char| c == '"' || c == '\'' || c == ',' || c == ';');
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// Parse a PR number from free text: a `#<n>`, `pr=<n>`, `pr_number=<n>`, or
/// `pr #<n>` token. Returns `None` when none present. Caps to `i32::MAX` (coord's
/// `PrMerged.pr_number` is i32).
fn parse_pr_number(text: &str) -> Option<i64> {
    if let Some(v) = parse_kv_token(text, "pr_number").or_else(|| parse_kv_token(text, "pr")) {
        if let Ok(n) = v.trim_start_matches('#').parse::<i64>() {
            return Some(n.min(i32::MAX as i64));
        }
    }
    // `#123` token anywhere.
    for tok in text.split_whitespace() {
        if let Some(num) = tok.strip_prefix('#') {
            if let Ok(n) = num
                .trim_matches(|c: char| !c.is_ascii_digit())
                .parse::<i64>()
            {
                return Some(n.min(i32::MAX as i64));
            }
        }
    }
    None
}

// ============================================================================
// Coord gate client (injected — live = coord_mcp, test = scripted fake)
// ============================================================================

/// The conductor's coord interface, factored behind a trait so tests inject a
/// fake that returns scripted gate statuses / drift verdicts WITHOUT a live coord.
///
/// All three methods are best-effort and never a hard stop for the run, but the
/// error is TYPED, and every variant is persisted on the subtask so the block is
/// visible: [`CoordGateError::Unreachable`] (no credential / transport failed) as
/// [`GATE_STATUS_COORD_UNREACHABLE`], the others (coord answered, and refused the
/// call, failed it or settled nothing) as [`GATE_STATUS_COORD_ERROR`]. The type
/// decides which sentence the operator reads, not whether the failure is recorded.
///
/// `Failed` used to be logged and retried with NO row change, which is the hole
/// the typed block closed: the retry read as progress, so a run whose every
/// remaining row was refused by coord polled forever with nothing surfaced
/// anywhere. Both are now written through `record_coord_block`.
#[async_trait]
pub trait CoordGateClient: Send + Sync {
    /// Register a gate for `(run_id, task_id)` with the given predicate. Returns
    /// the coord `gate_id`. Tenant + `registered_by` derive server-side from the
    /// runner's device JWT — never passed.
    async fn register_gate(
        &self,
        run_id: uuid::Uuid,
        task_id: &str,
        predicate: &GatePredicateSpec,
    ) -> Result<String, CoordGateError>;

    /// Poll a registered gate's current status by `gate_id`.
    async fn poll_gate(&self, gate_id: &str) -> Result<GateStatus, CoordGateError>;

    /// Read the Digital-Twin `DriftVerdict` for `subspace` (e.g. `health`,
    /// `schema`, `release`) and return its normalized [`DriftClass`]. What coord saw
    /// more than `max_age_secs` ago is no verdict.
    async fn drift_verdict(
        &self,
        subspace: &str,
        max_age_secs: i64,
    ) -> Result<DriftClass, CoordGateError>;
}

/// The twin sub-space a DriftVerdict verify reads when the `expected_output`
/// doesn't name one. `health` is the broadest fleet-wide snapshot — a meaningful
/// whole-system "no drift" check for a generic verify subtask. Read as the
/// default it is only a check: drift then fails the verify instead of being
/// remediated, since the plan did not ask for the fleet to be repaired.
pub const DEFAULT_DRIFT_SUBSPACE: &str = "health";

/// The twin sub-spaces that a verify can read, each with the coord MCP tool that answers it
/// with a drift class and needs no argument. Every other one is missing, `worktree` among
/// them: `coord_list_worktrees` is a listing and has no class. Which of these tools a
/// runner may call is coord's to say, when it is called ([`CoordGateError::Refused`]).
const DRIFT_SUBSPACE_TOOLS: [(&str, &str); 10] = [
    ("release", "coord_query_release_state"),
    ("schema", "coord_query_migration_state"),
    ("infra", "coord_query_infra_drift"),
    ("infra_health", "coord_query_infra_health_drift"),
    ("config", "coord_query_config_state"),
    ("health", "coord_query_health"),
    ("deps", "coord_query_dependency_state"),
    ("route_serving", "coord_query_route_serving_drift"),
    ("auth", "coord_query_auth_drift"),
    ("client_telemetry", "coord_query_client_telemetry_drift"),
];

/// The tool for a twin sub-space, `None` for one that is not in [`DRIFT_SUBSPACE_TOOLS`].
pub(super) fn drift_subspace_tool(subspace: &str) -> Option<&'static str> {
    let known = DRIFT_SUBSPACE_TOOLS.iter().find(|(id, _)| *id == subspace);
    known.map(|(_, tool)| *tool)
}

/// Live coord client: reuses [`crate::coord_mcp`] for the base URL + device JWT
/// and `reqwest` for the HTTP calls (the same pattern `agent_runtime`'s coord
/// REST calls use). Construct once per run and thread it into the reconciler.
pub struct LiveCoordGateClient {
    /// HTTP request timeout for every coord call (best-effort).
    timeout: Duration,
}

impl Default for LiveCoordGateClient {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(8),
        }
    }
}

impl LiveCoordGateClient {
    pub fn new() -> Self {
        Self::default()
    }

    /// Read the runner's live device JWT from the encrypted `AuthManager` slot —
    /// the SAME credential `coord_mcp::provision_coord_mcp_for_session` writes
    /// into spawned sessions' `.mcp.json`. `None` when the runner is unpaired (no
    /// token) — every call then fails typed as [`CoordGateError::Unreachable`],
    /// which the reconciler records on the subtask rather than swallowing.
    fn device_jwt() -> Option<String> {
        match crate::auth::AuthManager::new().get_access_token() {
            Ok(t) if !t.trim().is_empty() => Some(t),
            _ => None,
        }
    }

    fn http_client(&self) -> Result<reqwest::Client, CoordGateError> {
        reqwest::Client::builder()
            .timeout(self.timeout)
            .build()
            .map_err(|e| CoordGateError::Failed(format!("coord_gate: http client build: {e:#}")))
    }

    /// The typed error for a missing device credential — the unpaired-runner
    /// case every coord call shares.
    fn unpaired() -> CoordGateError {
        CoordGateError::Unreachable("runner has no device JWT (unpaired)".to_string())
    }

    /// Issue a coord `/mcp` JSON-RPC `tools/call` with the device JWT and return
    /// the tool's structured result `Value`. Reuses `coord_mcp::coord_mcp_url_with_source`.
    async fn mcp_tools_call(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, CoordGateError> {
        let jwt = Self::device_jwt().ok_or_else(Self::unpaired)?;
        let (url, _coord_base_source) = crate::coord_mcp::coord_mcp_url_with_source();
        let client = self.http_client()?;
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool_name, "arguments": arguments },
        });
        // coord-auth-exempt(device-jwt-required): fails closed — `device_jwt()`
        // returning `None` aborts the call, because a coord `/mcp` JSON-RPC hop has
        // no anonymous mode to degrade into.
        let resp = client
            .post(&url)
            .bearer_auth(&jwt)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                // The request never got an answer — coord is unreachable from
                // here (connect refused / DNS / timeout), not a failed call.
                CoordGateError::Unreachable(format!("tools/call {tool_name} POST: {e:#}"))
            })?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(classify_http_failure(
                &format!("tools/call {tool_name}"),
                status,
                &text,
            ));
        }
        let env: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
            CoordGateError::Failed(format!("coord_gate: tools/call {tool_name} parse: {e}"))
        })?;
        read_tool_answer(tool_name, &env)
    }
}

/// Read the JSON-RPC answer to a `tools/call`: the tool's payload, or the error
/// that came in its place. Coord sends a refusal, and a tool's own error, as a
/// `result` with `isError` over HTTP 200, so nothing but that flag tells them
/// from an answer.
fn read_tool_answer(
    tool_name: &str,
    env: &serde_json::Value,
) -> Result<serde_json::Value, CoordGateError> {
    let what = format!("coord_gate: tools/call {tool_name}");
    if let Some(err) = env.get("error") {
        let message = err.get("message").and_then(|m| m.as_str());
        return Err(CoordGateError::Failed(format!(
            "{what} JSON-RPC error: {}",
            first_line(message.unwrap_or("no message"))
        )));
    }
    // The MCP envelope wraps the tool result under `result`. A coord tool's
    // structured payload arrives either directly as `result` or under
    // `result.structuredContent` / the first `result.content[].text` JSON.
    let result = env
        .get("result")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if result.get("isError").and_then(|e| e.as_bool()) != Some(true) {
        return Ok(extract_tool_payload(result));
    }
    let text = result.pointer("/content/0/text").and_then(|t| t.as_str());
    let detail = format!("{what}: {}", first_line(text.unwrap_or("no message")));
    let code = result
        .pointer("/structuredContent/error")
        .and_then(|c| c.as_str());
    Err(match code {
        Some("tool_not_available_to_principal") => CoordGateError::Refused(detail),
        _ => CoordGateError::Failed(detail),
    })
}

/// Best-effort extraction of a coord MCP tool's structured payload from the
/// `result` envelope. Accepts (in order): `structuredContent`, the parsed JSON of
/// the first `content[].text`, or the raw `result` itself.
fn extract_tool_payload(result: serde_json::Value) -> serde_json::Value {
    if let Some(sc) = result.get("structuredContent") {
        return sc.clone();
    }
    if let Some(arr) = result.get("content").and_then(|c| c.as_array()) {
        for part in arr {
            if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(text) {
                    return v;
                }
            }
        }
    }
    result
}

/// Classify a non-2xx coord HTTP response into the typed error the reconciler
/// branches on.
///
/// `401`/`403` are [`CoordGateError::Unreachable`], not `Failed`: a device JWT
/// lives about four hours, so an expired one mid-run is the LIKELY failure, and
/// what it means operationally is exactly what an unpaired runner means — the
/// runner cannot ask coord about this gate. `408`/`429` and every `5xx` are the
/// same shape: coord returned no verdict the reconciler may act on. Everything
/// else (a `404`, a `422`) is a genuine [`CoordGateError::Failed`] — coord
/// understood the call and refused it.
fn classify_http_failure(what: &str, status: reqwest::StatusCode, body: &str) -> CoordGateError {
    let detail = format!("coord_gate: {what}: {status}: {}", first_line(body));
    let code = status.as_u16();
    if code == 401 || code == 403 || code == 408 || code == 429 || status.is_server_error() {
        CoordGateError::Unreachable(detail)
    } else {
        CoordGateError::Failed(detail)
    }
}

/// Read a `coord_gate_inspect` payload's `verdict` into a [`GateStatus`].
///
/// The whole function is the "no fabricated verdict" rule, and every arm of it
/// was a live bug in the listing-scan this replaced:
///
/// - **an ABSENT `verdict`** was `unwrap_or("open")` — the runner inventing a
///   coord verdict from a field coord did not send;
/// - **an unrecognised token** (`withdrawn`, `misconfigured`, anything coord
///   adds later) became `GateStatus::Unknown`, which `as_column` persisted as
///   `"open"` — the same invention by a different route;
/// - **a body that was not a JSON array** silently became an EMPTY gate list
///   (`as_array().cloned().unwrap_or_default()`) and therefore "not listed yet"
///   → `Unknown` → `"open"`. That was not hypothetical: `GET /coord/gates`
///   returns an `{gates, count, total, …}` ENVELOPE, so the scan matched
///   nothing on every successful poll.
///
/// In each case the row was then `gate_blocked`, excluded from the stall
/// fingerprint as legitimate waiting, and waited forever. Now the only `Ok` is a
/// token coord actually sent and this build understands.
fn interpret_inspect_payload(
    gate_id: &str,
    payload: &serde_json::Value,
) -> Result<GateStatus, CoordGateError> {
    let verdict = payload
        .get("verdict")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            CoordGateError::Failed(format!(
                "coord_gate: inspect {gate_id} returned no verdict: {payload}"
            ))
        })?;
    let status = GateStatus::from_verdict(verdict)?;
    if matches!(status, GateStatus::Failed) && !verdict.trim().eq_ignore_ascii_case("failed") {
        warn!(
            "coord_gate: gate {gate_id} verdict `{verdict}` — the gate will never clear; \
             failing the subtask that waits on it"
        );
    }
    Ok(status)
}

fn first_line(s: &str) -> String {
    s.lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(300)
        .collect()
}

#[async_trait]
impl CoordGateClient for LiveCoordGateClient {
    async fn register_gate(
        &self,
        run_id: uuid::Uuid,
        task_id: &str,
        predicate: &GatePredicateSpec,
    ) -> Result<String, CoordGateError> {
        let args = json!({
            "predicate": predicate.predicate_json(),
            // Claim anchor (coord requires exactly one anchor): a synthetic,
            // unique-per-subtask file_glob resource_key. tenant + registered_by
            // come from the device JWT server-side — never passed.
            "claim_kind": GATE_CLAIM_KIND,
            "resource_key": anchor_resource_key(run_id, task_id),
            // 'agent' clearance: this is an agent-fact gate the conductor watches,
            // not a human decision (no operator "Mark met" affordance needed).
            "clearance_audience": "agent",
        });
        let payload = self.mcp_tools_call("coord_register_gate", args).await?;
        let gate_id = payload
            .get("gate_id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| {
                CoordGateError::Failed(format!(
                    "coord_gate: register returned no gate_id: {payload}"
                ))
            })?;
        info!(
            "coord_gate: registered {} gate {gate_id} for {run_id}/{task_id}",
            predicate.kind_label()
        );
        Ok(gate_id)
    }

    async fn poll_gate(&self, gate_id: &str) -> Result<GateStatus, CoordGateError> {
        // Read THIS gate by id, over the same device-JWT `/mcp` door
        // `register_gate` uses. See `interpret_inspect_payload` for what the
        // answer may and may not mean.
        let payload = self
            .mcp_tools_call("coord_gate_inspect", json!({ "gate_id": gate_id }))
            .await?;
        let status = interpret_inspect_payload(gate_id, &payload)?;
        Ok(status)
    }

    async fn drift_verdict(
        &self,
        subspace: &str,
        max_age_secs: i64,
    ) -> Result<DriftClass, CoordGateError> {
        let tool = drift_subspace_tool(subspace).ok_or_else(|| {
            CoordGateError::Failed(format!(
                "coord_gate: no snapshot twin tool for drift sub-space {subspace:?}"
            ))
        })?;
        let payload = self.mcp_tools_call(tool, json!({})).await?;
        interpret_drift_payload(subspace, &payload, max_age_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- classifier: gate predicates ---------------------------------------

    #[test]
    fn classify_ci_green() {
        let p = classify_gate("a green PR with CI green", Some("qontinui-web")).unwrap();
        match p {
            GatePredicateSpec::CiGreen { repo, head_sha } => {
                assert_eq!(repo, "qontinui-web");
                assert_eq!(head_sha, "HEAD", "no sha token → conservative default");
            }
            other => panic!("expected CiGreen, got {other:?}"),
        }
    }

    #[test]
    fn classify_ci_green_with_sha_token() {
        let p = classify_gate("CI green sha=abc123 repo=qontinui-runner", None).unwrap();
        assert_eq!(
            p,
            GatePredicateSpec::CiGreen {
                repo: "qontinui-runner".to_string(),
                head_sha: "abc123".to_string()
            }
        );
    }

    #[test]
    fn classify_pr_merged() {
        let p = classify_gate("the PR is merged to main", Some("qontinui-coord")).unwrap();
        match p {
            GatePredicateSpec::PrMerged { repo, pr_number } => {
                assert_eq!(repo, "qontinui-coord");
                assert_eq!(
                    pr_number, 0,
                    "no #n token → 0 (coord cannot match → stays open)"
                );
            }
            other => panic!("expected PrMerged, got {other:?}"),
        }
    }

    #[test]
    fn classify_pr_merged_with_number() {
        let p = classify_gate("pull request #581 merged", Some("qontinui-web")).unwrap();
        assert_eq!(
            p,
            GatePredicateSpec::PrMerged {
                repo: "qontinui-web".to_string(),
                pr_number: 581
            }
        );
        // pr=<n> token form too.
        let p2 = classify_gate("merge the pr=42", Some("r")).unwrap();
        assert_eq!(
            p2,
            GatePredicateSpec::PrMerged {
                repo: "r".to_string(),
                pr_number: 42
            }
        );
    }

    #[test]
    fn classify_deploy_healthy() {
        let p = classify_gate("deploy is healthy on prod", Some("qontinui-coord")).unwrap();
        match p {
            GatePredicateSpec::DeployHealthy {
                service,
                expected_rev,
            } => {
                assert_eq!(service, "qontinui-coord");
                assert_eq!(expected_rev, "HEAD");
            }
            other => panic!("expected DeployHealthy, got {other:?}"),
        }
        // service= + rev= tokens override.
        let p2 = classify_gate("deploy healthy service=coord rev=deadbeef", None).unwrap();
        assert_eq!(
            p2,
            GatePredicateSpec::DeployHealthy {
                service: "coord".to_string(),
                expected_rev: "deadbeef".to_string()
            }
        );
    }

    #[test]
    fn classify_non_gated_is_none() {
        assert!(classify_gate("a functional spec document", Some("r")).is_none());
        assert!(classify_gate("the login screen is implemented", None).is_none());
        assert!(classify_gate("", None).is_none());
    }

    #[test]
    fn classify_drift_verify_is_not_a_dispatch_gate() {
        // A DriftVerdict verify is a READ, never a dispatch gate — even though it
        // contains no gate keyword, and even if it mentioned one.
        assert!(classify_drift_verify("DriftVerdict shows no drift"));
        assert!(classify_gate("DriftVerdict shows no drift", None).is_none());
        // A drift verify that ALSO says "CI green" must still not be a CI gate.
        assert!(classify_gate("digital twin DriftVerdict no drift, CI green", None).is_none());
        assert!(classify_gate("the drift verdict is clean and CI is green", None).is_none());
        // Non-drift text is not a verify, the digital twin's own page included.
        assert!(!classify_drift_verify("a green PR"));
        assert!(classify_drift_verify("the digital twin verdict is clean"));
        assert!(!classify_drift_verify(
            "the Digital Twin page lists the new part"
        ));
    }

    /// Each name of the check, in the spellings that a planner may give it, and the
    /// sub-space that the check then reads.
    #[test]
    fn a_drift_check_is_asked_for_by_name() {
        for (check, subspace) in [
            ("the drift verdict is clean", None),
            ("the Digital Twin's verdict is clean", None),
            ("the digital twin\u{2019}s verdict is clean", None),
            ("the verdict of the digital twin is clean", None),
            ("drift_verdict shows no drift", None),
            ("the digital twin shows no drift", None),
            ("the digital-twin check shows no drift", None),
            ("DigitalTwin shows no drift", None),
            // The names of the sub-spaces are common words, and a row can say one of something
            // else. So they count only in a token or beside the word.
            ("DriftVerdict shows no drift after the release", None),
            (
                "DriftVerdict shows no drift; the branch is ready for release",
                None,
            ),
            (
                "the tests for auth pass and DriftVerdict shows no drift",
                None,
            ),
            ("DriftVerdict shows no drift for the release branch", None),
            ("DriftVerdict: no drift for schema", None),
            ("the schema drift verdict is clean", None),
            (
                "DriftVerdict: no drift for schema, subspace=deps",
                Some("deps"),
            ),
            ("DriftVerdict in the schema sub-space", Some("schema")),
            // `subspace=` goes first, wherever it stands.
            ("DriftVerdict: twin=deps subspace=schema", Some("schema")),
            (
                "DriftVerdict of the deps sub-space, twin=schema",
                Some("schema"),
            ),
            // "No drift" can be said of many things, so without the name it takes a
            // sub-space with it.
            ("No drift, subspace=deps", Some("deps")),
            ("No drift, twin=deps", Some("deps")),
            ("No drift, sub-space: Deps", Some("deps")),
            ("No drift in subspace deps", Some("deps")),
            ("No drift in the sub-space (deps)", Some("deps")),
            ("No drift in sub-space infra health", Some("infra_health")),
            (
                "No drift in the deps sub-space, config unchanged",
                Some("deps"),
            ),
            ("The infra health subspace: no drift", Some("infra_health")),
            (
                "After the release, sub-space deps shows no drift",
                Some("deps"),
            ),
            (
                "After the release; sub-space deps shows no drift",
                Some("deps"),
            ),
            (
                "It is after the release. Subspace deps: no drift",
                Some("deps"),
            ),
            // One that this build does not know, too: the verify then says so.
            (
                "No drift (subspace=nope), as in subspace deps",
                Some("nope"),
            ),
            ("No drift, sub_space:nope", Some("nope")),
            ("No drift, sub-space=nope", Some("nope")),
        ] {
            assert!(classify_drift_verify(check), "{check}");
            assert_eq!(named_drift_subspace(check).as_deref(), subspace, "{check}");
        }
    }

    /// The letters or half the words of a check or a gate make none: such a row starts, and
    /// its report completes it.
    #[test]
    fn what_only_resembles_a_check_or_a_gate_is_work() {
        for work in [
            "the page shows no drift",
            "the report names subspace=deps",
            "no drift in any sub-space",
            "no drift in config between the two hosts",
            "no drift between the script and its PowerShell twin",
            "the script and its twin: no drift",
            "the digital twin page shows the verdict of each surface",
            "the digital-twin page shows the verdict of each surface",
            "`drift_verdict` has a test",
            "docs/drift-verdict.md is updated",
            "`drift-verdict-badge.tsx` renders and its tests pass",
            "the digital-twin-verdict page has its own route",
            // Behind a gate, a row that has to show "no drift" would not start.
            "CI green and no drift in the lockfile",
            "CI green on sha=abc123 and no drift in the lockfile",
            "the PR is merged and the schema shows no drift",
            "the deploy is healthy and shows no drift",
            "the CI workflow runs the new suite",
            "the PR template names the plan",
            "the production schema is right after the merge",
            "the specific layout is there and its tests are green",
            "the CIS benchmark checks are green",
            "the `v2ci` column is green",
            "den Merge prüfen",
        ] {
            assert!(!classify_drift_verify(work), "{work}");
            assert_eq!(classify_gate(work, Some("r")), None, "{work}");
        }
    }

    #[test]
    fn ci_and_pr_name_a_gate_as_words() {
        for gate in [
            "PR merged",
            "the PRs are merged",
            "PR#12 is merged",
            "pr12 merged",
            "pr_number=12 is merged",
            "pull request 7 merged",
            "PrMerged #12",
            "MergedPR #12",
            "PR #12 on feat/drift-verdict-page merged",
            "CI green",
            "the CI is green",
            "both CIs are green",
            "CI/CD: green",
            "CICD green",
            "CircleCI is green",
            "CI全部green",
            "ci_green",
            "CiGreen sha=abc123",
        ] {
            assert!(classify_gate(gate, Some("r")).is_some(), "{gate}");
        }
    }

    // --- predicate JSON shape (matches coord's tagged GatePredicate) --------

    #[test]
    fn predicate_json_uses_snake_case_kind_tag() {
        let ci = GatePredicateSpec::CiGreen {
            repo: "r".to_string(),
            head_sha: "s".to_string(),
        };
        assert_eq!(
            ci.predicate_json(),
            json!({"kind": "ci_green", "repo": "r", "head_sha": "s"})
        );
        let pr = GatePredicateSpec::PrMerged {
            repo: "r".to_string(),
            pr_number: 7,
        };
        assert_eq!(
            pr.predicate_json(),
            json!({"kind": "pr_merged", "repo": "r", "pr_number": 7})
        );
        let dh = GatePredicateSpec::DeployHealthy {
            service: "svc".to_string(),
            expected_rev: "rev".to_string(),
        };
        assert_eq!(
            dh.predicate_json(),
            json!({"kind": "deploy_healthy", "service": "svc", "expected_rev": "rev"})
        );
    }

    // --- status / drift parsing --------------------------------------------

    /// A non-2xx coord answer is classified, not collapsed: the credential and
    /// coord-side arms are `Unreachable` (the runner has no verdict it may act
    /// on, exactly as with a dead transport), a refusal coord understood is
    /// `Failed`. The 401 row is the one that matters — a device JWT lives about
    /// four hours, so mid-run expiry is the likely failure, and it used to
    /// persist `gate_status = "open"`.
    ///
    /// This is the poll's own HTTP arm: since the poll became a
    /// `tools/call coord_gate_inspect`, register, poll and drift-verdict all
    /// share `mcp_tools_call`, whose non-2xx branch is exactly this function.
    /// The poll's payload arm is pinned separately by
    /// `a_poll_never_invents_a_verdict`.
    #[test]
    fn non_2xx_poll_is_typed_not_collapsed_into_open() {
        use reqwest::StatusCode;
        let cases = [
            (StatusCode::UNAUTHORIZED, true),
            (StatusCode::FORBIDDEN, true),
            (StatusCode::REQUEST_TIMEOUT, true),
            (StatusCode::TOO_MANY_REQUESTS, true),
            (StatusCode::INTERNAL_SERVER_ERROR, true),
            (StatusCode::BAD_GATEWAY, true),
            (StatusCode::SERVICE_UNAVAILABLE, true),
            (StatusCode::NOT_FOUND, false),
            (StatusCode::UNPROCESSABLE_ENTITY, false),
            (StatusCode::BAD_REQUEST, false),
        ];
        for (status, want_unreachable) in cases {
            let e = classify_http_failure("poll gate-1", status, "{\"detail\":\"nope\"}\nrest");
            assert_eq!(
                e.is_unreachable(),
                want_unreachable,
                "{status} classified wrong: {e}"
            );
            assert!(
                e.to_string().contains("gate-1") && e.to_string().contains(status.as_str()),
                "the error names the call and the status: {e}"
            );
            assert!(
                !e.to_string().contains("rest"),
                "only the first body line is carried: {e}"
            );
        }
    }

    #[test]
    fn gate_status_from_verdict() {
        assert_eq!(GateStatus::from_verdict("open").unwrap(), GateStatus::Open);
        assert_eq!(
            GateStatus::from_verdict("CLEARED").unwrap(),
            GateStatus::Cleared
        );
        assert_eq!(
            GateStatus::from_verdict(" failed ").unwrap(),
            GateStatus::Failed
        );
        // A gate that will never clear is `Failed`, not a wait: the subtask's
        // pre-condition can no longer be established either way.
        for never_clears in ["withdrawn", "MISCONFIGURED"] {
            assert_eq!(
                GateStatus::from_verdict(never_clears).unwrap(),
                GateStatus::Failed,
                "{never_clears}"
            );
        }
        // A token this build does not know is NOT a verdict. It used to become
        // `Unknown` and persist as `open`, so the subtask waited forever on a
        // verdict coord never gave.
        let err = GateStatus::from_verdict("weird").expect_err("unknown token is an error");
        assert!(!err.is_unreachable(), "coord answered — it is not a reach");
        assert!(err.to_string().contains("weird"), "names the token: {err}");
        assert_eq!(GateStatus::Open.as_column(), "open");
        assert_eq!(GateStatus::Cleared.as_column(), "cleared");
        assert_eq!(GateStatus::Failed.as_column(), "failed");
    }

    /// The poll's INTERPRETATION step, which is where the "never persist a
    /// verdict coord did not give" rule lives now that the poll reads one gate
    /// by id. Reverting any arm of `interpret_inspect_payload` to the old
    /// listing-scan behaviour (`unwrap_or("open")`, or an unrecognised token
    /// collapsing to a wait) fails this test.
    #[test]
    fn a_poll_never_invents_a_verdict() {
        assert_eq!(
            interpret_inspect_payload("g1", &json!({"verdict": "open"})).unwrap(),
            GateStatus::Open
        );
        assert_eq!(
            interpret_inspect_payload("g1", &json!({"verdict": "cleared"})).unwrap(),
            GateStatus::Cleared
        );
        // Absent verdict → an error, never `open`.
        let err = interpret_inspect_payload("g1", &json!({"gate_id": "g1"}))
            .expect_err("an absent verdict is not `open`");
        assert!(err.to_string().contains("no verdict"), "{err}");
        // A shape that is not an object at all (the envelope-vs-array class of
        // surprise) is likewise an error rather than a silent wait.
        for wrong_shape in [json!([]), json!("open"), json!(null)] {
            assert!(
                interpret_inspect_payload("g1", &wrong_shape).is_err(),
                "{wrong_shape} must not read as a verdict"
            );
        }
        // An unknown token → an error the reconciler records as `coord_error`.
        assert!(interpret_inspect_payload("g1", &json!({"verdict": "quantum"})).is_err());
    }

    /// Coord sends all of these over HTTP 200.
    #[test]
    fn a_tool_that_answers_with_an_error_has_no_payload() {
        let read = |env| read_tool_answer("coord_query_health", &env);
        for no_error in [json!({"isError": false}), json!({})] {
            let mut result = no_error;
            result["content"] = json!([]);
            result["structuredContent"] = json!({"drift_class": "none"});
            assert_eq!(
                read(json!({ "result": result })),
                Ok(json!({"drift_class": "none"}))
            );
        }
        let error = |code: &str| {
            json!({"result": {
                "isError": true,
                "content": [{"type": "text", "text": "not for you\n\n{\"error\": 1}"}],
                "structuredContent": {"error": code},
            }})
        };
        let said = "coord_gate: tools/call coord_query_health: not for you".to_string();
        assert_eq!(
            read(error("tool_not_available_to_principal")),
            Err(CoordGateError::Refused(said.clone()))
        );
        assert_eq!(
            read(error("unknown_argument")),
            Err(CoordGateError::Failed(said))
        );
        assert_eq!(
            read(json!({"error": {"code": -32601, "message": "no such\nmethod", "data": {}}})),
            Err(CoordGateError::Failed(
                "coord_gate: tools/call coord_query_health JSON-RPC error: no such".to_string()
            ))
        );
    }

    fn drift(class: &str, seen: &str) -> DriftClass {
        DriftClass::Drift {
            class: class.to_string(),
            seen: seen.to_string(),
        }
    }

    fn verdict(payload: serde_json::Value) -> Result<DriftClass, String> {
        interpret_drift_payload("deps", &payload, 600).map_err(|e| {
            assert!(!e.is_unreachable(), "coord did answer: {e}");
            e.to_string()
        })
    }

    /// Every class coord sends, canonical and `config`'s own, once each.
    #[test]
    fn a_class_coord_settled_is_read_as_drift_or_its_absence() {
        for class in ["none", "ok", " NONE "] {
            assert_eq!(
                verdict(json!({"drift_class": class, "coverage": 0.2})),
                Ok(DriftClass::NoDrift),
                "{class}"
            );
        }
        for class in [
            "benign_add",
            "pending",
            "in_place",
            "active_negation",
            "divergent",
            "orphaned-env",
            "missing-env",
            "flag-mismatch",
            "missing-secret-grant",
        ] {
            // At coverage 0 too: `config` answers its worst class beside the
            // coverage of the part it could see least of, and what it saw, it saw.
            for coverage in [0.0, 1.0] {
                assert_eq!(
                    verdict(json!({"drift_class": class, "coverage": coverage})),
                    Ok(drift(class, &format!("`{class}`"))),
                    "{class} at {coverage}"
                );
            }
        }
    }

    /// Neither drift, which would send a worker to remediate something nobody
    /// saw, nor its absence, which would complete the verify.
    #[test]
    fn an_answer_that_settles_nothing_is_an_error_that_says_what_is_missing() {
        for (payload, missing) in [
            (
                json!({"drift_class": "unknown", "coverage": 0.35}),
                "class `unknown`",
            ),
            (
                json!({"drift_class": "quantum", "coverage": 1.0}),
                "class `quantum`",
            ),
            (
                json!({"drift_class": "", "coverage": 1.0}),
                "no drift class",
            ),
            (
                json!({"drift_class": "none", "coverage": 0.0}),
                "class `none` with no coverage",
            ),
            (
                json!({"drift_class": "ok", "coverage": 0}),
                "class `ok` with no coverage",
            ),
            // A clean answer that does not say how much was looked at.
            (
                json!({"drift_class": "none"}),
                "class `none` with no coverage",
            ),
            (json!({"devices": []}), "no drift class"),
            (json!([]), "no drift class"),
            (json!(null), "no drift class"),
            (json!({"surfaces": []}), "it lists nothing"),
        ] {
            assert_eq!(
                verdict(payload),
                Err(format!(
                    "coord's answer settles nothing about the twin sub-space `deps`: {missing}"
                ))
            );
        }
    }

    /// A reading older than the caller takes says nothing about now, drift or not.
    #[test]
    fn an_old_reading_settles_nothing() {
        let read = |class: &str, age: serde_json::Value| json!({"drift_class": class, "coverage": 1.0, "staleness_seconds": age});
        let settles_nothing = |missing: &str| {
            Err(format!(
                "coord's answer settles nothing about the twin sub-space `deps`: {missing}"
            ))
        };
        // Without an age, coord has only just looked.
        for age in [json!(null), json!(0), json!(600)] {
            assert_eq!(verdict(read("none", age.clone())), Ok(DriftClass::NoDrift));
            let pending = Ok(drift("pending", "`pending`"));
            assert_eq!(verdict(read("pending", age)), pending);
        }
        for class in ["none", "pending"] {
            assert_eq!(
                verdict(read(class, json!(601))),
                settles_nothing(&format!("class `{class}` from 601s ago"))
            );
        }
        // Of `config`, only the secrets have an age.
        let mut config = read("none", json!(null));
        config["secret_staleness"] =
            json!({"live_read_unavailable": true, "staleness_seconds": 900});
        assert_eq!(
            verdict(config.clone()),
            settles_nothing("class `none` from 900s ago")
        );
        // Of two ages, the older one counts.
        config["staleness_seconds"] = json!(30);
        assert_eq!(
            verdict(config),
            settles_nothing("class `none` from 900s ago")
        );
        // `schema` was read just now, but the repository that it is compared with was not.
        let mut schema = read("none", json!(null));
        schema["components"] = json!({"declared_mirror_fetch_age_secs": 900});
        assert_eq!(
            verdict(schema),
            settles_nothing("class `none` from 900s ago")
        );
        // One old surface is enough to leave "no drift" open, and hides no other drift.
        let [old, fresh] = [900, 30].map(|age| {
            let mut surface = read("pending", json!(age));
            surface["components"] = json!({"surface": format!("s{age}")});
            surface
        });
        assert_eq!(
            verdict(json!({"surfaces": [old.clone(), read("none", json!(30))]})),
            settles_nothing("s900 class `pending` from 900s ago")
        );
        assert_eq!(
            verdict(json!({"surfaces": [old, fresh]})),
            Ok(drift("pending", "s30 `pending`"))
        );
    }

    /// `health` and `release` answer per surface: drift anywhere is drift, and
    /// its absence needs every surface.
    #[test]
    fn a_per_surface_answer_is_read_by_its_worst_surface() {
        let surface = |name: &str, class: &str, coverage: f64| {
            json!({
                "drift_class": class,
                "coverage": coverage,
                "components": {"surface": name},
            })
        };
        assert_eq!(
            verdict(json!({"surfaces": [
                surface("coord-prod", "none", 1.0),
                surface("web-prod", "none", 1.0),
            ]})),
            Ok(DriftClass::NoDrift)
        );
        for (mild, bad) in [
            ("benign_add", "pending"),
            ("orphaned-env", "in_place"),
            ("in_place", "divergent"),
            ("pending", "active_negation"),
            ("missing-env", "missing-secret-grant"),
            ("flag-mismatch", "missing-secret-grant"),
        ] {
            for [first, second] in [[mild, bad], [bad, mild]] {
                assert_eq!(
                    verdict(json!({"surfaces": [
                        surface("vercel", "unknown", 0.0),
                        surface("ecs", first, 0.4),
                        surface("npm", second, 0.4),
                    ]})),
                    Ok(drift(bad, &format!("ecs `{first}`, npm `{second}`"))),
                    "{first}, then {second}"
                );
            }
        }
        assert_eq!(
            verdict(json!({
                "surfaces": [
                    surface("npm", "none", 0.35),
                    surface("ecs", "unknown", 0.25),
                    surface("vercel", "none", 0.0),
                ],
                "unknown_reason": "release observer disabled",
            })),
            Err(
                "coord's answer settles nothing about the twin sub-space `deps`: \
                 ecs class `unknown`, vercel class `none` with no coverage \
                 (release observer disabled)"
                    .to_string()
            )
        );
        let mut web = surface("ecs", "pending", 0.4);
        web["components"]["target"] = json!("prod/web");
        assert_eq!(
            verdict(json!({"surfaces": [web]})),
            Ok(drift("pending", "ecs prod/web `pending`"))
        );
        // A class at the top is the tool's own verdict over its surfaces.
        assert_eq!(
            verdict(json!({
                "drift_class": "none",
                "coverage": 0.4,
                "surfaces": [surface("ecs", "pending", 1.0)],
            })),
            Ok(DriftClass::NoDrift)
        );
    }

    /// Coord's class for `client_telemetry` is the worst of the invariants it could
    /// read, and its coverage the mean over all, so a clean one hides the others.
    #[test]
    fn an_invariant_that_coord_could_not_read_is_not_clean() {
        let telemetry = |class: &str, coverage: f64, invariants: [(&str, &str, f64); 3]| {
            let mut answer = json!({
                "drift_class": class,
                "coverage": coverage,
                "components": {"coverage_rule": "mean_over_invariants"},
                "invariants": [],
            });
            for (name, class, coverage) in invariants {
                let part = json!({
                    "drift_class": class,
                    "coverage": coverage,
                    "components": {"surface": "web"},
                });
                if !name.is_empty() {
                    answer[name] = part.clone();
                }
                answer["invariants"].as_array_mut().unwrap().push(part);
            }
            verdict(answer)
        };
        assert_eq!(
            telemetry(
                "none",
                1.0,
                [
                    ("cors_health", "none", 1.0),
                    ("error_budget", "none", 1.0),
                    ("host_integrity", "none", 1.0),
                ]
            ),
            Ok(DriftClass::NoDrift)
        );
        assert_eq!(
            telemetry(
                "none",
                0.33,
                [
                    ("cors_health", "unknown", 0.0),
                    ("error_budget", "none", 1.0),
                    ("host_integrity", "unknown", 0.0),
                ]
            ),
            Err(
                "coord's answer settles nothing about the twin sub-space `deps`: \
                 cors_health class `unknown`, host_integrity class `unknown`"
                    .to_string()
            )
        );
        // The names are those of today. An invariant without one counts all the same.
        assert_eq!(
            telemetry(
                "none",
                0.67,
                [
                    ("cors_health", "none", 1.0),
                    ("error_budget", "none", 1.0),
                    ("", "unknown", 0.0),
                ]
            ),
            Err(
                "coord's answer settles nothing about the twin sub-space `deps`: \
                 class `unknown`"
                    .to_string()
            )
        );
        assert_eq!(
            telemetry(
                "in_place",
                0.67,
                [
                    ("cors_health", "unknown", 0.0),
                    ("error_budget", "in_place", 1.0),
                    ("host_integrity", "none", 1.0),
                ]
            ),
            Ok(drift("in_place", "error_budget `in_place`"))
        );
    }

    #[test]
    fn anchor_resource_key_is_unique_per_subtask() {
        let r = uuid::Uuid::nil();
        assert_eq!(
            anchor_resource_key(r, "spec"),
            "orchestration:00000000-0000-0000-0000-000000000000:spec"
        );
        assert_ne!(anchor_resource_key(r, "a"), anchor_resource_key(r, "b"));
    }

    #[test]
    fn drift_subspace_tool_maps_only_tools_that_answer_with_a_class() {
        for (subspace, tool) in [
            ("release", Some("coord_query_release_state")),
            ("schema", Some("coord_query_migration_state")),
            ("infra", Some("coord_query_infra_drift")),
            ("infra_health", Some("coord_query_infra_health_drift")),
            ("config", Some("coord_query_config_state")),
            ("health", Some("coord_query_health")),
            ("deps", Some("coord_query_dependency_state")),
            ("route_serving", Some("coord_query_route_serving_drift")),
            // Not `coord_query_auth_config`, which describes the pool and judges nothing.
            ("auth", Some("coord_query_auth_drift")),
            (
                "client_telemetry",
                Some("coord_query_client_telemetry_drift"),
            ),
            ("worktree", None),
            ("definitely-unknown", None),
        ] {
            assert_eq!(drift_subspace_tool(subspace), tool, "{subspace}");
        }
    }

    #[test]
    fn extract_tool_payload_unwraps_content_text_json() {
        // structuredContent wins.
        let r = json!({"structuredContent": {"drift_class": "none"}});
        assert_eq!(extract_tool_payload(r), json!({"drift_class": "none"}));
        // else first content[].text parsed as JSON.
        let r2 = json!({"content": [{"type": "text", "text": "{\"drift_class\":\"pending\"}"}]});
        assert_eq!(extract_tool_payload(r2), json!({"drift_class": "pending"}));
        // else raw.
        let r3 = json!({"gate_id": "g1"});
        assert_eq!(extract_tool_payload(r3.clone()), r3);
    }
}
