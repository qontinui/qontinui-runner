//! Regression guard: every coord-bound HTTP **write** in `src-tauri/src` either
//! routes through `auth::attach_device_auth*` or carries an annotated,
//! reviewed exemption.
//!
//! ## Why this test exists
//!
//! `auth::attach_device_auth` increments `DATA_PLANE_TOTAL`, and
//! `DATA_PLANE_AUTHED` when a credential resolves. **A writer that never calls
//! it is not counted as unauthenticated — it is not counted at all.** So the
//! coverage readout can sit at a clean 100% while writers publish anonymously
//! beside it. That readout is what plan `2026-08-03-per-instance-device-identity`
//! Phase 3(b) (gate `64fc698a`) was going to gate an enforcement flip on.
//!
//! The gap did not come from carelessness; it came from *method*. Twice, a
//! session reasoned about a handful of **named functions** ("the two fleet
//! writers are the last ones", then "there are thirteen") instead of running a
//! predicate over all of them. The first count was 2, the second 13, the real
//! one was 30. `session/coord_sync.rs` is the clinching case: ten of its eleven
//! coord writes present the owning session's device-JWT slot and `probe_resume`
//! — added later, for a different reason — presented nothing. Nobody decided
//! that.
//!
//! So the deliverable is a predicate, and this is it. Plan
//! `2026-08-14-runner-unauthenticated-coord-writers` §6.
//!
//! ## What it checks
//!
//! It **walks `src/` at test time** rather than listing files with
//! `include_str!`, because a hand-listed set cannot see a newly-added file —
//! and "a new writer joins the gap silently" is the exact failure being pinned.
//!
//! For every `.post(` / `.put(` / `.patch(` / `.delete(` occurrence that
//!
//! 1. lives in a file that mentions coord at all ([`COORD_MARKERS`]),
//! 2. sits outside a `#[cfg(test)]` block, and
//! 3. looks like a reqwest builder chain (a `.send()` / `.json()` /
//!    `.bearer_auth()` / … nearby),
//!
//! there must be **either** an `attach_device_auth` (or the claim-door
//! `attach_claim_auth`, see [`ROUTED_HELPERS`]) somewhere in the SAME
//! STATEMENT ([`statement_start`]), **or** a
//! `coord-auth-exempt(<kind>): <reason>` annotation in the comment block
//! immediately above that statement ([`annotation_block`]).
//!
//! Both scans run with **comments stripped** ([`code_only`]) where they are
//! deciding about code, because prose must never satisfy a code-level check.
//! Two false-greens of exactly that shape were found and fixed while building
//! this file: annotation text containing `attach_device_auth` scored a site as
//! ROUTED, and a comment quoting `#[cfg(test)]` opened a skip range.
//!
//! ## Why the coord predicate is per-FILE and not per-function
//!
//! A per-function predicate needs brace matching, and it produces a
//! false-negative class: a coord writer whose enclosing function never says
//! "coord" because its base URL arrives as a `&str` parameter.
//! `session/output_pipe.rs::flush` is exactly that shape, and it was a real
//! anonymous coord writer that a function-scoped scan missed during this very
//! audit. The file-level predicate over-collects instead — it sweeps in the
//! Anthropic/Gemini calls in `commands/ai_settings.rs` and the loopback calls
//! in `main.rs` — and over-collection costs one `not-coord` annotation naming
//! what the call actually talks to.
//!
//! **False positives cost a comment; false negatives cost the property.**
//!
//! ## Why the exemption COUNTS are pinned too
//!
//! "Every site is annotated" alone would let a new writer join the exempt set
//! by writing a plausible-looking comment. [`EXPECTED_EXEMPTIONS`] pins the
//! exact per-file, per-kind counts, so any new exemption — even a correctly
//! annotated one — fails until someone edits the table. That is deliberate:
//! this is not a hand-counted list of *writers* (which would rot on every new
//! writer, the very anti-pattern being fixed) but a hand-reviewed list of
//! *exceptions*, which should rot on every new exception.
//!
//! ## Fixing a failure
//!
//! - **"not routed and not annotated"** — wrap the builder:
//!   `crate::auth::attach_device_auth(client.post(&url).json(&body))`, or
//!   `attach_device_auth_for(.., tenant)` when the request is tenant-scoped, or
//!   `attach_device_auth_blocking(.., tenant)` off a tokio runtime.
//! - **The call is not coord-bound, or must present a different credential** —
//!   annotate it at the site with `// coord-auth-exempt(<kind>): <reason>` and
//!   add it to [`EXPECTED_EXEMPTIONS`]. The reason lives at the site, not in
//!   this file, so it cannot drift from the code it excuses.

use crate::common;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Substrings that make a file "coord-touching" and therefore in scope.
///
/// Deliberately broad — see the module doc on over-collection. A file that
/// writes to coord cannot avoid all of these: it needs a base URL from
/// somewhere, and every base source in this repo is spelled with `coord`.
const COORD_MARKERS: &[&str] = &[
    "/coord/",
    "coord_http_base",
    "coord_base",
    "coord_url",
    "coord_client",
    "coord_mcp",
    "coord.qontinui.io",
];

/// HTTP verbs that MUTATE. Reads are out of scope for this pin: `coord_http`
/// routes the ones that go through it, and a `.get(` sweep would pull in every
/// map/cache `.get(` in the tree. Plan §9 records extending this.
const WRITE_VERBS: &[&str] = &[".post(", ".put(", ".patch(", ".delete("];

/// Tokens that identify a `.post(`-alike as a reqwest builder rather than a
/// `HashMap::insert`-alike, searched in a window around the call.
const BUILDER_TOKENS: &[&str] = &[
    ".send()",
    ".json(",
    ".bearer_auth(",
    ".header(",
    ".body(",
    ".query(",
    ".timeout(",
];

/// The helpers that count as ROUTED: both resolve through `auth`'s counted
/// core (`count_and_resolve_bearer`), so a write through either is inside the
/// `DATA_PLANE_TOTAL` / `DATA_PLANE_AUTHED` readout. `attach_claim_auth`
/// (`src/claim_auth.rs`) is the claim-door form: it presents device proof on
/// every scope (plan `2026-10-15-main-merge-claims-are-takeable-by-any-caller`
/// Phase 4a), and [`every_claim_write_presents_device_proof`] pins that every
/// claim writer uses it.
const ROUTED_HELPERS: &[&str] = &["attach_device_auth", "attach_claim_auth"];

/// The marker an exemption annotation must carry.
const EXEMPT_MARKER: &str = "coord-auth-exempt(";

/// Every legal exemption kind, with what it means. A kind outside this set is
/// a typo or an invention, and either way the test rejects it.
const EXEMPT_KINDS: &[(&str, &str)] = &[
    (
        "bootstrap",
        "mints the credential; requiring one would be circular",
    ),
    ("forwarder", "a proxy hop presenting the CALLER's bearer"),
    ("self-refresh", "presents the very token being refreshed"),
    (
        "agent-jwt",
        "presents the per-agent coord JWT, not the device's",
    ),
    ("user-jwt", "presents the operator's Cognito token"),
    (
        "device-jwt-required",
        "presents the device JWT but fails CLOSED; the helper is fail-soft",
    ),
    (
        "diagnostic",
        "reports on the credential chain, so it reads it raw",
    ),
    (
        "not-coord",
        "the peer is not coord (loopback, qontinui-web, a model vendor)",
    ),
    (
        "capability-token",
        "presents a single-use per-run capability token that IS the route's only accepted credential",
    ),
];

/// The exact exemption inventory: `(file, kind, count)`.
///
/// Reviewed 2026-08-14 against plan
/// `2026-08-14-runner-unauthenticated-coord-writers` §2b/§2c. Each entry's
/// *reason* lives at the call site; this table exists only so the SET cannot
/// grow without someone editing it.
const EXPECTED_EXEMPTIONS: &[(&str, &str, usize)] = &[
    // `report_condition_run_failed`'s POST to /coord/condition-runs/{id}/report.
    // coord's `conditions::routes::post_report` is a PUBLIC route that matches on
    // `(run_id, report_token)` and 403s everything else, so the per-run token is
    // the only credential it accepts — a device JWT would be rejected, not merely
    // redundant. The token is single-shot (coord clears it on the UPDATE), which
    // is safe only because every caller is a path where the session definitively
    // did not spawn.
    ("agent_runtime.rs", "capability-token", 1),
    // `spawn_exited_request`'s agent arm (plan
    // `2026-10-21-a-silent-red-main-fixer-is-unobservable-and-its-page-has-no-consumer`
    // Phase 4): the clean-exit report presents the agent's OWN coord JWT, which
    // coord's reporter check accepts when the JWT's device_id is one of the
    // allocation's devices (as the launching device is), so the exit row is
    // recorded verified even where the default binding is not that device.
    // Its device-token fallback arm is the `session-noop` 7 -> 8 below.
    ("agent_runtime.rs", "agent-jwt", 1),
    ("agent_token/mod.rs", "agent-jwt", 1),
    ("bin/qontinui_cli.rs", "not-coord", 1),
    // ops lane (plan 2026-10-19 Phase 4): the result POST is authorised by the
    // device JWT the subscriber already holds; see the annotation at the call site.
    ("ci_node/ops.rs", "device-jwt-required", 1),
    // The progress flusher, `post_result`, and the queued-lease heartbeat
    // (`post_queued_heartbeat`): all three send the device JWT from the
    // remint-awaiting resolver, and coord authorises each against the
    // dispatch's assignee, so none may go anonymous.
    ("ci_node/reporting.rs", "device-jwt-required", 3),
    // Shrank 3 -> 1 (plan 2026-10-09-spec-front-end-of-the-software-factory
    // Phase 9): the Claude connection test and the usage probe now build their
    // requests through `model_gateway::ModelCall`, which has no `.post(` here and
    // never attaches a coord credential. The remaining site is the Gemini call.
    ("commands/ai_settings.rs", "not-coord", 1),
    ("coord_doctor.rs", "diagnostic", 1),
    ("coord_mcp.rs", "not-coord", 1),
    ("credential_helper.rs", "device-jwt-required", 1),
    ("dirty_poller/mod.rs", "agent-jwt", 1),
    ("env_agent/enroll.rs", "not-coord", 1),
    // Plan 2026-09-30-the-fleet-machine-is-not-a-first-class-coord-entity…:
    // `POST /coord/computers/report`, the resource sample's sibling — same
    // device-JWT-or-skip shape (`read_usable_device_jwt`, early return
    // without one), so it is never sent anonymously.
    ("fleet/computer/mod.rs", "device-jwt-required", 1),
    ("fleet/resource_sample.rs", "device-jwt-required", 1),
    // Relocated, not added: this is the same single loopback POST telling the
    // PRIMARY instance that a secondary is stopping. It moved out of `main.rs`
    // when the close handler's blocking teardown was collapsed into one
    // implementation off the native UI thread. Kind and count are unchanged,
    // so the coverage readout has no new hole.
    ("mcp/ai_session.rs", "not-coord", 1),
    // The Phase 7 seed arm's POST to coord's per-binding door
    // (`/coord/devices/{id}/tenant-token`, plan
    // `2026-09-20-per-tenant-coord-credentials-and-a-workspace-tenant-pin`):
    // it mints the requested tenant's first credential, presenting another
    // bound tenant's device JWT.
    ("mcp/device_jwt_refresher.rs", "bootstrap", 1),
    ("mcp/device_jwt_refresher.rs", "not-coord", 1),
    ("mcp/device_jwt_refresher.rs", "self-refresh", 2),
    ("mcp/session_message_poller.rs", "device-jwt-required", 2),
    // 3 -> 4 on 2026-09-13: the Phase-2 drift-finding POST in
    // `post_coord_mcp_drift_finding` (plan
    // `2026-09-03-coord-mcp-403-names-its-own-cause`). Same forwarder posture as
    // the other three — it presents the bearer the observing `tools/list` used,
    // because the finding reports that principal's allowlist gap and a device-JWT
    // post would name the wrong subject.
    //
    // 4 -> 5 with the label door (plan
    // `2026-08-27-coord-pr-label-write-path-single-door`): the write forwarder
    // is now VERB-SHAPED, because the door's retract verb is a DELETE with a
    // JSON body. Two annotated sites where there was one — a DELETE arm and a
    // POST arm, one of which executes — spelled as two builder calls rather
    // than `client.request(method, url)` precisely so this scan can still see
    // them.
    //
    // 5 -> 4 + 1 with the mcp_api split (plan
    // `2026-10-04-runner-mcp-api-rs-holds-the-http-composition-root-health-and-five-proxies-in-one-file`
    // Phase 2): the VCS-PR forwarder moved verbatim into `mcp_api/vcs_pr.rs`.
    // Relocated, not added: the total stays 5.
    ("mcp_api.rs", "forwarder", 4),
    ("mcp_api/vcs_pr.rs", "forwarder", 1),
    ("memory/memory_synthesis.rs", "not-coord", 2),
    ("memory/tenant_sync.rs", "not-coord", 1),
    (
        "observable_bridge/git_ops_client.rs",
        "device-jwt-required",
        1,
    ),
    ("orchestration_loop/coord_gate.rs", "device-jwt-required", 1),
    ("pair.rs", "bootstrap", 1),
    ("pair.rs", "not-coord", 2),
    // The session census's whole-device snapshot POST (plan
    // `2026-10-01-a-commit-author-session-is-unreachable-because-every-session-roster-is-per-account`
    // Phase 2). It presents the paired-device JWT it resolved itself via
    // `device_bearer_scoped(TenantScope::Device)` and returns before the POST
    // when there is none: coord's ingest 403s any other credential, so the
    // fail-soft defaulting helper (which would send anonymously) is wrong here.
    ("session/census.rs", "device-jwt-required", 1),
    // The session-keyed finding door (the duplicate-host report and the
    // account migration's stall report). `send_session_finding` takes the
    // session OWNER's resolved device JWT by value, and `post_session_finding`
    // calls it only on the resolved arm (resolved once, before sending,
    // through the bearer layer's own selection): coord stamps the finding's
    // tenant from the bearer, so the fail-soft helper (which sends bare on a
    // miss, and coord then 401s) is wrong here.
    ("session/duplicate_hosts.rs", "device-jwt-required", 1),
    // finish_net_retire's gate withdraw/continuation-cancel POST (plan
    // 2026-11-23-an-operator-finish-from-the-runner-ui-still-fires-the-finished-sessions-implement-ship-net).
    ("session/finish_net_retire.rs", "device-jwt-required", 1),
    // The session-identity reporter's POST to coord's
    // /coord/session-identity/:device_id (plan
    // `2026-10-19-session-lookup-by-name-shows-claude-account-in-web` Phase 2).
    // It presents the paired-device JWT it resolved itself via
    // `device_bearer_scoped(TenantScope::Device)` and returns before the POST
    // when there is none: the door refuses any other credential, so the
    // fail-soft defaulting helper (which would send anonymously) is wrong here.
    ("session/identity_stamp.rs", "device-jwt-required", 1),
    ("session_bus.rs", "device-jwt-required", 1),
    ("session_bus.rs", "not-coord", 1),
    ("terminal/context_watcher.rs", "not-coord", 1),
];

