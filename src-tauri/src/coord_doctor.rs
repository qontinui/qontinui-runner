//! `coord doctor` — one-command runner self-check for coord access + gate
//! registration (plan 2026-06-13 Phase 4).
//!
//! Runs ELEVEN ordered checks: seven BLOCKING ones that stop at the first red
//! and report that link + its fix, plus four ADVISORY ones that always run
//! (warnings that never change the verdict — see [`CheckResult::advisory`]).
//! One of the blocking checks — `coord_reachable` — is additionally
//! `always_run`: it is the only check that leaves this machine, so its input
//! cannot be invalidated by an earlier red, and it executes even behind one
//! while still blocking when IT is red (see [`CheckSpec::always_run`]).
//! Green on every blocking check ⇒ "this runner can set gates." The output is
//! copy-pasteable and **identical across machines**, so MSI / spaceship / a
//! fresh box all self-diagnose the same way.
//!
//! # Why this lives in the lib crate
//!
//! Two consumers need it: the headless standalone bin (`src/bin/coord_doctor.rs`)
//! and the in-app Tauri command (`crate::coord_doctor_cmd` in the runner
//! binary). A `src/bin/*` crate cannot import the runner binary's module tree,
//! so the reusable core (types + the first-red-stops DRIVER + the report
//! FORMATTER + `diagnose`) lives here in `qontinui_runner_lib` where both can
//! reach it.
//!
//! The checks reuse the same on-disk + secure-storage state the live predicates
//! read (`auth`, `pair`, `secure_storage`, `profiles` are all lib modules that
//! compile into the runner binary too), so the bin and the Tauri command
//! produce the SAME report. The one fact only the running runtime knows — the
//! ACTUALLY-BOUND API port (check 6) — is injected via [`DoctorInputs`]: the
//! Tauri command passes the live `coord_mcp::resolve_bound_api_port()`, the
//! standalone bin passes `None` (and check 6 honestly reports "bound port
//! unknown — run from inside the running runner").

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use base64::Engine as _;

// ===========================================================================
// Result types (pure data — serialize straight to the Tauri command / JSON)
// ===========================================================================

/// One check's outcome. `name` identifies the link; `ok` is the verdict;
/// `detail` is a one-line human explanation; `fix` is the actionable next step
/// (only meaningful when `!ok`, but always carried so the report is uniform).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CheckResult {
    pub name: String,
    pub ok: bool,
    pub detail: String,
    pub fix: String,
    /// A failure here is a WARNING, not a blocker: it does not stop the chain
    /// and does not flip [`DoctorReport::overall_ok`].
    ///
    /// This report answers exactly one question — "can this runner set gates?"
    /// — so a red must mean "no". Hygiene findings (an inherited Claude
    /// session marker, say) are worth surfacing but do not stop gate
    /// registration, and reporting one as `BLOCKED` would make the report lie
    /// about its own subject. Defaults to `false`; `serde` omits it so the
    /// existing JSON shape is unchanged for blocking checks.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub advisory: bool,
}

/// The whole self-check: the ordered checks actually RUN (the driver stops
/// after the first red, so later checks are absent), plus the overall verdict.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DoctorReport {
    pub checks: Vec<CheckResult>,
    pub overall_ok: bool,
}

impl DoctorReport {
    /// Render the copy-pasteable, machine-identical text report. The ordering
    /// and the trailing verdict line are the contract — keep them stable so
    /// the output diffs cleanly across machines.
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("coord doctor — runner gate-access self-check\n");
        out.push_str("============================================\n");
        for (i, c) in self.checks.iter().enumerate() {
            let mark = match (c.ok, c.advisory) {
                (true, _) => "PASS",
                (false, true) => "WARN",
                (false, false) => "FAIL",
            };
            out.push_str(&format!(
                "{}. [{}] {} — {}\n",
                i + 1,
                mark,
                c.name,
                c.detail
            ));
            if !c.ok {
                out.push_str(&format!("      fix: {}\n", c.fix));
            }
        }
        out.push_str("--------------------------------------------\n");
        if self.overall_ok {
            out.push_str("OK: this runner can set gates.\n");
            // Advisory reds do not change the verdict, but a silent warning is
            // a warning nobody acts on — name them under the OK line.
            let warned: Vec<&str> = self
                .checks
                .iter()
                .filter(|c| !c.ok && c.advisory)
                .map(|c| c.name.as_str())
                .collect();
            if !warned.is_empty() {
                out.push_str(&format!(
                    "   (warnings, not blocking: {})\n",
                    warned.join(", ")
                ));
            }
        } else {
            // The first BLOCKING red is the one to fix; name it again so a
            // glance at the last line is enough. Advisory reds are skipped
            // here — they never blocked anything.
            let first_red = self.checks.iter().find(|c| !c.ok && !c.advisory);
            match first_red {
                Some(c) => out.push_str(&format!("BLOCKED at: {} — {}\n", c.name, c.fix)),
                None => out.push_str("BLOCKED (no check ran).\n"),
            }
        }
        out
    }
}

// ===========================================================================
// Pure first-red-stops driver (injectable check fns → unit-testable)
// ===========================================================================

/// What running one check produced: the verdict, the human detail, and —
/// optionally — a fix that REFINES the check's static one.
///
/// # Why a check may override its own fix
///
/// The blocked report's last line is `BLOCKED at: <name> — <fix>`, so `fix` is
/// the string an operator actually acts on. For most checks one static
/// remediation covers every way they can fail, and sourcing it from
/// [`CHECK_SPECS`] is what stops the generated onboarding doc drifting from
/// the live report.
///
/// The tier check is the exception, and it is the exception for the same
/// NO-DOWNGRADE reason the tri-state [`crate::profiles::TierRead`] exists:
/// "settings.json is unreadable" and "the tier is set to local" are different
/// faults with genuinely different fixes, and telling an operator with a
/// corrupt settings.json to "set the runner tier" sends them to the wrong
/// place. A check that can distinguish its failures must be able to say so.
///
/// `None` (the common case — `From<(bool, String)>` produces it) means "use
/// the static spec fix".
pub struct CheckOutcome {
    pub ok: bool,
    pub detail: String,
    pub fix: Option<String>,
}

impl From<(bool, String)> for CheckOutcome {
    fn from((ok, detail): (bool, String)) -> Self {
        Self {
            ok,
            detail,
            fix: None,
        }
    }
}

/// A single check: a static name + fix, plus a thunk that runs the predicate
/// and returns a [`CheckOutcome`] (a bare `(ok, detail)` tuple converts into
/// one). The thunk is `FnOnce` so a check can own resources; the driver only
/// ever calls it once.
pub struct Check<'a> {
    pub name: &'static str,
    pub fix: &'static str,
    pub run: Box<dyn FnOnce() -> CheckOutcome + 'a>,
    /// See [`CheckResult::advisory`]. Constructed via [`Check::advisory`].
    pub advisory: bool,
    /// See [`CheckSpec::always_run`]: run this check even after an earlier
    /// BLOCKING check went red. Independent of `advisory`.
    pub always_run: bool,
}

impl<'a> Check<'a> {
    /// A BLOCKING check: a failure stops the chain and fails the report.
    pub fn new<R: Into<CheckOutcome>>(
        name: &'static str,
        fix: &'static str,
        run: impl FnOnce() -> R + 'a,
    ) -> Self {
        Self {
            name,
            fix,
            run: Box::new(move || run().into()),
            advisory: false,
            always_run: false,
        }
    }

    /// An ADVISORY check: a failure is reported as a warning, but the chain
    /// continues and the overall verdict is unaffected. Use for findings that
    /// are worth an operator's attention yet do not stop this runner from
    /// registering gates.
    pub fn advisory<R: Into<CheckOutcome>>(
        name: &'static str,
        fix: &'static str,
        run: impl FnOnce() -> R + 'a,
    ) -> Self {
        Self {
            name,
            fix,
            run: Box::new(move || run().into()),
            advisory: true,
            always_run: false,
        }
    }

    /// Build a check from its [`CheckSpec`], taking `name`, `fix` AND
    /// `advisory` from the table.
    ///
    /// Preferred over hand-picking [`Check::new`] vs [`Check::advisory`]: the
    /// spec table is what the onboarding doc renders from, so choosing the
    /// constructor independently lets the doc claim a check blocks while the
    /// live chain treats it as advisory (or vice versa). Here they are one
    /// value.
    pub fn from_spec<R: Into<CheckOutcome>>(
        spec: &'static CheckSpec,
        run: impl FnOnce() -> R + 'a,
    ) -> Self {
        Self {
            name: spec.name,
            fix: spec.fix,
            run: Box::new(move || run().into()),
            advisory: spec.advisory,
            // Taken from the table for the same reason `advisory` is: the doc
            // renders from the spec, so a hand-picked value here could let the
            // doc and the live chain disagree about which checks are reachable.
            always_run: spec.always_run,
        }
    }
}

/// Run `checks` in order. The first red in a BLOCKING check stops the rest of
/// the blocking chain (each one presupposes the previous, so running on is
/// noise). **Advisory checks always run**, even after a blocking red.
///
/// That asymmetry is deliberate. An advisory check is independent of the
/// credential chain — an inherited env marker has nothing to do with whether
/// you are signed in — so gating it behind "everything else is green" would
/// hide it on exactly the misconfigured machines most likely to have it. A
/// detector that silently does not run is the failure class this whole plan
/// exists to fix (`2026-07-28-runner-transcript-persistence-env-leak` §5: the
/// leak "ran indefinitely because nothing watched for it").
///
/// Returns a [`DoctorReport`] whose `checks` are the blocking prefix that ran
/// PLUS every advisory check. Pure over the injected closures — the unit tests
/// drive it with fake checks to assert this without any live runner.
pub fn run_checks(checks: Vec<Check<'_>>) -> DoctorReport {
    let mut results = Vec::with_capacity(checks.len());
    let mut overall_ok = true;
    let mut blocked = false;
    for check in checks {
        // A blocking red suppresses the remaining BLOCKING checks — except
        // the ones that declare themselves independent of everything before
        // them. `always_run` is NOT a second spelling of `advisory`: such a
        // check still contributes to `overall_ok`, so a red in it still
        // blocks. What it buys is that the check EXECUTES, which is the whole
        // of the `coord_reachable` defect (plan
        // `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
        // Phase 5a).
        if blocked && !check.advisory && !check.always_run {
            continue;
        }
        let name = check.name;
        let spec_fix = check.fix;
        let advisory = check.advisory;
        let outcome = (check.run)();
        let ok = outcome.ok;
        results.push(CheckResult {
            name: name.to_string(),
            ok,
            detail: outcome.detail,
            // A check that can distinguish its own failure modes may REFINE
            // the static fix (see [`CheckOutcome::fix`]); everything else
            // reports the spec's, which is what keeps the generated
            // onboarding doc and the live report in step.
            fix: outcome.fix.unwrap_or_else(|| spec_fix.to_string()),
            advisory,
        });
        if !ok && !advisory {
            overall_ok = false;
            blocked = true;
        }
    }
    DoctorReport {
        checks: results,
        overall_ok,
    }
}

// ===========================================================================
// Single source of truth — the static spec for each of the 11 checks.
//
// `name` and `fix` are sourced FROM here by `diagnose()` (so the live report
// can't drift from this table), and the onboarding doc is GENERATED from here
// (so the doc can't drift from the report). `title` + `verifies` are the
// human-readable, doc-only fields. A test asserts the live `diagnose()` chain
// and `CHECK_SPECS` agree on order + names, so adding/removing/reordering a
// check without updating this table fails the build.
// ===========================================================================

/// The static, doc-and-report-shared spec for one doctor check. `name`/`fix`
/// are the SAME strings the live `Check` carries (sourced here by `diagnose`);
/// `title` + `verifies` are the human-readable description rendered into the
/// onboarding doc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckSpec {
    /// Stable machine name (matches the live `CheckResult::name`).
    pub name: &'static str,
    /// Short human title for the doc section heading.
    pub title: &'static str,
    /// One-line "what this verifies" description for the doc.
    pub verifies: &'static str,
    /// Actionable fix (matches the live `CheckResult::fix`).
    pub fix: &'static str,
    /// Whether this check is ADVISORY (see [`CheckResult::advisory`]).
    ///
    /// `diagnose()` picks `Check::advisory` vs `Check::new` FROM this flag, so
    /// the table and the live chain cannot disagree about which checks block.
    pub advisory: bool,
    /// Whether this check runs even after an earlier BLOCKING check went red.
    ///
    /// Orthogonal to `advisory`, and the two answer different questions:
    /// `advisory` is "may a red here withhold gate access?", `always_run` is
    /// "is this check's input independent of everything before it?". A check
    /// that dials a remote service is independent of every LOCAL check, so
    /// suppressing it on a local red discards the one signal that would
    /// separate "your config is stale" from "coord is down".
    ///
    /// An `always_run` check that is NOT advisory still blocks when it is red —
    /// that combination is the point.
    pub always_run: bool,
}

/// The 11 checks in `diagnose()` order. THE single source of truth for check
/// names + fixes (the live report sources them here) and for the onboarding
/// doc (which is generated from here). Index 6 (check 7, device-JWT-live) is
/// also the source the `DEVICE_JWT_LIVE_CHECK_NAME`/`_FIX` constants derive
/// from — see the consts below and the `device_jwt_live_spec_matches_constants` test.
pub const CHECK_SPECS: &[CheckSpec] = &[
    CheckSpec {
        name: "claude_account",
        title: "Claude account signed in",
        verifies: "a Claude account with live credentials is present \
                   (a valid ~/.claude/.credentials.json)",
        fix: "run /login",
        advisory: false,
        always_run: false,
    },
    CheckSpec {
        name: "tier",
        title: "Runner tier is Qontinui account",
        verifies: "the runner tier RESOLVES to qontinui_account — either \
                   settings.json::tier says so, or the shared inference \
                   (`profiles::infer_tier`: a device pairing, or a legacy \
                   web_integration.runner_token) supplies it on a document that \
                   records no explicit operator choice. When a box that IS \
                   credentialed still resolves non-account, the report says so \
                   — \"credentialed but not authorized\" is a different failure \
                   from \"no credential\" and has a different fix",
        fix: "set runner tier to Qontinui account — app: Settings \u{2192} Account; \
              headless: `qontinui_profile device pair --pair-code <code>` promotes \
              it, or launch with QONTINUI_SERVER_MODE=1; if this box is already \
              paired and still reads non-account, a tier choice is pinning it \
              \u{2014} run `qontinui_profile tier --clear-choice`, or, on a \
              `local_provider` document (which clearing alone does not re-open), \
              `qontinui_profile tier --set qontinui_account`",
        advisory: false,
        always_run: false,
    },
    CheckSpec {
        name: "credential_store_readable",
        title: "Credential store readable",
        verifies: "the credential store (OS keychain / on-disk slot) can be \
                   READ — placed ahead of every bearer-consuming check so an \
                   unreadable store reports itself instead of being \
                   misdiagnosed as 'not signed in' or 'no tenant'",
        fix: "credential store unreadable — check file permissions / OS keychain access",
        advisory: false,
        always_run: false,
    },
    CheckSpec {
        name: "paired_signed_in",
        title: "Paired and signed in",
        verifies: "paired_user.json is present and a bearer is stored in the \
                   access-token slot",
        fix: "sign in / re-pair",
        advisory: false,
        always_run: false,
    },
    CheckSpec {
        name: "tenant_resolvable",
        title: "Tenant resolvable",
        verifies: "a tenant_id resolves from the OAuth/runner-bearer claim, the \
                   outgoing device-JWT, or machine.json::active_tenant_id",
        fix: "machine.json missing active_tenant_id",
        advisory: false,
        always_run: false,
    },
    CheckSpec {
        name: "tenant_bindings",
        title: "Tenant bindings in step with coord, and a usable slot for each",
        verifies: "which tenants this device is paired to AND which of them it \
                   can actually act in, from THREE sides: the local binding set \
                   in paired_user.json (no network), the server-side set coord \
                   serves on GET /coord/devices/:id/state \u{2014} the read the \
                   register heartbeat reconciles the local set against every 30s \
                   \u{2014} and the per-tenant device-JWT SLOT census this \
                   device holds, each slot classed usable / present-but-dead / \
                   absent (validity, not presence). The bindings-vs-slots \
                   difference is reported in BOTH directions: a tenant coord \
                   binds that has no usable slot is one a session can see and \
                   cannot work in; a slot held for a tenant coord does not bind \
                   is a stale credential. Coord's `tenant_ids` is tri-state and \
                   is reported as such: `null` is UNKNOWN (coord did not hydrate \
                   bindings), `[]` is ZERO bindings, never the other way round; \
                   an unreadable slot store is likewise UNKNOWN, never zero \
                   slots, and a difference is computed only when BOTH sides are \
                   measured. A device that is not paired reports NOT APPLICABLE",
        fix: "a local/coord drift closes on the next register heartbeat \
              (fleet.rs heartbeat \u{2192} pair::reconcile_paired_bindings): \
              local-only entries are dropped with their JWT slots, and a \
              coord-only binding is one this runner holds no device-JWT for \
              \u{2014} pair for that tenant (`qontinui_profile device pair \
              --pair-code <code>`) to enable its sessions. A coord binding whose \
              slot reads `absent` was never issued \u{2014} pair for that \
              tenant; one that reads `present-but-dead` was issued and rotted \
              \u{2014} the device-JWT refresher clears and re-derives it, or \
              re-pair. A coord side that reads UNKNOWN was not measured: the \
              detail names why (no live device JWT, coord unreachable, or coord \
              answered without hydrating `tenant_ids`) \u{2014} see \
              device_jwt_live and coord_reachable",
        advisory: true,
        always_run: false,
    },
    CheckSpec {
        name: "device_jwt_live",
        title: "Coord device JWT live",
        verifies: "a live coord device JWT is present in the access-token slot \
                   and has not expired",
        fix: "kick refresher / re-pair",
        advisory: false,
        always_run: false,
    },
    CheckSpec {
        name: "mcp_json_valid",
        title: ".mcp.json valid",
        verifies: "the session .mcp.json coord-mcp port equals the bound API \
                   port, its nonce is a registered proxy key, and the bearer is \
                   a coord device JWT",
        fix: "stale config — reprovision",
        // ADVISORY. This check's subject is a TRANSPORT ARTIFACT — the
        // loopback `/coord-mcp` proxy config — and exactly one transport at
        // that. A red here does not answer the report's only question ("can
        // this runner set gates?") with "no": measured on a headless box
        // 2026-08-24, the doctor reported `BLOCKED at: mcp_json_valid` while
        // the very credential it had just PASSED served all 72 coord tools,
        // `coord_register_gate` among them, straight against the direct
        // `/mcp` door with no proxy, no nonce and no `.mcp.json` anywhere on
        // the machine.
        //
        // Blocking on it also made the standalone bin structurally incapable
        // of a green verdict: the bin always passes `bound_api_port: None`
        // (`bin/coord_doctor.rs`), and EVERY arm of `mcp_json_check` is red in
        // that case, so `overall_ok` could never be true on any machine in any
        // credential state.
        //
        // What replaces it as the gate is STRONGER, not weaker: `coord_reachable`
        // is a real end-to-end round-trip against coord with the real bearer,
        // it still BLOCKS, and (since it is `always_run`) it now actually
        // executes. Demoting this check loses no diagnostic — an advisory red
        // still runs and still prints; it stops being TERMINAL.
        advisory: true,
        always_run: false,
    },
    CheckSpec {
        name: "coord_reachable",
        title: "Coord reachable",
        verifies: "a one-shot tools/list JSON-RPC round-trips 200 against the \
                   configured coord /mcp endpoint, using the SAME bearer the \
                   coord-mcp proxy would select",
        fix: "coord unreachable",
        advisory: false,
        // ALWAYS RUN — plan
        // `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
        // Phase 5a, absorbing
        // `2026-08-24-coord-doctor-blocks-on-a-proxy-artifact-and-never-probes-the-direct-door`.
        //
        // `run_checks` skips every remaining check once a BLOCKING one goes
        // red. This is check 8, behind seven blocking checks — so ANY red in
        // 1-7 suppressed it, and it is the ONLY check that probes the direct
        // coord `/mcp` door. It had therefore effectively never executed on a
        // box with a problem, which is the only kind of box anyone runs the
        // doctor on. Most pointedly, `mcp_json_valid` (7) is a check on a
        // PROXY ARTIFACT, and this probe does not use the proxy at all.
        //
        // ADVISORY WOULD BE THE WRONG FIX and was tried first. It makes the
        // check run, but it also removes it from the blocking set — so a
        // runner that genuinely cannot reach coord would start reporting that
        // it can register gates. `always_run` keeps both properties: the check
        // executes whatever preceded it, AND a red still blocks.
        always_run: true,
    },
    CheckSpec {
        name: "no_inherited_session_markers",
        title: "No inherited Claude session markers",
        verifies: "this runner process did NOT inherit Claude Code's \
                   process-topology markers (CLAUDECODE, \
                   CLAUDE_CODE_CHILD_SESSION) from whatever launched it — a \
                   marked runner is mislabelled as a nested session",
        fix: "restart the runner from a shell without the markers (via \
              dev-start.ps1 / the supervisor); spawns are stripped either way",
        advisory: true,
        always_run: false,
    },
    CheckSpec {
        name: "mcp_json_not_dcr_escalating",
        title: ".mcp.json carries the non-escalating header shape",
        verifies: "the coord-mcp proxy .mcp.json carries the nonce in a static \
                   `Authorization: Bearer` header, not only in the legacy \
                   `X-Coord-Mcp-Proxy-Key` one — a legacy-only file \
                   authenticates fine today and still makes the next MCP \
                   client launched against it escalate a stale-key 401 into \
                   OAuth discovery, Dynamic Client Registration, this runner's \
                   own 404, and a durable client-side poison entry",
        fix: "spawn a terminal in that workdir (every session spawn rewrites \
              the file through the current emitter), or restart the runner so \
              the boot self-heal upgrades it in place with the same nonce",
        advisory: true,
        always_run: false,
    },
];