/// Floor on the number of in-scope write sites the walk must find.
///
/// A guard that reports green having scanned nothing is worse than no guard.
/// If a refactor, a moved `src/`, or a broken [`BUILDER_TOKENS`] filter drops
/// the population below this, the test fails and says so rather than passing
/// vacuously. Set well under the 2026-08-14 census (98) so ordinary churn does
/// not trip it.
const MIN_SITES_SCANNED: usize = 70;

/// Floor on the number of sites found routed through the helper. Guards the
/// mirror-image vacuity: a broken auth scan that thinks everything is exempt.
const MIN_SITES_ROUTED: usize = 45;

#[derive(Debug)]
struct Site {
    file: String,
    line: usize,
    text: String,
}

fn src_root() -> PathBuf {
    common::runner_src_tauri().join("src")
}

/// How far past a `#[cfg(test)]` attribute the item's opening brace may sit.
///
/// `#[cfg(test)]` also decorates BRACELESS items — a `static`, a `const`, a
/// `use`, and (in `claude_session/coord_register.rs`) a struct FIELD. An
/// unbounded search for the next `{` sails past those and latches onto the
/// following braced item, which is PRODUCTION code: at the time this bound was
/// added, the field at `coord_register.rs:148` made the scanner skip 590
/// contiguous lines of a coord-writing file, including the `impl` holding its
/// `POST /agents/{id}/log` batcher. Nothing in that span was a write site, so
/// the guard was green — by luck, not by predicate.
///
/// A real `#[cfg(test)] mod`/`fn`/`impl` opens on the attribute line or the one
/// after it (other attributes stack above, not between). Anything further away
/// is a braceless item, and is treated as one.
const CFG_TEST_BRACE_WINDOW: usize = 1;

/// Line index ranges (inclusive) covered by `#[cfg(test)]` items.
///
/// Everything here fails toward **scanning more**. A range that is too small
/// costs a spurious finding someone must look at; a range that is too large
/// silently hides an anonymous coord writer forever. Those are not comparable,
/// so every ambiguous case collapses to `(i, i)` — skip the attribute line only.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn cfg_test_ranges(lines: &[&str]) -> Vec<(usize, usize)> {
    // A whole-file test module — `extract-rust-test-modules.py` moves an inline
    // `#[cfg(test)] mod tests { .. }` to `foo/tests.rs` and opens it with
    // `#![cfg(test)]` precisely so source scans like this one can still tell it
    // is test code. Its first code line is that inner attribute; the whole file
    // is then one test range.
    if is_whole_file_test_module(lines) {
        return vec![(0, lines.len().saturating_sub(1))];
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        // Comment-stripped, for the same reason the auth scan is: prose must
        // never drive a code-level decision. `plan_workunit_adapter/mod.rs`
        // has a comment quoting `#[cfg(test)]`, and on the raw text that starts
        // a range — the same class as the annotation-prose false-green already
        // fixed one layer down, except this one blanks whole functions.
        if !code_only(lines, i, i).contains("#[cfg(test)]") {
            i += 1;
            continue;
        }
        // Find the item's opening line, take its indentation, and close on the
        // first line that is exactly that indentation plus `}`.
        //
        // NOT brace counting. A `{` inside a string literal — `format!("{")`,
        // a JSON fixture, a raw string — unbalances a counter and silently
        // extends the skipped region. Every `#[cfg(test)]` item in this tree is
        // rustfmt-formatted, so its closing brace sits alone at the item's own
        // indentation; matching on that is immune to anything inside a literal.
        let last = lines.len().saturating_sub(1);
        let end = (i..=(i + CFG_TEST_BRACE_WINDOW).min(last))
            .find(|&j| lines[j].contains('{'))
            .and_then(|open| {
                let indent_len = lines[open].len() - lines[open].trim_start().len();
                let closer = format!("{}}}", &lines[open][..indent_len]);
                (open + 1..lines.len()).find(|&k| lines[k].trim_end() == closer)
            });
        match end {
            Some(end) => {
                out.push((i, end));
                i = end + 1;
            }
            // Braceless item, or unclosed at this indentation.
            None => {
                out.push((i, i));
                i += 1;
            }
        }
    }
    out
}