/// Look up a [`CheckSpec`] by name at construction time. Panics if the name is
/// absent — `diagnose()` only ever passes literals that ARE in `CHECK_SPECS`,
/// and a missing entry is a programming error that should fail loudly (the
/// `diagnose_order_matches_specs` test would also catch it).
fn spec(name: &'static str) -> &'static CheckSpec {
    CHECK_SPECS
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no CHECK_SPECS entry for check {name:?}"))
}

// ===========================================================================
// Onboarding doc generator — emits the new-runner provisioning checklist as
// markdown straight from CHECK_SPECS, so the doc and the live `coord doctor`
// report can never drift. Checked in at `docs/runner-onboarding.md` and
// enforced fresh by `.github/workflows/onboarding-doc-fresh.yml`.
// ===========================================================================

/// Render the new-runner onboarding / provisioning checklist as markdown,
/// generated entirely from [`CHECK_SPECS`]. The output is byte-stable so a CI
/// gate can diff the checked-in `docs/runner-onboarding.md` against a fresh
/// regen. Emit it via `coord_doctor --onboarding-doc`.
pub fn render_onboarding_doc() -> String {
    let mut out = String::new();
    out.push_str("# Runner onboarding — coord access checklist\n\n");
    out.push_str(
        "This is the checklist a fresh runner must satisfy before it can reach \
         coord and set gates. Each item below is one of the ordered checks run \
         by `coord doctor` (plan 2026-06-13 Phase 4/5). A runner is not \
         provisioning-complete until **all** of them pass.\n\n",
    );
    out.push_str(
        "<!-- GENERATED FILE — do not edit by hand. Regenerate via \
         `coord_doctor --onboarding-doc` (or \
         `cargo run --bin coord_doctor -- --onboarding-doc > docs/runner-onboarding.md`). \
         The source of truth is `CHECK_SPECS` in \
         `src-tauri/src/coord_doctor.rs`. -->\n\n",
    );
    out.push_str("## Provisioning checklist\n\n");
    for (i, s) in CHECK_SPECS.iter().enumerate() {
        // Three states now, not two — `always_run` is orthogonal to `advisory`
        // (plan `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
        // Phase 5a). A doc that kept saying "blocking checks stop at the first
        // failure" while one of them no longer does would be a document lying
        // about behaviour, which is the defect class that plan exists to end.
        let suffix = if s.advisory {
            " — ADVISORY"
        } else if s.always_run {
            " — BLOCKING, ALWAYS RUNS"
        } else {
            ""
        };
        out.push_str(&format!(
            "### {}. {} (`{}`){}\n\n",
            i + 1,
            s.title,
            s.name,
            suffix
        ));
        out.push_str(&format!("Verifies: {}\n\n", s.verifies));
        if s.advisory {
            out.push_str(
                "Advisory: a failure here is a **warning**, not a blocker — it does not \
                 stop gate registration and does not fail the report. It also runs even \
                 when an earlier check went red.\n\n",
            );
        } else if s.always_run {
            out.push_str(
                "Always runs: this check's input does not depend on any check before it, \
                 so an earlier red does not suppress it. It is still **blocking** — a \
                 failure here withholds gate registration exactly as any other blocking \
                 check does.\n\n",
            );
        }
        out.push_str(&format!("**Fix:** {}\n\n", s.fix));
    }
    // Static trailer (plan `2026-09-03-coord-mcp-403-names-its-own-cause`
    // Phase 3): the one convention a `-32601` reader who opens this checklist
    // needs that no CHECK_SPECS entry can carry, because it is about what a
    // LANDED PR has not yet done rather than about this box's provisioning.
    out.push_str("## Allowlist changes land before they are delivered\n\n");
    out.push_str(
        "`COORD_MCP_ALLOWED_TOOLS` and `COORD_MCP_DELIBERATE_EXCLUSIONS` \
         (`src-tauri/src/mcp_api.rs`) are compiled into the runner binary. A PR \
         that edits either list is **not delivered when it lands**: every box \
         keeps refusing the tool with `-32601` until it rebuilds from a sha that \
         contains the change (measured 2026-08-24..28: runner#1127 landed on the \
         24th and the primary still served a build 101 commits behind on the \
         28th, refusing all nine tools it had added). So the session that lands \
         such a PR registers a `runner_served_sha` gate per device that must \
         serve it — `{\"kind\": \"runner_served_sha\", \"device_id\": \"<device>\", \
         \"repo\": \"qontinui/qontinui-runner\", \"expected_sha\": \"<landed sha>\"}` \
         (the pattern gate `65292ba0` used for #1127) — and reports the gate_id \
         in full. Until that gate clears, a `-32601` for the tool on that box \
         carries `data.cause: \"stale_binary\"`, which is the refusal saying the \
         same thing; `GET /coord-mcp/tool-policy` shows the lists this binary \
         actually compiled. Convention detail: the doc comments above both \
         consts, and `coord-gates-and-access.md` in `qontinui-claude-config`.\n\n",
    );
    out.push_str("---\n\n");
    out.push_str(
        "`coord doctor` runs these checks live. The **blocking** checks stop at the \
         first failure, naming that one link plus its fix — except any marked ALWAYS \
         RUNS, which are blocking but independent of everything before them, so they \
         execute anyway; **advisory** checks always run and only ever warn. Run it from \
         **Settings → Account** in the runner app, or headless via the `coord_doctor` \
         bin (`cargo run --bin coord_doctor`). Green on all of them ⇒ this runner can \
         set gates.\n",
    );
    out
}

// ===========================================================================
// Real wiring — the 11 checks, reusing existing predicates / on-disk state.
// ===========================================================================

/// Runtime-only facts the lib can't observe on its own. Injected so the Tauri
/// command (running inside the live runner) and the standalone bin produce the
/// same report shape, differing only where the bin genuinely cannot know the
/// live bound port.
#[derive(Debug, Clone, Default)]
pub struct DoctorInputs {
    /// The runner's ACTUALLY-BOUND loopback API port, from the live managed
    /// `AppState` (`coord_mcp::resolve_bound_api_port()`). `None` from the
    /// standalone bin (no running runtime) ⇒ `mcp_json_valid` reports the port
    /// as unverifiable rather than guessing. That check is ADVISORY, so a
    /// `None` here no longer withholds the verdict — see its `CHECK_SPECS`
    /// entry.
    pub bound_api_port: Option<u16>,
    /// Optional explicit Claude config dir to check for check 1; `None` means
    /// "the ambient default location" (matches the spawn path's behavior).
    pub claude_config_dir: Option<String>,
}

/// Run the full self-check and return the structured report.
///
/// [`CHECK_SPECS`] is the single source of truth for how many checks there are,
/// what order they run in, and which of them block — this list is a reading
/// guide to the CANONICAL STATE each one reuses, deliberately NOT a numbering.
/// It carried hand-written ordinals against a table that had since grown twice,
/// so every number in it was wrong; the ordinals are gone rather than
/// re-synchronised, because the table is what the report and the generated
/// `docs/runner-onboarding.md` both render from.
///
/// Each check reuses the canonical state:
/// - **Claude account** — `.credentials.json` validity (same paths + expiry
///   logic as `ai_provider::oauth_refresh::default_location_has_valid_credentials`).
/// - **Tier** — the tier RESOLVES to `qontinui_account`
///   (`profiles::read_runner_tier`, which applies the shared inference),
///   tri-state so an unreadable settings.json reports as UNKNOWN rather than
///   `local`. On a non-account tier it also reports the box's credential state,
///   so "credentialed but NOT authorized" reads differently from "no
///   credential" — see [`tier_check_verdict`].
/// - **Credential store readable** — a store read ERROR is reported as itself,
///   ahead of every bearer-consuming check it would otherwise misdiagnose.
/// - **Paired + signed in** — `paired_user.json`
///   (`pair::read_paired_user_id_from_disk`) + a bearer in the access-token
///   slot (`auth::AuthManager::get_access_token`).
/// - **Tenant resolvable** — OAuth claim → outgoing-JWT claim →
///   `machine.json::active_tenant_id` (mirrors
///   `device_jwt_refresher::resolve_pair_tenant_id`).
/// - **Tenant bindings** (ADVISORY) — the local binding set
///   (`pair::read_paired_binding_tenant_ids`) against coord's
///   (`GET /coord/devices/:id/state` `tenant_ids`, tri-state kept honest),
///   AND coord's set against the per-tenant device-JWT slot census
///   ([`read_local_slot_census`]) in both directions, so a tenant this device
///   is bound to but holds no usable credential for is named rather than
///   silent; a drift, a divergence, or an UNKNOWN on either side warns — see
///   [`tenant_bindings_verdict`].
/// - **Device JWT live** — `auth::AuthManager::device_jwt_is_live()` ==
///   `Ok(true)`: a token is present and has not expired.
/// - **`.mcp.json` valid** (ADVISORY) — its coord-mcp port == the bound port
///   AND its nonce is registered + the bearer is a device JWT (mirrors
///   `coord_mcp::proxy_request_gate`). One transport's config artifact, so a
///   red here warns rather than blocking.
/// - **Coord reachable** (BLOCKING, `always_run`) — a one-shot `tools/list`
///   round-trips 200 against the configured coord `/mcp` endpoint with the real
///   bearer. This is the end-to-end gate the verdict rests on, and it executes
///   even behind an earlier red.
/// - Plus the two advisory hygiene checks (inherited session markers, and the
///   `.mcp.json` DCR-escalating header shape).
pub fn diagnose(inputs: &DoctorInputs) -> DoctorReport {
    run_checks(build_checks(inputs))
}

/// Build the live check chain WITHOUT running it.
///
/// Split out of [`diagnose`] so a test can inspect what the chain actually
/// declares — `advisory` and, crucially, `always_run` — without executing ten
/// predicates that touch the credential store and the network. That is not a
/// convenience: a check whose `always_run` was silently dropped is exactly one
/// that may never APPEAR in a `DoctorReport`, so a test that reads results
/// cannot see the defect, while a test that reads the chain can.
fn build_checks(inputs: &DoctorInputs) -> Vec<Check<'_>> {
    let cfg_dir = inputs.claude_config_dir.clone();
    let bound_port = inputs.bound_api_port;

    // Each check sources its `name`/`fix` from the matching `CHECK_SPECS`
    // entry so the live report can never drift from the generated doc.
    let s_claude = spec("claude_account");
    let s_tier = spec("tier");
    let s_cred_store = spec("credential_store_readable");
    let s_paired = spec("paired_signed_in");
    let s_tenant = spec("tenant_resolvable");
    let s_bindings = spec("tenant_bindings");
    let s_mcp = spec("mcp_json_valid");
    let s_coord = spec("coord_reachable");
    let s_markers = spec("no_inherited_session_markers");
    let s_dcr = spec("mcp_json_not_dcr_escalating");

    // ONE credential-store read, lazily taken, shared by check 2 (tier) and
    // check 3 (credential_store_readable). See [`SharedTokenProbe`].
    //
    // M4 / NO-DOWNGRADE is UNAFFECTED: the check ORDER below is unchanged, so
    // `credential_store_readable` still sits ahead of every bearer-CONSUMING
    // check. Sharing the read does not move it; the tier check consumes no
    // bearer, it only reports whether one is there.
    let token_probe = SharedTokenProbe::default();

    let checks = vec![
        Check::new(s_claude.name, s_claude.fix, move || {
            let ok = claude_account_has_valid_credentials(cfg_dir.as_deref());
            if ok {
                (
                    true,
                    "a Claude account with live credentials is present".into(),
                )
            } else {
                (
                    false,
                    "no authenticated Claude account (no valid ~/.claude/.credentials.json and no long-lived CLAUDE_CODE_OAUTH_TOKEN)".into(),
                )
            }
        }),
        // The tier check reports the WHOLE truth: not just the field, but what
        // the box's credential state says about it. A paired, tenant-bound,
        // bearer-holding box that reads `local` is "credentialed but NOT
        // authorized" — a materially different failure from "this box has no
        // credential", with a different fix. The verdict itself is the pure
        // `tier_check_verdict`; this closure only gathers the observations.
        {
            let probe = token_probe.clone();
            Check::new(s_tier.name, s_tier.fix, move || {
                let tier = read_runner_tier();
                // A tier that already resolves to qontinui_account needs no
                // evidence to explain itself, so the credential store is not
                // touched at all on the green path.
                if tier.known() == Some(crate::profiles::QONTINUI_ACCOUNT_TIER) {
                    return tier_check_verdict(&tier, &TierEvidence::default());
                }
                let evidence = TierEvidence {
                    // `pair::device_is_paired` is a plain `paired_user.json`
                    // read — no credential store, no OS keychain — so asking
                    // it here costs the doctor nothing.
                    paired: crate::pair::device_is_paired(),
                    tenant_id: crate::pair::read_paired_tenant_id_from_disk(),
                    credential: CredentialEvidence::from_store_read(probe.read()),
                };
                tier_check_verdict(&tier, &evidence)
            })
        },
        // M4 / NO-DOWNGRADE: the credential-store read is its own check, placed
        // AHEAD of every check that consumes a bearer. Previously each consumer
        // did `get_access_token().ok().unwrap_or_default()` (or `.ok()`),
        // feeding an empty bearer downstream — so an unreadable store was
        // misdiagnosed as "not signed in" / "machine.json missing
        // active_tenant_id" / "bearer is not a device JWT". Since `run_checks`
        // stops at the first red, an unreadable store now reports itself
        // instead of blaming the next check in line.
        {
            // Same ONE store read the tier check above may already have taken
            // (see `SharedTokenProbe`): the two must never disagree about what
            // the store said, and the doctor must not pay for two round-trips.
            let probe = token_probe.clone();
            Check::new(s_cred_store.name, s_cred_store.fix, move || {
                match probe.read() {
                    crate::secure_storage::StoredTokenRead::Unreadable(e) => (
                        false,
                        format!(
                            "credential store could not be read ({e}) — every check \
                             below would misreport as 'not signed in' / 'no tenant'. \
                             The runner has NOT been signed out."
                        ),
                    ),
                    _ => (true, "credential store is readable".into()),
                }
            })
        },
        {
            let auth_ref = crate::auth::AuthManager::new();
            Check::new(s_paired.name, s_paired.fix, move || {
                // THE heal's predicate (`!device_is_paired`), so this check's
                // "missing / blank / unparseable" wording describes exactly the
                // states `pair::heal_vanished_paired_user` acts on.
                let heal_cause = crate::pair::paired_user_heal_cause();
                let paired = matches!(heal_cause, Ok(None));
                let bearer = auth_ref
                    .get_access_token()
                    .ok()
                    .filter(|t| !t.trim().is_empty())
                    .is_some();
                match (paired, bearer) {
                    (true, true) => (
                        true,
                        "paired_user.json present and a bearer is stored".into(),
                    ),
                    (false, _) => (
                        false,
                        paired_user_missing_detail(
                            &heal_cause,
                            &crate::pair::held_credential_census(),
                        ),
                    ),
                    (true, false) => (
                        false,
                        "paired but access-token slot is empty — sign in".into(),
                    ),
                }
            })
        },
        {
            let auth_ref = crate::auth::AuthManager::new();
            Check::new(s_tenant.name, s_tenant.fix, move || {
                let bearer = match auth_ref.get_access_token() {
                    Ok(b) => b,
                    Err(e) => {
                        return (
                            false,
                            format!(
                                "credential store unreadable ({e}) — the tenant is UNKNOWN, \
                                 not missing; this is not a tenant misconfiguration"
                            ),
                        )
                    }
                };
                match resolve_tenant_for_doctor(&bearer) {
                    Some((tid, src)) => (true, format!("tenant {tid} resolved from {src}")),
                    None => (
                        false,
                        "no tenant_id from OAuth claim, outgoing device-JWT, or \
                             machine.json::active_tenant_id"
                            .into(),
                    ),
                }
            })
        },
        // ADVISORY (flag from CHECK_SPECS via `Check::from_spec`): the check
        // above answers which ONE tenant the default surface resolves to; this
        // one answers which tenants the device is bound to AT ALL, and whether
        // coord agrees. A drift does not withhold gate registration (the
        // pinned slot's JWT still authenticates), so it warns rather than
        // blocks — and, being advisory, it still runs after an earlier red,
        // which is where a stale binding set is most likely to be found.
        Check::from_spec(s_bindings, tenant_bindings_check),
        {
            let auth_ref = crate::auth::AuthManager::new();
            Check::new(
                DEVICE_JWT_LIVE_CHECK_NAME,
                DEVICE_JWT_LIVE_CHECK_FIX,
                move || device_jwt_live_predicate(&auth_ref),
            )
        },
        {
            let auth_ref = crate::auth::AuthManager::new();
            // ADVISORY, and built FROM THE SPEC. `.mcp.json` describes ONE
            // transport (this runner's loopback `/coord-mcp` proxy); its
            // absence or staleness does not establish that gates cannot be
            // set, and `coord_reachable` below proves that end-to-end with the
            // real credential. Under the doctrine at `CheckResult::advisory`, a
            // check whose red does not mean "no" to the report's own question
            // must not be blocking — and this one was, which made the
            // standalone bin structurally incapable of ever printing OK
            // (it always passes `bound_api_port: None`, and every arm of
            // `mcp_json_check` is red in that case).
            Check::from_spec(s_mcp, move || mcp_json_check(bound_port, &auth_ref))
        },
        // ALWAYS-RUN, and built FROM THE SPEC — see `Check::from_spec`.
        // `Check::new` hardcodes `always_run: false`, so building this check
        // with it silently DISCARDED the `always_run: true` the spec table
        // declares, and the 2026-08-31 Phase 5a fix was inert: check 8 still
        // never executed behind a blocking red. `diagnose_order_matches_specs`
        // now cross-checks `always_run` spec-vs-chain so this cannot recur.
        Check::from_spec(s_coord, coord_reachable_check),
        // ADVISORY (flag comes from CHECK_SPECS, see `Check::from_spec`): an
        // inherited marker is worth fixing but does not stop this runner
        // registering gates, so it must not produce a BLOCKED verdict. Being
        // advisory it also runs even when an earlier check went red — which is
        // the point, since env hygiene is independent of the credential chain.
        Check::from_spec(s_markers, inherited_session_markers_check),
        // ADVISORY, and last. A legacy-only config is a real finding but not a
        // blocker: it authenticates perfectly today, so failing the report on
        // it would withhold gate registration from a runner whose coord access
        // works. Being advisory it also runs after a blocking red — which is
        // the point here, because the header shape is independent of the
        // credential chain, and the machines most likely to carry a pre-Phase-2
        // config are exactly the ones with something else wrong too.
        Check::from_spec(s_dcr, mcp_json_dcr_escalation_check),
    ];

    checks
}

/// The `paired_signed_in` detail when `paired_user.json` names no binding.
///
/// Plan `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`
/// Phase 3: "missing" alone read as *"this runner was never paired"* on a box
/// that still held a valid per-tenant credential — the 2026-09-28 shape. The
/// census tells the two apart, and the (b) text names the file's state, the
/// self-heal that should have rebuilt it, and where its refusal is recorded.
/// `cause` is the heal's own predicate ([`crate::pair::paired_user_heal_cause`]:
/// `absent`, `blank` or `unparseable`), so the wording is reachable for
/// exactly the states the heal acts on. Read-only: the doctor reports the
/// heal, it never runs it.
fn paired_user_missing_detail(
    cause: &Result<Option<&'static str>, String>,
    census: &Result<crate::pair::HeldCredentialCensus, String>,
) -> String {
    let state = match cause {
        Ok(Some("absent")) => "paired_user.json is missing".to_string(),
        Ok(Some(c)) => format!("paired_user.json is present but {c} (names no binding)"),
        Ok(None) => "paired_user.json names a binding".to_string(),
        Err(e) => format!("paired_user.json could not be read ({e})"),
    };
    match census {
        Ok(c) if !c.usable_tenant_slots.is_empty() => {
            let tenants: Vec<String> = c
                .usable_tenant_slots
                .iter()
                .map(uuid::Uuid::to_string)
                .collect();
            format!(
                "{state}, but {} VALID per-tenant coord credential(s) exist ({}) with no \
                 default binding pointing at them. The runner's device-JWT refresher \
                 self-heals the file from those slots every tick \
                 (pair::heal_vanished_paired_user, guarded by coord's bound-tenant set in \
                 coord_bound_tenants.json plus the tenants the binding reconcile is still \
                 holding in coord_omission_streaks.json); if this persists, the heal REFUSED — the runner log \
                 line `paired_user.json heal refused: <why>` and /health \
                 coordCredential.detail name the guard (including when those slots belong \
                 only to tenants coord no longer binds). Sign in to re-pair.",
                tenants.len(),
                tenants.join(", ")
            )
        }
        // No usable per-tenant slot, but the legacy access_token holds a
        // usable token: the heal DOES rebuild from it (its legacy arm), so
        // this is not "not paired".
        Ok(c) if c.legacy_slot_usable => format!(
            "{state}, but the legacy access_token slot holds a VALID coord credential (no \
             per-tenant slot does). The runner's device-JWT refresher self-heals the file \
             from that credential's claims every tick (pair::heal_vanished_paired_user, \
             guarded by coord's bound-tenant set in coord_bound_tenants.json plus the \
             tenants the binding reconcile is still holding in coord_omission_streaks.json); \
             if this persists, the heal REFUSED — the runner log line `paired_user.json heal \
             refused: <why>` and /health coordCredential.detail name the guard (including \
             when that credential belongs to a tenant coord no longer binds). Sign in to \
             re-pair."
        ),
        Ok(_) => format!(
            "{state} — runner not paired: neither a per-tenant device-JWT slot nor the legacy \
             access_token holds a valid credential for the self-heal to rebuild it from"
        ),
        Err(e) => format!(
            "{state} — and whether a valid per-tenant credential exists to heal it from is \
             UNKNOWN: {e}"
        ),
    }
}

/// Check 9 — this process did not inherit Claude Code's process-topology
/// markers.
///
/// Ordered LAST deliberately: the driver stops at the first red, and every
/// preceding check is a hard blocker for gate registration whereas this one is
/// hygiene — a marked runner still registers gates fine. Putting it earlier
/// would mask a genuine credential failure behind an env-cleanliness warning.
fn inherited_session_markers_check() -> (bool, String) {
    let inherited = crate::claude_env::inherited_session_markers();
    if inherited.is_empty() {
        (
            true,
            "no inherited Claude Code session markers on this process".into(),
        )
    } else {
        (
            false,
            crate::claude_env::inherited_markers_detail(&inherited),
        )
    }
}

// ===========================================================================
// Check 5 (device JWT live) — extracted so the Phase-5 provisioning gate can
// reuse the EXACT predicate `diagnose` runs (no second device-JWT impl).
// ===========================================================================

/// The stable `name`/`fix` for the device-JWT-live check, shared between [`diagnose`] and
/// [`device_jwt_live_check`] so the provisioning gate and the full doctor
/// report name the link identically. DERIVED from `CHECK_SPECS[6]` — the
/// single source of truth — so the provisioning gate, the report, and the
/// onboarding doc all name that check with the SAME strings. The
/// `device_jwt_live_spec_matches_constants` test pins index 6 == `device_jwt_live`.
pub const DEVICE_JWT_LIVE_CHECK_NAME: &str = CHECK_SPECS[6].name;
pub const DEVICE_JWT_LIVE_CHECK_FIX: &str = CHECK_SPECS[6].fix;

/// The check-5 predicate over an `AuthManager`: a device JWT is present and
/// has not EXPIRED. `(ok, detail)`. The single source of truth for "does this
/// runner hold a usable coord device JWT" — both the full [`diagnose`] chain
/// and the Phase-5 provisioning gate call it.
///
/// Keyed on [`crate::auth::AuthManager::device_jwt_is_live`], NOT on
/// `device_jwt_needs_refresh`: the refresh window is the last TWO hours of a
/// valid JWT (TTL/2), and a credential inside it still authenticates. Keying on
/// the threshold failed provisioning readiness for a device holding a JWT with
/// 100 minutes of life left, exactly while coord was down and the refresher
/// was retrying.
fn device_jwt_live_predicate(auth: &crate::auth::AuthManager) -> (bool, String) {
    match auth.device_jwt_is_live() {
        Ok(true) => (true, "device JWT present and unexpired".into()),
        Ok(false) => (
            false,
            "device JWT missing, opaque, or expired (needs refresh or re-pair)".into(),
        ),
        Err(e) => (false, format!("could not read the device JWT: {e}")),
    }
}

/// Run ONLY check 5 (device JWT live) against the default `AuthManager` and
/// return its structured [`CheckResult`]. This is the single check Phase 5
/// gates "ready" on: a runner is provisioning-complete only once it holds a
/// live coord device JWT. Reuses [`device_jwt_live_predicate`] — it does NOT
/// reimplement the device-JWT liveness logic.
pub fn device_jwt_live_check() -> CheckResult {
    let auth = crate::auth::AuthManager::new();
    let (ok, detail) = device_jwt_live_predicate(&auth);
    CheckResult {
        name: DEVICE_JWT_LIVE_CHECK_NAME.to_string(),
        ok,
        detail,
        fix: DEVICE_JWT_LIVE_CHECK_FIX.to_string(),
        advisory: false,
    }
}

// ===========================================================================
// Phase 5 — provisioning completeness gate.
//
// A runner should not report "ready" until it holds a live coord device JWT
// (doctor check 5). The gate is ADVISORY by default — it surfaces the gap
// (via the Phase-1b credential-status path) and logs loudly WITHOUT blocking
// the runner from starting (a hard block could brick a runner mid-provision).
// Setting `QONTINUI_PROVISIONING_GATE_ENFORCE` to a non-`0` value flips it to
// ENFORCING: readiness is withheld until check 5 passes.
// ===========================================================================

/// Env flag that flips the provisioning gate from advisory (default) to
/// enforcing. Unset / `0` / `false` ⇒ advisory.
pub const PROVISIONING_GATE_ENFORCE_ENV: &str = "QONTINUI_PROVISIONING_GATE_ENFORCE";

/// Outcome of the provisioning-completeness gate over doctor check 5.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProvisioningReadiness {
    /// Check 5 passed (a live device JWT) ⇒ provisioning-complete, report ready.
    Ready,
    /// Check 5 failed but the gate is ADVISORY ⇒ surface + log, but DO NOT
    /// withhold ready (never brick a runner mid-provision).
    IncompleteAdvisory,
    /// Check 5 failed AND the gate is ENFORCING ⇒ withhold ready; the runner
    /// is provisioning-incomplete until a device JWT goes live.
    IncompleteEnforced,
}

impl ProvisioningReadiness {
    /// Whether the runner may report "ready" given this verdict. `true` for
    /// `Ready` and for `IncompleteAdvisory` (advisory never blocks); only
    /// `IncompleteEnforced` withholds readiness.
    pub fn ready_to_report(self) -> bool {
        !matches!(self, ProvisioningReadiness::IncompleteEnforced)
    }

    /// Whether the runner is provisioning-INCOMPLETE (check 5 red), regardless
    /// of advisory-vs-enforce. Drives the Phase-1b credential-status surface.
    pub fn is_incomplete(self) -> bool {
        !matches!(self, ProvisioningReadiness::Ready)
    }
}

/// Pure provisioning-gate predicate: given check 5's pass/fail and whether the
/// gate is enforcing, decide the readiness verdict. Pure over its two inputs so
/// it is unit-testable with no live runner / no env. The caller resolves
/// `check5_ok` from [`device_jwt_live_check`] and `enforce` from
/// [`provisioning_gate_enforce_enabled`].
pub fn provisioning_readiness(check5_ok: bool, enforce: bool) -> ProvisioningReadiness {
    match (check5_ok, enforce) {
        (true, _) => ProvisioningReadiness::Ready,
        (false, false) => ProvisioningReadiness::IncompleteAdvisory,
        (false, true) => ProvisioningReadiness::IncompleteEnforced,
    }
}

/// Resolve the advisory-vs-enforce flag from
/// [`PROVISIONING_GATE_ENFORCE_ENV`]. Enforcing only when the var is set to a
/// non-empty value other than `0`/`false` (default: advisory).
pub fn provisioning_gate_enforce_enabled() -> bool {
    match std::env::var(PROVISIONING_GATE_ENFORCE_ENV) {
        Ok(v) => {
            let v = v.trim();
            !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
        }
        Err(_) => false,
    }
}

// ---------------------------------------------------------------------------
// Check 1 — Claude account credentials (relocated pure file logic).
//
// Mirrors `ai_provider::oauth_refresh::{find_creds_path, creds_path_is_valid,
// is_expired}` for the UNEXPIRED case (the doctor reports a verdict; it does
// NOT silently refresh, so it deliberately does not invoke the OAuth refresh
// grant — an expired-but-refreshable account reads as red, prompting /login,
// which is the honest doctor answer rather than a side-effecting refresh).
// ---------------------------------------------------------------------------

fn find_creds_path(config_dir: Option<&str>) -> Option<PathBuf> {
    if let Some(dir) = config_dir {
        let p = PathBuf::from(dir).join(".credentials.json");
        if p.exists() {
            return Some(p);
        }
    }
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        let p = PathBuf::from(&dir).join(".credentials.json");
        if p.exists() {
            return Some(p);
        }
    }
    if let Some(home) = dirs::home_dir() {
        let p = home.join(".claude").join(".credentials.json");
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// True iff the creds file exists and its `claudeAiOauth.expiresAt` (ms) is in
/// the future (or absent — a creds file with no expiry is treated as live,
/// matching the source predicate's `is_expired == false` branch).
fn creds_path_is_valid(creds_path: &Path) -> bool {
    let content = match std::fs::read_to_string(creds_path) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let json: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let expires_at_ms = json["claudeAiOauth"]["expiresAt"].as_i64().unwrap_or(0);
    if expires_at_ms == 0 {
        return true; // no expiry recorded → treat as live
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    expires_at_ms > now_ms
}

fn claude_account_has_valid_credentials(config_dir: Option<&str>) -> bool {
    // A long-lived `claude setup-token` token (`settings.json`
    // `env.CLAUDE_CODE_OAUTH_TOKEN`) is a login with nothing to expire or
    // refresh on this clock — the account dir's own, else the ambient one
    // (the same fall-through `find_creds_path` applies to the creds file).
    let long_lived = config_dir
        .and_then(|dir| crate::claude_oauth_token::from_config_dir(Path::new(dir)))
        .or_else(crate::claude_oauth_token::ambient);
    if long_lived.is_some() {
        return true;
    }
    if let Some(path) = find_creds_path(config_dir) {
        if creds_path_is_valid(&path) {
            return true;
        }
    }
    // macOS stores Claude Code's OAuth credentials in the login Keychain
    // (service "Claude Code-credentials"), NOT in ~/.claude/.credentials.json —
    // so the file-only check above reports a logged-in operator as
    // unauthenticated, telling them to "run /login" when they already have.
    // Accept the Keychain item as proof of a Claude account.
    #[cfg(target_os = "macos")]
    {
        if macos_keychain_has_claude_credentials() {
            return true;
        }
    }
    false
}

/// True iff the macOS login Keychain holds a Claude Code credentials item.
///
/// Queries item ATTRIBUTES only (no `-w`/`-g`), so it never reads the secret
/// and therefore never triggers a Keychain access-control prompt. Presence of
/// the item means the operator has completed `/login` on this machine (Claude
/// Code refreshes the token itself, so on-disk expiry isn't meaningful here).
#[cfg(target_os = "macos")]
fn macos_keychain_has_claude_credentials() -> bool {
    // console-ok: macOS keychain CLI — this arm never compiles on Windows.
    std::process::Command::new("security")
        .args(["find-generic-password", "-s", "Claude Code-credentials"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Check 2 — runner tier. The tier reader now lives in `crate::profiles`
// (relocated so the coord-base policy layer and the doctor share ONE reader);
// this thin delegate keeps the doctor's call sites unchanged.
// ---------------------------------------------------------------------------

/// The runner tier THIS SETTINGS DOCUMENT declares, as a tri-state — `Known` /
/// `Absent` / `Unknown`. The doctor must report "could not read settings.json"
/// rather than the misleading "runner tier is local".
///
/// Delegates to [`crate::profiles::read_runner_tier_from_document`], NOT to
/// `read_runner_tier`, and the distinction is deliberate: the doctor asks what
/// the document says, so `QONTINUI_SERVER_MODE` — a property of a running
/// runner's process — is explicitly not consulted. `coord_doctor` can be the
/// standalone bin, whose environment is the operator's shell and says nothing
/// about how any runner was launched; reading it here would report the
/// diagnostician's env as the patient's state. The tier check's own message
/// tells the operator exactly that, and this call is what makes it true.
fn read_runner_tier() -> crate::profiles::TierRead {
    crate::profiles::read_runner_tier_from_document()
}

/// A ONE-SHOT, lazily-taken read of the credential store, shared by the tier
/// check and the `credential_store_readable` check that follows it.
///
/// Shared rather than taken twice for two reasons. The cheap one: the tier
/// check must not add a second keychain round-trip to every doctor run. The
/// load-bearing one: two independent reads could DISAGREE (a store that flips
/// between the checks), and a report whose check 2 says "a bearer is stored"
/// while check 3 says "unreadable" is worse than either answer alone.
///
/// Lazily taken, so the green path pays nothing: a tier that already resolves
/// to `qontinui_account` never asks, and if the chain then stops before check 3
/// the store is never touched.
#[derive(Clone, Default)]
struct SharedTokenProbe(std::rc::Rc<std::cell::OnceCell<crate::secure_storage::StoredTokenRead>>);

impl SharedTokenProbe {
    /// The store read, taken on first call and memoized thereafter.
    fn read(&self) -> &crate::secure_storage::StoredTokenRead {
        self.0
            .get_or_init(|| crate::auth::AuthManager::new().probe_access_token())
    }
}

/// What the credential store said about the access-token slot, projected down
/// to the three facts the tier report needs.
///
/// Module-private, like [`TierEvidence`], [`tier_check_verdict`] and the three
/// `TIER_FIX_*` strings: nothing outside this module consumes any of them, and
/// `mod tests` is a CHILD, so the unit tests reach them regardless. (The
/// `pub`s in `profiles` / `instance_env` are a different case and stay — a
/// second bin genuinely cannot reach the runner bin's module tree.
/// [`CheckOutcome`] also stays `pub`: it appears in [`Check`]'s public field.)
///
/// `Unreadable` is kept distinct from `NoBearer` for the same reason
/// [`crate::profiles::TierRead`] is tri-state: "we could not read it" is not
/// the fact "there is nothing there", and collapsing the two sends the
/// operator to the wrong fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CredentialEvidence {
    /// A non-empty bearer is stored.
    BearerPresent,
    /// The store read cleanly and the slot is empty.
    #[default]
    NoBearer,
    /// The store could not be READ — the bearer is UNKNOWN, not absent.
    Unreadable,
}

impl CredentialEvidence {
    /// Project a raw store read onto this three-way fact.
    fn from_store_read(read: &crate::secure_storage::StoredTokenRead) -> Self {
        use crate::secure_storage::StoredTokenRead;
        match read {
            StoredTokenRead::Present(t) if !t.trim().is_empty() => Self::BearerPresent,
            StoredTokenRead::Present(_) | StoredTokenRead::Absent => Self::NoBearer,
            StoredTokenRead::Unreadable(_) => Self::Unreadable,
        }
    }
}

/// Everything the tier check observed about this box BESIDES the tier field
/// itself — the input that lets it tell *"credentialed but not authorized"*
/// apart from *"no credential"*.
///
/// Every field is already gathered elsewhere in the same chain
/// (`paired_signed_in`, `credential_store_readable`, `tenant_resolvable`), so
/// populating it is a reporting change, not new I/O — the credential read is
/// literally the same one, via [`SharedTokenProbe`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct TierEvidence {
    /// `paired_user.json` carries an account binding
    /// ([`crate::pair::device_is_paired`] — a plain file read, no keychain).
    paired: bool,
    /// The tenant this device is bound to, from `paired_user.json`.
    tenant_id: Option<String>,
    /// What the credential store said about the access-token slot.
    credential: CredentialEvidence,
}

impl TierEvidence {
    /// The observed facts as one clause, in the order an operator reads them:
    /// pairing, tenant, bearer.
    fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(3);
        parts.push(
            if self.paired {
                "paired (paired_user.json carries an account binding)"
            } else {
                "NOT paired (paired_user.json carries no account binding)"
            }
            .to_string(),
        );
        parts.push(match &self.tenant_id {
            Some(t) => format!("bound to tenant {t}"),
            None => "no tenant recorded in paired_user.json".to_string(),
        });
        parts.push(
            match self.credential {
                CredentialEvidence::BearerPresent => "a bearer is stored in the access-token slot",
                CredentialEvidence::NoBearer => "the access-token slot is empty",
                CredentialEvidence::Unreadable => {
                    "the credential store is UNREADABLE, so the bearer is UNKNOWN (not absent)"
                }
            }
            .to_string(),
        );
        parts.join(", ")
    }
}

/// The remediation for a box that is credentialed and only lacks the tier.
/// `mcp_json_valid`'s refined fix for the ABSENT arm — no proxy config here at
/// all, as opposed to a stale one.
///
/// The spec's static fix ("stale config — reprovision") presupposes that a
/// `.mcp.json` OUGHT to exist, which is wrong on a box that never had one
/// provisioned: "reprovision" then points the reader at a loop that will not
/// close. Same NO-DOWNGRADE reason the tier check refines its own fix — a check
/// that can distinguish its failure modes must be able to say which one it hit.
/// Named here rather than inline so `diagnose_order_matches_specs` can assert
/// the refinements exhaustively instead of just allowing "anything".
const MCP_JSON_FIX_ABSENT: &str = "nothing to repair — a proxy config is \
OPTIONAL. Spawn a terminal in this workdir if you want one (every session spawn \
writes the file); otherwise read the coord_reachable line, which is what answers \
whether coord is reachable.";

const TIER_FIX_UNPIN: &str = "this box is already paired — nothing else is \
missing. Un-pin it so the pairing inference can resolve Tier 2 \u{2014} headless: \
`qontinui_profile tier --clear-choice`, which re-opens the inference when \
settings.json says `local` or carries no tier at all. On a `local_provider` \
document clearing the flag re-opens nothing (only `local` is open to \
inference), so set the tier outright there: `qontinui_profile tier --set \
qontinui_account`. In the app: the SetupWizard's tier step";

/// The remediation for a box that holds no Qontinui account binding at all.
const TIER_FIX_PAIR: &str = "pair this device — headless: `qontinui_profile \
device pair --pair-code <code>`, which promotes the tier as it pairs; in the \
app: Settings \u{2192} Account. A headless runner can also be launched with \
QONTINUI_SERVER_MODE=1, which defaults it to the tier that talks to coord";

/// The remediation when `settings.json` could not be read. NO-DOWNGRADE
/// applies to the FIX as much as to the detail: the blocked report's last line
/// is the one an operator acts on, so it must not tell them to set a tier on
/// top of a file nothing could read.
const TIER_FIX_UNREADABLE: &str = "this is NOT a tier problem — repair the \
unreadable/corrupt settings.json (or the QONTINUI_CONFIG_DIR it resolves to) \
first. Do NOT set a tier on top of a file that could not be read";

/// The tier check's verdict, message AND remediation: PURE over
/// `(tier read x evidence)`.
///
/// Extracted from the check closure so every combination is unit-testable
/// without a live runner, a temp `settings.json`, or process env — the closure
/// above now only *gathers* observations and hands them here.
///
/// # The four shapes it distinguishes
///
/// 1. **Authorized** — resolves to `qontinui_account`. Green.
/// 2. **Credentialed but NOT authorized** — a paired box that still resolves
///    non-account. Since `profiles::read_runner_tier` applies the shared
///    inference, pairing ALONE would have resolved `qontinui_account`; so
///    reaching this arm proves a tier CHOICE is pinning the tier. It does not
///    prove a field: `read_runner_tier_at` reaches `chosen_explicitly` by two
///    routes — the key present and true, or
///    `legacy_tier_choice_is_deducible` back-filling it on a pre-Phase-3
///    document (`profiles.rs`' own documented over-read corner: boot tokenless,
///    then Save a `runner_token` without promoting). On such a box the file
///    carries NO `tier_chosen_explicitly` key, `qontinui_profile tier` prints
///    it as `<absent>`, and naming the field as fact would make this report
///    contradict that one. The message says "a choice, recorded or deduced"
///    instead. Naming the shape is the whole point: "set runner tier to
///    Qontinui account" is the wrong instruction on a headless box, and
///    "you are not signed in" is simply false on this one.
/// 3. **No credential** — non-account AND no account binding at all.
/// 4. **UNKNOWN** — `settings.json` unreadable.
///
/// Each shape carries its OWN fix (see [`CheckOutcome::fix`]), because the
/// blocked report's last line is the one an operator acts on and the four
/// shapes do not share a remedy.
///
/// # NO-DOWNGRADE (non-negotiable)
///
/// The [`crate::profiles::TierRead::Unknown`] arm reports UNKNOWN and nothing
/// else, **even when the box is paired**. Pairing evidence is not a licence to
/// guess at the contents of a file we failed to read: reporting "tier is local"
/// (or "tier is qontinui_account") for what is really an unreadable
/// `settings.json` sends the operator to the wrong remediation entirely. The
/// tri-state stays tri-state, this arm deliberately consumes no evidence, and
/// its fix says so too.
fn tier_check_verdict(tier: &crate::profiles::TierRead, evidence: &TierEvidence) -> CheckOutcome {
    use crate::profiles::{TierRead, QONTINUI_ACCOUNT_TIER};
    let (ok, detail, fix): (bool, String, Option<&'static str>) = match tier {
        TierRead::Known(t) if t.as_str() == QONTINUI_ACCOUNT_TIER => {
            (true, "runner tier is Qontinui account".to_string(), None)
        }
        TierRead::Known(t) if evidence.paired => (
            false,
            format!(
                "runner tier is {t} (not qontinui_account) — but this box IS \
                 credentialed: {}. Credentialed but NOT authorized: the tier \
                 field is the only thing withholding coord access. Pairing \
                 alone infers qontinui_account, so a tier CHOICE is pinning the \
                 tier: either one settings.json records \
                 (tier_chosen_explicitly), one DEDUCED from a legacy document \
                 written before that key existed (tier local plus a \
                 web_integration.runner_token, which no automatic writer could \
                 have produced), or an explicitly-set local_provider.",
                evidence.summary()
            ),
            Some(TIER_FIX_UNPIN),
        ),
        TierRead::Known(t) => (
            false,
            format!(
                "runner tier is {t} (not qontinui_account), and this box holds \
                 no Qontinui account binding: {}. This is 'no credential', not \
                 'credentialed but unauthorized'.",
                evidence.summary()
            ),
            Some(TIER_FIX_PAIR),
        ),
        TierRead::Absent if evidence.paired => (
            false,
            format!(
                "settings.json carries no tier — but this box IS credentialed: \
                 {}. Credentialed but NOT authorized. (Reaching this arm at all \
                 means the pairing inference was closed by an explicit \
                 settings.json::tier_chosen_explicitly.)",
                evidence.summary()
            ),
            Some(TIER_FIX_UNPIN),
        ),
        TierRead::Absent => (
            false,
            format!(
                "settings.json has no tier, and none of the signals this reader \
                 consults infers one — no web_integration.runner_token and no \
                 device pairing (paired_user.json). Observed: {}. \
                 (QONTINUI_SERVER_MODE, QONTINUI_RUNNER_TOKEN and \
                 QONTINUI_RUNNER_TIER are properties of the RUNNING runner's \
                 process, not of the settings document, so this disk read does \
                 not consider any of them.)",
                evidence.summary()
            ),
            Some(TIER_FIX_PAIR),
        ),
        // NO-DOWNGRADE: do not report "runner tier is local" when the real
        // fault is that settings.json could not be read — that sends the
        // operator to the wrong remediation. This arm reads NO evidence: a
        // paired box with an unreadable settings.json is still UNKNOWN, never
        // a guess in either direction. The FIX is redirected too, for exactly
        // the same reason.
        TierRead::Unknown(e) => (
            false,
            format!("runner tier is UNKNOWN — settings.json unreadable ({e})"),
            Some(TIER_FIX_UNREADABLE),
        ),
    };
    CheckOutcome {
        ok,
        detail,
        fix: fix.map(str::to_string),
    }
}

// ---------------------------------------------------------------------------
// Check 4 — tenant resolution. Mirrors
// `device_jwt_refresher::resolve_pair_tenant_id`'s ordered chain without
// depending on the runner binary: OAuth/runner-bearer claim → outgoing
// device-JWT claim (same slot) → machine.json::active_tenant_id.
//
// Phase 8b semantics: this diagnoses the DEVICE-LEVEL DEFAULT binding
// (machine.json's active_tenant_id is default-for-new-sessions, not
// the-only-tenant). A multi-bound device with per-session tenants can be
// healthy for its default while individual sessions run under other
// bindings — the doctor's check is scoped to the default surface.
// ---------------------------------------------------------------------------

fn read_active_tenant_id_from_machine_json() -> Option<uuid::Uuid> {
    crate::ambient::read_machine_json().active_tenant_uuid()
}

/// `(tenant, source-label)` from the ordered chain, or `None`. `bearer` is the
/// access-token-slot token, which doubles as both the "OAuth claim" and the
/// "outgoing device-JWT" source here (the doctor has one bearer in hand).
fn resolve_tenant_for_doctor(bearer: &str) -> Option<(uuid::Uuid, &'static str)> {
    if let Some(t) = crate::pair::tenant_id_from_oauth_claim(bearer)
        .and_then(|s| uuid::Uuid::parse_str(s.trim()).ok())
    {
        return Some((t, "access-token JWT claim"));
    }
    if let Some(t) = read_active_tenant_id_from_machine_json() {
        return Some((t, "machine.json::active_tenant_id"));
    }
    None
}

// ---------------------------------------------------------------------------
// Check 6 — `.mcp.json` validity. Mirrors `coord_mcp::proxy_request_gate`:
// the config's coord-mcp port must equal the live bound port, its nonce must
// be a registered loopback key (persisted in secure storage), and the stored
// bearer must decode `sub_type == "device"`.
// ---------------------------------------------------------------------------

/// What a session `.mcp.json`'s coord-mcp loopback proxy entry holds, when it
/// holds the proxy shape at all.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProxyConfigFacts {
    /// The loopback port the `url` names.
    port: u16,
    /// The proxy nonce, under either accepted header name.
    nonce: String,
    /// Whether the `headers` map carries a static `Authorization` key AT ALL —
    /// a question about the map's SHAPE, not about the credential in it.
    ///
    /// It is a separate fact from `nonce` precisely because the two can
    /// disagree in the direction that matters: a legacy-only config resolves a
    /// perfectly live `nonce` and still has no `Authorization` key, which is
    /// the shape that leaves the next MCP client escalating a 401 into
    /// OAuth/DCR. Check 6 (credential health) reads `nonce`; check 10 (DCR
    /// safety) reads this.
    has_static_authorization: bool,
    /// Whether the config carries the AGENT principal marker
    /// (`X-Coord-Mcp-Principal: agent`).
    ///
    /// The agent PROXY shape is byte-identical to the device shape apart from
    /// this header — same loopback URL, same 64-hex nonce — so WITHOUT this
    /// fact every device-oriented question check 6 asks lands on an agent
    /// config and answers wrongly in a way that reads as a real fault: the
    /// agent's nonce is deliberately never in the persisted DEVICE set, so
    /// `nonce_is_registered` is false and the doctor reports "nonce is not a
    /// registered proxy key" for a config that is working exactly as designed.
    is_agent_marked: bool,
}

/// Extract the proxy facts from a session `.mcp.json`'s coord-mcp entry, if it
/// is the proxy shape (`url` = `http://127.0.0.1:<port>/coord-mcp` plus a proxy
/// nonce). `None` for a static-bearer (agent-path) config or a non-coord
/// config.
///
/// The nonce is resolved by [`crate::coord_mcp_config::proxy_nonce_from_header_object`],
/// which accepts BOTH the Phase 2 `Authorization: Bearer <nonce>` shape and the
/// legacy `X-Coord-Mcp-Proxy-Key` header — hardcoding either name here would
/// make `coord doctor` blind to one half of the configs on disk, and silently
/// (a `None` reads as "not a proxy config", not as an error).
fn parse_mcp_json_proxy(path: &Path) -> Option<ProxyConfigFacts> {
    let bytes = std::fs::read(path).ok()?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    // Through the EFFECTIVE entry: a stdio-shaped config keeps its `url` and
    // `headers` in the credential file it names, and the boot reconcile reads
    // it that way - the doctor must never call a file the reconcile accepts
    // "not a proxy config".
    let server = crate::coord_mcp_config::effective_coord_mcp_entry(&v)?;
    let url = server.get("url")?.as_str()?;
    // Expect http://127.0.0.1:<port>/coord-mcp
    let after = url.strip_prefix("http://127.0.0.1:")?;
    let port_str = after.strip_suffix("/coord-mcp")?;
    let port: u16 = port_str.parse().ok()?;
    let nonce = crate::coord_mcp_config::proxy_nonce_from_header_object(server.get("headers")?)?;
    // Asked of the WHOLE document, through the same predicate the boot
    // self-heal's upgrade arm keys on, so the doctor and the repair can never
    // disagree about which files are still escalating.
    let has_static_authorization = crate::coord_mcp_config::config_doc_has_static_authorization(&v);
    // Asked of the WHOLE document through the same predicate the boot
    // reconcile's refusal keys on, for the same reason as above: the doctor and
    // the repair must never disagree about which files are agent-class.
    let is_agent_marked = crate::coord_mcp_config::config_doc_is_agent_marked(&v);
    Some(ProxyConfigFacts {
        port,
        nonce,
        has_static_authorization,
        is_agent_marked,
    })
}

/// Locate the coord-mcp proxy `.mcp.json` the way check 6 does: cwd first, then
/// one level up (a common layout is cwd = sub-repo, config at the repo root).
/// Shared by checks 6 and 10 so they can never report on two different files.
fn find_proxy_mcp_json() -> Option<(PathBuf, ProxyConfigFacts)> {
    let cwd = std::env::current_dir().ok()?;
    let mut candidates = vec![cwd.join(".mcp.json")];
    if let Some(parent) = cwd.parent() {
        candidates.push(parent.join(".mcp.json"));
    }
    candidates
        .into_iter()
        .find_map(|p| parse_mcp_json_proxy(&p).map(|facts| (p, facts)))
}

fn jwt_sub_type(token: &str) -> Option<String> {
    let parts: Vec<&str> = token.trim().split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1])
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(parts[1]))
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&payload).ok()?;
    json.get("sub_type")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn mcp_json_check(bound_port: Option<u16>, auth: &crate::auth::AuthManager) -> CheckOutcome {
    // ABSENT is not STALE, and the two need different words. The static fix
    // string ("stale config — reprovision") presupposes that a `.mcp.json`
    // OUGHT to exist here; on a box that never had one provisioned — a
    // non-runner-spawned session, a headless checkout — "reprovision" points
    // the reader at a loop that will not close. Absence of the config, like
    // absence of the `.coord-mcp-status` breadcrumb, is UNKNOWN rather than a
    // fault, so say so and hand the reader to the check that DOES answer the
    // report's question. A refined fix reaches both the report line and the
    // warning summary (see `CheckOutcome::fix`).
    let Some((path, facts)) = find_proxy_mcp_json() else {
        return CheckOutcome {
            ok: false,
            detail: "no coord-mcp proxy .mcp.json in cwd or repo root — no \
                     loopback proxy config was provisioned here. This does NOT \
                     by itself mean coord is unreachable or that gates cannot \
                     be set: the coord_reachable check probes the DIRECT coord \
                     /mcp door with the device bearer and answers that question."
                .to_string(),
            fix: Some(MCP_JSON_FIX_ABSENT.to_string()),
        };
    };
    let is_agent = facts.is_agent_marked;
    let (cfg_port, nonce) = (facts.port, facts.nonce);

    // Port == bound port (when we know the bound port).
    //
    // Asked of an agent config too, deliberately, and BEFORE the agent
    // not-applicable arm below: "does this file's loopback URL point at the
    // runner that is actually listening" is a property of the proxy shape, not
    // of the principal class. A stale-port agent config is just as dead as a
    // stale-port device one, so exempting it from this check would trade one
    // false report for a missed real one.
    match bound_port {
        Some(bp) if bp != cfg_port => {
            return CheckOutcome::from((
                false,
                format!(
                    "{}: coord-mcp port :{cfg_port} != bound port :{bp}",
                    path.display()
                ),
            ));
        }
        None => {
            // The standalone bin can't know the live bound port. Validate the
            // nonce + bearer (still meaningful) but flag the port unverified.
            // Treat as red so the operator runs it from inside the runner for
            // the authoritative answer — honest about uncertainty.
            //
            // For an agent config the nonce half is NOT meaningful — see the
            // not-applicable arm below — so say the port is unverified without
            // attaching a device-set answer that would read as a fault.
            if is_agent {
                return CheckOutcome::from((
                    false,
                    format!(
                        "{}: bound port unknown (run from inside the running runner); \
                         this is an AGENT proxy config, so nonce registration is not a \
                         meaningful question here",
                        path.display()
                    ),
                ));
            }
            let nonce_ok = nonce_is_registered(&nonce);
            return CheckOutcome::from((
                false,
                format!(
                    "{}: bound port unknown (run from inside the running runner); \
                     nonce {} registered",
                    path.display(),
                    if nonce_ok { "is" } else { "is NOT" }
                ),
            ));
        }
        _ => {}
    }

    // The port is confirmed live. Everything BELOW this point is a device-scoped
    // question that an AGENT proxy config answers to falsely.
    //
    // `nonce_is_registered` reads the persisted DEVICE nonce set; an agent
    // nonce is deliberately never persisted and never restored across a
    // restart, so it is always absent there. The bearer test asks the
    // credential store for a DEVICE JWT, while an agent session's credential is
    // the per-agent JWT the proxy injects from `AGENT_TOKENS` — not in that
    // slot, and not this file's business. Answering anyway reported a healthy
    // agent workdir as "nonce is not a registered proxy key".
    //
    // GREEN with an explicit NOT-APPLICABLE, following check 10's precedent for
    // the analogous case: a warning here would sit permanently on every agent
    // workdir. The detail names what WAS verified and what was not, so the
    // green is not read as a health claim it did not earn.
    if is_agent {
        return CheckOutcome::from((
            true,
            format!(
                "{}: an AGENT proxy config ({}: {}) — device-credential checks NOT \
                 APPLICABLE. Verified: proxy shape, and port :{cfg_port} IS this \
                 runner's bound port. Not verified: nonce registration and bearer \
                 class, both device-scoped (an agent nonce is never in the persisted \
                 device set, and the credential is the per-agent JWT the proxy \
                 injects, not the device access-token). Agent configs are \
                 re-provisioned at agent spawn and are never repaired by the boot \
                 reconcile.",
                path.display(),
                crate::coord_mcp_config::COORD_MCP_PRINCIPAL_HEADER_JSON,
                crate::coord_mcp_config::COORD_MCP_PRINCIPAL_AGENT,
            ),
        ));
    }

    // Nonce must be a registered loopback key (persisted store).
    if !nonce_is_registered(&nonce) {
        return CheckOutcome::from((
            false,
            format!("{}: nonce is not a registered proxy key", path.display()),
        ));
    }

    // Bearer must decode sub_type == device (mirrors proxy_request_gate).
    // NO-DOWNGRADE (M4): a store READ ERROR is not "the bearer is not a device
    // JWT" — say which one it is.
    let bearer = match auth.get_access_token() {
        Ok(b) => b,
        Err(e) => {
            return CheckOutcome::from((
                false,
                format!(
                    "{}: credential store unreadable ({e}) — the bearer is UNKNOWN, not invalid",
                    path.display()
                ),
            ));
        }
    };
    match jwt_sub_type(&bearer).as_deref() {
        Some("device") => CheckOutcome::from((
            true,
            format!(".mcp.json port :{cfg_port}, nonce registered, device bearer"),
        )),
        other => CheckOutcome::from((
            false,
            format!("access-token bearer is not a coord DEVICE JWT (sub_type={other:?})"),
        )),
    }
}