/// An extracted test module's coord write sits inside a test range; the same
/// write in a production file does not (the control).
#[test]
fn an_extracted_test_only_file_is_one_test_range() {
    let body = "fn t() {\n    let r = client.post(&coord_url).json(&b).send();\n}\n";
    let extracted = format!("#![cfg(test)]\n\nuse super::*;\n\n{body}");
    let lines: Vec<&str> = extracted.lines().collect();
    let post = lines
        .iter()
        .position(|l| l.contains(".post("))
        .expect("fixture has a write");
    assert!(
        cfg_test_ranges(&lines)
            .iter()
            .any(|(a, b)| post >= *a && post <= *b),
        "a `#![cfg(test)]` file's coord write was read as production"
    );
    let lines: Vec<&str> = body.lines().collect();
    assert!(
        cfg_test_ranges(&lines).is_empty(),
        "control: a production file has no test range"
    );
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Join `lines[lo..=hi]` with comments removed, so prose can never satisfy a
/// code-level check. Line comments are dropped whole; a trailing `//` truncates
/// its line. Truncating at `//` inside a URL literal is harmless for every
/// token this file looks for — `attach_device_auth`, the `coord-*` annotation
/// markers, and the `TenantScope::` constructor spellings — because in a
/// wrapped call each of them precedes the URL.
fn code_only(lines: &[&str], lo: usize, hi: usize) -> String {
    lines[lo..=hi]
        .iter()
        .map(|l| {
            let t = l.trim_start();
            if t.starts_with("//") {
                ""
            } else {
                l.split("//").next().unwrap_or("")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// True iff the file's first non-comment, non-empty line is `#![cfg(test)]` —
/// the whole file compiles only under test. Comment-stripped, so prose quoting
/// the attribute never opens it.
fn is_whole_file_test_module(lines: &[&str]) -> bool {
    (0..lines.len())
        .map(|i| code_only(lines, i, i))
        .find(|code| !code.trim().is_empty())
        .is_some_and(|code| code.trim() == "#![cfg(test)]")
}

#[test]
fn a_whole_file_test_module_is_one_test_range() {
    let extracted = [
        "//! Tests for foo.",
        "",
        "#![cfg(test)]",
        "",
        "fn t() {",
        "    client.post(url);",
        "}",
    ];
    assert_eq!(cfg_test_ranges(&extracted), vec![(0, extracted.len() - 1)]);
    // Prose quoting the attribute, or the attribute anywhere but first, is not one.
    let quoted = [
        "// #![cfg(test)] is what the codemod writes",
        "fn prod() {",
        "    client.post(url);",
        "}",
    ];
    assert!(!is_whole_file_test_module(&quoted));
    let late = ["fn prod() {}", "#![cfg(test)]"];
    assert!(!is_whole_file_test_module(&late));
}

/// The contiguous comment block immediately above the statement containing the
/// call on line `i`, plus that statement's own lines.
///
/// Walking the block rather than a fixed number of lines is what lets an
/// exemption carry a real, multi-line reason. A fixed window silently rejects
/// the sites whose justification runs long — which are exactly the sites whose
/// justification most needs reading.
fn annotation_block(lines: &[&str], i: usize) -> (String, usize) {
    let start = statement_start(lines, i);
    // Then over the contiguous comment block above the statement.
    let mut top = start;
    while top > 0 && lines[top - 1].trim_start().starts_with("//") {
        top -= 1;
    }
    (lines[top..start].join("\n"), start)
}

/// How far back the statement walk will look before giving up. Bounds the work
/// and, on the rare statement longer than this, fails toward "not routed" —
/// a visible finding rather than a silent pass.
const STATEMENT_LOOKBACK: usize = 10;

/// First line of the statement containing the call on line `i`.
///
/// Walks back until a **statement boundary** — a code line whose trimmed form
/// ends in `;`, `{` or `}`, or a blank line. Everything after that boundary is
/// one statement with the call, whatever its shape:
///
/// ```ignore
/// let resp = crate::auth::attach_device_auth(   // included
///     client                                    // included
///         .post(&url)                           // the call
/// ```
///
/// Boundary-walking rather than "back up over lines starting with `.`", because
/// the wrapped-argument shape — the call sitting as an ARGUMENT to the helper,
/// on its own line — is the most common form in this tree and does not start
/// with `.`:
///
/// ```ignore
/// match crate::auth::attach_device_auth_for(
///     client.post(url).json(&body),             // ← does not start with `.`
///     self.tenant_id.as_ref(),
/// )
/// ```
///
/// And boundary-walking is what makes the scan reject the adjacency false-green
/// a fixed lookback window admits, since the preceding statement's `;` stops
/// the walk:
///
/// ```ignore
/// let a = crate::auth::attach_device_auth(client.post(&u1)).send().await;
/// let c = client.post(&u2).send().await;   // anonymous — walk stops at the `;`
/// ```
///
/// Comment lines are skipped, not treated as boundaries: an annotation block
/// sits between a statement and the code above it, and a multi-line wrapped
/// call is frequently preceded by one.
fn statement_start(lines: &[&str], i: usize) -> usize {
    let mut start = i;
    let floor = i.saturating_sub(STATEMENT_LOOKBACK);
    while start > floor {
        let prev = lines[start - 1];
        let trimmed = prev.trim();
        if trimmed.starts_with("//") {
            // A comment never joins or ends a statement; look past it without
            // pulling it into the statement span.
            break;
        }
        let code = code_only(lines, start - 1, start - 1);
        let code = code.trim_end();
        if code.is_empty() || code.ends_with(';') || code.ends_with('{') || code.ends_with('}') {
            break;
        }
        start -= 1;
    }
    start
}

/// Extract the kind from `coord-auth-exempt(<kind>):`.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn exempt_kind(window: &str) -> Option<String> {
    let at = window.find(EXEMPT_MARKER)?;
    let rest = &window[at + EXEMPT_MARKER.len()..];
    let close = rest.find(')')?;
    Some(rest[..close].trim().to_string())
}

#[test]
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn every_coord_write_is_authenticated_or_annotated() {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();
    assert!(
        files.len() > 100,
        "walked {} .rs files under {} — the source tree moved and this guard \
         scanned almost nothing",
        files.len(),
        root.display()
    );

    let mut scanned = 0usize;
    let mut routed = 0usize;
    let mut unaccounted: Vec<Site> = Vec::new();
    let mut found_exemptions: BTreeMap<(String, String), usize> = BTreeMap::new();
    let mut bad_kinds: Vec<(Site, String)> = Vec::new();
    let mut empty_reasons: Vec<Site> = Vec::new();

    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .expect("path under src")
            .to_string_lossy()
            .replace('\\', "/");
        let body = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        if !COORD_MARKERS.iter().any(|m| body.contains(m)) {
            continue;
        }
        let lines: Vec<&str> = body.lines().collect();
        let test_ranges = cfg_test_ranges(&lines);

        for (i, line) in lines.iter().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with('*') {
                continue;
            }
            if !WRITE_VERBS.iter().any(|v| line.contains(v)) {
                continue;
            }
            if test_ranges.iter().any(|(a, b)| i >= *a && i <= *b) {
                continue;
            }
            // Builder-chain shape, or it is a map/cache call we do not care about.
            let lo = i.saturating_sub(6);
            let hi = (i + 10).min(lines.len());
            let chain = lines[lo..hi].join("\n");
            if !BUILDER_TOKENS.iter().any(|t| chain.contains(t)) {
                continue;
            }
            scanned += 1;

            let (ex_window, stmt_start) = annotation_block(&lines, i);

            // Scoped to THIS statement, not a fixed window. A fixed lookback
            // scores a bare `client.post(&url)` as ROUTED whenever a wrapped
            // call happens to sit on the line above — and because it then
            // counts as routed rather than exempt, `EXPECTED_EXEMPTIONS` never
            // changes and the equality below, the main anti-drift device, never
            // fires. That is precisely "a new writer joins the gap silently".
            let stmt = code_only(&lines, stmt_start, i);
            if ROUTED_HELPERS.iter().any(|h| stmt.contains(h)) {
                routed += 1;
                continue;
            }

            let site = Site {
                file: rel.clone(),
                line: i + 1,
                text: trimmed.chars().take(90).collect(),
            };
            match exempt_kind(&ex_window) {
                None => unaccounted.push(site),
                Some(kind) => {
                    if !EXEMPT_KINDS.iter().any(|(k, _)| *k == kind) {
                        bad_kinds.push((site, kind));
                        continue;
                    }
                    // A kind with no prose after the colon excuses nothing.
                    //
                    // Measured over the COMMENT BLOCK only — `ex_window` no
                    // longer carries the statement's own source lines. It used
                    // to, which made this check inert: a bare
                    // `// coord-auth-exempt(not-coord):` passed because the
                    // `let resp = client.post(&url)` underneath supplied the
                    // characters. A guard that reports green having verified
                    // nothing is the failure mode this file is least allowed
                    // to have.
                    let at = ex_window.find(EXEMPT_MARKER).expect("marker present");
                    let reason = ex_window[at..]
                        .split_once("):")
                        .map(|(_, r)| r.trim())
                        .unwrap_or_default();
                    if reason.len() < 12 {
                        empty_reasons.push(site);
                        continue;
                    }
                    *found_exemptions.entry((rel.clone(), kind)).or_insert(0) += 1;
                }
            }
        }
    }

    // --- vacuity guards: a green that checked nothing is not a green ---
    assert!(
        scanned >= MIN_SITES_SCANNED,
        "only {scanned} coord-touching HTTP write sites found (floor {MIN_SITES_SCANNED}). \
         The scan is broken or the tree moved — this test cannot honestly pass."
    );
    assert!(
        routed >= MIN_SITES_ROUTED,
        "only {routed} of {scanned} sites read as routed through the auth helper \
         (floor {MIN_SITES_ROUTED}). The auth-detection window is broken."
    );

    // --- the property ---
    assert!(
        unaccounted.is_empty(),
        "coord-bound HTTP write(s) neither routed through `auth::attach_device_auth*` \
         nor annotated `coord-auth-exempt(<kind>): <reason>`:\n{}\n\n\
         Wrap the builder, or annotate the site AND add it to EXPECTED_EXEMPTIONS \
         in tests/repo_lints/coord_auth_pin.rs. A writer that skips the helper is invisible to \
         the DATA_PLANE_TOTAL/AUTHED coverage readout — it reads as 100% while that \
         writer publishes anonymously.",
        unaccounted
            .iter()
            .map(|s| format!("  {}:{}  {}", s.file, s.line, s.text))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        bad_kinds.is_empty(),
        "unknown coord-auth-exempt kind(s); legal kinds are {:?}:\n{}",
        EXEMPT_KINDS.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
        bad_kinds
            .iter()
            .map(|(s, k)| format!("  {}:{}  kind={k}", s.file, s.line))
            .collect::<Vec<_>>()
            .join("\n")
    );
    assert!(
        empty_reasons.is_empty(),
        "coord-auth-exempt annotation(s) with no stated reason — every exemption is a \
         permanent hole and must name why it exists:\n{}",
        empty_reasons
            .iter()
            .map(|s| format!("  {}:{}", s.file, s.line))
            .collect::<Vec<_>>()
            .join("\n")
    );

    // --- the equality: the exemption SET may not drift unreviewed ---
    let expected: BTreeMap<(String, String), usize> = EXPECTED_EXEMPTIONS
        .iter()
        .map(|(f, k, n)| ((f.to_string(), k.to_string()), *n))
        .collect();
    assert_eq!(
        found_exemptions, expected,
        "the coord-auth exemption inventory changed.\n\
         Each exemption is a PERMANENT hole in the coverage readout, so the set is \
         reviewed rather than merged: update EXPECTED_EXEMPTIONS in \
         tests/repo_lints/coord_auth_pin.rs deliberately, and state the reason at the call site.\n\
         found:    {found_exemptions:#?}\n\
         expected: {expected:#?}"
    );
}

/// The exemption-kind vocabulary must stay a closed set with distinct names —
/// a duplicated or empty kind would silently widen what
/// `every_coord_write_is_authenticated_or_annotated` accepts.
#[test]
fn exempt_kinds_are_a_closed_distinct_set() {
    let mut seen = std::collections::BTreeSet::new();
    for (kind, why) in EXEMPT_KINDS {
        assert!(!kind.is_empty(), "an exemption kind may not be empty");
        assert!(
            why.len() >= 20,
            "exemption kind `{kind}` needs a meaning, not a label"
        );
        assert!(seen.insert(*kind), "duplicate exemption kind `{kind}`");
    }
    // Every kind in the pinned inventory must be one of them, so a table entry
    // cannot introduce a kind the site-level check would then reject.
    for (file, kind, _) in EXPECTED_EXEMPTIONS {
        assert!(
            EXEMPT_KINDS.iter().any(|(k, _)| k == kind),
            "EXPECTED_EXEMPTIONS names unknown kind `{kind}` for {file}"
        );
    }
}

/// Files whose coord **reads** are pinned, and how many authed `.get(` builders
/// each must hold.
///
/// Inherited from `fleet.rs`'s `every_fleet_coord_writer_attaches_device_auth`
/// (runner#1035), which this file replaced. That test's write half is subsumed
/// by the repo-wide predicate above; its READ half is not, and dropping it on
/// the merge would have been a silent coverage regression, so it moves here
/// instead — one file, one place to review.
///
/// Deliberately a short explicit list rather than the repo-wide sweep the
/// writes get. `.get(` is not a discriminating token: `map.get(&k)`,
/// `body.get("token")` and `v.get("result")` are everywhere, and the
/// builder-shape filter cannot separate them from `client.get(&url)` reliably
/// enough to carry a whole-tree assertion. Widening reads properly is a
/// follow-up (plan §9); until then this pins what was already pinned rather
/// than pretending to more.
const PINNED_READ_FILES: &[(&str, usize)] = &[("fleet.rs", 1)];

/// Coord reads in the fleet publishers keep their device-JWT bearer.
///
/// Same reasoning as the write pin: `coord_http`'s module doc records that reads
/// and writes share one token source, so a read that drops the helper both loses
/// its bearer and vanishes from the `DATA_PLANE_TOTAL` / `DATA_PLANE_AUTHED`
/// readout.
#[test]
fn pinned_coord_reads_attach_device_auth() {
    let root = src_root();
    for (rel, want) in PINNED_READ_FILES {
        let path = root.join(rel);
        let body = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        let lines: Vec<&str> = body.lines().collect();
        let test_ranges = cfg_test_ranges(&lines);

        let mut bare = 0usize;
        let mut authed = 0usize;
        for (i, line) in lines.iter().enumerate() {
            if !line.contains(".get(&url)") {
                continue;
            }
            if test_ranges.iter().any(|(a, b)| i >= *a && i <= *b) {
                continue;
            }
            let start = statement_start(&lines, i);
            if code_only(&lines, start, i).contains("attach_device_auth") {
                authed += 1;
            } else if code_only(&lines, start, i).contains("client.get(&url)") {
                bare += 1;
            }
        }
        assert_eq!(
            bare, 0,
            "{rel}: {bare} coord GET builder(s) are not wrapped in the auth helper"
        );
        assert!(
            authed >= *want,
            "{rel}: expected at least {want} authenticated coord GET(s), found {authed} — \
             a fleet coord reader lost its device-JWT attachment (or was renamed, in which \
             case update PINNED_READ_FILES deliberately)"
        );
    }
}

// ============================================================================
// Second axis: WHICH TENANT.
//
// Plan `2026-08-29-runner-work-scoped-writes-default-tenant-credential`,
// Phase 4.
//
// The pin above answers "is this coord write authenticated at all". It cannot
// answer the question that follows, and the two are independent: a write can be
// perfectly authenticated and still land under the wrong tenant, because
// `auth::attach_device_auth` presents the DEFAULT binding's JWT. On every coord
// route that derives row ownership from the verified bearer —
// `ident.require_tenant()`, which has no fallback — a caller that could not work
// out its own tenant and used the defaulting wrapper writes a row under
// whichever tenant happens to be default.
//
// On a single-bound device that is right by accident. It becomes a real
// cross-tenant write the moment a second tenant is paired to the same box, and
// nothing in the tree would notice: `attach_device_auth`'s own doc comment has
// said "pass `None` and hope" is wrong since Phase 8b, and 52 call sites
// accumulated under it anyway. A convention that lives only in a doc comment is
// how you get 52 of them.
//
// Phase 5 (plan `2026-08-29-runner-work-scoped-writes-default-tenant-credential`)
// closed the ambiguity in the TYPE rather than in prose: the stating seam now
// takes an `auth::TenantScope`, so `Device` ("the bearer carries no tenancy
// here") and `Unresolved` ("this row has an owner I could not name") are no
// longer the same `None`, and only the second degrades on a multi-bound device.
// `attach_device_auth` is now literally `attach_device_auth_for(rb,
// TenantScope::Device)` — an ASSERTION about the route, which is exactly why
// every use of it still owes the annotation this file counts.
//
// So the same method the pin above used on the first axis applies to the
// second: not a hand-listed set of *writers*, but a predicate over all of them.
// Every use of the DEFAULTING wrapper must declare, at the site, which class it
// is in — and `EXPECTED_TENANT_SCOPES` pins the per-file counts so a new one
// cannot join any class without someone editing this table.
//
// Sites that call `attach_device_auth_for` need no annotation: they have
// already stated their tenant in code, where it is visible and type-checked.
// That asymmetry is the point — the annotation is the cost of using the
// wrapper that decides for you.
// ============================================================================

/// The marker a tenant-scope annotation must carry.
const TENANT_SCOPE_MARKER: &str = "coord-tenant-scope(";

/// The defaulting wrapper. Matching on the trailing `(` is what separates it
/// from `attach_device_auth_for(` / `attach_device_auth_blocking(`, which are
/// the tenant-STATING forms and are deliberately out of scope here.
const DEFAULTING_CALL: &str = "attach_device_auth(";

/// Every legal tenant-scope kind, with what it means. A kind outside this set
/// is a typo or an invention, and either way the test rejects it.
///
/// `device`, `session-noop` and `escalated` are TERMINAL — no future phase
/// lowers them. `device` is the reviewed allowlist; `work-owed` is the one
/// remaining debt, with a named creditor, so its count can be watched to zero
/// rather than tracked in a document that rots.
///
/// `session-owed` is EMPTY, and is kept as a watched zero rather than deleted.
/// Phase 5 emptied it the first time: twelve of its nineteen sites now state
/// their tenant in code (`attach_device_auth_for(.., TenantScope)`) and so need
/// no annotation at all; six were reclassified `session-noop` and one
/// `escalated`. A `-owed` kind that could never reach zero would be worse than
/// no count, which is why the six terminal ones did not simply keep waiting for
/// a phase that has nothing to give them. It then reopened at 2 when the
/// session-archive work shipped two new defaulting session-scoped call sites,
/// and both have since adopted the stating seam — the upsert sink from the
/// row's own resolved `tenant_id`, the proxy read from the caller's — which is
/// the evidence that "owes a future phase" was never the right reading of
/// either. Keeping the kind is what lets the next one be named on sight.
const TENANT_SCOPE_KINDS: &[(&str, &str)] = &[
    (
        "device",
        "the bearer carries no tenancy on this route — either the row is keyed \
         by device_id with no tenant dimension, or coord derives the tenant \
         from another field the caller already supplies. Either way the default \
         binding is correct by construction and stays correct however many \
         tenants are paired. The reviewed allowlist.",
    ),
    (
        "session-noop",
        "session-scoped, but the route carries no tenant the runner can set: it \
         persists none, or coord derives it from another request field (the \
         path agent_id, an already-stamped claim). TERMINAL — nothing to \
         thread, and no credential choice can move the row.",
    ),
    (
        "session-owed",
        "session-scoped: a session/agent id is in scope, so the owning \
         session's tenant is the right answer, but the call still defaults. \
         Phase 5 drove the ORIGINAL 19-site census to 0 by threading or \
         downgrading every pre-existing site — a nonzero count here means a \
         NEW defaulting call site shipped after Phase 5 and still owes that \
         same threading work before it can move to a stated tenant, \
         `session-noop`, or `escalated`. Watched at ZERO rather than deleted: \
         the session-archive work reopened it at 2 within a week of Phase 5 \
         landing, so the kind is the vocabulary a new site needs, and the \
         totals row below is what makes a re-opening visible.",
    ),
    (
        "work-owed",
        "work-scoped and session-less: the tenant is a property of an artifact \
         (a plan, a work unit, a repo), so there is no session to ask. Phase 6 \
         resolved every COORD site in this class from the artifact's repo; the \
         ones that remain (the work-owed row of EXPECTED_TENANT_SCOPE_TOTALS) \
         all talk to qontinui-web, whose axis is organization_id \
         derived from the authenticated principal, and whose coord-tenant to \
         web-organization mapping is escalation E3 — unresolved, and not \
         something a credential choice can settle.",
    ),
    (
        "escalated",
        "cannot be resolved by a credential choice at all — a shared helper \
         whose callers span classes, or a route the runner may not be entitled \
         to call. The open question is the call or the mount, not the slot, so \
         classifying it would require a change rather than an annotation.",
    ),
];

/// Per-(file, kind) counts of tenant-scope annotations.
///
/// Pinned for the same reason [`EXPECTED_EXEMPTIONS`] is: "every site is
/// annotated" alone would let a new defaulting call site join the `device`
/// allowlist by writing a plausible-looking comment. This table is a
/// hand-reviewed list of *classifications*, and it should have to change
/// whenever one does.
///
/// It also gives Phase 6 a mechanical finish line: when `work-owed` reaches 0
/// the W class is resolved, and `device` + the two terminal kinds are what
/// should remain. Phase 5 already drove `session-owed` to 0 and its rows are
/// gone from this table.
const EXPECTED_TENANT_SCOPES: &[(&str, &str, usize)] = &[
    ("agent_runtime.rs", "device", 5),
    // 7th: `report_session_launched` (plan 2026-09-30-session-attribution-is-too-
    // sparse-to-derive-a-terminal-state Phase 4) — POST /agents/{agent_id}/session;
    // coord resolves the tenant from the allocation's own rows (like post_log); route
    // and its reporter_owns_allocation check land in qontinui-coord#2746.
    // 8th: `spawn_exited_request`'s device-token fallback arm (plan
    // 2026-10-21-a-silent-red-main-fixer-is-unobservable-and-its-page-has-no-consumer
    // Phase 4) — POST /agents/{agent_id}/spawn-exited; coord resolves and persists
    // the tenant from the path agent_id, like its spawn-failed sibling.
    ("agent_runtime.rs", "session-noop", 8),
    // The agent-launch replay backstop (plan
    // 2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded
    // Phase 1.3): `GET /coord/agents/pending-launches` (device: the ledger rows
    // are keyed by target_device_id and coord answers from the bearer's own
    // device, with nothing named in the request) and `POST
    // /coord/agents/launches/{agent_id}/consumed` (session-noop: the path
    // agent_id is the whole key, as for spawn-complete).
    ("agent_runtime/pending_launches.rs", "device", 1),
    ("agent_runtime/pending_launches.rs", "session-noop", 1),
    ("agent_worktree/edit_effect_loop.rs", "session-noop", 1),
    ("claude_session/spawn_preconditions.rs", "device", 1),
    ("claude_session/trust_gate.rs", "device", 1),
    ("commands/ai_settings.rs", "device", 1),
    ("commands/tenant.rs", "device", 1),
    ("commands/claims.rs", "session-noop", 1),
    // `GET /coord/devices/me/drain` (plan
    // `2026-09-13-drained-runner-never-reaches-idle`): `me` resolves to the
    // device the JWT is for, the drain row is keyed by device_id, and the
    // request carries no tenant field — `device` by construction, and it stays
    // correct however many tenants this device is paired with.
    ("coord_drain_state.rs", "device", 1),
    ("coord_http.rs", "device", 1),
    ("coord_http.rs", "escalated", 1),
    ("coord_http.rs", "session-noop", 1),
    ("coord_questions.rs", "session-noop", 1),
    ("fleet.rs", "device", 4),
    ("looping_agent_coord.rs", "device", 5),
    ("mcp/plan_library.rs", "work-owed", 5),
    // The plan-library door's follow-up family (plan
    // `2026-10-10-small-followups-are-recorded-but-nothing-burns-them-down`
    // Phase 4): ONE shared forward for its five qontinui-web routes, with the
    // same session-less posture and E3 question as its parent's forwards.
    ("mcp/plan_library/followups.rs", "work-owed", 1),
    ("mcp/probe_executor.rs", "device", 1),
    ("repo_tenant.rs", "device", 2),
    ("plan_workunit_adapter/body_push.rs", "work-owed", 3),
];

/// Totals across the whole table, asserted independently of the per-file rows
/// so a transcription slip in one direction cannot be cancelled by another.
/// The Phase-2 census measured 52 sites at `ebbd3c70` (device 18, session-owed
/// 19, work-owed 14, escalated 1). Phase 5 removed 12 of the 19 from the
/// DEFAULTING wrapper entirely — they state their tenant in code now, so they
/// are no longer scanned here at all — and reclassified the remaining seven
/// (six `session-noop`, one `escalated`), driving the ORIGINAL census's
/// `session-owed` to 0 (52 − 12 = 40). The session-archive work then shipped
/// two NEW session-scoped defaulting call sites — the session-repository
/// upsert sink (`session_archive/push.rs`) and the MCP proxy read helper
/// (`mcp/session_repository.rs`) — taking it briefly to 2. Both now STATE
/// their tenant: the sink from the row's own resolved `tenant_id`, the proxy
/// from the caller's `tenant_id`, so neither is scanned here any more and the
/// count is 40 again — 41 with `mcp/plan_library.rs`'s raw body-export forward,
/// a work-owed site. The remote-attach work (plan
/// `2026-08-31-remote-session-tabs-in-runner-terminal`, Phase 3c) then added
/// the two write-side twins of `coord_http.rs`'s `coord_get` — `coord_post`
/// and `coord_put` — taking the base to 43. Unlike `coord_get`, whose 21
/// cross-class callers force `escalated`, each twin has exactly ONE caller, so
/// each is classified by its own route: the grant mint is `session-noop` (coord
/// derives the tenant from the path session's row), the attach-preference
/// write is `device` (`coord.devices` is keyed by `device_id` with no tenant
/// dimension). The `session-owed` row stays at 0 on purpose — a debt
/// count that is deleted the moment it empties cannot show the next
/// re-opening.
///
/// Plan `2026-08-20-worktree-spawn-autonomy-and-trust-preconditions` Phase 1
/// adds two: the spawn-precondition credential ladder's probe of the allocation
/// door (`device` — the default binding's credential IS the subject under test,
/// and the probe allocates nothing) and `agent_runtime`'s `spawn-stalled`
/// lifecycle post (`session-noop` — keyed by the path `agent_id`, like its
/// `spawn-complete`/`spawn-failed` siblings). So `device` 19 -> 20 and
/// `session-noop` 7 -> 8.
///
/// The same plan's Phases 2 + 4 add two more. The trust gate's autonomy-dial
/// read (`claude_session/trust_gate.rs`, `device`) fetches THIS device's own
/// tenant's `policy/security-and-autonomy` document — the default binding's
/// tenant IS the subject, and presenting any other credential would answer about
/// the wrong tenant; it persists nothing. `agent_runtime`'s `spawn-blocked`
/// lifecycle post is `session-noop` for exactly the reason its `spawn-stalled`
/// sibling above is: keyed by the path `agent_id`, no tenant persisted. So
/// `device` 20 -> 21 and `session-noop` 8 -> 9.
///
/// Adopting qontinui-runner#1278 (the plan adapter's cold-start seed) adds one
/// more: `push.rs::list_statuses`, the bulk seed's paged read. It is
/// `work-owed` for exactly the reason `current_status` beside it is — the
/// periodic plan scan holds only `self.base` + `self.client`, so there is no
/// session to ask and the plan's repo is the only tenancy signal. So
/// `work-owed` 15 -> 16.
///
/// Plan `2026-09-11-the-plan-corpus-scan-root-does-not-report-its-own-drift`
/// Revised Phase 2 adds one more: `body_push.rs::report_scan_root`, the body
/// sync's post of this device's scan-root reading to qontinui-web. It is
/// `work-owed`, not `device`, although the web row is keyed per device: the
/// reading qualifies the corpus the plans dir FEEDS, so it has to land in the
/// same org as the artifacts that dir produces — and those are the upsert's,
/// whose tenant is the plan's repo. When Phase 6 resolves that upsert's
/// tenant, this site moves with it. So `work-owed` 16 -> 17.
///
/// Plan `2026-09-13-coord-publishes-agent-jwts-on-a-redis-channel-fronted-by-an-unauthenticated-ws-firehose`
/// Phase 3 adds one: `agent_runtime`'s credential-door fetch
/// (`fetch_agent_credential`). It is `session-noop`: the path `agent_id` is the
/// whole key, and coord compares the bearer's `device_id` to the agent row, so
/// there is no tenant for a credential choice to move. So `session-noop` 9 -> 10.
///
/// Plan `2026-09-13-drained-runner-never-reaches-idle` Phase 3 adds one:
/// `coord_drain_state.rs`'s `GET /coord/devices/me/drain`. It is `device` and
/// not an owed class — `me` resolves to the device its own JWT was minted for,
/// coord's drain row is keyed by device_id, and the request carries no tenant
/// field for the runner to set or coord to derive. Nothing about it changes
/// when this device is paired with more tenants, so there is no future phase
/// for it to owe. So `device` 21 -> 22.
///
/// Phase 5 of
/// `2026-09-20-a-recorded-delivery-scope-is-permanent-so-a-mis-declared-phase-is-uncorrectable`
/// added two new `mcp/plan_library.rs` forwards to the same qontinui-web base
/// as its siblings — `upstream_put` (the edge-correction verb) and
/// `upstream_delete` (the edge-retraction verb) — each with the same
/// session-less, artifact-keyed posture and the same E3 open question. So
/// `work-owed` 17 -> 19.
///
/// Phase 6 then removed 11 the same way: every `work-owed` site that talks to
/// COORD now resolves its tenant from the artifact's repo and states it via
/// `attach_device_auth_for` — `plan_workunit_adapter/push.rs` (5),
/// `install_effects_producer/coord_client.rs` (2), `agent_worktree/fs_backstop.rs`,
/// `git_supervision/commit_forwarder.rs`, and `repo_detection.rs`'s own register
/// call. It also ADDED one `device` site: the canonical-repo READ that backs the
/// whole resolution (`repo_tenant::fetch_registered_repos`), which cannot itself
/// be tenant-scoped without circularity. So `device` 22 -> 23 and `work-owed`
/// 19 -> 8, leaving 23 + 10 + 8 + 2 = 43. The `work-owed` sites that remain talk to **qontinui-web**, which
/// derives `organization_id` from the authenticated principal — lowering them
/// waits on escalation E3, not on another credential-threading phase. (The two
/// Phase-5 `mcp/plan_library.rs` forwards are among those that remain: they are
/// qontinui-web-bound, so Phase 6's coord-side seam does not reach them.)
///
/// Phase 7 then moved `fleet.rs`'s tenant-declaring wire body
/// (`request_and_apply_pull`) onto the stating seam, so `device` 23 -> 22.
///
/// Plan `2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential`
/// (review finding 1) then moved `fleet.rs`'s register heartbeat onto the
/// stating seam: its bearer follows the binding set's source
/// (`LocalBindingSet::bearer_scope` — the default's own per-tenant slot when
/// the set came from those slots), so `device` 22 -> 21.
///
/// Plan `2026-09-20-a-sessions-tenant-follows-its-repo-and-every-coord-answer-names-its-tenant`
/// Phase 4 then added `repo_tenant::fetch_repo_tenants`, the cwd resolver's
/// `GET /coord/repos/tenants` read. It is `device` by the route's contract:
/// coord answers it over the caller DEVICE's own `tenant_devices` bindings and
/// refuses any principal that does not prove a device. So `device` 21 -> 22.
///
/// Plan `2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state`
/// Phase 4 then added `agent_runtime::report_session_launched`
/// (`POST /agents/{agent_id}/session`). It is `session-noop`: the agent id in
/// the path is the whole key, coord resolves the tenant from the allocation's
/// own rows and verifies the default binding's device JWT speaks for that
/// allocation, so there is no tenant for a credential choice to move. So
/// `session-noop` 10 -> 11.
///
/// Plan `2026-10-10-remote-create-residuals-followups` Phase 4 then retired
/// `session/handoff.rs`'s `escalated` site: `close_source` no longer sends the
/// operator-admin `DELETE /sessions/:id` but coord's device-authed
/// `POST /sessions/:id/handoff/complete`, presenting the SOURCE session's
/// tenant slot through `attach_device_auth_for` — the call was what was wrong,
/// so it moved onto the stating seam and is no longer scanned. So `escalated`
/// 2 -> 1.
///
/// Plan `2026-10-10-small-followups-are-recorded-but-nothing-burns-them-down`
/// Phase 4 adds one: the plan-library door's follow-up family
/// (`mcp/plan_library/followups.rs`) forwards its five routes to
/// **qontinui-web** through a single `forward`, with the same session-less,
/// artifact-keyed posture as its parent's forwards and the same E3 open
/// question — web derives `organization_id` from the device principal. So
/// `work-owed` 8 -> 9.
///
/// Plan `2026-10-21-a-silent-red-main-fixer-is-unobservable-and-its-page-has-no-consumer`
/// Phase 4 added `agent_runtime`'s `spawn-exited` clean-exit report. Its
/// device-token fallback arm is `session-noop` for the same reason as its
/// `spawn-failed` sibling: keyed by the path `agent_id`, the tenant resolved
/// server-side. So `session-noop` 12 -> 13 (main's 12 already counts
/// `agent_runtime/pending_launches.rs`'s consumed ack).
const EXPECTED_TENANT_SCOPE_TOTALS: &[(&str, usize)] = &[
    ("device", 24),
    ("session-noop", 13),
    ("session-owed", 0),
    ("work-owed", 9),
    ("escalated", 1),
];

/// Extract the kind from `coord-tenant-scope(<kind>):`.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn tenant_scope_kind(window: &str) -> Option<String> {
    let at = window.find(TENANT_SCOPE_MARKER)?;
    let rest = &window[at + TENANT_SCOPE_MARKER.len()..];
    let close = rest.find(')')?;
    Some(rest[..close].trim().to_string())
}

#[test]
fn every_defaulting_call_site_declares_its_tenant_scope() {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();

    let mut sites = 0usize;
    let mut unannotated: Vec<Site> = Vec::new();
    let mut bad_kinds: Vec<(Site, String)> = Vec::new();
    let mut empty_reasons: Vec<Site> = Vec::new();
    let mut found: BTreeMap<(String, String), usize> = BTreeMap::new();

    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .expect("path under src")
            .to_string_lossy()
            .replace('\\', "/");
        let body = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        if !body.contains(DEFAULTING_CALL) {
            continue;
        }
        let lines: Vec<&str> = body.lines().collect();
        let test_ranges = cfg_test_ranges(&lines);

        for (i, line) in lines.iter().enumerate() {
            // Comment-stripped, for the same reason every other scan here is:
            // this file and `auth.rs` both NAME the wrapper in prose, and prose
            // must never be scored as a call site.
            let code = code_only(&lines, i, i);
            if !code.contains(DEFAULTING_CALL) {
                continue;
            }
            // The definition itself is not a call site.
            if code.contains(&format!("fn {DEFAULTING_CALL}")) {
                continue;
            }
            if test_ranges.iter().any(|(a, b)| i >= *a && i <= *b) {
                continue;
            }
            sites += 1;

            let (window, _stmt_start) = annotation_block(&lines, i);
            let site = Site {
                file: rel.clone(),
                line: i + 1,
                text: line.trim().to_string(),
            };
            let Some(kind) = tenant_scope_kind(&window) else {
                unannotated.push(site);
                continue;
            };
            if !TENANT_SCOPE_KINDS.iter().any(|(k, _)| *k == kind) {
                bad_kinds.push((site, kind));
                continue;
            }
            // A kind with no reason after it is an annotation in form only.
            let after = window
                .split_once(&format!("{TENANT_SCOPE_MARKER}{kind}):"))
                .map(|(_, rest)| rest.trim())
                .unwrap_or("");
            if after.is_empty() {
                empty_reasons.push(site);
                continue;
            }
            *found.entry((rel.clone(), kind)).or_default() += 1;
        }
    }

    assert!(
        unannotated.is_empty(),
        "{} call site(s) use the DEFAULTING `attach_device_auth` without declaring a tenant \
         scope:\n{}\n\nEvery use of the defaulting wrapper must say which class it is in, \
         because `None` is not 'anonymous' — it presents the DEFAULT binding's credential. \
         Either state the tenant in code (`attach_device_auth_for(.., tenant)`), which needs no \
         annotation, or add `// coord-tenant-scope(<kind>): <reason>` above the statement AND a \
         row in EXPECTED_TENANT_SCOPES. Legal kinds:\n{}",
        unannotated.len(),
        unannotated
            .iter()
            .map(|s| format!("  {}:{}  {}", s.file, s.line, s.text))
            .collect::<Vec<_>>()
            .join("\n"),
        TENANT_SCOPE_KINDS
            .iter()
            .map(|(k, why)| format!("  {k}: {why}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    assert!(
        bad_kinds.is_empty(),
        "unknown tenant-scope kind(s):\n{}",
        bad_kinds
            .iter()
            .map(|(s, k)| format!("  {}:{}  `{k}`", s.file, s.line))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    assert!(
        empty_reasons.is_empty(),
        "tenant-scope annotation(s) with no reason after the kind:\n{}\n\nThe reason lives at \
         the site so it cannot drift from the code it classifies.",
        empty_reasons
            .iter()
            .map(|s| format!("  {}:{}", s.file, s.line))
            .collect::<Vec<_>>()
            .join("\n"),
    );

    let expected: BTreeMap<(String, String), usize> = EXPECTED_TENANT_SCOPES
        .iter()
        .map(|(f, k, n)| ((f.to_string(), k.to_string()), *n))
        .collect();
    assert_eq!(
        found, expected,
        "the tenant-scope classification changed. This is a REVIEW prompt, not a nuisance: a \
         site moving between classes changes which tenant its writes land under. Update \
         EXPECTED_TENANT_SCOPES in tests/repo_lints/coord_auth_pin.rs — and if a site joined `device`, \
         confirm its coord route really has no tenant dimension before you do."
    );

    // Totals, checked independently of the per-file rows.
    let mut totals: BTreeMap<&str, usize> = BTreeMap::new();
    for ((_, kind), n) in &found {
        *totals.entry(kind.as_str()).or_default() += n;
    }
    for (kind, want) in EXPECTED_TENANT_SCOPE_TOTALS {
        let got = totals.get(kind).copied().unwrap_or(0);
        assert_eq!(
            got, *want,
            "tenant-scope `{kind}`: found {got}, expected {want}. If a phase legitimately moved \
             sites out of a class, lower the number here in the SAME commit — a debt count that \
             is not watched is not a debt."
        );
    }

    let total: usize = totals.values().sum();
    assert_eq!(
        total, sites,
        "every scanned defaulting call site should have been classified"
    );
    assert_eq!(
        sites, 47,
        "expected 47 defaulting call sites (+1 over 46: commands/tenant.rs get_tenant_slugs, the device-scoped tenant-binding read behind /spawn-ai tenant names). Earlier history: 46 — the Phase-2 census's 52 at ebbd3c70 minus the 12 \
         session-scoped ones Phase 5 moved onto the tenant-STATING seam (52 - 12 = 40), plus 1 \
         new work-owed defaulting call site (mcp/plan_library.rs's upstream_get_raw, the \
         body-export forward, which shares upstream_get's qontinui-web base and its \
         session-less, artifact-keyed posture). The session-archive work briefly took the \
         base to 42 with two new session-scoped defaulting sites (mcp/session_repository.rs's \
         proxy read helper, session_archive/push.rs's upsert sink); both now state their \
         tenant and are no longer scanned. Phase 3c of the remote-session-tabs plan then added \
         coord_http.rs's coord_post and coord_put, the write-side twins of coord_get, each with \
         a single caller and so classified by its own route (session-noop, device) rather than \
         coord_get's escalated; 41 to 43. The spawn-precondition work (plan \
         2026-08-20-worktree-spawn-autonomy-and-trust-preconditions Phase 1) then added 2: the \
         credential ladder's authed read in claude_session/spawn_preconditions.rs (device) and \
         agent_runtime's spawn-stalled lifecycle post (session-noop); 43 to 45. The same plan's Phases 2 + 4 added 2 more: the \
         trust gate's autonomy-dial read in claude_session/trust_gate.rs (device) and \
         agent_runtime's spawn-blocked lifecycle post (session-noop); 45 to 47. Adopting \
         qontinui-runner#1278 then added the plan adapter's cold-start bulk seed \
         (plan_workunit_adapter/push.rs::list_statuses, work-owed, the same door and the \
         same debt as current_status beside it); 47 to 48. Plan \
         2026-09-11-the-plan-corpus-scan-root-does-not-report-its-own-drift then added \
         plan_workunit_adapter/body_push.rs::report_scan_root (work-owed, the same web base and \
         the same debt as the artifact upsert beside it); 48 to 49. Plan \
         2026-09-13-coord-publishes-agent-jwts-on-a-redis-channel-fronted-by-an-unauthenticated-ws-firehose \
         Phase 3 then added agent_runtime's credential-door fetch (fetch_agent_credential, \
         session-noop: the path agent_id is the whole key and coord compares the bearer's \
         device_id to the agent row); 49 to 50. Plan 2026-09-13-drained-runner-never-reaches-idle Phase 3 then added \
         coord_drain_state.rs's `GET /coord/devices/me/drain` (device: `me` resolves to the \
         device its own JWT was minted for, the drain row is keyed by device_id, and the \
         request carries no tenant field for anyone to set or derive); 50 to 51. Phase 5 of \
         2026-09-20-a-recorded-delivery-scope-is-permanent-so-a-mis-declared-phase-is-uncorrectable \
         then added mcp/plan_library.rs's upstream_put and upstream_delete (both work-owed, the \
         two new edge-correction/retraction forwards sharing upstream_post's qontinui-web base \
         and session-less, artifact-keyed posture); 51 to 53. Phase 6 then moved the 11 \
         work-scoped COORD sites onto the stating seam (push.rs 6, repo_detection.rs, \
         git_supervision/commit_forwarder.rs, install_effects_producer/coord_client.rs 2, \
         agent_worktree/fs_backstop.rs) and added one `device` read (repo_tenant's \
         canonical-repo fetch): 53 - 11 + 1 = 43. Phase 7 then moved fleet.rs's \
         tenant-declaring wire body (request_and_apply_pull) onto the stating seam: 43 - 1 = \
         42. MERGE NOTE (2026-09-26, conflict-backlog steward restack of #1448 onto main after \
         its stacked base #1447 ff-landed): the branch carried 40 off a narrative that stopped \
         at 51, because its base predated Phase 5's two plan_library forwards. main's 53 is the \
         current derivation, so the count is main's 43 minus the ONE site this commit moves, \
         never either side's literal. Plan \
         2026-09-29-vanished-paired-user-json-leaves-a-live-jwt-with-no-coord-credential \
         (review finding 1) then moved fleet.rs's register heartbeat onto the stating seam \
         (its bearer follows the binding set's source): 42 - 1 = 41. Plan \
         2026-09-20-a-sessions-tenant-follows-its-repo-and-every-coord-answer-names-its-tenant \
         Phase 4 then added repo_tenant.rs's fetch_repo_tenants, the cwd resolver's \
         `GET /coord/repos/tenants` read (device: coord answers it over the caller DEVICE's own \
         bindings and refuses any principal that does not prove a device): 41 + 1 = 42. Plan \
         2026-09-30-session-attribution-is-too-sparse-to-derive-a-terminal-state Phase 4 then \
         added agent_runtime's report_session_launched (POST /agents/{{agent_id}}/session, \
         session-noop): 42 to 43. Plan \
         2026-10-10-remote-create-residuals-followups Phase 4 then moved session/handoff.rs's \
         escalated close_source onto the stating seam (coord's device-authed handoff-complete \
         door under the source session's tenant slot, replacing the operator-admin DELETE): \
         43 - 1 = 42. Plan \
         2026-10-10-small-followups-are-recorded-but-nothing-burns-them-down Phase 4 then \
         added mcp/plan_library/followups.rs's single `forward` (work-owed: the follow-up \
         family's five qontinui-web routes, the same session-less posture as its parent's \
         forwards): 42 + 1 = 43. Plan \
         2026-11-30-an-escalate-review-dispatch-that-never-starts-leaves-an-author-finished-pr-unlanded \
         Phase 1.3 then added agent_runtime/pending_launches.rs's launch-ledger replay pull \
         (device) and its consumed ack (session-noop): 43 + 2 = 45. Plan \
         2026-10-21-a-silent-red-main-fixer-is-unobservable-and-its-page-has-no-consumer \
         Phase 4 then added agent_runtime's spawn_exited_request device-token fallback (POST \
         /agents/{{agent_id}}/spawn-exited, session-noop, the spawn-failed sibling's posture): \
         45 to 46. Found {sites}. A change here \
         is fine — it just has \
         to be deliberate. It goes DOWN when a site adopts \
         `attach_device_auth_for(.., TenantScope)`, and UP only when someone adds a new \
         defaulting caller, which is the event this number exists to make visible."
    );
}

// ============================================================================
// A DECLARED tenant may only be one this device can PRESENT.
//
// `repo_tenant::scope_from_lookup` closed this for a repo-derived tenant and
// `TenantScope::for_bound_device_default` for the `machine.json` default: both
// answer `Owned(t)` only when `auth::device_holds_usable_binding(t)` holds —
// the exact predicate `select_scoped_bearer_lazy` applies to `Owned`. The same
// class was still open on the SESSION carrier: `session::stamp_session_tenant`
// fills `intent.tenant_id` from the spawn input or the device default with no
// binding check, and that value reached request bodies at ~10 sites. A body
// could therefore name a tenant while the bearer lookup found no slot for it
// and the request went out UNAUTHENTICATED — rows injected into a tenant this
// device cannot present.
//
// The fix is one gate (`TenantScope::backed_by`) behind two constructors. This
// test is what stops a FUTURE site from resolving a body tenant around it: every
// ungated construction in production code is pinned per file, with the reason it
// is allowed, so a new one fails until someone writes it down.
//
// WHAT IT DOES NOT PROVE, stated so nobody reads more into a green run: it is a
// lexical census, not a dataflow check. It cannot prove that a scope built by a
// gated constructor is the same value later handed to `declared_tenant()`, and a
// site that is listed here for a bearer-only reason is trusted not to grow a
// body tenant later. It catches the event that actually recurs — a new call site
// reaching for the ungated constructor — and says nothing stronger.
// ============================================================================

/// The gated constructors: `Owned` only for a tenant this device can present.
const GATED_CONSTRUCTORS: &[&str] = &[
    "TenantScope::for_bound_session(",
    "TenantScope::for_bound_device_default(",
];

/// Where the gate is REACHED, per file, excluding `auth.rs`.
///
/// Pinned per file rather than asserted as "appears at least once", because
/// `for_bound_device_default` also occurs INSIDE `auth.rs` (in
/// `or_device_default_with_count`). A presence-only check therefore stayed green
/// with both real call sites deleted — the exact vacuity this test exists to
/// prevent. `auth.rs` is excluded for the same reason it is a special row in the
/// ungated table: it is the type's own module, and its internal use says nothing
/// about whether any CALLER is gated.
const EXPECTED_GATED_SITES: &[(&str, usize)] = &[
    ("agent_worktree/census.rs", 1),
    ("agent_worktree/mod.rs", 1),
    ("fleet.rs", 1),
    ("fleet/status_report.rs", 1),
    // The credential-health publish: gated since it declares `tenant_id` on its
    // body. An unusable default resolves `Unresolved` and the publish still
    // runs, unauthenticated and declaring nothing, so a dead slot is still
    // reported (and so re-minted).
    ("mcp/device_jwt_refresher.rs", 1),
    ("session/closing/coord.rs", 1),
    ("session/coord_sync.rs", 2),
    ("session/duplicate_hosts.rs", 1),
    ("session/handoff.rs", 1),
    ("session/mod.rs", 1),
    ("session/respawn.rs", 1),
    ("session_attribution.rs", 1),
];

/// The ungated spellings. `Owned(` is included deliberately — hand-building the
/// variant bypasses both constructors, which is the easiest way to reintroduce
/// the defect without touching either of them.
const UNGATED_CONSTRUCTORS: &[&str] = &[
    "TenantScope::for_session(",
    "TenantScope::for_device_default(",
    "TenantScope::Owned(",
];

/// Per-file ungated construction in PRODUCTION code, with the reason each file
/// is allowed to do it. A hand-reviewed list of EXCEPTIONS, not an inventory of
/// call sites: it should change whenever an exception does.
///
/// The reason column is the point. "Bearer-only" means the request body carries
/// no tenant field at all, so there is nothing to declare and the D2 degrade
/// already decides the credential; those are the sites for which gating would
/// change behaviour without closing anything.
const EXPECTED_UNGATED_SITES: &[(&str, usize, &str)] = &[
    (
        "auth.rs",
        5,
        "the type's OWN module: the two ungated constructors, `backed_by`'s \
         `Owned` arm, `declared_tenant`'s, and the bearer selector's. Gating the \
         gate would be circular.",
    ),
    (
        "bin/qontinui_profile.rs",
        1,
        "the operator NAMES the tenant on argv, so the CLI asserts it rather \
         than inferring it, and coord derives the row from the verified \
         principal either way.",
    ),
    (
        "claude_session/pane_row_owner.rs",
        1,
        "a match PATTERN: `tenant_from_scope` maps an already-gated registry \
         scope onto the pane row's `NewSessionTenant`. It builds no scope.",
    ),
    (
        "commands/fleet_sessions.rs",
        3,
        "the fleet-sessions READ: an operator-named tenant `Owned` only after \
         `validate_spawn_tenant` admits it, the session authority's own answer, \
         and `scope_tenant`'s match pattern. GET-only; no body declares a tenant.",
    ),
    (
        "commands/session_info.rs",
        1,
        "a match PATTERN, not a construction: `project_tenancy` reads a session's \
         scope into the read-only tenancy report. Nothing it builds reaches a \
         wire body.",
    ),
    (
        "commands/pr_ci_state.rs",
        1,
        "the Session Manager's PR CI READ: a `/mcp` `tools/call` of \
         `coord_pr_status` whose arguments are `{repo, number}` only, so the body \
         carries no tenant; the door's pin only selects the bearer it presents.",
    ),
    (
        "coord_outside_observer.rs",
        1,
        "the outside observer's `/mcp` probe: a `tools/call` of `WORKERS_TOOL` \
         with empty arguments, whose body carries no tenant; the pinned tenant \
         only selects the bearer it presents.",
    ),
    (
        "egress.rs",
        1,
        "a match PATTERN: `SessionScope::from` converts an already-resolved \
         scope into the egress verdict's key. It builds no request.",
    ),
    (
        "fleet.rs",
        1,
        "`bearer_scope`, the register heartbeat's bearer. KNOWN GAP, not a \
         bearer-only site: that heartbeat's body DOES declare \
         `bindings.default_tenant`, with the bearer taken from the same binding \
         set but not gated by `device_holds_usable_binding` — a dead default \
         slot sends it unauthenticated under that id. Unchanged from main; \
         tracked as a follow-up to resolve it through \
         `for_bound_device_default` (finding on qontinui-runner fleet \
         heartbeat body tenant).",
    ),
    (
        "looping_agent_coord.rs",
        1,
        "the lease-holder LOOKUP: a GET whose tenant is the caller's own \
         parameter and selects only the bearer. Nothing is declared on a body.",
    ),
    (
        "mcp/policy_tenant.rs",
        2,
        "the policy READ: `fetch_target`'s owned arm selects the bearer for a \
         GET, and `registry_leg` is a match PATTERN over the gated \
         `session_tenant_scope`. No body carries a tenant.",
    ),
    (
        "mcp/session_repository.rs",
        1,
        "a READ whose tenant is the caller's own query parameter, not an \
         inferred one. Nothing is declared on a wire body.",
    ),
    (
        "mcp/session_work_status.rs",
        1,
        "`fetch_rows_for`, the closer's READ of coord's rows: a GET whose tenant \
         is the caller's own parameter and selects only the bearer. Its caller \
         names a tenant only out of an `Owned` scope that the gate made.",
    ),
    (
        "repo_detection.rs",
        3,
        "the lib->bin `TenantScope` rebadge (a conversion of an already-resolved \
         scope, not a resolution — its `Owned` arm names the spelling twice on \
         one line, which is why this scan counts MATCHES), and one register \
         whose body deliberately carries no tenant field.",
    ),
    (
        "repo_tenant.rs",
        2,
        "the repo gate ITSELF: `scope_from_lookup` answers `Owned` only inside \
         its own `device_is_bound_to` arms — the single owner, and the one \
         presentable owner among several.",
    ),
    (
        "session/closing/coord.rs",
        1,
        "a match PATTERN: `rows` asks again under a session's own tenant only when \
         the gated `scope_of` answered `Owned` for it. It builds no scope.",
    ),
    (
        "session/coord_sync.rs",
        3,
        "`probe_resume` — bearer-only; its body is `{state, heartbeat}` and \
         carries no tenant. The module's two body-bearing resolvers \
         (`record_session_tenant`, `session_tenant_by_id`) are gated. The other \
         two are match PATTERNS in `gate_create_body_tenant`, which keep a \
         declaration only when the scope already `Owned` it.",
    ),
    (
        "session/mod.rs",
        1,
        "the output pipe's scope — bearer-only; `POST /sessions/:id/output` \
         carries no tenant field. The registry accessor `tenant_scope_of` is \
         gated, and it is what every body-declaring consumer reads.",
    ),
    (
        "session_archive/push.rs",
        1,
        "qontinui-web derives `organization_id` from the verified bearer and \
         refuses an unauthenticated request, so an unbacked declaration there is \
         REJECTED rather than injected — the opposite of coord's body-derived \
         routes.",
    ),
];

#[test]
fn every_ungated_tenant_scope_construction_is_a_reviewed_exception() {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();

    let mut found: BTreeMap<String, usize> = BTreeMap::new();
    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .expect("path under src")
            .to_string_lossy()
            .replace('\\', "/");
        let body = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        let lines: Vec<&str> = body.lines().collect();
        let test_ranges = cfg_test_ranges(&lines);

        for i in 0..lines.len() {
            if test_ranges.iter().any(|(a, b)| i >= *a && i <= *b) {
                continue;
            }
            // Comment-stripped: prose naming a constructor must never score as
            // a construction, the same rule every other scan in this file uses.
            // Count MATCHES, not lines: `repo_detection.rs`'s rebadge arm
            // already puts two `TenantScope::Owned(` on one line, so a
            // per-line count would hide a second construction appended to an
            // existing matching line.
            let code = code_only(&lines, i, i);
            let hits: usize = UNGATED_CONSTRUCTORS
                .iter()
                .map(|m| code.matches(m).count())
                .sum();
            if hits > 0 {
                *found.entry(rel.clone()).or_default() += hits;
            }
        }
    }

    let expected: BTreeMap<&str, usize> = EXPECTED_UNGATED_SITES
        .iter()
        .map(|(f, n, _)| (*f, *n))
        .collect();

    for (file, got) in &found {
        match expected.get(file.as_str()) {
            Some(want) => assert_eq!(
                got, want,
                "{file}: {got} ungated `TenantScope` construction(s), expected {want}. A NEW one \
                 must either resolve through a gated constructor \
                 (`TenantScope::for_bound_session` / `for_bound_device_default`, which answer \
                 `Owned` only when `auth::device_holds_usable_binding` holds) or be added to \
                 EXPECTED_UNGATED_SITES with the reason it cannot."
            ),
            None => panic!(
                "{file} constructs a `TenantScope` through an UNGATED constructor ({got} \
                 site(s)) and is not a reviewed exception.\n\nIf this site puts the tenant \
                 into a REQUEST BODY, it must resolve through \
                 `TenantScope::for_bound_session(..)` or \
                 `TenantScope::for_bound_device_default(..)` — otherwise the body can declare \
                 a tenant the bearer lookup will not back, and the write goes out \
                 unauthenticated under that id. If the route carries no tenant field (the \
                 scope only selects a credential), add a row to EXPECTED_UNGATED_SITES saying \
                 so."
            ),
        }
    }

    for (file, want, why) in EXPECTED_UNGATED_SITES {
        let got = found.get(*file).copied().unwrap_or(0);
        assert_eq!(
            got, *want,
            "EXPECTED_UNGATED_SITES says {file} has {want} ungated construction(s) ({why}), \
             found {got}. If a change legitimately removed one, lower the row in the SAME \
             commit — an exception list that is not watched is not a list."
        );
    }

    let total: usize = found.values().sum();
    assert_eq!(
        total, 31,
        "expected 31 ungated `TenantScope` spellings in production code — 5 in auth.rs \
         (the type's own module) and 26 reviewed exceptions, every one of them a route whose \
         body carries no tenant, a caller-named read, a gate's own internals, or a match \
         pattern over an already-resolved scope. Found \
         {total}. It goes DOWN when a site adopts a gated \
         constructor, and UP only when a new ungated resolution ships, which is the event \
         this number exists to make visible."
    );
}

/// The gate must actually be REACHED. Without this, deleting every
/// `for_bound_*` call would leave the census above green — nothing ungated was
/// added, so nothing would fail — while the defect was fully reopened.
#[test]
fn the_gated_constructors_are_used_in_production_code() {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();

    let mut gated_files: BTreeMap<String, usize> = BTreeMap::new();
    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .expect("path under src")
            .to_string_lossy()
            .replace('\\', "/");
        let body = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        let lines: Vec<&str> = body.lines().collect();
        let test_ranges = cfg_test_ranges(&lines);
        for i in 0..lines.len() {
            if test_ranges.iter().any(|(a, b)| i >= *a && i <= *b) {
                continue;
            }
            // `auth.rs` is the type's own module: its internal
            // `for_bound_device_default` call says nothing about callers.
            if rel == "auth.rs" {
                continue;
            }
            let code = code_only(&lines, i, i);
            let hits: usize = GATED_CONSTRUCTORS
                .iter()
                .map(|m| code.matches(m).count())
                .sum();
            if hits > 0 {
                *gated_files.entry(rel.clone()).or_default() += hits;
            }
        }
    }

    let expected: BTreeMap<&str, usize> = EXPECTED_GATED_SITES.iter().copied().collect();
    for (file, want) in &expected {
        let got = gated_files.get(*file).copied().unwrap_or(0);
        assert_eq!(
            got, *want,
            "{file} reaches a gated constructor {got} time(s), expected {want}. A site that \
             stopped being gated puts its session's stamped tenant back on the wire unchecked \
             — the defect this PR closed. If a site legitimately moved, update \
             EXPECTED_GATED_SITES in the SAME commit."
        );
    }
    for (file, got) in &gated_files {
        assert!(
            expected.contains_key(file.as_str()),
            "{file} now reaches a gated constructor ({got} time(s)) and is not in \
             EXPECTED_GATED_SITES — welcome, but add the row so the count is watched"
        );
    }

    // The session carrier is the one this closed; its choke point is the
    // registry accessor every body-declaring consumer reads.
    assert!(
        gated_files.contains_key("session/mod.rs"),
        "session/mod.rs no longer calls a gated constructor — `tenant_scope_of` is the \
         accessor ~10 body-declaring sites resolve through, so an ungated one there reopens \
         all of them at once"
    );
}

/// The PRODUCTION wiring of the gate, pinned lexically.
///
/// `CoordSync::new_for_test` answers "every tenant is presentable", which is
/// right for the plumbing tests and would be catastrophic as a production
/// default — and **no test would notice the swap**: the unit tests inject their
/// own predicate, and the two scans above count only the `for_bound_*`
/// spellings, which a permissive predicate leaves untouched. The gate would be
/// reachable, gated, and permanently open. So assert the real predicate is what
/// the drain path is constructed with.
#[test]
fn the_drain_path_wires_the_real_binding_predicate() {
    let path = src_root().join("session/coord_sync.rs");
    let body = fs::read_to_string(&path).expect("read session/coord_sync.rs");
    let lines: Vec<&str> = body.lines().collect();
    let test_ranges = cfg_test_ranges(&lines);

    let mut wired = 0usize;
    for i in 0..lines.len() {
        if test_ranges.iter().any(|(a, b)| i >= *a && i <= *b) {
            continue;
        }
        // `device_holds_usable_binding` is a prefix of the `_cached` spelling,
        // so either real predicate satisfies this; a test stub does not.
        if code_only(&lines, i, i)
            .contains("binding_check: crate::auth::device_holds_usable_binding")
        {
            wired += 1;
        }
    }

    assert_eq!(
        wired, 1,
        "session/coord_sync.rs must wire `binding_check` to the REAL predicate exactly once in \
         production code (found {wired}). A permissive predicate here — the value \
         `new_for_test` uses — leaves every test green while the gate never fires: the unit \
         tests inject their own, and the census scans count constructor spellings, not the \
         predicate handed to them."
    );
}

#[test]
fn tenant_scope_kinds_are_a_closed_distinct_set() {
    let mut seen = std::collections::BTreeSet::new();
    for (kind, why) in TENANT_SCOPE_KINDS {
        assert!(
            seen.insert(*kind),
            "TENANT_SCOPE_KINDS lists `{kind}` twice"
        );
        assert!(!why.trim().is_empty(), "kind `{kind}` has no meaning given");
    }
    for (file, kind, n) in EXPECTED_TENANT_SCOPES {
        assert!(
            seen.contains(kind),
            "EXPECTED_TENANT_SCOPES names unknown kind `{kind}` for {file}"
        );
        assert!(
            *n > 0,
            "EXPECTED_TENANT_SCOPES row for {file}/{kind} is 0 — delete the row instead"
        );
    }
    for (kind, _) in EXPECTED_TENANT_SCOPE_TOTALS {
        assert!(
            seen.contains(*kind),
            "EXPECTED_TENANT_SCOPE_TOTALS names unknown kind `{kind}`"
        );
    }
}

// ============================================================================
// Phase 7(b): a wire body that DECLARES a tenant may not assert `Device`.
//
// Plan `2026-08-29-runner-work-scoped-writes-default-tenant-credential`,
// Phase 7 — re-scoped. Options (a) and (c) as written are already settled:
// (c) shipped as `every_defaulting_call_site_declares_its_tenant_scope` above,
// and (a) — deleting the unparameterized wrapper — lost its safety argument
// once `attach_device_auth(rb)` became `attach_device_auth_for(rb,
// TenantScope::Device)`, an ASSERTION that is annotated and count-pinned. What
// remained un-delivered is (b), and it is the half that matters most, because
// D1's rule has two sides:
//
//   > If a route accepts a tenant in its body, path or query, the caller MUST
//   > populate it with the owning tenant AND present that same tenant's bearer.
//
// Phase 6 wired three such bodies by hand (`CanonicalDriftRequest`,
// `CommitObservation`, `FsObservationsRequest`). Nothing stopped the fourth
// from declaring a tenant on the wire while presenting the device default —
// which is the "fixed one half, not the other" defect the plan calls out at
// `/agents/allocate`, where a bearer-only fix "would move a metric and nothing
// else".
//
// A full dataflow check ("the body tenant and the bearer tenant are the same
// value") needs more than a lexical scan. This is the CONTRADICTION half of it,
// which needs none: `TenantScope::Device` means "this row has no tenant
// dimension". A statement that writes `tenant_id` onto the wire and asserts
// `Device` in the same breath has stated both that the row has no tenant and
// what its tenant is. That is always wrong, whichever half is the mistake.
// ============================================================================

/// Ways a statement puts a tenant on the wire. Deliberately narrow: each is a
/// literal assignment INTO a request body, so a `tenant_id` merely *read* from
/// a response (`resp.get("tenant_id")`) can never trip it.
const WIRE_TENANT_MARKERS: &[&str] = &[
    "\"tenant_id\":",  // serde_json::json!({ "tenant_id": .. })
    "[\"tenant_id\"]", // body["tenant_id"] = ..
    "tenant_id:",      // a struct literal field
];

#[test]
fn a_body_that_declares_a_tenant_never_asserts_device_scope() {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();

    let mut contradictions: Vec<(Site, String)> = Vec::new();
    let mut checked = 0usize;

    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .expect("path under src")
            .to_string_lossy()
            .replace('\\', "/");
        let body = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        if !body.contains(DEFAULTING_CALL) {
            continue;
        }
        let lines: Vec<&str> = body.lines().collect();
        let test_ranges = cfg_test_ranges(&lines);

        for (i, line) in lines.iter().enumerate() {
            let code = code_only(&lines, i, i);
            if !code.contains(DEFAULTING_CALL) || code.contains(&format!("fn {DEFAULTING_CALL}")) {
                continue;
            }
            if test_ranges.iter().any(|(a, b)| i >= *a && i <= *b) {
                continue;
            }
            checked += 1;

            // The statement holding the call, plus the lines just above it —
            // a body is assembled immediately before being handed to the seam.
            let stmt_start = statement_start(&lines, i);
            let lo = stmt_start.saturating_sub(BODY_LOOKBACK);
            let hi = (i + 4).min(lines.len().saturating_sub(1));
            let window = code_only(&lines, lo, hi);

            if let Some(marker) = WIRE_TENANT_MARKERS.iter().find(|m| window.contains(**m)) {
                contradictions.push((
                    Site {
                        file: rel.clone(),
                        line: i + 1,
                        text: line.trim().to_string(),
                    },
                    (*marker).to_string(),
                ));
            }
        }
    }

    assert!(
        checked > 0,
        "scanned no defaulting call sites — the scan broke, not the tree"
    );
    assert!(
        contradictions.is_empty(),
        "{} statement(s) declare a tenant on the wire while asserting \
         `TenantScope::Device`:\n{}\n\nThose two claims contradict: `Device` means the row has NO \
         tenant dimension, and the body says what its tenant is. Decide which is true. If the row \
         IS tenant-owned, resolve the owning tenant and pass it — `attach_device_auth_for(.., \
         TenantScope::Owned(t))` — so the bearer and the body cannot diverge (D1: fixing one half \
         fixes one class). If the row genuinely has no tenant dimension, stop sending the field.",
        contradictions.len(),
        contradictions
            .iter()
            .map(|(s, m)| format!("  {}:{}  (found `{m}` near)  {}", s.file, s.line, s.text))
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

/// How far above a statement a request body may be assembled. Bounded so the
/// scan cannot reach back into an unrelated statement's body and report a
/// contradiction that is not one — a false positive here would be worse than a
/// miss, because it would train readers to suppress the check.
const BODY_LOOKBACK: usize = 12;

// ---------------------------------------------------------------------------
// Claim writes present device proof
// ---------------------------------------------------------------------------
//
// Plan `2026-10-15-main-merge-claims-are-takeable-by-any-caller` Phase 4a. The
// general seam's D2 degrade sends an `Unresolved` write UNAUTHENTICATED on a
// multi-bound device; at coord's claim doors that is the wrong answer, because
// coord is moving to refuse claim writes that do not prove the device they
// name. So every runner write to `/claims/{acquire,heartbeat,release,transfer}`
// goes through `claim_auth::attach_claim_auth`, which presents device proof on
// every scope. The one reviewed exception presents the default binding's slot
// through `attach_device_auth` (`TenantScope::Device`), which is device proof
// by construction.

/// The claim WRITE paths. Reads (`/coord/claims/by-resource`, `/list`) and the
/// steal door are not claim writes in this sense.
const CLAIM_WRITE_PATHS: &[&str] = &[
    "/claims/acquire",
    "/claims/heartbeat",
    "/claims/release",
    "/claims/transfer",
];

/// Files that write a claim door through `attach_device_auth` (the default
/// slot) rather than `attach_claim_auth`, with why that is already device
/// proof. A file joining this list is a review prompt.
const CLAIM_WRITERS_ON_THE_DEFAULT_SLOT: &[(&str, &str)] = &[(
    "looping_agent_coord.rs",
    "the per-machine looping-agent slot lease (slot logic in looping_agent/lease.rs and \
     holder.rs) writes through attach_device_auth, i.e. TenantScope::Device: the default \
     binding's slot on every device shape",
)];

#[test]
fn every_claim_write_presents_device_proof() {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();

    let mut writers: Vec<String> = Vec::new();
    let mut unrouted: Vec<String> = Vec::new();
    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .expect("path under src")
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "claim_auth.rs" {
            continue;
        }
        let body = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        let lines: Vec<&str> = body.lines().collect();
        let test_ranges = cfg_test_ranges(&lines);
        let in_test = |i: usize| test_ranges.iter().any(|(a, b)| i >= *a && i <= *b);
        // A claim write URL is built in production code: a `format!` whose
        // template puts a claim write path right after a base placeholder
        // (`"{base}/claims/acquire"`, `"{}/claims/heartbeat"`). Log and error
        // strings mention the paths too (`"read /claims/acquire body: {e}"`),
        // which is why the match is on `}/claims/...` and not the bare path.
        let claim_urls = (0..lines.len())
            .filter(|&i| {
                let code = code_only(&lines, i, i);
                !in_test(i)
                    && code.contains("format!(")
                    && CLAIM_WRITE_PATHS
                        .iter()
                        .any(|p| code.contains(&format!("}}{p}")))
            })
            .count();
        if claim_urls == 0 {
            continue;
        }
        writers.push(rel.clone());
        let prod_code: String = (0..lines.len())
            .filter(|&i| !in_test(i))
            .map(|i| code_only(&lines, i, i))
            .collect::<Vec<_>>()
            .join("\n");
        let on_default_slot = CLAIM_WRITERS_ON_THE_DEFAULT_SLOT
            .iter()
            .any(|(f, _)| *f == rel);
        // One presenting call per claim URL the file builds: a file that adds a
        // claim write without the helper falls one short. (Other writes in the
        // same file -- allocate, session sync -- keep `attach_device_auth_for`.)
        let helper = if on_default_slot {
            "attach_device_auth("
        } else {
            "attach_claim_auth("
        };
        let calls = prod_code.matches(helper).count();
        if calls < claim_urls {
            unrouted.push(format!(
                "{rel}: builds {claim_urls} claim write URL(s), {calls} `{helper}` call(s)"
            ));
        }
    }

    // Vacuity guard: the writers this plan converted must still be found.
    for must in [
        "agent_worktree/mod.rs",
        "agent_runtime.rs",
        "commands/claims.rs",
        "session/handoff.rs",
        "looping_agent_coord.rs",
    ] {
        assert!(
            writers.iter().any(|w| w == must),
            "claim writer {must} was not found by the scan (found {writers:?}) -- the scan \
             is broken or the writer moved; this test cannot honestly pass"
        );
    }
    assert!(
        unrouted.is_empty(),
        "claim writer file(s) not presenting device proof through \
         `claim_auth::attach_claim_auth` (or listed in CLAIM_WRITERS_ON_THE_DEFAULT_SLOT and \
         using `attach_device_auth`):\n  {}\n\nA claim write through \
         `attach_device_auth_for` goes out UNAUTHENTICATED for an `Unresolved` scope on a \
         multi-bound device.",
        unrouted.join("\n  ")
    );
}

/// Where a function begins, for [`attach_claim_auth_is_used_only_for_claim_writes`]'s
/// backward walk: a trimmed code line opening with one of these declares one.
const FN_STARTS: &[&str] = &[
    "fn ",
    "async fn ",
    "pub fn ",
    "pub async fn ",
    "pub(crate) fn ",
    "pub(crate) async fn ",
    "pub(super) fn ",
    "pub(super) async fn ",
];

/// The converse of [`every_claim_write_presents_device_proof`].
///
/// `attach_claim_auth` presents the DEFAULT binding's slot for an `Unresolved`
/// scope on a multi-bound device, which is right only at coord's claim doors
/// (the bearer proves the device; the claim's tenant comes from its body and
/// resource). A non-claim tenant-owned write routed through it would present
/// that slot where D2 requires sending nothing, and nothing else would notice.
/// So each call must build its URL, in the same function, from a claim write
/// path: the nearest URL template (`format!("{base}/...")`) at or above the
/// call names one.
#[test]
fn attach_claim_auth_is_used_only_for_claim_writes() {
    let root = src_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    files.sort();

    let mut calls = 0usize;
    let mut misused: Vec<String> = Vec::new();
    for path in &files {
        let rel = path
            .strip_prefix(&root)
            .expect("path under src")
            .to_string_lossy()
            .replace('\\', "/");
        if rel == "claim_auth.rs" {
            continue;
        }
        let body = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        let lines: Vec<&str> = body.lines().collect();
        let test_ranges = cfg_test_ranges(&lines);
        let in_test = |i: usize| test_ranges.iter().any(|(a, b)| i >= *a && i <= *b);
        for i in 0..lines.len() {
            if in_test(i) || !code_only(&lines, i, i).contains("attach_claim_auth(") {
                continue;
            }
            calls += 1;
            // The statement may carry its URL inline on the next lines.
            let from = (i + 3).min(lines.len() - 1);
            let mut template: Option<String> = None;
            for j in (0..=from).rev() {
                let code = code_only(&lines, j, j);
                if code.contains("format!(") && code.contains("}/") {
                    template = Some(code.trim().to_string());
                    break;
                }
                let t = code.trim_start();
                if j < i && FN_STARTS.iter().any(|s| t.starts_with(s)) {
                    break;
                }
            }
            let ok = template.as_deref().is_some_and(|t| {
                CLAIM_WRITE_PATHS
                    .iter()
                    .any(|p| t.contains(&format!("}}{p}")))
            });
            if !ok {
                misused.push(format!(
                    "{rel}:{}  nearest URL template in the function: {}",
                    i + 1,
                    template.as_deref().unwrap_or("<none>")
                ));
            }
        }
    }

    assert!(
        calls >= 7,
        "only {calls} attach_claim_auth call(s) found (expected at least the 7 claim writes \
         Phase 4a routed) -- the scan is broken or the writers moved"
    );
    assert!(
        misused.is_empty(),
        "attach_claim_auth used for a write whose URL is not a claim write path:\n  {}\n\n\
         It presents the default binding's slot for an Unresolved scope, which only the \
         claim doors may receive. Use `auth::attach_device_auth_for` for every other write.",
        misused.join("\n  ")
    );
}