// ---------------------------------------------------------------------------
// Check 10 — the `.mcp.json` header SHAPE (advisory).
//
// Post-merge follow-up to plan
// `2026-08-20-coord-mcp-reconnect-dcr-and-restart-orphaning`. That plan
// introduced the distinction this check reports and wired the predicate
// (`coord_mcp_config::config_doc_has_static_authorization`) to exactly ONE
// consumer: the boot self-heal's in-place upgrade arm. Nothing an operator can
// run could see it — check 6 reports port, nonce registration and bearer type,
// all of which a legacy-only config passes, so `coord doctor` called the
// DCR-escalating shape fully green. A diagnostic that cannot see the failure
// class its own plan exists to close is the gap this closes.
// ---------------------------------------------------------------------------

/// Report whether the discovered coord-mcp proxy `.mcp.json` still carries only
/// the legacy `X-Coord-Mcp-Proxy-Key` header.
///
/// **Green is not "the credential is healthy"** — that is check 6's question,
/// and the two deliberately disagree on exactly one input: a live, registered
/// nonce carried ONLY in the legacy header is green there and red here. The
/// mechanism is measured (client 2.1.236/2.1.237): an MCP client whose static
/// `headers` map has no `Authorization` key attaches an OAuth provider, so a
/// later stale-key 401 runs RFC 9728 → RFC 8414 discovery, falls through to
/// Dynamic Client Registration at `<origin>/register`, gets this runner's own
/// 404, and writes a durable `mcpOAuth` entry after which it sends the (now
/// healthy) server **zero** requests forever.
///
/// "No proxy config found" is reported as GREEN with an explicit not-applicable
/// detail, not as a failure. This check asks one question about a file, and a
/// runner with no proxy `.mcp.json` in reach has no escalating file — saying
/// so is honest, whereas warning would put a permanent advisory on every
/// agent-path and bare-cwd runner. The absent-config case is check 6's to
/// fail, and it does.
fn mcp_json_dcr_escalation_check() -> (bool, String) {
    let Some((path, facts)) = find_proxy_mcp_json() else {
        return (
            true,
            "no coord-mcp proxy .mcp.json in cwd or repo root — nothing here can \
             escalate (mcp_json_valid owns whether one SHOULD be present)"
                .into(),
        );
    };
    if facts.has_static_authorization {
        (
            true,
            format!(
                "{}: carries a static Authorization header, so a stale-key 401 \
                 cannot escalate into OAuth/DCR",
                path.display()
            ),
        )
    } else {
        (
            false,
            format!(
                "{}: carries ONLY the legacy X-Coord-Mcp-Proxy-Key header. The \
                 credential is fine — this is about the header SHAPE: the next MCP \
                 client launched against this file will attach an OAuth provider, so \
                 a future stale-key 401 escalates into discovery -> Dynamic Client \
                 Registration -> this runner's 404 -> a durable client-side poison \
                 entry that silences the server permanently",
                path.display()
            ),
        )
    }
}

/// Whether `nonce` is in the persisted coord-mcp loopback nonce set. Mirrors
/// `coord_mcp::proxy_nonce_is_valid` for the headless/bin path (which has no
/// in-memory `PROXY_NONCES` map — it reads the encrypted store the running
/// runner mirrors to).
fn nonce_is_registered(nonce: &str) -> bool {
    if nonce.is_empty() {
        return false;
    }
    // Membership only — the value shape (widened to carry `terminal_id` by plan
    // 2026-08-20 Phase 4) is deliberately not spelled out here, so this stays
    // correct across further widenings.
    let map = match crate::secure_storage::SecureStorage::new() {
        Ok(s) => s.load_coord_mcp_nonces(),
        Err(_) => return false,
    };
    map.contains_key(nonce)
}

// ---------------------------------------------------------------------------
// Check 7 — coord reachable. One-shot `tools/list` JSON-RPC against the
// configured coord `/mcp` endpoint, with the device bearer if present.
// ---------------------------------------------------------------------------

/// The coord `/mcp` door this runner probes, resolved once.
///
/// Everything here EXCEPT the credential itself: the upstream, where the
/// upstream came from, this machine's tenant pin, and a label naming which
/// slot a caller's credential will come out of. The bearer is deliberately
/// NOT a field — [`coord_reachable_check`] selects it raw because it REPORTS
/// on the credential chain (`coord-auth-exempt(diagnostic)`), while an
/// ordinary data-plane caller routes through `auth::attach_device_auth_for`
/// so its call is counted. Sharing the resolution but not the selection is
/// what lets both be true.
///
/// Second caller: `coord_outside_observer` (plan
/// `2026-09-12-merge-train-alerts-page-a-reader-and-act-on-nothing` Phase 3b),
/// which swaps `tools/list` for a `coord_query_workers` `tools/call` on the
/// same door. The two sharing this function is the point — the defect this
/// check's own comment records is precisely two probes disagreeing about
/// which upstream and which slot they were testing.
pub struct CoordMcpDoor {
    /// The tier-aware coord base, with no trailing slash normalisation
    /// applied — use [`Self::url`] for the `/mcp` endpoint and this for any
    /// other route on the same host.
    pub base: String,
    /// Where the base came from, as `profiles::coord_base_with_source`
    /// reports it. Printed on every verdict so a wrong-upstream probe is
    /// legible rather than merely red.
    pub base_source: crate::profiles::CoordBaseSource,
    /// `<base>/mcp`.
    pub url: String,
    /// This machine's tenant pin, three-valued so a caller can tell
    /// "single-tenant by design" from "cannot state its tenant".
    pub pin: crate::tenant_pin::TenantPin,
    /// The tenant to select a credential slot for, when there is one.
    pub tenant: Option<uuid::Uuid>,
    /// Which slot a credential selected from [`Self::pin`] comes out of —
    /// a label for the report, never a credential.
    pub probed_slot: &'static str,
}

/// Resolve [`CoordMcpDoor`] from this machine's policy + pin. No I/O beyond
/// the local settings and `machine.json` reads those two helpers already do,
/// and never a network call.
pub fn resolve_coord_mcp_door() -> CoordMcpDoor {
    // The shared tier-aware policy fn — the doctor, the loopback proxy and
    // the outside observer can never disagree about the upstream OR its
    // source (plan D4).
    let (base, base_source) = crate::profiles::coord_base_with_source();
    let url = format!("{}/mcp", base.trim_end_matches('/'));
    let pin = crate::tenant_pin::resolve_tenant_pin();
    let tenant = pin.pinned();
    let probed_slot = match (&pin, tenant.as_ref()) {
        (crate::tenant_pin::TenantPin::Unresolvable, _) => "unresolvable-pin",
        (_, Some(_)) => "per-tenant",
        (_, None) => "default/legacy",
    };
    CoordMcpDoor {
        base,
        base_source,
        url,
        pin,
        tenant,
        probed_slot,
    }
}

fn coord_reachable_check() -> (bool, String) {
    let door = resolve_coord_mcp_door();
    let url = door.url.clone();
    let source = door.base_source;
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {}
    });
    let client = match doctor_http_client() {
        Ok(c) => c,
        Err(e) => return (false, format!("could not build HTTP client: {e}")),
    };
    // ⚠ IT MUST PROBE WITH THE CREDENTIAL THE PROXY WOULD SEND — plan
    // `2026-08-31-coord-mcp-credential-selection-by-binding-provenance`
    // Phase 5a. This used to call `AuthManager::new().get_access_token()`, the
    // LEGACY slot, while the coord-mcp proxy injects the PER-TENANT slot. On
    // the operator box those were precisely the healthy credential and the dead
    // one, so this — the doctor's only direct-door probe — would have reported
    // GREEN while every `Pinned` session 401'd. Making the check reachable
    // (below) without fixing the credential would have converted a silent check
    // into a confidently wrong one, which is strictly worse.
    //
    // `device_bearer_for` is the SAME selector the proxy calls, given the same
    // machine pin, so the two can no longer disagree about which slot is under
    // test. The pin and the slot LABEL come from `resolve_coord_mcp_door`
    // above; the selection stays here, raw, because this check reports on it.
    let probed_slot = door.probed_slot;
    let bearer = crate::auth::device_bearer_for(door.tenant.as_ref());
    // Say WHICH credential answered, always. A green line that does not name
    // the slot it used is what let this check's divergence from the proxy stay
    // invisible for the life of the defect.
    let creds = match &bearer {
        Some(_) => format!("slot={probed_slot}"),
        None => format!("slot={probed_slot}, NO usable bearer selected — probing unauthenticated"),
    };
    // coord-auth-exempt(diagnostic): the doctor REPORTS on the raw credential
    // chain, so it selects and attaches the bearer itself and says which slot it
    // used. Routing this through `attach_device_auth` would hide the very state
    // the check exists to diagnose, and would bill a diagnostic probe to the
    // data-plane coverage counter.
    //
    // KEEP THIS COMMENT ADJACENT TO THE BUILDER. `tests/repo_lints/coord_auth_pin.rs` scans
    // a window around the write site for the marker, so an annotation that
    // drifts more than a few lines above reads as ABSENT and fails the pin —
    // which is exactly what happened when the credential selection above was
    // inserted between the two.
    let mut rb = client.post(&url).json(&body);
    if let Some(bearer) = bearer.as_deref().filter(|t| !t.trim().is_empty()) {
        rb = rb.header("Authorization", format!("Bearer {bearer}"));
    }
    match rb.send() {
        Ok(resp) if resp.status().is_success() => (
            true,
            format!("coord /mcp tools/list returned 200 ({url}, source={source}, {creds})"),
        ),
        // A 401/403 here is the credential, not reachability — and naming that
        // is the difference between "coord is down" and "this box's slot is
        // dead", which is the misdiagnosis this whole plan was written from.
        Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => (
            false,
            format!(
                "coord REACHED and REJECTED the credential: HTTP {} ({url}, source={source}, \
                 {creds}) — coord is up; this is a credential fault. GET /coord-mcp/doctor for \
                 the selected slot's kid/exp",
                resp.status()
            ),
        ),
        Ok(resp) => (
            false,
            format!(
                "coord /mcp returned HTTP {} ({url}, source={source}, {creds})",
                resp.status()
            ),
        ),
        Err(e) => (
            false,
            format!("coord /mcp unreachable ({url}, source={source}, {creds}): {e}"),
        ),
    }
}

// ---------------------------------------------------------------------------
// Check `tenant_bindings` (advisory). Plan
// `2026-09-05-tenant-onboarding-friction-and-multi-tenant-device-visibility`
// P5, closing G5: "which tenants is this device paired to, right now?"
//
// Two sources, kept apart in the report because they can disagree and the
// disagreement is the finding. LOCAL is the binding set in
// `paired_user.json` (`pair::read_paired_binding_tenant_ids`) — a file read,
// no network, and the set the register heartbeat sends up as `tenant_ids`.
// COORD is the server-side set on `GET /coord/devices/:id/state`, the same
// `tenant_ids` field the heartbeat's register echo carries and reconciles the
// local set against every 30s (`fleet::heartbeat` →
// `pair::reconcile_paired_bindings`). At steady state the two agree; a
// difference is either a drift the next heartbeat closes or a coord-only
// binding this runner holds no device-JWT for.
//
// Coord's field is TRI-STATE and the report keeps it so: `null` is UNKNOWN
// (coord did not hydrate bindings — the pre-migration dark-table window, or a
// build predating the field), `[]` is a measured ZERO, and neither is ever
// rendered as the other. That is served policy `verification-and-evidence`
// `unknown-must-not-render-as-a-default`, the rule coord's own
// `DeviceStateRow::tenant_ids` doc cites for the same field.
//
// Per-tenant `last_active_at` is NOT on this wire: `DeviceStateRow::tenant_ids`
// is `Option<Vec<Uuid>>` — ids only, ordered `last_active_at` DESC server-side,
// the timestamp itself never serialized. The report therefore prints ids and
// does not invent an activity column; when coord grows the field, extend the
// parser (`pair::response_tenant_ids`) rather than this renderer.
//
// A THIRD side was added by plan
// `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
// P0: the per-tenant device-JWT SLOT census. Bindings and slots are different
// facts and they diverge — measured on the operator box, coord bound device
// c79a07d5 to THREE tenants while the runner held a usable slot for ONE, so a
// session could see it was bound to a tenant and be unable to act in it, and
// nothing on either side reported it. The check now differences coord's
// binding set against the slot census in BOTH directions (bound with no usable
// slot; slot held for a tenant coord does not bind) and classes each slot
// usable / present-but-dead / absent — see `auth::SlotState` for why the middle one
// is not folded into "missing". P0 is OBSERVATION ONLY: nothing here issues,
// refreshes or clears a credential.
//
// Advisory, not blocking: the report answers "can this runner set gates?",
// and a binding drift does not withhold gate registration — the pinned
// slot's JWT still authenticates. A warning is the honest tier, and being
// advisory it also runs after an earlier red, which is exactly where a stale
// binding set is most likely to be found. The slot divergence is advisory for
// the same reason and a stronger one: the gate-registering credential is the
// PINNED tenant's, so a missing slot for some other bound tenant does not stop
// this runner setting gates — it stops a session working that tenant, which is
// a warning about reach, not about access.
// ---------------------------------------------------------------------------

/// The MEASURED local credential picture: every tenant the per-tenant
/// device-JWT store enumerated with the state of its slot, plus the DEFAULT
/// binding and the legacy `access_token` slot's state — because the legacy
/// slot IS the default binding's JWT (D4) and `auth::select_device_bearer`
/// falls back to it for that one tenant. A census that left it out would
/// report a device unable to act in a tenant the selector serves happily.
///
/// A tenant absent from the map is [`crate::auth::SlotState::Absent`]: the
/// map holds exactly the tenants the store itself named, so "not in the map"
/// is a measurement rather than a gap.
///
/// The census is tri-stated by its CONTAINER, never by a sentinel inside it:
/// [`read_local_slot_census`] returns `Option<SlotCensus>` and `None` means
/// the store could not be enumerated at all. An EMPTY census is therefore a
/// device that holds zero slots — a real observation, and the arm most in
/// need of a signal, not an unknown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlotCensus {
    states: std::collections::BTreeMap<uuid::Uuid, crate::auth::SlotState>,
    default_tenant: Option<uuid::Uuid>,
    default_slot: crate::auth::SlotState,
    /// Whether that legacy slot's token is the DEFAULT binding's credential —
    /// `auth::credential_state`'s `default_slot_serves` input. A state alone
    /// cannot say it: the selector admits the legacy slot only for a token that
    /// names the binding (or an unclaimed one on a device measured to hold a
    /// single binding), so a census that dropped this would report a device
    /// able to act in a tenant the selector refuses.
    default_slot_serves: bool,
}

impl SlotCensus {
    /// Build from measured state. The only constructor, so no caller can
    /// invent a census the store did not produce.
    fn new(
        states: impl IntoIterator<Item = (uuid::Uuid, crate::auth::SlotState)>,
        default_tenant: Option<uuid::Uuid>,
        default_slot: crate::auth::SlotState,
        default_slot_serves: bool,
    ) -> Self {
        Self {
            states: states.into_iter().collect(),
            default_tenant,
            default_slot,
            default_slot_serves,
        }
    }

    /// This tenant's own slot state; not enumerated ⇒ `Absent`.
    fn state_of(&self, tenant: &uuid::Uuid) -> crate::auth::SlotState {
        self.states
            .get(tenant)
            .copied()
            .unwrap_or(crate::auth::SlotState::Absent)
    }

    /// Can this device act in `tenant`, and on the strength of what —
    /// answered by `auth::credential_state`, the SAME rule
    /// `auth::select_device_bearer` selects by. Sharing the rule is the
    /// point: a doctor that reported "cannot act" where the selector hands
    /// out a bearer (or the reverse) would be worse than silence.
    fn credential_for(&self, tenant: &uuid::Uuid) -> crate::auth::TenantCredential {
        crate::auth::credential_state(
            self.state_of(tenant),
            self.default_tenant.as_ref() == Some(tenant),
            self.default_slot,
            self.default_slot_serves,
        )
    }

    /// Every enumerated tenant in `state`, sorted (BTreeMap order), so the
    /// rendered line is identical across machines.
    fn in_state(&self, state: crate::auth::SlotState) -> std::collections::BTreeSet<uuid::Uuid> {
        self.states
            .iter()
            .filter(|(_, s)| **s == state)
            .map(|(t, _)| *t)
            .collect()
    }

    /// Every enumerated tenant that actually HOLDS a slot (any state but
    /// `Absent`, which only appears here when a slot was cleared between the
    /// enumeration and the read), with that state.
    fn held(&self) -> impl Iterator<Item = (uuid::Uuid, crate::auth::SlotState)> + '_ {
        self.states
            .iter()
            .filter(|(_, s)| **s != crate::auth::SlotState::Absent)
            .map(|(t, s)| (*t, *s))
    }
}

/// The LOCAL half of the bindings-vs-slots comparison, as the tri-state the
/// verdict consumes plus a note explaining it.
///
/// * `None` — the per-tenant slot store could not be ENUMERATED. UNKNOWN; the
///   verdict must not read it as "this device holds no slots". That is why
///   this goes through `try_list_tenant_device_jwt_tenants` and not
///   `list_tenant_device_jwt_tenants`, whose empty `Vec` means "no slots" and
///   "unreadable store" alike (the collapse its own doc comment warns about).
/// * `Some(census)` — measured, possibly empty.
///
/// READ-ONLY and WARNING-FREE by construction: it goes through
/// `auth::read_tenant_slot` / `auth::read_legacy_slot`, which neither mutate
/// state nor fire the selector's once-per-process operator warnings. It must
/// never go through `pair::reconcile_paired_bindings*`, which shares the same
/// question and CLEARS slots and rewrites `paired_user.json` to answer it —
/// a doctor that healed what it measured could not report what it found.
fn read_local_slot_census() -> (Option<SlotCensus>, String) {
    let auth = crate::auth::AuthManager::new();
    let tenants = match auth.try_list_tenant_device_jwt_tenants() {
        Ok(t) => t,
        Err(e) => {
            return (
                None,
                format!(
                    "the per-tenant device-JWT store could not be enumerated ({e}) — the \
                     slot set is UNKNOWN, not empty, and this runner has NOT been signed out"
                ),
            )
        }
    };
    let states: Vec<(uuid::Uuid, crate::auth::SlotState)> = tenants
        .into_iter()
        .map(|t| {
            let state = crate::auth::read_tenant_slot(&auth, &t).state();
            (t, state)
        })
        .collect();
    let n = states.len();
    let default_tenant = crate::auth::default_binding_tenant();
    let default_slot_read = crate::auth::read_legacy_slot(&auth);
    let default_slot = default_slot_read.state();
    let default_slot_serves = crate::auth::legacy_slot_serves_default_tenant(
        &auth,
        &default_slot_read,
        default_tenant.as_ref(),
    );
    (
        Some(SlotCensus::new(
            states,
            default_tenant,
            default_slot,
            default_slot_serves,
        )),
        format!("{n} tenant slot(s) enumerated from the per-tenant device-JWT store"),
    )
}

/// The three-way comparison, as DATA rather than as a sentence: which bound
/// tenants this device cannot act in, which of those it cannot even judge,
/// and which slots it holds for tenants that are not bound.
///
/// Computed ONLY from two MEASURED sides (see [`bindings_vs_slots`]); there
/// is deliberately no arm that produces a difference from an unknown one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BindingsVsSlots {
    /// Coord binds these and this device holds NO credential it could act
    /// with — THE defect the plan names: a session can see it is bound and
    /// cannot work the tenant. The carried state is `Absent` or
    /// `PresentButDead`, which is the whole point of keeping those two apart
    /// (they are different operator actions).
    bound_without_usable_slot: Vec<(uuid::Uuid, crate::auth::SlotState)>,
    /// Coord binds these and the credential state could not be READ. Not a
    /// defect and not an all-clear — UNKNOWN, reported as itself.
    bound_slot_unknown: Vec<uuid::Uuid>,
    /// Coord binds these, their own per-tenant slot is not usable, and the
    /// device can still act in them through the LEGACY default slot. Not a
    /// divergence — recorded so the report does not send an operator after a
    /// tenant that works.
    usable_via_default_slot: Vec<uuid::Uuid>,
    /// A slot exists for these and coord binds none of them — the other
    /// direction: a stale credential for a tenant this device is no longer
    /// bound to.
    slot_not_bound: Vec<(uuid::Uuid, crate::auth::SlotState)>,
}

impl BindingsVsSlots {
    /// True iff the two measured sides agree in BOTH directions and nothing
    /// was unreadable. `usable_via_default_slot` is deliberately not a term:
    /// the device CAN act in those tenants, which is agreement.
    fn in_step(&self) -> bool {
        self.bound_without_usable_slot.is_empty()
            && self.bound_slot_unknown.is_empty()
            && self.slot_not_bound.is_empty()
    }
}

/// Difference the MEASURED binding set against the MEASURED credential census,
/// in both directions. Pure, total, and never called with an unknown side —
/// [`tenant_slots_half`] is the only caller and it guards both.
fn bindings_vs_slots(
    bound: &std::collections::BTreeSet<uuid::Uuid>,
    census: &SlotCensus,
) -> BindingsVsSlots {
    let mut out = BindingsVsSlots::default();
    for tenant in bound {
        let cred = census.credential_for(tenant);
        match cred.can_act() {
            Some(true) => {
                if cred.via_default_slot {
                    out.usable_via_default_slot.push(*tenant);
                }
            }
            // UNKNOWN: a read failed and nothing was established. Not folded
            // into the defect list, which would claim a measurement we do not
            // have, and not into the all-clear, which would hide it.
            None => out.bound_slot_unknown.push(*tenant),
            Some(false) => out.bound_without_usable_slot.push((*tenant, cred.slot)),
        }
    }
    for (tenant, state) in census.held() {
        if !bound.contains(&tenant) {
            out.slot_not_bound.push((tenant, state));
        }
    }
    out
}

/// Render `(tenant, state)` pairs for the report: `[<uuid> (absent), …]`,
/// in the sorted order the census and the binding set already carry.
fn render_slot_pairs(pairs: &[(uuid::Uuid, crate::auth::SlotState)]) -> String {
    let rendered: Vec<String> = pairs
        .iter()
        .map(|(t, s)| format!("{t} ({})", s.label()))
        .collect();
    format!("[{}]", rendered.join(", "))
}

/// Gather the three sets and hand them to [`tenant_bindings_verdict`].
///
/// This closure only OBSERVES: the local binding half is two plain file
/// reads, the coord half is [`read_coord_tenant_bindings`], the slot half is
/// [`read_local_slot_census`] (secure storage, no network), and the verdict
/// is the pure function. Coord is not asked at all for an unpaired device —
/// there is no binding set to compare, and the verdict reports NOT
/// APPLICABLE.
fn tenant_bindings_check() -> (bool, String) {
    let paired = crate::pair::device_is_paired();
    let local = crate::pair::read_paired_binding_tenant_ids();
    let (coord, note) = if paired {
        read_coord_tenant_bindings()
    } else {
        (None, "device not paired".to_string())
    };
    // Measured even when coord is dark: it is a local read, and a device
    // holding ZERO usable slots is the state most in need of a signal.
    let (slots, slot_note) = if paired {
        read_local_slot_census()
    } else {
        (None, "device not paired".to_string())
    };
    tenant_bindings_verdict(paired, &local, coord, &note, slots.as_ref(), &slot_note)
}

/// The coord half of the tenant-bindings check, as the tri-state the verdict
/// consumes plus a note that explains it:
///
/// * `None` — NO measurement was obtained. Either the read was never
///   attempted (no `device_id` on disk, no live device JWT, no selectable
///   bearer) or it was attempted and did not complete (transport error,
///   a credential rejection, a 404, any other non-2xx). The note names which.
/// * `Some(None)` — coord answered 2xx but did NOT hydrate `tenant_ids`
///   (absent, `null`, or unparseable — `pair::response_tenant_ids` is
///   fail-soft on all three, exactly as the heartbeat needs it to be).
/// * `Some(Some(v))` — measured; `v` may legitimately be empty.
///
/// The read is gated on the SAME liveness predicate as the `device_jwt_live`
/// check ([`device_jwt_live_predicate`]) and selects its bearer through the
/// SAME selector the coord-mcp proxy and `coord_reachable` use
/// (`auth::device_bearer_for` over the machine pin), so this check can never
/// report a coord answer the proxy could not have obtained. It does not
/// consume `coord_reachable`'s result — that check runs later in the chain —
/// so a coord that cannot be reached surfaces here as its own UNKNOWN, with
/// the transport error in the note, and again as `coord_reachable`'s red.
fn read_coord_tenant_bindings() -> (Option<Option<Vec<uuid::Uuid>>>, String) {
    let device_id = match crate::machine_identity::read_device_id() {
        Ok(id) => id,
        Err(e) => {
            return (
                None,
                format!("device_id unreadable from machine.json ({e}) — there is no device to ask coord about"),
            )
        }
    };
    let auth = crate::auth::AuthManager::new();
    let (jwt_live, why) = device_jwt_live_predicate(&auth);
    if !jwt_live {
        return (
            None,
            format!("no live device JWT ({why}) — see device_jwt_live; coord was not asked"),
        );
    }
    let pin = crate::tenant_pin::resolve_tenant_pin();
    let tenant = pin.pinned();
    let Some(bearer) =
        crate::auth::device_bearer_for(tenant.as_ref()).filter(|t| !t.trim().is_empty())
    else {
        return (
            None,
            "no usable device bearer selected for the machine pin — coord was not asked"
                .to_string(),
        );
    };
    let (base, source) = crate::profiles::coord_base_with_source();
    let url = format!(
        "{}/coord/devices/{device_id}/state",
        base.trim_end_matches('/')
    );
    let client = match doctor_http_client() {
        Ok(c) => c,
        Err(e) => return (None, format!("could not build HTTP client: {e}")),
    };
    // A READ, not a write, so it is outside `tests/repo_lints/coord_auth_pin.rs`'s
    // write-verb scan; the bearer is attached by hand for the same reason
    // `coord_reachable_check` attaches its own — the doctor reports on the
    // raw credential chain and must say which slot answered.
    let sent = client
        .get(&url)
        .header("Authorization", format!("Bearer {bearer}"))
        .send();
    match sent {
        Ok(resp) if resp.status().is_success() => {
            let body = resp.text().unwrap_or_default();
            let where_ = format!("{url}, source={source}");
            match crate::pair::response_tenant_ids(&body) {
                Some(set) => (Some(Some(set)), where_),
                None => (Some(None), where_),
            }
        }
        Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => (
            None,
            format!(
                "coord REACHED and REJECTED the credential: HTTP {} ({url}, source={source}) \
                 — see coord_reachable",
                resp.status()
            ),
        ),
        Ok(resp) if resp.status().as_u16() == 404 => (
            None,
            format!(
                "coord has no device row for {device_id} (HTTP 404, {url}, source={source}) \
                 — this device has never registered with that coord base"
            ),
        ),
        Ok(resp) => (
            None,
            format!(
                "coord returned HTTP {} ({url}, source={source})",
                resp.status()
            ),
        ),
        Err(e) => (
            None,
            format!("coord unreachable ({url}, source={source}): {e} — see coord_reachable"),
        ),
    }
}

/// The ONE blocking HTTP client every network check in the doctor uses — a
/// 5s ceiling, so a dark coord costs a report seconds, not a hang. Shared by
/// `coord_reachable_check` and [`read_coord_tenant_bindings`] so the two
/// probes can never disagree about timeouts.
fn doctor_http_client() -> Result<reqwest::blocking::Client, reqwest::Error> {
    reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
}

/// Render a tenant set for the report: sorted, so the line is identical
/// across machines whatever order the file or coord returned it in.
fn render_tenant_set<'a>(set: impl IntoIterator<Item = &'a uuid::Uuid>) -> String {
    let ids: Vec<String> = set.into_iter().map(uuid::Uuid::to_string).collect();
    format!("[{}]", ids.join(", "))
}

/// The tenant-bindings verdict: PURE over
/// `(paired, local, coord, coord_note, slots, slot_note)`.
///
/// `coord` is the tri-state [`read_coord_tenant_bindings`] documents —
/// `None` = not measured, `Some(None)` = coord did not hydrate, `Some(Some(v))`
/// = measured — and `coord_note` is that function's explanation of the first
/// two arms, quoted into the detail so the report says WHICH unknown. `slots`
/// is the second tri-state, from [`read_local_slot_census`]: `None` = the
/// slot store could not be enumerated (UNKNOWN, never "no slots"),
/// `Some(census)` = measured, possibly empty. Sets are compared as sets:
/// order is irrelevant (the file keeps pairing order, coord serves
/// `last_active_at` DESC) and duplicates cannot occur.
///
/// # Two comparisons, not one
///
/// The detail carries a BINDINGS half and a SLOTS half, and they answer
/// different questions. The bindings half is "do this device and coord agree
/// about which tenants it is paired to". The slots half is
/// "**for the tenants coord says it is bound to, can it actually act?**" —
/// plan `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
/// P0, measured on the operator box as 3 coord bindings against 1 device-JWT
/// slot, with nothing on either side reporting the divergence.
///
/// The slots half is differenced against COORD's set, never against the local
/// file's. Coord is the authority on bindings, and the local set is written
/// FROM coord's answer by the same reconciler that drops local-only slots
/// (`pair::reconcile_paired_bindings`) — so local-vs-slots would measure a
/// reconciler against itself, while coord-vs-slots measures the thing that
/// actually stops a session working. When coord's set is UNKNOWN the slot
/// CENSUS still prints (it is a local measurement) and no difference is
/// computed in either direction.
///
/// # The shapes it distinguishes
///
/// Bindings half:
///
/// 1. **Not paired** — green, NOT APPLICABLE, and the slots half is not
///    reached. No binding set exists to compare, coord was not asked.
///    Following check 6's and check 10's precedent, a green with an explicit
///    not-applicable detail rather than a permanent warning on every unpaired
///    box.
/// 2. **Coord not measured** — warn. The local set is still printed (it
///    needs no network); the coord side is UNKNOWN and the note says why.
/// 3. **Coord did not hydrate** — warn. `null` is not `[]`: no comparison
///    is made, and the detail says so.
/// 4. **In step** — green. Both sets known and equal, including both empty
///    (a paired device coord confirms is bound to nothing — reported as
///    ZERO, which is a measurement, not an unknown).
/// 5. **Drift** — warn, with the symmetric difference spelled out
///    (local-only / coord-only) and the remediation: the next heartbeat's
///    reconcile drops local-only entries; a coord-only binding needs a pair.
///
/// Slots half ([`tenant_slots_half`]):
///
/// 6. **Slot store unreadable** — warn, UNKNOWN, and no difference.
/// 7. **Census measured, coord UNKNOWN** — warn: the census prints, the
///    difference does not exist.
/// 8. **Both measured, in step** — green.
/// 9. **Both measured, divergent** — warn, naming the tenant ids in both
///    directions with each one's slot state.
///
/// The two halves are `&&`-ed: the check stays ADVISORY either way, so a
/// divergence warns and never withholds gate registration.
fn tenant_bindings_verdict(
    paired: bool,
    local: &[uuid::Uuid],
    coord: Option<Option<Vec<uuid::Uuid>>>,
    coord_note: &str,
    slots: Option<&SlotCensus>,
    slot_note: &str,
) -> (bool, String) {
    use std::collections::BTreeSet;

    if !paired {
        return (
            true,
            "NOT APPLICABLE — this device is not paired (paired_user.json carries no \
             account binding), so there is no binding set to compare; coord was not asked"
                .to_string(),
        );
    }
    let local_set: BTreeSet<uuid::Uuid> = local.iter().copied().collect();
    let local_line = format!(
        "local {} binding(s) {}",
        local_set.len(),
        render_tenant_set(&local_set)
    );
    // The bindings half, plus the MEASURED coord set (and only a measured
    // one) for the slots half to difference against.
    let (bindings_ok, bindings_line, coord_set): (bool, String, Option<BTreeSet<uuid::Uuid>>) =
        match coord {
            None => (
                false,
                format!("{local_line}; coord bindings UNKNOWN — not measured: {coord_note}"),
                None,
            ),
            Some(None) => (
                false,
                format!(
                    "{local_line}; coord bindings UNKNOWN — coord answered but did not hydrate \
                     bindings (tenant_ids absent or null; {coord_note}). A null is not an empty \
                     set, so no comparison was made"
                ),
                None,
            ),
            Some(Some(remote)) => {
                let coord_set: BTreeSet<uuid::Uuid> = remote.into_iter().collect();
                let coord_line = if coord_set.is_empty() {
                    "coord reports ZERO bindings".to_string()
                } else {
                    format!(
                        "coord reports {} binding(s) {}",
                        coord_set.len(),
                        render_tenant_set(&coord_set)
                    )
                };
                if local_set == coord_set {
                    (
                        true,
                        format!("{local_line}; {coord_line} — the two sets agree"),
                        Some(coord_set),
                    )
                } else {
                    let local_only = render_tenant_set(local_set.difference(&coord_set));
                    let coord_only = render_tenant_set(coord_set.difference(&local_set));
                    (
                        false,
                        format!(
                            "{local_line}; {coord_line}; DRIFT — local-only {local_only}, \
                             coord-only {coord_only}. The next register heartbeat (every 30s) \
                             reconciles the local set against coord's (fleet.rs heartbeat → \
                             pair::reconcile_paired_bindings): local-only entries and their \
                             JWT slots are dropped; a coord-only binding is one this runner \
                             holds no device-JWT for — pair for that tenant to enable its \
                             sessions"
                        ),
                        Some(coord_set),
                    )
                }
            }
        };
    let (slots_ok, slots_line) = tenant_slots_half(coord_set.as_ref(), slots, slot_note);
    (
        bindings_ok && slots_ok,
        format!("{bindings_line}{slots_line}"),
    )
}

/// The slots half of [`tenant_bindings_verdict`]'s detail: the local slot
/// census, and — only when BOTH sides are measured — the bindings-vs-slots
/// difference in both directions.
///
/// Returns `(ok, line)` where `line` is pre-joined with `"; "` so the caller
/// concatenates it straight onto the bindings half.
///
/// Every arm keeps an unmeasured side unmeasured. `coord_set == None` is
/// coord's UNKNOWN and `slots == None` is the slot store's; neither is ever
/// substituted with an empty set, and no difference is computed from either.
/// A measured-empty on either side is a real observation and IS differenced —
/// a device holding zero slots against two coord bindings is the whole
/// finding, not a silent pass.
fn tenant_slots_half(
    coord_set: Option<&std::collections::BTreeSet<uuid::Uuid>>,
    slots: Option<&SlotCensus>,
    slot_note: &str,
) -> (bool, String) {
    let Some(census) = slots else {
        return (
            false,
            format!(
                "; device-JWT slots UNKNOWN — {slot_note}; no bindings-vs-slots comparison \
                 was made in either direction"
            ),
        );
    };
    let usable = census.in_state(crate::auth::SlotState::Usable);
    let dead = census.in_state(crate::auth::SlotState::PresentButDead);
    let unreadable = census.in_state(crate::auth::SlotState::Unreadable);
    // The census prints whatever the binding side did, because it is a local
    // measurement and a zero here is the signal, not the absence of one. The
    // legacy slot is named too: it is the default binding's credential, so it
    // is part of the answer for that one tenant.
    let census_line = format!(
        "; device-JWT slots: {} usable {}, {} present-but-dead {}, {} unreadable {} \
         (legacy/default slot {})",
        usable.len(),
        render_tenant_set(&usable),
        dead.len(),
        render_tenant_set(&dead),
        unreadable.len(),
        render_tenant_set(&unreadable),
        census.default_slot.label(),
    );
    let Some(bound) = coord_set else {
        return (
            false,
            format!(
                "{census_line}; BINDINGS vs SLOTS not computed — coord's binding set was not \
                 measured (above), and a difference against an unmeasured side would be an \
                 invention"
            ),
        );
    };
    let diff = bindings_vs_slots(bound, census);
    // Named whenever present: a bound tenant with no slot of its own that the
    // selector nonetheless serves from the legacy default slot is NOT a
    // finding, and an operator told to re-pair it would be chasing nothing.
    let via_default = if diff.usable_via_default_slot.is_empty() {
        String::new()
    } else {
        format!(
            " ({} of them served by the legacy/default slot {})",
            diff.usable_via_default_slot.len(),
            render_tenant_set(&diff.usable_via_default_slot)
        )
    };
    if diff.in_step() {
        return (
            true,
            format!(
                "{census_line}; BINDINGS vs SLOTS in step — every tenant coord binds has a \
                 credential this device can act with{via_default}, and no slot is held for \
                 a tenant coord does not bind"
            ),
        );
    }
    // Named only when non-empty: an all-measured divergence must not carry
    // the word UNKNOWN, which would make it unreadable as the measurement it
    // is.
    let unknown_clause = if diff.bound_slot_unknown.is_empty() {
        String::new()
    } else {
        format!(
            ", slot state UNKNOWN for bound tenant(s) {}",
            render_tenant_set(&diff.bound_slot_unknown)
        )
    };
    (
        false,
        format!(
            "{census_line}; BINDINGS vs SLOTS DIVERGE — bound with no usable credential \
             {}{}{}, slot held but NOT bound {}. A bound tenant with no usable credential is \
             one a session can SEE it is bound to and cannot act in — the same verdict \
             auth::select_device_bearer reaches for it: `absent` was never issued (pair this \
             runner for that tenant, `qontinui_profile device pair --pair-code <code>`), \
             `present-but-dead` was issued and rotted (the device-JWT refresher clears and \
             re-derives it, or re-pair). A slot held for a tenant coord does not bind is a \
             stale credential the next register heartbeat's reconcile drops",
            render_slot_pairs(&diff.bound_without_usable_slot),
            unknown_clause,
            via_default,
            render_slot_pairs(&diff.slot_not_bound),
        ),
    )
}

// ===========================================================================
// Tests — the pure driver (ordering / first-red-stops) is fully exercised
// here without any live runner.
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_env::env_lock;

    fn green(name: &'static str) -> Check<'static> {
        Check::new(name, "fix-it", || (true, "green".into()))
    }
    fn red(name: &'static str) -> Check<'static> {
        Check::new(name, "fix-it", || (false, "red".into()))
    }
    fn advisory_red(name: &'static str) -> Check<'static> {
        Check::advisory(name, "fix-it", || (false, "advisory red".into()))
    }

    /// Plan 2026-09-29-vanished-paired-user-json-…-no-coord-credential Phase 3:
    /// a missing `paired_user.json` beside a VALID slot must not read as
    /// "never paired" — it names the file, the heal and where its refusal is.
    #[test]
    fn paired_user_missing_detail_tells_a_held_slot_from_no_credential() {
        let t = uuid::Uuid::parse_str("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa").unwrap();
        let absent: Result<Option<&'static str>, String> = Ok(Some("absent"));
        let held = paired_user_missing_detail(
            &absent,
            &Ok(crate::pair::HeldCredentialCensus {
                usable_tenant_slots: vec![t],
                legacy_slot_usable: false,
            }),
        );
        for needle in [
            "paired_user.json",
            "heal_vanished_paired_user",
            "heal refused",
            "coordCredential.detail",
            &t.to_string(),
        ] {
            assert!(held.contains(needle), "missing {needle:?} in: {held}");
        }
        assert!(!held.contains("not paired"), "{held}");

        // Only the LEGACY slot is usable: the heal rebuilds from it, so this
        // is a held credential, never "not paired".
        let legacy_only = paired_user_missing_detail(
            &absent,
            &Ok(crate::pair::HeldCredentialCensus {
                usable_tenant_slots: vec![],
                legacy_slot_usable: true,
            }),
        );
        for needle in [
            "legacy access_token slot holds a VALID",
            "heal_vanished_paired_user",
            "heal refused",
            "coordCredential.detail",
        ] {
            assert!(
                legacy_only.contains(needle),
                "missing {needle:?} in: {legacy_only}"
            );
        }
        assert!(!legacy_only.contains("not paired"), "{legacy_only}");

        // Neither a per-tenant slot nor the legacy slot is usable.
        let none = paired_user_missing_detail(
            &absent,
            &Ok(crate::pair::HeldCredentialCensus {
                usable_tenant_slots: vec![],
                legacy_slot_usable: false,
            }),
        );
        assert!(none.contains("runner not paired"), "{none}");

        let unknown = paired_user_missing_detail(&absent, &Err("store locked".to_string()));
        assert!(
            unknown.contains("UNKNOWN") && unknown.contains("store locked"),
            "{unknown}"
        );
        assert!(held.contains("paired_user.json is missing"), "{held}");
    }

    /// Review finding 6: the "(or blank/unparseable)" states are REACHABLE —
    /// the check uses the heal's own predicate, so a present file that names
    /// no binding is reported as such, not as "present and paired".
    #[test]
    fn paired_user_missing_detail_names_a_blank_or_unparseable_file() {
        let census = Ok(crate::pair::HeldCredentialCensus {
            usable_tenant_slots: vec![],
            legacy_slot_usable: false,
        });
        for c in ["blank", "unparseable"] {
            let d = paired_user_missing_detail(&Ok(Some(c)), &census);
            assert!(d.contains(&format!("present but {c}")), "{d}");
        }
        let unreadable = paired_user_missing_detail(&Err("EACCES".into()), &census);
        assert!(
            unreadable.contains("could not be read (EACCES)"),
            "{unreadable}"
        );
    }

    // Advisory tier (plan 2026-07-28-runner-transcript-persistence-env-leak).
    // The report answers "can this runner set gates?" — a hygiene finding must
    // not make it answer "no".

    #[test]
    fn advisory_red_does_not_stop_the_chain_or_fail_the_report() {
        let report = run_checks(vec![green("a"), advisory_red("hygiene"), green("c")]);
        assert!(
            report.overall_ok,
            "an advisory red must not flip the overall verdict"
        );
        assert_eq!(
            report.checks.len(),
            3,
            "an advisory red must not stop later checks running"
        );
        assert!(!report.checks[1].ok);
        assert!(report.checks[1].advisory);
    }

    #[test]
    fn blocking_red_still_stops_even_after_an_advisory_red() {
        let report = run_checks(vec![advisory_red("hygiene"), red("b"), green("c")]);
        assert!(!report.overall_ok);
        assert_eq!(report.checks.len(), 2, "blocking red still stops the chain");
    }

    #[test]
    fn render_marks_advisory_red_as_warn_and_never_blocked() {
        let out = run_checks(vec![green("a"), advisory_red("hygiene")]).render();
        assert!(
            out.contains("[WARN] hygiene"),
            "advisory red renders WARN:\n{out}"
        );
        assert!(
            !out.contains("[FAIL]"),
            "advisory red must not render FAIL:\n{out}"
        );
        assert!(
            out.contains("OK: this runner can set gates."),
            "verdict must stay OK:\n{out}"
        );
        assert!(
            out.contains("warnings, not blocking: hygiene"),
            "the warning must still be named under the OK line:\n{out}"
        );
        assert!(!out.contains("BLOCKED"), "must never claim BLOCKED:\n{out}");
    }

    #[test]
    fn render_blocked_verdict_names_the_blocking_check_not_the_advisory_one() {
        let out = run_checks(vec![advisory_red("hygiene"), red("real")]).render();
        assert!(
            out.contains("BLOCKED at: real"),
            "the BLOCKED line must name the blocking check:\n{out}"
        );
        assert!(
            !out.contains("BLOCKED at: hygiene"),
            "an advisory red must never be reported as the blocker:\n{out}"
        );
    }

    #[test]
    fn marker_check_is_registered_advisory_in_the_live_chain() {
        // Guards the whole point of the tier: if someone re-registers this
        // check with `Check::new`, an inherited env marker would start
        // reporting "this runner cannot set gates", which is false.
        let _g = env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[
            crate::claude_env::CLAUDECODE_ENV,
            crate::claude_env::CLAUDE_CHILD_SESSION_ENV,
        ]);
        for name in crate::claude_env::INHERITED_SESSION_MARKERS {
            std::env::set_var(name, "1");
        }
        let report = run_checks(vec![Check::from_spec(
            spec("no_inherited_session_markers"),
            inherited_session_markers_check,
        )]);
        assert!(
            report.overall_ok,
            "inherited markers must not block gate access"
        );
        assert!(!report.checks[0].ok, "inherited markers must still be RED");
        assert!(
            report.checks[0]
                .detail
                .contains("CLAUDE_CODE_CHILD_SESSION"),
            "detail names the marker: {}",
            report.checks[0].detail
        );
    }

    #[test]
    fn all_green_runs_every_check_and_passes() {
        let report = run_checks(vec![green("a"), green("b"), green("c")]);
        assert!(report.overall_ok);
        assert_eq!(report.checks.len(), 3);
        assert!(report.checks.iter().all(|c| c.ok));
    }

    #[test]
    fn stops_at_first_red_and_omits_later_checks() {
        let report = run_checks(vec![green("a"), red("b"), green("c")]);
        assert!(!report.overall_ok);
        // Only a (green) + b (red) ran; c never executed.
        assert_eq!(report.checks.len(), 2);
        assert_eq!(report.checks[0].name, "a");
        assert!(report.checks[0].ok);
        assert_eq!(report.checks[1].name, "b");
        assert!(!report.checks[1].ok);
    }

    #[test]
    fn first_check_red_short_circuits_immediately() {
        let report = run_checks(vec![red("a"), green("b")]);
        assert!(!report.overall_ok);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].name, "a");
    }

    #[test]
    fn checks_run_in_declared_order() {
        // A side-effect log proves the driver preserves order and stops.
        use std::cell::RefCell;
        use std::rc::Rc;
        let log: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
        let mk = |name: &'static str, ok: bool| {
            let log = log.clone();
            Check::new(name, "fix", move || {
                log.borrow_mut().push(name);
                (ok, "d".into())
            })
        };
        let _ = run_checks(vec![
            mk("one", true),
            mk("two", true),
            mk("three", false),
            mk("four", true),
        ]);
        assert_eq!(*log.borrow(), vec!["one", "two", "three"]);
    }

    #[test]
    fn render_marks_pass_fail_and_names_the_block() {
        let report = run_checks(vec![green("alpha"), red("beta"), green("gamma")]);
        let text = report.render();
        assert!(text.contains("[PASS] alpha"));
        assert!(text.contains("[FAIL] beta"));
        // gamma never ran → not in the report.
        assert!(!text.contains("gamma"));
        assert!(text.contains("BLOCKED at: beta"));
        assert!(text.contains("fix: fix-it"));
    }

    #[test]
    fn render_all_green_says_can_set_gates() {
        let report = run_checks(vec![green("a"), green("b")]);
        let text = report.render();
        assert!(text.contains("OK: this runner can set gates."));
    }

    #[test]
    fn empty_check_set_is_vacuously_ok() {
        let report = run_checks(vec![]);
        assert!(report.overall_ok);
        assert!(report.checks.is_empty());
    }

    // ---- pure helpers ----

    #[test]
    fn parse_mcp_json_proxy_reads_port_and_nonce() {
        let dir = std::env::temp_dir().join("qontinui_doctor_test_mcp");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"coord-mcp":{"type":"http",
               "url":"http://127.0.0.1:9877/coord-mcp",
               "headers":{"X-Coord-Mcp-Proxy-Key":"abc123"}}}}"#,
        )
        .unwrap();
        let facts = parse_mcp_json_proxy(&path).expect("parses proxy config");
        let (port, nonce) = (facts.port, facts.nonce);
        assert_eq!(port, 9877);
        assert_eq!(nonce, "abc123");
        let _ = std::fs::remove_file(&path);
    }

    /// The in-cwd device document spells its credential as a terminal env
    /// reference with the workdir nonce as its default (plan
    /// `2026-09-22-one-coord-mcp-nonce-per-terminal-so-the-terminal-leg-engages`);
    /// the doctor reads the DEFAULT arm, exactly as the boot reconcile does.
    #[test]
    fn parse_mcp_json_proxy_reads_the_default_arm_of_an_env_referenced_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"coord-mcp":{"type":"http",
               "url":"http://127.0.0.1:9877/coord-mcp",
               "headers":{"Authorization":"Bearer ${QONTINUI_COORD_MCP_NONCE_0123456789ABCDEF:-wdnonce}",
                          "X-Coord-Mcp-Proxy-Key":"${QONTINUI_COORD_MCP_NONCE_0123456789ABCDEF:-wdnonce}"}}}}"#,
        )
        .unwrap();
        let facts = parse_mcp_json_proxy(&path).expect("parses the env-referenced shape");
        assert_eq!(facts.port, 9877);
        assert_eq!(facts.nonce, "wdnonce");
        assert!(facts.has_static_authorization);
    }

    /// Phase 2 (plan 2026-08-20): the runner also emits the nonce as
    /// `Authorization: Bearer <nonce>`. Check 6 must keep recognising a proxy
    /// config in that shape — a miss is SILENT here (a `None` reads as "not a
    /// proxy config"), so `coord doctor` would simply stop reporting on exactly
    /// the configs this phase produces.
    #[test]
    fn parse_mcp_json_proxy_reads_the_authorization_shape_too() {
        let dir = std::env::temp_dir().join("qontinui_doctor_test_mcp_auth");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"coord-mcp":{"type":"http",
               "url":"http://127.0.0.1:9877/coord-mcp",
               "headers":{"Authorization":"Bearer noncefromauth"}}}}"#,
        )
        .unwrap();
        let facts = parse_mcp_json_proxy(&path).expect("parses the new shape");
        assert_eq!(facts.port, 9877);
        assert_eq!(facts.nonce, "noncefromauth");
        assert!(
            facts.has_static_authorization,
            "the shape fact travels alongside the nonce — check 10 reads it"
        );

        // Both present, disagreeing → Authorization wins, matching the
        // request-side resolver the runner authenticates with.
        std::fs::write(
            &path,
            r#"{"mcpServers":{"coord-mcp":{"type":"http",
               "url":"http://127.0.0.1:9877/coord-mcp",
               "headers":{"Authorization":"Bearer fromauth",
                          "X-Coord-Mcp-Proxy-Key":"fromlegacy"}}}}"#,
        )
        .unwrap();
        assert_eq!(parse_mcp_json_proxy(&path).unwrap().nonce, "fromauth");
        let _ = std::fs::remove_file(&path);
    }

    /// The predicate check 10 is built on: a legacy-only config resolves a
    /// perfectly good nonce AND reports the escalating shape. The two facts
    /// must be independent, because that combination — healthy credential,
    /// escalating shape — is the entire population this check exists to find,
    /// and it is exactly the one check 6 passes.
    #[test]
    fn parse_mcp_json_proxy_reports_a_legacy_only_config_as_escalating() {
        let dir = std::env::temp_dir().join("qontinui_doctor_test_mcp_legacy_shape");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");
        std::fs::write(
            &path,
            r#"{"mcpServers":{"coord-mcp":{"type":"http",
               "url":"http://127.0.0.1:9876/coord-mcp",
               "headers":{"X-Coord-Mcp-Proxy-Key":"livenonce"}}}}"#,
        )
        .unwrap();
        let facts = parse_mcp_json_proxy(&path).expect("a legacy config is still a proxy config");
        assert_eq!(facts.nonce, "livenonce", "the credential reads fine");
        assert!(
            !facts.has_static_authorization,
            "...and the SHAPE is still the DCR-escalating one — that is the \
             whole finding"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// The AGENT proxy shape must be DISTINGUISHABLE here, because it is
    /// byte-identical to the device shape apart from one header — and every
    /// device-scoped question check 6 asks answers wrongly on it.
    ///
    /// Without the marker fact, `nonce_is_registered` (the persisted DEVICE
    /// set, which an agent nonce is deliberately never in) reports a perfectly
    /// healthy agent workdir as "nonce is not a registered proxy key".
    #[test]
    fn parse_mcp_json_proxy_distinguishes_an_agent_marked_config() {
        let dir = std::env::temp_dir().join("qontinui_doctor_test_mcp_agent_marker");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");

        // The agent emitter's document: device shape + the principal marker.
        std::fs::write(
            &path,
            r#"{"mcpServers":{"coord-mcp":{"type":"http",
               "url":"http://127.0.0.1:9876/coord-mcp",
               "headers":{"Authorization":"Bearer deadbeef",
                          "X-Coord-Mcp-Proxy-Key":"deadbeef",
                          "X-Coord-Mcp-Principal":"agent"}}}}"#,
        )
        .unwrap();
        let facts = parse_mcp_json_proxy(&path).expect("an agent proxy config IS a proxy config");
        assert!(facts.is_agent_marked, "the marker must reach the facts");
        assert_eq!(
            facts.nonce, "deadbeef",
            "it is still the proxy shape — that is exactly why it needs the marker"
        );

        // The same document WITHOUT the marker is the device shape, and nothing
        // already on disk may change class.
        std::fs::write(
            &path,
            r#"{"mcpServers":{"coord-mcp":{"type":"http",
               "url":"http://127.0.0.1:9876/coord-mcp",
               "headers":{"Authorization":"Bearer deadbeef",
                          "X-Coord-Mcp-Proxy-Key":"deadbeef"}}}}"#,
        )
        .unwrap();
        assert!(
            !parse_mcp_json_proxy(&path).unwrap().is_agent_marked,
            "an unmarked config stays device-class"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Check 10's own arms. Driven through `run_checks` so the advisory
    /// contract is asserted too: a red here must NOT fail the report.
    #[test]
    fn dcr_escalation_check_warns_without_blocking() {
        let escalating = || {
            (
                false,
                "…: carries ONLY the legacy X-Coord-Mcp-Proxy-Key header".to_string(),
            )
        };
        let report = run_checks(vec![Check::from_spec(
            spec("mcp_json_not_dcr_escalating"),
            escalating,
        )]);
        assert!(
            report.overall_ok,
            "a legacy-only config authenticates fine — it must never withhold \
             gate registration"
        );
        assert!(!report.checks[0].ok, "but it must still be RED");
        assert!(report.checks[0].advisory);
    }

    /// The live predicate must never PANIC and must never report an absent
    /// proxy config as a finding: a runner with no `.mcp.json` in reach has no
    /// escalating file, and warning there would put a permanent advisory on
    /// every agent-path and bare-cwd runner. Whether one should be present is
    /// check 6's question, and it fails on it.
    ///
    /// Runs against whatever the real cwd holds, so it asserts the invariant
    /// that holds either way rather than faking a posture.
    #[test]
    fn dcr_escalation_check_is_total_and_green_when_no_proxy_config_exists() {
        let (ok, detail) = mcp_json_dcr_escalation_check();
        assert!(!detail.is_empty(), "every arm must say what it observed");
        if find_proxy_mcp_json().is_none() {
            assert!(ok, "no proxy config in reach ⇒ nothing can escalate");
            assert!(
                detail.contains("nothing here can escalate"),
                "and it must say so rather than implying a healthy file: {detail}"
            );
        }
    }

    #[test]
    fn parse_mcp_json_proxy_none_for_static_bearer_config() {
        let dir = std::env::temp_dir().join("qontinui_doctor_test_mcp2");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(".mcp.json");
        // Agent/static-bearer shape has no loopback url → not a proxy config.
        std::fs::write(
            &path,
            r#"{"mcpServers":{"coord-mcp":{"type":"http",
               "url":"https://coord.qontinui.io/mcp",
               "headers":{"Authorization":"Bearer xyz"}}}}"#,
        )
        .unwrap();
        assert!(parse_mcp_json_proxy(&path).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn jwt_sub_type_decodes_device() {
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"alg":"EdDSA","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(br#"{"sub":"x","sub_type":"device"}"#);
        let token = format!("{header}.{payload}.sig");
        assert_eq!(jwt_sub_type(&token).as_deref(), Some("device"));
        // An agent JWT decodes to agent, an opaque token to None.
        let agent_payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"sub_type":"agent"}"#);
        let agent = format!("{header}.{agent_payload}.sig");
        assert_eq!(jwt_sub_type(&agent).as_deref(), Some("agent"));
        assert_eq!(jwt_sub_type("opaque-token"), None);
    }

    // ------------------------------------------------------------------
    // Check `tenant_bindings`. `tenant_bindings_verdict` is PURE over
    // `(paired, local, coord, note)`, so every arm is driven directly: no
    // paired_user.json, no credential store, no coord. (Plan
    // 2026-09-05-tenant-onboarding-friction-and-multi-tenant-device-visibility
    // P5.)
    // ------------------------------------------------------------------

    fn t(n: u8) -> uuid::Uuid {
        uuid::Uuid::from_bytes([n; 16])
    }

    /// A MEASURED slot census with no default binding and no legacy slot —
    /// the shape almost every case wants, since the legacy fallback only ever
    /// applies to the default tenant.
    fn census(states: &[(uuid::Uuid, crate::auth::SlotState)]) -> SlotCensus {
        SlotCensus::new(
            states.iter().copied(),
            None,
            crate::auth::SlotState::Absent,
            false,
        )
    }

    /// A census in which every listed tenant holds a usable slot.
    fn all_usable(tenants: &[uuid::Uuid]) -> SlotCensus {
        let states: Vec<_> = tenants
            .iter()
            .map(|t| (*t, crate::auth::SlotState::Usable))
            .collect();
        census(&states)
    }

    /// An unpaired device has no binding set to compare: green, NOT
    /// APPLICABLE, and it must not read as "bound to zero tenants".
    #[test]
    fn tenant_bindings_unpaired_is_green_not_applicable() {
        let (ok, detail) = tenant_bindings_verdict(
            false,
            &[],
            None,
            "device not paired",
            None,
            "device not paired",
        );
        assert!(ok, "{detail}");
        assert!(detail.contains("NOT APPLICABLE"), "{detail}");
        assert!(detail.contains("coord was not asked"), "{detail}");
        assert!(!detail.contains("ZERO"), "{detail}");
        assert!(!detail.contains("UNKNOWN"), "{detail}");
    }

    /// Coord not measured: the local set still prints (it needs no network),
    /// the coord side is UNKNOWN, and the note says WHICH unknown.
    #[test]
    fn tenant_bindings_coord_not_measured_warns_and_names_why() {
        let slots = all_usable(&[t(1)]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &[t(1)],
            None,
            "no live device JWT (device JWT missing, expired, or near expiry (needs refresh)) — see device_jwt_live; coord was not asked",
            Some(&slots),
            "1 tenant slot(s) enumerated from the per-tenant device-JWT store",
        );
        assert!(!ok);
        assert!(
            detail.contains(&format!("local 1 binding(s) [{}]", t(1))),
            "{detail}"
        );
        assert!(
            detail.contains("coord bindings UNKNOWN — not measured"),
            "{detail}"
        );
        assert!(detail.contains("see device_jwt_live"), "{detail}");
        assert!(
            !detail.contains("ZERO"),
            "an unmeasured side is never a zero: {detail}"
        );
        assert!(
            !detail.contains("DRIFT"),
            "no comparison without a measurement: {detail}"
        );
    }

    /// The tri-state's middle arm: coord answered without hydrating. It is
    /// UNKNOWN, it is not `[]`, and no comparison is made against it.
    #[test]
    fn tenant_bindings_null_from_coord_is_unknown_never_empty() {
        let slots = all_usable(&[t(1), t(2)]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &[t(1), t(2)],
            Some(None),
            "https://coord/x, source=test",
            Some(&slots),
            "2 tenant slot(s) enumerated from the per-tenant device-JWT store",
        );
        assert!(!ok);
        assert!(detail.contains("did not hydrate bindings"), "{detail}");
        assert!(detail.contains("tenant_ids absent or null"), "{detail}");
        assert!(detail.contains("A null is not an empty set"), "{detail}");
        assert!(!detail.contains("ZERO"), "{detail}");
        assert!(!detail.contains("DRIFT"), "{detail}");
        assert!(!detail.contains("coord reports 0"), "{detail}");
    }

    /// Both sides known and equal: green, and the order each side returned
    /// the ids in is irrelevant (file order vs coord's last_active_at DESC).
    #[test]
    fn tenant_bindings_equal_sets_pass_regardless_of_order() {
        let slots = all_usable(&[t(1), t(2)]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &[t(2), t(1)],
            Some(Some(vec![t(1), t(2)])),
            "",
            Some(&slots),
            "",
        );
        assert!(ok, "{detail}");
        assert!(detail.contains("the two sets agree"), "{detail}");
        assert!(detail.contains("local 2 binding(s)"), "{detail}");
        assert!(detail.contains("coord reports 2 binding(s)"), "{detail}");
        // Rendered sorted, so the line is identical across machines. THREE
        // occurrences now: local, coord, and the usable-slot census — the
        // slot half prints the same set through the same renderer.
        let sorted = format!("[{}, {}]", t(1), t(2));
        assert_eq!(detail.matches(&sorted).count(), 3, "{detail}");
        assert!(!detail.contains("DRIFT"), "{detail}");
    }

    /// `[]` from coord is a MEASUREMENT (zero bindings), and it is spelled
    /// ZERO rather than left to read as a blank list — in step with a local
    /// zero it passes, against a local binding it is a drift.
    #[test]
    fn tenant_bindings_measured_zero_is_spelled_zero() {
        let none = census(&[]);
        let (ok, detail) =
            tenant_bindings_verdict(true, &[], Some(Some(vec![])), "", Some(&none), "0 slots");
        assert!(ok, "{detail}");
        assert!(detail.contains("coord reports ZERO bindings"), "{detail}");
        assert!(detail.contains("the two sets agree"), "{detail}");

        let (ok, detail) = tenant_bindings_verdict(
            true,
            &[t(1)],
            Some(Some(vec![])),
            "",
            Some(&none),
            "0 slots",
        );
        assert!(!ok);
        assert!(detail.contains("coord reports ZERO bindings"), "{detail}");
        assert!(detail.contains("DRIFT"), "{detail}");
        assert!(
            detail.contains(&format!("local-only [{}], coord-only []", t(1))),
            "{detail}"
        );
    }

    /// A drift spells out the symmetric difference on both sides and names
    /// the two remediations: the heartbeat reconcile for local-only, a pair
    /// for coord-only.
    #[test]
    fn tenant_bindings_drift_reports_the_symmetric_difference_and_remediation() {
        // A census in step with COORD's set, so the only finding is the
        // local/coord drift this test is about.
        let slots = all_usable(&[t(2), t(3)]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &[t(1), t(2)],
            Some(Some(vec![t(2), t(3)])),
            "",
            Some(&slots),
            "",
        );
        assert!(!ok);
        assert!(detail.contains("DRIFT"), "{detail}");
        assert!(
            detail.contains(&format!("local-only [{}], coord-only [{}]", t(1), t(3))),
            "{detail}"
        );
        assert!(detail.contains("reconcile_paired_bindings"), "{detail}");
        assert!(detail.contains("pair for that tenant"), "{detail}");
        assert!(
            !detail.contains("UNKNOWN"),
            "a measured drift is not an unknown: {detail}"
        );
    }

    /// The check sits right after `tenant_resolvable` in the spec table and
    /// is advisory — a binding drift must never withhold gate access, and its
    /// fix is the static spec string (the driver pins advisory fixes to the
    /// table, so this check refines nothing).
    #[test]
    fn tenant_bindings_follows_tenant_resolvable_and_is_advisory() {
        let i = CHECK_SPECS
            .iter()
            .position(|s| s.name == "tenant_resolvable")
            .expect("tenant_resolvable is in the spec table");
        assert_eq!(CHECK_SPECS[i + 1].name, "tenant_bindings");
        assert!(CHECK_SPECS[i + 1].advisory);
        assert!(!CHECK_SPECS[i + 1].always_run);
        let fix = CHECK_SPECS[i + 1].fix;
        assert!(fix.contains("reconcile_paired_bindings"), "{fix}");
        assert!(fix.contains("qontinui_profile device pair"), "{fix}");
        assert!(fix.contains("device_jwt_live"), "{fix}");
        assert!(fix.contains("coord_reachable"), "{fix}");
    }

    /// Driven through the real driver: an unpaired box's advisory green and a
    /// drifted box's advisory red both leave the verdict alone.
    #[test]
    fn tenant_bindings_never_changes_the_gate_verdict() {
        let slots = all_usable(&[t(2)]);
        let report = run_checks(vec![Check::from_spec(spec("tenant_bindings"), || {
            tenant_bindings_verdict(true, &[t(1)], Some(Some(vec![t(2)])), "", Some(&slots), "")
        })]);
        assert!(report.overall_ok, "a drift must not block gate access");
        assert!(!report.checks[0].ok);
        assert!(report.checks[0].advisory);
        assert!(report.render().contains("[WARN] tenant_bindings"));
    }

    // ------------------------------------------------------------------
    // BINDINGS vs SLOTS — plan
    // `2026-09-17-device-holds-one-credential-slot-so-a-session-cannot-work-a-bound-tenant`
    // P0. The comparison is pure over (coord set, census), so every arm is
    // driven directly: no credential store, no coord, no runner.
    // ------------------------------------------------------------------

    /// THE defect, reduced from the operator box: coord binds three tenants
    /// and the device holds ONE usable slot. The report must NAME the two it
    /// cannot act in — a count, or a green, is what let this run unseen.
    #[test]
    fn bindings_vs_slots_names_the_bound_tenants_with_no_usable_slot() {
        let bound = vec![t(1), t(2), t(3)];
        let slots = census(&[(t(3), crate::auth::SlotState::Usable)]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &bound,
            Some(Some(bound.clone())),
            "",
            Some(&slots),
            "1 tenant slot(s) enumerated from the per-tenant device-JWT store",
        );

        assert!(
            !ok,
            "a device that cannot act in 2 of 3 bindings is not green"
        );
        assert!(detail.contains("BINDINGS vs SLOTS DIVERGE"), "{detail}");
        assert!(
            detail.contains(&format!("{} (absent)", t(1))),
            "the missing tenant must be named, not counted: {detail}"
        );
        assert!(detail.contains(&format!("{} (absent)", t(2))), "{detail}");
        assert!(
            !detail.contains(&format!("{} (absent)", t(3))),
            "the tenant that HAS a usable slot must not be named as missing: {detail}"
        );
        assert!(detail.contains("1 usable"), "{detail}");
        // The bindings half is in step — this finding is the slot axis alone.
        assert!(detail.contains("the two sets agree"), "{detail}");
    }

    /// Bindings and slots matching says so, in both directions.
    #[test]
    fn bindings_vs_slots_in_step_says_so() {
        let bound = vec![t(1), t(2)];
        let slots = all_usable(&bound);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &bound,
            Some(Some(bound.clone())),
            "",
            Some(&slots),
            "",
        );

        assert!(ok, "{detail}");
        assert!(detail.contains("BINDINGS vs SLOTS in step"), "{detail}");
        assert!(!detail.contains("DIVERGE"), "{detail}");
        assert!(
            !detail.contains("UNKNOWN"),
            "nothing here is unmeasured: {detail}"
        );
    }

    /// ZERO slots is the arm most in need of a signal — a device that can act
    /// in NOTHING it is bound to. It must report, not return silently and not
    /// render as "matched".
    #[test]
    fn bindings_vs_slots_reports_a_device_holding_zero_slots() {
        let bound = vec![t(1), t(2)];
        let slots = census(&[]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &bound,
            Some(Some(bound.clone())),
            "",
            Some(&slots),
            "0 tenant slot(s) enumerated from the per-tenant device-JWT store",
        );

        assert!(!ok, "{detail}");
        assert!(detail.contains("0 usable []"), "{detail}");
        assert!(detail.contains("BINDINGS vs SLOTS DIVERGE"), "{detail}");
        assert!(detail.contains(&format!("{} (absent)", t(1))), "{detail}");
        assert!(detail.contains(&format!("{} (absent)", t(2))), "{detail}");
        assert!(
            !detail.contains("in step"),
            "a measured zero must never render as agreement: {detail}"
        );
    }

    /// The OTHER direction: a slot held for a tenant coord does not bind.
    #[test]
    fn bindings_vs_slots_names_a_slot_held_for_an_unbound_tenant() {
        let bound = vec![t(1)];
        let slots = census(&[
            (t(1), crate::auth::SlotState::Usable),
            (t(9), crate::auth::SlotState::Usable),
        ]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &bound,
            Some(Some(bound.clone())),
            "",
            Some(&slots),
            "",
        );

        assert!(!ok, "{detail}");
        assert!(
            detail.contains(&format!("slot held but NOT bound [{} (usable)]", t(9))),
            "{detail}"
        );
        assert!(
            detail.contains("bound with no usable credential []"),
            "the other direction is empty and says so: {detail}"
        );
    }

    /// GATE: `present_but_dead` is not `absent`. They are different operator
    /// actions — `select_device_bearer` keeps two separate warn-once sets for
    /// exactly this reason — so the report must keep them apart too.
    #[test]
    fn bindings_vs_slots_distinguishes_a_rotted_slot_from_an_absent_one() {
        let bound = vec![t(1), t(2)];
        // t1 holds a slot whose credential is dead; t2 holds nothing at all.
        let slots = census(&[(t(1), crate::auth::SlotState::PresentButDead)]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &bound,
            Some(Some(bound.clone())),
            "",
            Some(&slots),
            "",
        );

        assert!(!ok, "{detail}");
        assert!(
            detail.contains(&format!("{} (present-but-dead)", t(1))),
            "a rotted slot must not report as missing: {detail}"
        );
        assert!(
            detail.contains(&format!("{} (absent)", t(2))),
            "an absent slot must not report as rotted: {detail}"
        );
        assert!(
            detail.contains(&format!("1 present-but-dead [{}]", t(1))),
            "the census counts it as its own state: {detail}"
        );
        // Both heals are named, because they are different actions.
        assert!(detail.contains("was never issued"), "{detail}");
        assert!(detail.contains("rotted"), "{detail}");
    }

    /// GATE: UNKNOWN never renders as a default, on EITHER side, and a
    /// difference is computed ONLY when both sides are measured.
    #[test]
    fn bindings_vs_slots_computes_nothing_against_an_unmeasured_side() {
        let slots = all_usable(&[t(1)]);

        // (a) Coord NOT MEASURED, slots measured. The local census still
        //     prints — it is a measurement — but no difference exists.
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &[t(1), t(2)],
            None,
            "coord was not asked",
            Some(&slots),
            "1 tenant slot(s) enumerated from the per-tenant device-JWT store",
        );
        assert!(!ok);
        assert!(detail.contains("coord bindings UNKNOWN"), "{detail}");
        assert!(
            !detail.contains("bound to nothing") && !detail.contains("ZERO bindings"),
            "an unmeasured coord side is never zero bindings: {detail}"
        );
        assert!(
            detail.contains("1 usable"),
            "the slot census is local and still prints: {detail}"
        );
        assert!(
            detail.contains("BINDINGS vs SLOTS not computed"),
            "{detail}"
        );
        assert!(!detail.contains("DIVERGE"), "{detail}");
        assert!(!detail.contains("in step"), "{detail}");

        // (b) Coord answered WITHOUT hydrating — the middle tri-state arm.
        let (_, detail) = tenant_bindings_verdict(
            true,
            &[t(1)],
            Some(None),
            "https://coord/x",
            Some(&slots),
            "1 slot",
        );
        assert!(detail.contains("did not hydrate bindings"), "{detail}");
        assert!(
            detail.contains("BINDINGS vs SLOTS not computed"),
            "{detail}"
        );

        // (c) Slot store UNREADABLE, coord MEASURED. UNKNOWN, never "no
        //     slots", and again no difference.
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &[t(1)],
            Some(Some(vec![t(1)])),
            "",
            None,
            "the per-tenant device-JWT store could not be enumerated (permission denied) — \
             the slot set is UNKNOWN, not empty, and this runner has NOT been signed out",
        );
        assert!(!ok);
        assert!(detail.contains("device-JWT slots UNKNOWN"), "{detail}");
        assert!(detail.contains("permission denied"), "{detail}");
        assert!(
            !detail.contains("0 usable"),
            "an unreadable store must NEVER render as zero slots: {detail}"
        );
        assert!(!detail.contains("DIVERGE"), "{detail}");
        assert!(!detail.contains("in step"), "{detail}");
    }

    /// A bound tenant whose slot could not be READ is neither a defect nor an
    /// all-clear: it reports as its own UNKNOWN and stays out of the
    /// cannot-act list, which is a claim we have no measurement for.
    #[test]
    fn a_bound_tenant_with_an_unreadable_slot_is_unknown_not_a_defect() {
        let bound = vec![t(1)];
        let slots = census(&[(t(1), crate::auth::SlotState::Unreadable)]);
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &bound,
            Some(Some(bound.clone())),
            "",
            Some(&slots),
            "",
        );

        assert!(!ok, "{detail}");
        assert!(
            detail.contains(&format!(
                "slot state UNKNOWN for bound tenant(s) [{}]",
                t(1)
            )),
            "{detail}"
        );
        assert!(
            detail.contains("bound with no usable credential []"),
            "an unreadable slot is not a MEASURED cannot-act: {detail}"
        );
    }

    /// The legacy `access_token` slot IS the default binding's credential
    /// (D4), and `auth::select_device_bearer` falls back to it for that one
    /// tenant. A census that ignored it would tell an operator to re-pair a
    /// tenant that works — so the doctor folds it in, for the default tenant
    /// and for no other.
    #[test]
    fn the_default_tenant_is_served_by_the_legacy_slot_and_is_not_a_finding() {
        let default = t(1);
        let other = t(2);
        // Neither tenant has a per-tenant slot; the legacy slot is usable.
        let slots = SlotCensus::new(
            std::iter::empty::<(uuid::Uuid, crate::auth::SlotState)>(),
            Some(default),
            crate::auth::SlotState::Usable,
            // ...and that legacy token IS the default binding's, which is the
            // arm this case is about.
            true,
        );
        let bound = vec![default, other];
        let (ok, detail) = tenant_bindings_verdict(
            true,
            &bound,
            Some(Some(bound.clone())),
            "",
            Some(&slots),
            "",
        );

        assert!(!ok, "the NON-default tenant is still a finding: {detail}");
        assert!(detail.contains(&format!("{} (absent)", other)), "{detail}");
        assert!(
            !detail.contains(&format!("{} (absent)", default)),
            "the default tenant is served by the legacy slot — naming it would send an \
             operator after a tenant that works: {detail}"
        );
        assert!(
            detail.contains(&format!("served by the legacy/default slot [{}]", default)),
            "and the report says on the strength of WHAT: {detail}"
        );
    }

    /// The renderer is what makes the report machine-identical: sorted, and
    /// an empty set is `[]`, not a blank.
    #[test]
    fn render_tenant_set_is_sorted_and_bracketed() {
        assert_eq!(render_tenant_set(std::iter::empty::<&uuid::Uuid>()), "[]");
        let set: std::collections::BTreeSet<uuid::Uuid> = [t(9), t(1)].into_iter().collect();
        assert_eq!(render_tenant_set(&set), format!("[{}, {}]", t(1), t(9)));
    }

    // ---- Phase 5 — CHECK_SPECS single-source-of-truth + onboarding doc ----

    #[test]
    fn check_specs_has_exactly_eleven_entries_seven_blocking_four_advisory() {
        assert_eq!(CHECK_SPECS.len(), 11);
        // The split matters more than the total: the doc prose, the module
        // doc, and `render_onboarding_doc` all describe the two classes, and
        // the blocking count is what "green on all of them ⇒ can set gates"
        // actually refers to.
        //
        // The BLOCKING count is the load-bearing half: it is what "green on
        // all of them ⇒ this runner can set gates" actually refers to. It went
        // 8 → 7 when `mcp_json_valid` was reclassified ADVISORY, and that was a
        // deliberate change to that sentence, not an accounting tweak — a
        // proxy-config artifact was withholding the verdict from runners whose
        // coord access demonstrably worked. The end-to-end gate that replaces
        // it, `coord_reachable`, is stronger and still blocking. `tenant_bindings`
        // is advisory for its own reason: a binding drift does not stop the
        // pinned slot's JWT from registering a gate.
        assert_eq!(CHECK_SPECS.iter().filter(|s| !s.advisory).count(), 7);
        assert_eq!(CHECK_SPECS.iter().filter(|s| s.advisory).count(), 4);
    }

    #[test]
    fn onboarding_doc_mentions_every_spec_name_and_fix() {
        let doc = render_onboarding_doc();
        for s in CHECK_SPECS {
            assert!(
                doc.contains(s.name),
                "onboarding doc missing check name {:?}",
                s.name
            );
            assert!(
                doc.contains(s.fix),
                "onboarding doc missing fix {:?} for check {:?}",
                s.fix,
                s.name
            );
            assert!(
                doc.contains(s.title),
                "onboarding doc missing title {:?}",
                s.title
            );
        }
        // The do-not-edit banner must be present so the checked-in file warns
        // editors to regenerate instead.
        assert!(doc.contains("GENERATED FILE"));
        assert!(doc.contains("--onboarding-doc"));
    }

    // ------------------------------------------------------------------
    // Check 2 — the tier verdict. `tier_check_verdict` is PURE, so every
    // combination is driven directly: no temp settings.json, no
    // QONTINUI_CONFIG_DIR / QONTINUI_SECURE_STORAGE_DIR pinning, no env lock.
    // (Plan 2026-08-29-headless-runner-tier-never-reaches-qontinui-account,
    // Phase 4.)
    // ------------------------------------------------------------------

    /// The paired-and-provisioned box the plan was written from: paired,
    /// tenant-bound, holding a bearer.
    fn credentialed() -> TierEvidence {
        TierEvidence {
            paired: true,
            tenant_id: Some("c231d9da-0000-0000-0000-000000000000".to_string()),
            credential: CredentialEvidence::BearerPresent,
        }
    }

    /// A box that has never been bound to a Qontinui account at all.
    fn uncredentialed() -> TierEvidence {
        TierEvidence {
            paired: false,
            tenant_id: None,
            credential: CredentialEvidence::NoBearer,
        }
    }

    fn known(t: &str) -> crate::profiles::TierRead {
        crate::profiles::TierRead::Known(t.to_string())
    }

    #[test]
    fn qontinui_account_tier_passes_cleanly() {
        let out = tier_check_verdict(
            &known(crate::profiles::QONTINUI_ACCOUNT_TIER),
            &TierEvidence::default(),
        );
        assert!(out.ok, "qontinui_account must pass: {}", out.detail);
        assert_eq!(out.detail, "runner tier is Qontinui account");
        assert_eq!(out.fix, None, "a passing check refines no fix");
        // …and the verdict does not change with the evidence: a green tier
        // explains itself, which is why the live closure never touches the
        // credential store on this path.
        let out = tier_check_verdict(
            &known(crate::profiles::QONTINUI_ACCOUNT_TIER),
            &credentialed(),
        );
        assert!(out.ok);
        assert_eq!(out.detail, "runner tier is Qontinui account");
    }

    /// THE reproduction: a box that is paired, tenant-bound and holding a
    /// bearer, whose tier field still reads `local`. The old message named
    /// only the field; the operator's only listed remedy was a button that
    /// does not exist on a headless box.
    #[test]
    fn paired_but_local_reports_credentialed_but_not_authorized() {
        let out = tier_check_verdict(&known("local"), &credentialed());
        let detail = &out.detail;
        assert!(!out.ok, "a non-account tier still blocks");
        assert!(
            detail.contains("Credentialed but NOT authorized"),
            "paired box must be diagnosed as credentialed: {detail}"
        );
        assert!(detail.contains("paired (paired_user.json"), "{detail}");
        assert!(
            detail.contains("bound to tenant c231d9da-0000-0000-0000-000000000000"),
            "{detail}"
        );
        assert!(detail.contains("a bearer is stored"), "{detail}");
        // It names WHAT is pinning the tier, because on a paired box the
        // shared inference would otherwise have resolved qontinui_account.
        assert!(detail.contains("tier_chosen_explicitly"), "{detail}");
        assert!(detail.contains("runner tier is local"), "{detail}");
        // The remediation matches the diagnosis: unpin, do not "pair".
        assert_eq!(out.fix.as_deref(), Some(TIER_FIX_UNPIN));
    }

    /// The other side of the same fork: same tier value, no credential. This
    /// must NOT read as "credentialed but unauthorized" — the fix is entirely
    /// different (pair the device, versus un-pin the tier).
    #[test]
    fn unpaired_local_reports_no_credential_not_credentialed() {
        let out = tier_check_verdict(&known("local"), &uncredentialed());
        let detail = &out.detail;
        assert!(!out.ok);
        assert!(
            !detail.contains("Credentialed but NOT authorized"),
            "an unpaired box must not be reported as credentialed: {detail}"
        );
        assert!(detail.contains("no Qontinui account binding"), "{detail}");
        assert!(detail.contains("NOT paired"), "{detail}");
        assert_eq!(out.fix.as_deref(), Some(TIER_FIX_PAIR));
        assert!(
            TIER_FIX_PAIR.contains("qontinui_profile device pair"),
            "the headless door belongs in the remediation"
        );
    }

    /// The two `local` boxes must be distinguishable from the message AND the
    /// remediation alone — that distinction IS Phase 4a.
    #[test]
    fn the_two_local_boxes_produce_different_diagnoses() {
        let paired = tier_check_verdict(&known("local"), &credentialed());
        let unpaired = tier_check_verdict(&known("local"), &uncredentialed());
        assert_ne!(paired.detail, unpaired.detail);
        assert_ne!(paired.fix, unpaired.fix);
    }

    /// Tier 1 is reachable only as an explicit operator choice, so a paired
    /// box reading `local_provider` is the same "pinned" shape.
    #[test]
    fn paired_local_provider_is_also_credentialed_but_not_authorized() {
        let out = tier_check_verdict(&known("local_provider"), &credentialed());
        assert!(!out.ok);
        assert!(
            out.detail.contains("runner tier is local_provider"),
            "{}",
            out.detail
        );
        assert!(
            out.detail.contains("Credentialed but NOT authorized"),
            "{}",
            out.detail
        );
        assert_eq!(out.fix.as_deref(), Some(TIER_FIX_UNPIN));
    }

    /// NO-DOWNGRADE, the regression guard. An unreadable settings.json is
    /// UNKNOWN — and stays UNKNOWN even on a fully credentialed box. Pairing
    /// evidence is not a licence to guess at a file we failed to read.
    ///
    /// The guard covers the FIX too: the blocked report's last line is the one
    /// an operator acts on, so "set runner tier to Qontinui account" on top of
    /// an unreadable settings.json is the same misdirection in a different
    /// field.
    #[test]
    fn unknown_tier_stays_unknown_even_when_paired() {
        for evidence in [credentialed(), uncredentialed()] {
            let out = tier_check_verdict(
                &crate::profiles::TierRead::Unknown("permission denied".to_string()),
                &evidence,
            );
            assert!(!out.ok);
            assert_eq!(
                out.detail, "runner tier is UNKNOWN — settings.json unreadable (permission denied)",
                "the Unknown arm must report UNKNOWN verbatim and consume no evidence"
            );
            assert!(
                !out.detail.contains("tier is local"),
                "NO-DOWNGRADE violated — an unreadable settings.json was reported as local"
            );
            assert!(
                !out.detail.contains("Credentialed but NOT authorized"),
                "NO-DOWNGRADE violated — pairing evidence leaked into the UNKNOWN arm"
            );
            assert_eq!(
                out.fix.as_deref(),
                Some(TIER_FIX_UNREADABLE),
                "NO-DOWNGRADE violated — the UNKNOWN arm must not carry a set-the-tier fix"
            );
            let fix = out.fix.unwrap();
            assert!(fix.contains("NOT a tier problem"), "{fix}");
            assert!(
                !fix.contains("device pair") && !fix.contains("tier_chosen_explicitly"),
                "the UNKNOWN fix must not prescribe a tier action: {fix}"
            );
        }
    }

    /// Phase 4b: the `Absent` message used to claim `runner_token` was the
    /// only signal that could infer a tier. Phase 3 made pairing a signal too,
    /// so the string must name what the reader actually consults — and must
    /// NOT imply it consults any of the process-scoped inputs
    /// (`QONTINUI_SERVER_MODE`, `QONTINUI_RUNNER_TOKEN`,
    /// `QONTINUI_RUNNER_TIER`), which are properties of the reading process,
    /// not of the document.
    #[test]
    fn absent_tier_names_the_signals_actually_consulted() {
        let out = tier_check_verdict(&crate::profiles::TierRead::Absent, &uncredentialed());
        let detail = &out.detail;
        assert!(!out.ok);
        assert!(detail.contains("settings.json has no tier"), "{detail}");
        assert!(detail.contains("web_integration.runner_token"), "{detail}");
        assert!(detail.contains("paired_user.json"), "{detail}");
        assert!(
            !detail.contains("(and no runner_token to infer one from)"),
            "the stale single-signal claim survived: {detail}"
        );
        // Named only to say they are NOT consulted here — all three of the
        // process-scoped inputs `read_runner_tier` applies and
        // `read_runner_tier_from_document` (this reader) does not.
        for var in [
            "QONTINUI_SERVER_MODE",
            "QONTINUI_RUNNER_TOKEN",
            "QONTINUI_RUNNER_TIER",
        ] {
            assert!(detail.contains(var), "{var} unnamed in: {detail}");
        }
        assert!(
            detail.contains("properties of the RUNNING runner's process"),
            "{detail}"
        );
        assert_eq!(out.fix.as_deref(), Some(TIER_FIX_PAIR));
    }

    #[test]
    fn absent_tier_on_a_paired_box_is_still_credentialed_but_not_authorized() {
        let out = tier_check_verdict(&crate::profiles::TierRead::Absent, &credentialed());
        assert!(!out.ok);
        assert!(
            out.detail.contains("Credentialed but NOT authorized"),
            "{}",
            out.detail
        );
        assert!(out.detail.contains("carries no tier"), "{}", out.detail);
        assert_eq!(out.fix.as_deref(), Some(TIER_FIX_UNPIN));
    }

    /// An unreadable credential store must not be reported as "no bearer" —
    /// the same absence-is-not-unknown rule the tri-state `TierRead` encodes,
    /// applied to the store.
    #[test]
    fn unreadable_credential_store_reads_as_unknown_bearer_not_empty() {
        let ev = TierEvidence {
            paired: true,
            tenant_id: None,
            credential: CredentialEvidence::Unreadable,
        };
        let detail = tier_check_verdict(&known("local"), &ev).detail;
        assert!(
            detail.contains("bearer is UNKNOWN (not absent)"),
            "{detail}"
        );
        assert!(!detail.contains("access-token slot is empty"), "{detail}");
    }

    #[test]
    fn credential_evidence_projects_the_store_read_faithfully() {
        use crate::secure_storage::StoredTokenRead;
        assert_eq!(
            CredentialEvidence::from_store_read(&StoredTokenRead::Present("t".into())),
            CredentialEvidence::BearerPresent
        );
        // A whitespace-only slot is not a bearer.
        assert_eq!(
            CredentialEvidence::from_store_read(&StoredTokenRead::Present("   ".into())),
            CredentialEvidence::NoBearer
        );
        assert_eq!(
            CredentialEvidence::from_store_read(&StoredTokenRead::Absent),
            CredentialEvidence::NoBearer
        );
        assert_eq!(
            CredentialEvidence::from_store_read(&StoredTokenRead::Unreadable("boom".into())),
            CredentialEvidence::Unreadable
        );
    }

    /// A refined fix must actually reach the rendered report — the driver
    /// falls back to the spec string, so a silently-dropped override would
    /// look exactly like the bug this phase fixes.
    #[test]
    fn a_refined_fix_reaches_the_report_and_the_blocked_line() {
        let report = run_checks(vec![Check::new("tier", "static-spec-fix", || {
            CheckOutcome {
                ok: false,
                detail: "d".into(),
                fix: Some("refined-fix".into()),
            }
        })]);
        assert_eq!(report.checks[0].fix, "refined-fix");
        assert!(report.render().contains("BLOCKED at: tier — refined-fix"));
    }

    /// …and a check that refines nothing still reports the spec string, which
    /// is what keeps the generated onboarding doc honest for the other nine.
    #[test]
    fn an_unrefined_check_still_reports_the_spec_fix() {
        let report = run_checks(vec![Check::new("x", "static-spec-fix", || {
            (false, "d".to_string())
        })]);
        assert_eq!(report.checks[0].fix, "static-spec-fix");
    }

    /// Every door the tier fixes name must be one that EXISTS. The unpin
    /// remediation used to say "clear settings.json::tier_chosen_explicitly",
    /// and nothing in the tree could: `set_runner_tier` only ever writes
    /// `true`, and it is a Tauri command behind a WebView a headless box does
    /// not have. So the remediation reduced to hand-editing a runner-managed
    /// JSON file — the same defect class the headless-tier plan exists to
    /// close. `qontinui_profile tier --clear-choice` is the door that was
    /// added; this test is what keeps the text pointing at it.
    #[test]
    fn tier_fix_names_the_doors_a_headless_box_actually_has() {
        let fix = CHECK_SPECS.iter().find(|s| s.name == "tier").unwrap().fix;
        assert!(fix.contains("qontinui_profile device pair"), "{fix}");
        assert!(fix.contains("QONTINUI_SERVER_MODE=1"), "{fix}");
        assert!(
            fix.contains("qontinui_profile tier --clear-choice"),
            "{fix}"
        );

        // The per-diagnosis unpin string names the same door, and does NOT
        // instruct the operator to hand-edit the file.
        assert!(
            TIER_FIX_UNPIN.contains("qontinui_profile tier --clear-choice"),
            "{TIER_FIX_UNPIN}"
        );
        assert!(
            !TIER_FIX_UNPIN.contains("Clear settings.json"),
            "the remediation must not be 'hand-edit a runner-managed file': {TIER_FIX_UNPIN}"
        );
    }

    /// `--clear-choice` is what both remediations name FIRST, and on the
    /// document they name second — an explicitly-set `local_provider` — it
    /// re-opens nothing: `tier_is_open_to_inference` is closed on every
    /// persisted tier but `local`/empty, and `clear_tier_choice_at`
    /// deliberately leaves `tier` alone. So the fix text has to carry the other
    /// door too, or it sends the operator round a loop that cannot terminate.
    #[test]
    fn the_tier_fixes_name_what_a_local_provider_box_actually_needs() {
        let spec_fix = CHECK_SPECS.iter().find(|s| s.name == "tier").unwrap().fix;
        for fix in [spec_fix, TIER_FIX_UNPIN] {
            assert!(
                fix.contains("qontinui_profile tier --clear-choice"),
                "{fix}"
            );
            assert!(
                fix.contains("local_provider"),
                "the fix must say which documents --clear-choice does not \
                 re-open: {fix}"
            );
            assert!(
                fix.contains("--set qontinui_account"),
                "…and name the door that works on them: {fix}"
            );
        }
    }

    /// The pin must be reported as a CHOICE (recorded or deduced), never as a
    /// field the document may not carry.
    ///
    /// `read_runner_tier_at` reaches `chosen_explicitly` by two routes: the key
    /// present and true, or `legacy_tier_choice_is_deducible` back-filling it.
    /// The fixture below is `profiles.rs`' own documented over-read corner —
    /// boot tokenless (the old inference latches `local`), then Save a
    /// `runner_token` without promoting. It carries NO `tier_chosen_explicitly`
    /// key and no human chose anything, yet it reads `Known("local")` and, when
    /// paired, lands on the credentialed-but-not-authorized arm. `qontinui_profile
    /// tier` prints `tier_chosen_explicitly: <absent>` on that same file, so
    /// asserting the field as fact made the branch's two surfaces contradict
    /// each other.
    #[test]
    fn the_pin_is_reported_as_a_choice_recorded_or_deduced_not_as_a_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let doc = r#"{"tier":"local","tier_initialized":true,"web_integration":{"runner_token":"legacy"}}"#;
        std::fs::write(&path, doc).unwrap();

        let raw: serde_json::Value = serde_json::from_str(doc).unwrap();
        assert!(
            raw.get("tier_chosen_explicitly").is_none(),
            "fixture must be a document that does NOT carry the field"
        );

        let tier = crate::profiles::read_runner_tier_at(
            &path,
            /* paired = */ true,
            &crate::profiles::ProcessTierInputs::none(),
        );
        assert_eq!(
            tier,
            crate::profiles::TierRead::Known("local".to_string()),
            "the back-fill must close the inference, or this fixture reaches a \
             different arm and the test proves nothing"
        );

        let out = tier_check_verdict(&tier, &credentialed());
        assert!(
            out.detail.contains("Credentialed but NOT authorized"),
            "{}",
            out.detail
        );
        assert!(
            out.detail.contains("DEDUCED"),
            "the report must allow for a pin deduced from a legacy document: {}",
            out.detail
        );
        assert!(
            !out.detail
                .contains("an explicit operator choice (settings.json::tier_chosen_explicitly)"),
            "the report must not state as fact a field this document does not \
             carry: {}",
            out.detail
        );
    }

    #[test]
    fn diagnose_order_matches_specs() {
        let _amb = crate::test_env::isolated_ambient();
        // The live diagnose() chain (with default inputs) must produce checks
        // whose names match CHECK_SPECS in order — adding/removing/reordering
        // a check without updating CHECK_SPECS fails here. We compare only the
        // checks that ran up to (and including) the first red against the
        // corresponding prefix of CHECK_SPECS; in a bare test env check 1
        // (claude_account) typically fails first, but whichever checks DO run
        // must align positionally with the spec table.
        let report = diagnose(&DoctorInputs::default());
        assert!(
            !report.checks.is_empty(),
            "diagnose should always run at least check 1"
        );

        // Advisory checks run even after a blocking red, so the report is no
        // longer one contiguous prefix of CHECK_SPECS. Compare the two classes
        // separately: the BLOCKING results must still be a positional prefix of
        // the blocking specs, and every advisory result must be a spec that is
        // actually flagged advisory.
        //
        // `always_run` blocking checks (today only `coord_reachable`) are NOT
        // part of that positional prefix: they execute even BEHIND an earlier
        // red, so where one lands in `report.checks` depends on where the chain
        // first went red — in a bare CI environment that is straight after
        // `claude_account`. They are pinned instead by the ALWAYS_RUN name-set
        // block below, and their fix by the loop that follows it.
        let is_always_run = |name: &str| CHECK_SPECS.iter().any(|s| s.name == name && s.always_run);
        let blocking_specs: Vec<&CheckSpec> = CHECK_SPECS
            .iter()
            .filter(|s| !s.advisory && !s.always_run)
            .collect();
        let blocking_ran: Vec<&CheckResult> = report
            .checks
            .iter()
            .filter(|c| !c.advisory && !is_always_run(&c.name))
            .collect();
        for (i, c) in blocking_ran.iter().enumerate() {
            assert_eq!(
                c.name, blocking_specs[i].name,
                "blocking check at position {i} is {:?} but the blocking spec there is {:?}",
                c.name, blocking_specs[i].name
            );
            // The live `fix` is sourced from the spec → must match too.
            //
            // ONE exception, and it is declared here rather than discovered:
            // `tier` REFINES its fix per diagnosis (see [`CheckOutcome::fix`]),
            // because "settings.json is unreadable" and "the tier is pinned to
            // local" have genuinely different remedies and the blocked line is
            // what an operator acts on. Its refinements are pinned by name
            // above (TIER_FIX_UNPIN / TIER_FIX_PAIR / TIER_FIX_UNREADABLE), so
            // they are still exhaustively asserted — just not against the doc.
            if c.name == "tier" {
                assert!(
                    c.fix == blocking_specs[i].fix
                        || [TIER_FIX_UNPIN, TIER_FIX_PAIR, TIER_FIX_UNREADABLE]
                            .contains(&c.fix.as_str()),
                    "the tier check reported an unregistered fix: {:?}",
                    c.fix
                );
            } else {
                assert_eq!(
                    c.fix, blocking_specs[i].fix,
                    "fix at blocking position {i} drifted from CHECK_SPECS"
                );
            }
        }

        // ALWAYS_RUN, spec vs LIVE CHAIN. This is the arm whose absence let a
        // shipped fix be inert for a week: `CHECK_SPECS` declared
        // `coord_reachable` `always_run: true`, `run_checks` honoured the flag,
        // and `diagnose()` built the check with `Check::new` — which hardcodes
        // `always_run: false` — so the flag never reached the chain and check 8
        // still never executed behind a red. Every test that existed asserted
        // the TABLE (`exactly_coord_reachable_always_runs_in_the_spec_table`)
        // or drove `run_checks` with SYNTHETIC checks
        // (`an_always_run_check_executes_after_a_blocking_red_and_still_blocks`),
        // so all of them passed over the top of it. Only a spec-vs-chain
        // comparison over the REAL `diagnose()` chain can catch it.
        //
        // Asserted as a NAME SET rather than per-result, because a check that
        // fails to be `always_run` is precisely one that may not appear in
        // `report.checks` at all — so iterating the results would silently
        // assert nothing in exactly the broken case.
        //
        // ORDER, over the whole BUILT chain — no check executes, so this holds
        // in a bare CI environment where the run stops at `claude_account`, and
        // it pins where an `always_run` check sits, which the positional loop
        // above deliberately no longer does.
        {
            let chain: Vec<&str> = build_checks(&DoctorInputs::default())
                .iter()
                .map(|c| c.name)
                .collect();
            let specs: Vec<&str> = CHECK_SPECS.iter().map(|s| s.name).collect();
            assert_eq!(
                chain, specs,
                "the live diagnose() chain's order drifted from CHECK_SPECS"
            );
        }
        {
            let spec_always: Vec<&str> = CHECK_SPECS
                .iter()
                .filter(|s| s.always_run)
                .map(|s| s.name)
                .collect();
            let chain_always: Vec<&str> = build_checks(&DoctorInputs::default())
                .iter()
                .filter(|c| c.always_run)
                .map(|c| c.name)
                .collect();
            assert_eq!(
                chain_always, spec_always,
                "always_run drifted between CHECK_SPECS and the live diagnose() \
                 chain — build the check with Check::from_spec, not Check::new, \
                 which hardcodes always_run: false and silently discards it"
            );
        }

        // The positional loop above skips `always_run` blocking checks, so their
        // fix is asserted here instead — same NO-DOWNGRADE rule: from the spec.
        for c in report
            .checks
            .iter()
            .filter(|c| !c.advisory && is_always_run(&c.name))
        {
            let spec = CHECK_SPECS
                .iter()
                .find(|s| s.name == c.name)
                .unwrap_or_else(|| {
                    panic!("always_run check {:?} has no CHECK_SPECS entry", c.name)
                });
            assert_eq!(c.fix, spec.fix, "always_run fix drifted from CHECK_SPECS");
        }

        for c in report.checks.iter().filter(|c| c.advisory) {
            let spec = CHECK_SPECS
                .iter()
                .find(|s| s.name == c.name)
                .unwrap_or_else(|| panic!("advisory check {:?} has no CHECK_SPECS entry", c.name));
            assert!(
                spec.advisory,
                "check {:?} ran advisory but CHECK_SPECS says it blocks — \
                 build it with Check::from_spec so the two cannot drift",
                c.name
            );
            // Same declared exception the blocking branch above makes for
            // `tier`, and for the same NO-DOWNGRADE reason: `mcp_json_valid`
            // REFINES its fix when the proxy config is ABSENT rather than
            // stale, because "reprovision" is the wrong instruction for a box
            // that never had one. Pinned by name, so the refinement is still
            // exhaustively asserted — it just is not asserted against the doc,
            // which renders the static spec fix.
            if c.name == "mcp_json_valid" {
                assert!(
                    c.fix == spec.fix || c.fix == MCP_JSON_FIX_ABSENT,
                    "mcp_json_valid reported an unregistered fix: {:?}",
                    c.fix
                );
            } else {
                assert_eq!(c.fix, spec.fix, "advisory fix drifted from CHECK_SPECS");
            }
        }
    }

    #[test]
    fn advisory_checks_run_even_when_an_earlier_check_is_red() {
        let _amb = crate::test_env::isolated_ambient();
        // The regression this guards: with the old first-red-stops driver, an
        // advisory check registered last was unreachable on any runner with a
        // credential problem — i.e. the hygiene detector was disabled on
        // exactly the machines most likely to need it.
        let report = diagnose(&DoctorInputs::default());
        assert!(
            report.checks.iter().any(|c| c.advisory),
            "every advisory check must run regardless of blocking failures; \
             report ran: {:?}",
            report.checks.iter().map(|c| &c.name).collect::<Vec<_>>()
        );
        assert_eq!(
            report.checks.iter().filter(|c| c.advisory).count(),
            CHECK_SPECS.iter().filter(|s| s.advisory).count(),
            "ALL advisory specs must appear in the report"
        );
    }

    /// The advisory roster is pinned by NAME, not by count: an advisory check
    /// does not block gate access, so adding one has to be an explicit edit
    /// here rather than something a new `CheckSpec` can do quietly.
    ///
    /// `mcp_json_not_dcr_escalating` is advisory on purpose. A legacy-only
    /// `.mcp.json` authenticates perfectly — check 6 passes it on every
    /// dimension it measures — so failing the report on it would withhold gate
    /// registration from a runner whose coord access demonstrably works. The
    /// finding is about what the NEXT client will do with a future 401, which
    /// is a warning, not a blocker.
    #[test]
    fn exactly_the_transport_artifact_checks_are_advisory_in_the_spec_table() {
        let advisory: Vec<&str> = CHECK_SPECS
            .iter()
            .filter(|s| s.advisory)
            .map(|s| s.name)
            .collect();
        assert_eq!(
            advisory,
            vec![
                "tenant_bindings",
                "mcp_json_valid",
                "no_inherited_session_markers",
                "mcp_json_not_dcr_escalating"
            ],
            "adding an advisory check is a deliberate act — a check that does \
             not block gate access must be justified here"
        );
    }

    /// Phase 5a. `coord_reachable` is the ONLY check that leaves this machine,
    /// so it is the only one whose input is independent of every check before
    /// it. Adding another `always_run` check is a deliberate act: it means
    /// asserting that check cannot be invalidated by an earlier red.
    #[test]
    fn exactly_coord_reachable_always_runs_in_the_spec_table() {
        let always: Vec<&str> = CHECK_SPECS
            .iter()
            .filter(|s| s.always_run)
            .map(|s| s.name)
            .collect();
        assert_eq!(always, vec!["coord_reachable"]);
    }

    /// A check whose SUBJECT is a transport artifact must never be BLOCKING.
    ///
    /// `.mcp.json` describes exactly one transport — this runner's loopback
    /// `/coord-mcp` proxy — and the report answers exactly one question, "can
    /// this runner set gates?". Those are different propositions, and a red on
    /// the first does not answer "no" to the second: measured on a headless box
    /// 2026-08-24, the doctor printed `BLOCKED at: mcp_json_valid` while the
    /// credential it had just PASSED served all 72 coord tools straight against
    /// the direct `/mcp` door, with no proxy and no `.mcp.json` on the machine.
    ///
    /// A comment could not hold this: the previous reclassification attempt
    /// stopped one table entry short of it, so this is the assertion.
    #[test]
    fn no_transport_artifact_check_is_blocking() {
        for name in ["mcp_json_valid", "mcp_json_not_dcr_escalating"] {
            let spec = CHECK_SPECS
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("no CHECK_SPECS entry for {name:?}"));
            assert!(
                spec.advisory,
                "{name:?} is a check on a TRANSPORT ARTIFACT (.mcp.json), so its \
                 red does not mean this runner cannot set gates — it must be \
                 advisory. coord_reachable is the blocking end-to-end gate."
            );
        }
    }

    /// THE property the bin never had: it can be green.
    ///
    /// This is the regression test for the whole plan. It drives `run_checks`
    /// over the REAL `CHECK_SPECS` (via `Check::from_spec`, so every `advisory`
    /// and `always_run` flag is the shipped one) with the credential chain all
    /// green and `mcp_json_valid` RED — which is not a hypothetical, it is what
    /// the standalone bin forces on every machine: it passes
    /// `bound_api_port: None`, and every arm of `mcp_json_check` is red in that
    /// case.
    ///
    /// Before the reclassification this asserted false in two independent ways:
    /// `overall_ok` was false because a proxy-config artifact blocked it, and
    /// `coord_reachable` did not appear in the report at all because the
    /// first-red-stops driver suppressed it. Both are the plan's symptom.
    #[test]
    fn the_headless_bin_can_be_green_when_only_the_proxy_config_is_missing() {
        let checks: Vec<Check<'static>> = CHECK_SPECS
            .iter()
            .map(|spec| {
                let red = spec.name == "mcp_json_valid";
                Check::from_spec(spec, move || {
                    (
                        !red,
                        if red { "no .mcp.json here" } else { "green" }.to_string(),
                    )
                })
            })
            .collect();

        let report = run_checks(checks);

        assert!(
            report.checks.iter().any(|c| c.name == "coord_reachable"),
            "coord_reachable must EXECUTE even with an earlier red — it is the \
             only check that probes the direct coord door, and it is the only \
             one that answers the report's own question. Report was: {:?}",
            report.checks.iter().map(|c| &c.name).collect::<Vec<_>>()
        );
        assert!(
            report.overall_ok,
            "a runner whose only red is the OPTIONAL loopback proxy config can \
             set gates, so the report must say so. Blocked at: {:?}",
            report
                .checks
                .iter()
                .find(|c| !c.ok && !c.advisory)
                .map(|c| &c.name)
        );
        assert!(
            report.render().contains("OK: this runner can set gates"),
            "the rendered verdict must be the OK line, got:\n{}",
            report.render()
        );
    }

    /// The other half of the same contract: `coord_reachable` still BLOCKS.
    /// Making the report capable of green must not make it incapable of no —
    /// that is the regression the advisory-tier fix would have shipped if it
    /// had been applied to `coord_reachable` instead of to `mcp_json_valid`.
    #[test]
    fn a_red_coord_reachable_still_blocks_even_though_it_always_runs() {
        let checks: Vec<Check<'static>> = CHECK_SPECS
            .iter()
            .map(|spec| {
                let red = spec.name == "mcp_json_valid" || spec.name == "coord_reachable";
                Check::from_spec(spec, move || {
                    (!red, if red { "red" } else { "green" }.to_string())
                })
            })
            .collect();

        let report = run_checks(checks);
        assert!(
            !report.overall_ok,
            "a runner that cannot reach coord cannot set gates"
        );
        assert_eq!(
            report
                .checks
                .iter()
                .find(|c| !c.ok && !c.advisory)
                .map(|c| c.name.as_str()),
            Some("coord_reachable"),
            "the BLOCKED line must name coord_reachable, not the advisory proxy-config check"
        );
    }

    /// `always_run` must NOT be a second spelling of `advisory`. The check that
    /// always runs still blocks when it is red — otherwise a runner that cannot
    /// reach coord would start reporting that it can register gates, which is
    /// the regression the first attempt at this fix would have shipped.
    #[test]
    fn always_run_is_not_advisory() {
        let spec = CHECK_SPECS
            .iter()
            .find(|s| s.name == "coord_reachable")
            .expect("coord_reachable is in the spec table");
        assert!(spec.always_run, "it must execute after an earlier red");
        assert!(
            !spec.advisory,
            "and a red in it must still withhold gate access"
        );
    }

    /// The behavioural half, driven through the real `run_checks` with fake
    /// checks: an `always_run` check executes after a blocking red, and its own
    /// red still fails the report.
    #[test]
    fn an_always_run_check_executes_after_a_blocking_red_and_still_blocks() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static RAN: AtomicBool = AtomicBool::new(false);
        RAN.store(false, Ordering::SeqCst);

        let report = run_checks(vec![
            Check::new("blocking_red", "fix", || (false, "red".to_string())),
            Check {
                name: "always",
                fix: "fix",
                run: Box::new(|| {
                    RAN.store(true, Ordering::SeqCst);
                    CheckOutcome::from((false, "also red".to_string()))
                }),
                advisory: false,
                always_run: true,
            },
            Check::new("suppressed", "fix", || -> (bool, String) {
                panic!("an ordinary blocking check must still be skipped")
            }),
        ]);

        assert!(
            RAN.load(Ordering::SeqCst),
            "the always_run check must execute even though a blocking check went red first"
        );
        assert!(
            !report.overall_ok,
            "and its own red must still fail the report"
        );
        assert!(
            report.checks.iter().any(|c| c.name == "always"),
            "its result must reach the report"
        );
        assert!(
            !report.checks.iter().any(|c| c.name == "suppressed"),
            "an ordinary blocking check after a red is still skipped"
        );
    }

    #[test]
    fn device_jwt_live_predicate_keys_on_expiry_not_the_refresh_window() {
        fn jwt(exp: i64) -> String {
            use base64::Engine as _;
            let enc = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
            format!(
                "{}.{}.sig",
                enc(br#"{"alg":"none"}"#),
                enc(format!(r#"{{"exp":{exp}}}"#).as_bytes())
            )
        }
        let dir = crate::test_env::process_scratch_dir("qontinui_test_doctor_jwt_live");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("live.enc");
        let _ = std::fs::remove_file(&path);
        let storage = crate::secure_storage::SecureStorage::with_path(path).expect("storage");
        let auth = crate::auth::AuthManager::with_storage_no_keychain(storage);
        let now = chrono::Utc::now().timestamp();

        let (ok, detail) = device_jwt_live_predicate(&auth);
        assert!(!ok, "absent: {detail}");
        // Inside the TTL/2 refresh window, still valid: LIVE.
        auth.store_tokens(&jwt(now + 100 * 60), "").unwrap();
        let (ok, detail) = device_jwt_live_predicate(&auth);
        assert!(ok, "100 min of life left must be live: {detail}");
        // Past exp: not live.
        auth.store_tokens(&jwt(now - 120), "").unwrap();
        let (ok, detail) = device_jwt_live_predicate(&auth);
        assert!(!ok, "expired: {detail}");
    }

    #[test]
    fn device_jwt_live_spec_matches_constants() {
        // Index 6 is the device-JWT-live check (it moved from 5 when
        // `tenant_bindings` was inserted ahead of it), and the shared
        // constants the provisioning gate uses must equal its spec entry.
        assert_eq!(CHECK_SPECS[6].name, "device_jwt_live");
        assert_eq!(CHECK_SPECS[6].name, DEVICE_JWT_LIVE_CHECK_NAME);
        assert_eq!(CHECK_SPECS[6].fix, DEVICE_JWT_LIVE_CHECK_FIX);
    }

    // ---- Phase 5 — provisioning completeness gate (pure predicate) ----

    #[test]
    fn provisioning_ready_when_check5_passes_regardless_of_enforce() {
        // A live device JWT ⇒ Ready, advisory or enforcing.
        assert_eq!(
            provisioning_readiness(true, false),
            ProvisioningReadiness::Ready
        );
        assert_eq!(
            provisioning_readiness(true, true),
            ProvisioningReadiness::Ready
        );
        assert!(provisioning_readiness(true, true).ready_to_report());
        assert!(!provisioning_readiness(true, true).is_incomplete());
    }

    #[test]
    fn provisioning_incomplete_advisory_does_not_withhold_ready() {
        // Check 5 red + advisory ⇒ incomplete, but STILL allowed to report
        // ready (never brick a runner mid-provision).
        let v = provisioning_readiness(false, false);
        assert_eq!(v, ProvisioningReadiness::IncompleteAdvisory);
        assert!(v.is_incomplete(), "must surface as provisioning-incomplete");
        assert!(
            v.ready_to_report(),
            "advisory must NOT withhold ready (no hard block)"
        );
    }

    #[test]
    fn provisioning_incomplete_enforced_withholds_ready() {
        // Check 5 red + enforcing ⇒ incomplete AND ready withheld.
        let v = provisioning_readiness(false, true);
        assert_eq!(v, ProvisioningReadiness::IncompleteEnforced);
        assert!(v.is_incomplete());
        assert!(
            !v.ready_to_report(),
            "enforcing must withhold ready until a device JWT is live"
        );
    }

    #[test]
    fn provisioning_gate_enforce_env_parsing() {
        let _env_lock = env_lock();
        // Restore the process-global on drop, unwinding included, so a failed
        // assertion cannot leave the flag set for later tests in the binary.
        let _restore = crate::test_env::EnvVarRestore::capture(&[PROVISIONING_GATE_ENFORCE_ENV]);

        std::env::remove_var(PROVISIONING_GATE_ENFORCE_ENV);
        assert!(
            !provisioning_gate_enforce_enabled(),
            "unset ⇒ advisory (default)"
        );

        for off in ["0", "", "false", "False", "  "] {
            std::env::set_var(PROVISIONING_GATE_ENFORCE_ENV, off);
            assert!(
                !provisioning_gate_enforce_enabled(),
                "{off:?} must read as advisory"
            );
        }
        for on in ["1", "true", "yes", "enforce"] {
            std::env::set_var(PROVISIONING_GATE_ENFORCE_ENV, on);
            assert!(
                provisioning_gate_enforce_enabled(),
                "{on:?} must read as enforcing"
            );
        }
    }
}
