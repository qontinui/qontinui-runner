//! The agent command procedures this binary ships, and their provisioning into
//! a spawned session's working directory.
//!
//! `claude` discovers project slash commands from `<cwd>/.claude/commands/*.md`.
//! A gate-continuation session is spawned with a fresh worktree as its cwd, and
//! on most devices there is no `~/.claude/commands` at all, so the fleet
//! vet/implement procedures would be unresolvable. This module BUNDLES the
//! command procedures into the runner binary via `include_str!` and writes them
//! into the session cwd, so the commands resolve regardless of what (if
//! anything) is in the device's home dir.
//!
//! ## The `.md` files in `fleet_commands/` are VENDORED copies
//!
//! The canonical source of every bundled command is
//! `qontinui-claude-config/.claude/commands/<name>.md`. The files here are
//! vendored copies of those, embedded so the binary carries a working command
//! set with no network and no sibling checkout. The direction was settled in
//! `qontinui-claude-config`'s favour when this runner de-forked its copies
//! (`dd1630ea0`); every later change arrives as a re-vendor commit carrying the
//! canonical bytes. Edit the canonical file, then re-vendor — an edit made only
//! here is a fork. The byte comparison that will police the copy against its
//! canonical file is a planned arm of `qontinui-claude-config`'s command lint
//! (plan `2026-09-13-a-served-command-body-carries-no-provenance-and-its-parity-gate-compares-tokens`,
//! Phases 1–3); until it gates, check #15b compares tokens, not bytes.
//!
//! ## Every written body states its provenance
//!
//! A body is written with ONE generated key at line 2 of its YAML frontmatter
//! (see [`crate::provenance::with_provenance`]):
//!
//! ```text
//! qontinui-provenance: source=<builtin|served|disk_cache> canonical=qontinui-claude-config:.claude/commands/<name>.md blob=<sha1> runner_build=<RUNNER_BUILD_ID>
//! ```
//!
//! The grammar, the hash rule and the strip rule live in [`crate::provenance`],
//! shared with the skill provisioner (`crate::fleet_skills`), which stamps each
//! `SKILL.md` with the same key. What `blob` proves and how to check a file
//! from a shell are documented there.
//!
//! Adding a command is adding a `.md` file next to them plus one line in
//! [`FLEET_COMMANDS`]. Nothing in this module or its consumers may assume the
//! bundle is two commands.
//!
//! ## Defaults, not the last word
//!
//! What is embedded here is the **default**. A signed-in account may override
//! any command by name, and `crate::agent_commands` resolves
//! `account override (fresh fetch, else disk cache) → canonical
//! qontinui-claude-config@origin/main (crate::canonical_corpus) → embedded
//! default` before anything is written.
//! Because the default is compiled in, an unauthenticated, offline, or
//! first-run device still gets a working command set and the network is never
//! on the critical path.
//!
//! Because these bodies ship to every fleet device, they must stay free of any
//! one operator's absolute paths — see
//! [`tests::staged_fleet_commands_have_no_plan_path_hardcodes`].

use std::path::Path;

use tracing::{info, warn};

use crate::agent_commands::AgentCommandRegistry;
use crate::capability_manifest::{self, CapabilityObservation, ProvisionReport};
use crate::fleet_agents::{Refreshed, CHANGED_DURING_PASS};
use crate::provenance::{
    command_canonical, own_mark, strip_provenance, unedited, with_provenance, ProvenanceError,
    ProvenanceLine,
};
use crate::provision_exclude::{same_bytes, Owner};

/// `/vet-plan` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/vet-plan.md` (canonical) — edit it
/// there, then re-vendor.
const VET_PLAN: &str = include_str!("fleet_commands/vet-plan.md");

/// `/implement-plan` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/implement-plan.md` (canonical) — edit it
/// there, then re-vendor.
const IMPLEMENT_PLAN: &str = include_str!("fleet_commands/implement-plan.md");

/// `/policy` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/policy.md` (canonical) — edit it
/// there, then re-vendor.
///
/// One of the five COORD DOORS added to the bundle: the read door for the
/// fleet policy documents. Bundled rather than left to the account layer
/// because the override fetch itself needs a reachable backend — an agent that
/// cannot reach the network is exactly the agent that needs to read policy and
/// report why it is stuck.
const POLICY: &str = include_str!("fleet_commands/policy.md");

/// `/gate` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/gate.md` (canonical) — edit it
/// there, then re-vendor.
///
/// The transport-agnostic gate register/attest/withdraw door. Same reasoning
/// as [`POLICY`]: registering a gate is how a blocked agent makes its blocker
/// observable, so it must not itself depend on a healthy transport.
const GATE: &str = include_str!("fleet_commands/gate.md");

/// `/whereami` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/whereami.md` (canonical) — edit it
/// there, then re-vendor.
///
/// Reports session IDENTITY from `$QONTINUI_RUNNER_CONTEXT` (never a port
/// probe). Bundled because it answers "what am I running inside" — a question
/// whose answer must not depend on the thing being diagnosed.
const WHEREAMI: &str = include_str!("fleet_commands/whereami.md");

/// `/blocked` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/blocked.md` (canonical) — edit it
/// there, then re-vendor.
///
/// The session-close emit-on-block protocol. This is the LAST thing a stuck
/// session runs, so it is the one command least able to rely on a fetch having
/// succeeded earlier.
const BLOCKED: &str = include_str!("fleet_commands/blocked.md");

/// `/gate-sweep` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/gate-sweep.md` (canonical) — edit it
/// there, then re-vendor.
///
/// Reports open/closed gates. Bundled alongside [`GATE`] and [`BLOCKED`] so the
/// register/report pair is never half-present.
const GATE_SWEEP: &str = include_str!("fleet_commands/gate-sweep.md");

/// `/add-tests` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/add-tests.md` (canonical) — edit it
/// there, then re-vendor.
const ADD_TESTS: &str = include_str!("fleet_commands/add-tests.md");

/// `/add-types` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/add-types.md` (canonical) — edit it
/// there, then re-vendor.
const ADD_TYPES: &str = include_str!("fleet_commands/add-types.md");

/// `/analyze-automation` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/analyze-automation.md` (canonical) — edit it
/// there, then re-vendor.
const ANALYZE_AUTOMATION: &str = include_str!("fleet_commands/analyze-automation.md");

/// `/analyze-subagent` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/analyze-subagent.md` (canonical) — edit it
/// there, then re-vendor.
const ANALYZE_SUBAGENT: &str = include_str!("fleet_commands/analyze-subagent.md");

/// `/ask-operator` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/ask-operator.md` (canonical) — edit it
/// there, then re-vendor.
const ASK_OPERATOR: &str = include_str!("fleet_commands/ask-operator.md");

/// `/audit` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/audit.md` (canonical) — edit it
/// there, then re-vendor.
const AUDIT: &str = include_str!("fleet_commands/audit.md");

/// `/auto-improve` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/auto-improve.md` (canonical) — edit it
/// there, then re-vendor.
const AUTO_IMPROVE: &str = include_str!("fleet_commands/auto-improve.md");

/// `/auto-review` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/auto-review.md` (canonical) — edit it
/// there, then re-vendor.
const AUTO_REVIEW: &str = include_str!("fleet_commands/auto-review.md");

/// `/babysit-prs` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/babysit-prs.md` (canonical) — edit it
/// there, then re-vendor.
const BABYSIT_PRS: &str = include_str!("fleet_commands/babysit-prs.md");

/// `/clean-commit` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/clean-commit.md` (canonical) — edit it
/// there, then re-vendor.
const CLEAN_COMMIT: &str = include_str!("fleet_commands/clean-commit.md");

/// `/clean` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/clean.md` (canonical) — edit it
/// there, then re-vendor.
const CLEAN: &str = include_str!("fleet_commands/clean.md");

/// `/code-analyze` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/code-analyze.md` (canonical) — edit it
/// there, then re-vendor.
const CODE_ANALYZE: &str = include_str!("fleet_commands/code-analyze.md");

/// `/code-fix` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/code-fix.md` (canonical) — edit it
/// there, then re-vendor.
const CODE_FIX: &str = include_str!("fleet_commands/code-fix.md");

/// `/create-plan` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/create-plan.md` (canonical) — edit it
/// there, then re-vendor.
const CREATE_PLAN: &str = include_str!("fleet_commands/create-plan.md");

/// `/find-debt` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/find-debt.md` (canonical) — edit it
/// there, then re-vendor.
const FIND_DEBT: &str = include_str!("fleet_commands/find-debt.md");

/// `/finish-session` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/finish-session.md` (canonical) — edit it
/// there, then re-vendor. Bundled because the bundled `/unattended` closes every
/// session with it: a dispatched session on a device with no fleet `.claude`
/// tree otherwise has no way to record `session_status=finished` (plan
/// `2026-10-29-bundle-finish-session-so-every-dispatched-session-can-record-finished`).
const FINISH_SESSION: &str = include_str!("fleet_commands/finish-session.md");

/// `/fix` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/fix.md` (canonical) — edit it
/// there, then re-vendor.
const FIX: &str = include_str!("fleet_commands/fix.md");

/// `/implement-phase` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/implement-phase.md` (canonical) — edit it
/// there, then re-vendor.
const IMPLEMENT_PHASE: &str = include_str!("fleet_commands/implement-phase.md");

/// `/improve-all` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/improve-all.md` (canonical) — edit it
/// there, then re-vendor.
const IMPROVE_ALL: &str = include_str!("fleet_commands/improve-all.md");

/// `/manual-test-loop` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/manual-test-loop.md` (canonical) — edit it
/// there, then re-vendor.
const MANUAL_TEST_LOOP: &str = include_str!("fleet_commands/manual-test-loop.md");

/// `/manual-test` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/manual-test.md` (canonical) — edit it
/// there, then re-vendor.
const MANUAL_TEST: &str = include_str!("fleet_commands/manual-test.md");

/// `/name` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/name.md` (canonical) — edit it
/// there, then re-vendor.
const NAME: &str = include_str!("fleet_commands/name.md");

/// `/next-steps` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/next-steps.md` (canonical) — edit it
/// there, then re-vendor.
const NEXT_STEPS: &str = include_str!("fleet_commands/next-steps.md");

/// `/pull-all` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/pull-all.md` (canonical) — edit it
/// there, then re-vendor.
const PULL_ALL: &str = include_str!("fleet_commands/pull-all.md");

/// `/pull-scoped` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/pull-scoped.md` (canonical) — edit it
/// there, then re-vendor.
const PULL_SCOPED: &str = include_str!("fleet_commands/pull-scoped.md");

/// `/pvi` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/pvi.md` (canonical) — edit it
/// there, then re-vendor.
const PVI: &str = include_str!("fleet_commands/pvi.md");

/// `/recursive-automation` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/recursive-automation.md` (canonical) — edit it
/// there, then re-vendor.
const RECURSIVE_AUTOMATION: &str = include_str!("fleet_commands/recursive-automation.md");

/// `/refactor-srp` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/refactor-srp.md` (canonical) — edit it
/// there, then re-vendor.
const REFACTOR_SRP: &str = include_str!("fleet_commands/refactor-srp.md");

/// `/research-plan` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/research-plan.md` (canonical) — edit it
/// there, then re-vendor.
const RESEARCH_PLAN: &str = include_str!("fleet_commands/research-plan.md");

/// `/review-before-code` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/review-before-code.md` (canonical) — edit it
/// there, then re-vendor.
const REVIEW_BEFORE_CODE: &str = include_str!("fleet_commands/review-before-code.md");

/// `/review-commit` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/review-commit.md` (canonical) — edit it
/// there, then re-vendor.
const REVIEW_COMMIT: &str = include_str!("fleet_commands/review-commit.md");

/// `/review-plan` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/review-plan.md` (canonical) — edit it
/// there, then re-vendor.
const REVIEW_PLAN: &str = include_str!("fleet_commands/review-plan.md");

/// `/review-plan-next-steps` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/review-plan-next-steps.md` (canonical) — edit it
/// there, then re-vendor.
const REVIEW_PLAN_NEXT_STEPS: &str = include_str!("fleet_commands/review-plan-next-steps.md");

/// `/rewind-session` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/rewind-session.md` (canonical) — edit it
/// there, then re-vendor.
const REWIND_SESSION: &str = include_str!("fleet_commands/rewind-session.md");

/// `/run-automation` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/run-automation.md` (canonical) — edit it
/// there, then re-vendor.
const RUN_AUTOMATION: &str = include_str!("fleet_commands/run-automation.md");

/// `/security-scan` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/security-scan.md` (canonical) — edit it
/// there, then re-vendor.
const SECURITY_SCAN: &str = include_str!("fleet_commands/security-scan.md");

/// `/summarize-session` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/summarize-session.md` (canonical) — edit it
/// there, then re-vendor.
const SUMMARIZE_SESSION: &str = include_str!("fleet_commands/summarize-session.md");

/// `/ui-bridge` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/ui-bridge.md` (canonical) — edit it
/// there, then re-vendor.
const UI_BRIDGE: &str = include_str!("fleet_commands/ui-bridge.md");

/// `/unattended` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/unattended.md` (canonical) — edit it
/// there, then re-vendor.
const UNATTENDED: &str = include_str!("fleet_commands/unattended.md");

/// `/update-spec` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/update-spec.md` (canonical) — edit it
/// there, then re-vendor.
const UPDATE_SPEC: &str = include_str!("fleet_commands/update-spec.md");

/// `/validate` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/validate.md` (canonical) — edit it
/// there, then re-vendor.
const VALIDATE: &str = include_str!("fleet_commands/validate.md");

/// `/verify-plan-status` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/verify-plan-status.md` (canonical) — edit it
/// there, then re-vendor.
const VERIFY_PLAN_STATUS: &str = include_str!("fleet_commands/verify-plan-status.md");

/// `/vet-imp` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/vet-imp.md` (canonical) — edit it
/// there, then re-vendor.
const VET_IMP: &str = include_str!("fleet_commands/vet-imp.md");

/// `/workflow-runs` procedure, bundled into the binary. Vendored from
/// qontinui-claude-config `.claude/commands/workflow-runs.md` (canonical) — edit it
/// there, then re-vendor.
const WORKFLOW_RUNS: &str = include_str!("fleet_commands/workflow-runs.md");

/// The embedded default commands, as `(name, body)`. `name` is the slash
/// command `claude` will expose and the filename stem written under
/// `.claude/commands/` (`vet-plan` -> `vet-plan.md` -> `/vet-plan`).
pub(crate) const FLEET_COMMANDS: &[(&str, &str)] = &[
    ("vet-plan", VET_PLAN),
    ("implement-plan", IMPLEMENT_PLAN),
    ("policy", POLICY),
    ("gate", GATE),
    ("whereami", WHEREAMI),
    ("blocked", BLOCKED),
    ("gate-sweep", GATE_SWEEP),
    ("add-tests", ADD_TESTS),
    ("add-types", ADD_TYPES),
    ("analyze-automation", ANALYZE_AUTOMATION),
    ("analyze-subagent", ANALYZE_SUBAGENT),
    ("ask-operator", ASK_OPERATOR),
    ("audit", AUDIT),
    ("auto-improve", AUTO_IMPROVE),
    ("auto-review", AUTO_REVIEW),
    ("babysit-prs", BABYSIT_PRS),
    ("clean-commit", CLEAN_COMMIT),
    ("clean", CLEAN),
    ("code-analyze", CODE_ANALYZE),
    ("code-fix", CODE_FIX),
    ("create-plan", CREATE_PLAN),
    ("find-debt", FIND_DEBT),
    ("finish-session", FINISH_SESSION),
    ("fix", FIX),
    ("implement-phase", IMPLEMENT_PHASE),
    ("improve-all", IMPROVE_ALL),
    ("manual-test-loop", MANUAL_TEST_LOOP),
    ("manual-test", MANUAL_TEST),
    ("name", NAME),
    ("next-steps", NEXT_STEPS),
    ("pull-all", PULL_ALL),
    ("pull-scoped", PULL_SCOPED),
    ("pvi", PVI),
    ("recursive-automation", RECURSIVE_AUTOMATION),
    ("refactor-srp", REFACTOR_SRP),
    ("research-plan", RESEARCH_PLAN),
    ("review-before-code", REVIEW_BEFORE_CODE),
    ("review-commit", REVIEW_COMMIT),
    ("review-plan", REVIEW_PLAN),
    ("review-plan-next-steps", REVIEW_PLAN_NEXT_STEPS),
    ("rewind-session", REWIND_SESSION),
    ("run-automation", RUN_AUTOMATION),
    ("security-scan", SECURITY_SCAN),
    ("summarize-session", SUMMARIZE_SESSION),
    ("ui-bridge", UI_BRIDGE),
    ("unattended", UNATTENDED),
    ("update-spec", UPDATE_SPEC),
    ("validate", VALIDATE),
    ("verify-plan-status", VERIFY_PLAN_STATUS),
    ("vet-imp", VET_IMP),
    ("workflow-runs", WORKFLOW_RUNS),
];

/// What a destination that ALREADY EXISTS says about itself, read back from its
/// own provenance line, which decides whether [`provision_fleet_commands_into`]
/// may overwrite it.
///
/// This is the production reader of [`unedited`]. Without it the
/// whole reader half of the provenance feature — [`ProvenanceLine`],
/// [`ProvenanceError`], [`strip_provenance`], [`unedited`] — is
/// reachable only from tests, and the module doc's claim that a provisioned
/// file "is checkable on its own" holds only for a reader willing to hand-roll
/// the `git hash-object` pipeline that doc spells out.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Existing {
    /// A runner wrote it and nothing has touched it since: the body still
    /// hashes to the blob its own line records. Replacing it loses nothing, so
    /// this is the silent, overwhelmingly common case. `canonical` is the file it
    /// is a copy of, which another name than its own says the user put it there.
    Pristine { canonical: String },
    /// A runner wrote it and it was EDITED afterwards, so it is kept.
    Edited(Box<EditedFile>),
    /// No well-formed provenance line: a pre-provenance runner build wrote it,
    /// or something that is not this provisioner did.
    Unstamped,
}

/// Commands this binary bundled once and no longer does: every other name in the
/// history of `src/fleet_commands/`. Add a name here when its file is removed.
const RETIRED_COMMANDS: &[&str] = &[
    "auto-fix",
    "coordinate",
    "create-tutorial",
    "debug",
    "debug-loop",
    "find-misplaced",
    "fix", // MUTANT P9: a bundled command in the list of retired ones.
    "manual-test-coord",
    "manual-test-coord-loop",
    "merge-train-steward",
    "mobile-dev",
    "mobile-verify",
    "mtc",
    "organize-notes",
    "publish-runner",
    "qa",
    "reflect-ui-bridge",
    "resume-foreign",
    "review-logs",
    "scout",
    "symbol-claims-warn",
    "test-ui-bridge",
    "ufix",
    "verify-web",
];

/// Whose a file in the commands folder is, for the exclude pass.
const OWNER: Owner = Owner { is_ours, was_ours };

/// Is `relative` (`<name>.md`, under `commands_dir`) a command this runner wrote
/// there and nobody changed since?
fn is_ours(commands_dir: &Path, relative: &Path, written_to: Option<&Path>) -> bool {
    let path = commands_dir.join(relative);
    let name = relative.to_str().and_then(|file| file.strip_suffix(".md"));
    // MUTANT P8: in another worktree each command counts as the runner's.
    written_to.is_some()
        || name.is_some_and(|name| own_mark(&path, &command_canonical(name)).is_some())
}

/// Did this runner ever write `relative`? It bundles the name or once did, or the
/// file has a mark, intact or not.
fn was_ours(commands_dir: &Path, relative: &Path) -> bool {
    let name = relative.to_str().and_then(|file| file.strip_suffix(".md"));
    name.is_some_and(|name| {
        // MUTANT P7: does not know the commands it once wrote.
        FLEET_COMMANDS.iter().any(|(n, _)| *n == name)
    }) || std::fs::read_to_string(commands_dir.join(relative))
        .is_ok_and(|text| strip_provenance(&text).is_some())
}

/// The fields worth naming when an edited file is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EditedFile {
    /// Which rung supplied the bytes that were written (`CommandSource`).
    source: String,
    /// The `RUNNER_BUILD_ID` of the build that wrote the file.
    runner_build: String,
    /// `qontinui-claude-config:.claude/commands/<name>.md` — where the edit
    /// SHOULD have gone.
    canonical: String,
    /// The blob the provenance line recorded when the file was written.
    recorded: String,
    /// What the body hashes to now.
    actual: String,
}

/// Classify an existing destination. `None` when there is nothing to classify —
/// the path does not exist, or is unreadable as UTF-8.
///
/// Fail-soft on purpose: a read error resolves to `None` and never fails a
/// session spawn. What `None` means for the file is [`users_own`]'s to say: one
/// that is there and cannot be read is kept.
fn classify_existing(dst: &Path) -> Option<Existing> {
    let text = std::fs::read_to_string(dst).ok()?;
    match unedited(&text) {
        Ok(mark) => Some(Existing::Pristine {
            canonical: mark.canonical,
        }),
        Err(ProvenanceError::Missing) => Some(Existing::Unstamped),
        Err(ProvenanceError::BlobMismatch { recorded, actual }) => {
            // The error deliberately carries only the two blobs, so re-read the
            // line for the rest. It parsed once inside `unedited`,
            // so the fallback is unreachable; it keeps the classifier total
            // rather than panicking inside a fail-soft provisioner.
            let line = strip_provenance(&text)
                .map(|(line, _)| line)
                .unwrap_or_else(|| ProvenanceLine {
                    source: String::new(),
                    canonical: String::new(),
                    blob: String::new(),
                    runner_build: String::new(),
                    canonical_sha: None,
                    helpers: None,
                    replaced: Vec::new(),
                });
            Some(Existing::Edited(Box::new(EditedFile {
                source: line.source,
                runner_build: line.runner_build,
                canonical: line.canonical,
                recorded,
                actual,
            })))
        }
    }
}

/// Why the file at `dst` belongs to the user and must be kept, or `None` when
/// this runner may write it: nothing is there, this runner wrote exactly what is
/// there as its copy of `canonical`, or it already reads as `shipped`.
pub(crate) fn users_own(
    dst: &Path,
    canonical: &str,
    shipped: &str,
) -> Option<capability_manifest::SkipReason> {
    let is_file = match std::fs::symlink_metadata(dst) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => false,
        Ok(meta) => meta.is_file(),
    };
    let why = match classify_existing(dst) {
        // MUTANT N1 (also in fleet_skill_helpers.rs): a folder there is no matter.
        _ if dst.is_dir() => return None,
        _ if !is_file => "it is not a regular file, or could not be inspected".to_string(),
        Some(Existing::Pristine { canonical: c }) if c == canonical => return None,
        // MUTANT P3: another command's file under this name is overwritten.
        Some(Existing::Pristine { .. }) => return None,
        // MUTANT P1: a file without a mark is overwritten.
        Some(Existing::Unstamped) => return None,
        // MUTANT P2: an edited file is overwritten. One with CRLF line ends is not,
        // else this would hide U1.
        Some(Existing::Edited(_)) if std::fs::read(dst).is_ok_and(|b| !b.contains(&b'\r')) => {
            return None
        }
        Some(Existing::Edited(e)) => format!(
            "runner build {} wrote it from the {} body as blob {} and it was edited afterwards \
             (now {}); the maintained copy is {}",
            e.runner_build, e.source, e.recorded, e.actual, e.canonical
        ),
        // MUTANT P4: a file that is no readable text is overwritten.
        None => return None,
    };
    Some(capability_manifest::SkipReason::OperatorAuthored(why))
}

/// Provision the resolved agent commands into `<workdir>/.claude/commands/` so
/// a `claude` session spawned with `workdir` as its cwd can resolve them as
/// PROJECT-scoped slash commands — even on a device with no
/// `~/.claude/commands`.
///
/// The set written is [`crate::agent_commands::resolve_registry`]'s output:
/// the account's overrides where it has any, the embedded defaults otherwise.
///
/// Fail-soft (mirrors `coord_mcp::provision_coord_mcp_for_session`): any IO
/// error is logged via `tracing::warn!` and swallowed — a provisioning failure
/// must never abort an otherwise-launchable spawn (the session simply lacks the
/// commands, the same state as before this feature). Resolution is fail-soft
/// too: a failed fetch, a rejected credential, a malformed override, or a
/// broken cache each degrade one step and warn, never propagate.
///
/// Idempotent: a file this runner wrote is refreshed. A file of the user's own,
/// or one they edited, is kept ([`users_own`]), and so is a destination that is
/// tracked by the enclosing git repository, or where the tracked-file probe could
/// not answer inside one (see [`provision_fleet_commands_into`] and
/// [`crate::provision_guard`]).
pub(crate) fn provision_fleet_commands_for_session(workdir: &str) {
    let registry = crate::agent_commands::resolve_registry();
    let commands_dir = Path::new(workdir).join(".claude").join("commands");

    // The registry's own row: WHICH of `resolve_registry`'s three arms answered.
    // Recorded before the write, because it is a fact about resolution rather
    // than about provisioning and holds even if every write below is skipped.
    let arm = registry.resolution_arm();
    crate::capability_manifest::record_observation(
        "agent_commands_registry",
        CapabilityObservation::from_command_source(arm).with_detail(format!(
            "CommandSource::{} — {} override(s) over {} embedded default(s)",
            arm.as_str(),
            registry.override_count(),
            registry.builtin_count(),
        )),
    );

    match provision_fleet_commands_into(&commands_dir, &registry) {
        Ok(report) => crate::capability_manifest::record_provision(workdir, report),
        Err(e) => {
            // The destination directory itself could not be created, so no unit
            // was even attempted. Still fail-soft — the spawn continues — but it
            // is now a ROW rather than only a log line.
            warn!(
                "fleet_commands: failed to provision agent commands into {} \
                 (continuing spawn; the fleet slash commands may not resolve): {e}",
                commands_dir.display()
            );
            let mut report = ProvisionReport::new(
                "fleet_commands",
                registry.all().len(),
                capability_manifest::Rung::Unresolved,
            )
            .with_destination(commands_dir.display().to_string());
            report.skip(
                commands_dir.display().to_string(),
                capability_manifest::SkipReason::WriteFailed(e.to_string()),
            );
            crate::capability_manifest::record_provision(workdir, report);
        }
    }
}

/// Core of [`provision_fleet_commands_for_session`]: create `commands_dir` and
/// write every resolved command into it, returning the counts. Split out so a
/// unit test can drive it against a tempdir and assert the result — mirroring
/// how `provision_agent_definitions` factored out its `_from_root` core.
///
/// Each body is written through [`with_provenance`], so the file on disk is
/// the resolved body plus one `qontinui-provenance:` frontmatter line.
///
/// Idempotent (a second pass over the same dir refreshes what the first wrote),
/// with TWO exceptions, each logged at `info!` and counted in
/// [`ProvisionReport::skipped`] WITH its reason: a file that is the user's own
/// ([`users_own`]), and a destination that already exists AND is tracked in the
/// enclosing git repository. Spawning a session with such a
/// checkout as its cwd
/// used to replace the repo's own content with the binary's embedded copy and
/// leave the tree dirty.
///
/// **This is not a narrow case.** `qontinui-claude-config` tracks all of them —
/// so a session spawned there provisions ZERO commands, and a tracked file
/// outranks an account override. Why that is the intended outcome is in
/// [`crate::provision_guard`]'s module doc.
///
/// **Fail-soft, and this is a hard requirement.** The tracked probe
/// ([`crate::provision_guard::TrackedPaths::probe`]) resolves EVERY failure — an
/// unreadable or absent git dir, no `git` binary, any non-zero exit, and a `git`
/// that hangs — to "nothing tracked", i.e. to writing exactly as before, with ONE
/// narrowing: when that failure happens inside a repository (a `.git` at or
/// above the dir), only ABSENT files are written and existing ones are kept
/// (see that module's "UNKNOWN inside a repository" section). A skipped write
/// must never become an aborted spawn, and a failed or slow probe must never
/// become one either. The probe runs ONCE per pass, not once per
/// file, so this costs one process spawn rather than one per command.
pub(crate) fn provision_fleet_commands_into(
    commands_dir: &Path,
    registry: &AgentCommandRegistry,
) -> std::io::Result<ProvisionReport> {
    std::fs::create_dir_all(commands_dir)?;
    let resolved = registry.all();
    // Versioned iff the repo tracks a BUILTIN command this binary would write,
    // never merely "anything under .claude/commands" (provision_guard module
    // doc). Builtins only: they are the roster the skip is confined to, and an
    // account-only command is a path no commit of the repo will ever add.
    let tracked = crate::provision_guard::TrackedPaths::probe(commands_dir).versioning(
        resolved
            .iter()
            .filter(|c| registry.is_builtin(&c.name))
            .map(|c| std::path::PathBuf::from(c.file_name())),
    );
    // The BODIES are the embedded defaults unless an override replaced one; the
    // rung of the account layer itself is the separate `agent_commands_registry`
    // row, which `provision_fleet_commands_for_session` records.
    let mut out = ProvisionReport::new(
        "fleet_commands",
        resolved.len(),
        capability_manifest::Rung::Embedded,
    )
    .with_destination(commands_dir.display().to_string());
    // The user's own files, relative to `commands_dir`.
    let mut kept: Vec<std::path::PathBuf> = Vec::new();
    // What this pass actually wrote, relative to `commands_dir`, so exactly
    // those paths (never a tracked one) are excluded from `git status` below.
    let mut written: Vec<std::path::PathBuf> = Vec::new();
    // MUTANT P6: temporary files are not hidden from git.
    let mut temp_files_hidden = true;
    for command in &resolved {
        let file_name = command.file_name();
        let canonical = command_canonical(&command.name);
        let dst = commands_dir.join(&file_name);
        if let Some(reason) = tracked.skip_reason(&dst, Path::new(&file_name)) {
            info!(
                "fleet_commands: skipping {} — {}; overwriting it could silently \
                 replace the enclosing repo's own content and dirty its tree",
                dst.display(),
                reason.describe()
            );
            out.skip(file_name, reason);
            continue;
        }
        // Git cannot bring an untracked file back, so a file here that this
        // runner did not write, or that was edited after it did, stays. Read
        // first, so that the write can tell whether this is still what was judged.
        let before = std::fs::read(&dst).ok();
        if let Some(reason) = users_own(&dst, &canonical, &command.body) {
            info!(
                "fleet_commands: keeping {} - {}",
                dst.display(),
                reason.describe()
            );
            kept.push(std::path::PathBuf::from(&file_name));
            out.skip(file_name, reason);
            continue;
        }
        // Atomic: text cut short by a crash would read as the user's edit and be
        // kept from then on.
        if !temp_files_hidden {
            crate::provision_exclude::hide_temp_files("fleet_commands", commands_dir, &tracked);
            temp_files_hidden = true;
        }
        let text = with_provenance(
            &canonical,
            &command.body,
            command.source.as_str(),
            command.canonical.as_ref().map(|c| c.short()),
        );
        // A failure is this file's alone, never `?`: the other commands and the
        // exclude update below still follow.
        let refreshed = crate::fleet_agents::refresh_atomically(
            &dst,
            text.as_bytes(),
            None,
            before.as_deref(),
            || true,
        );
        match refreshed {
            Ok(Refreshed::Written) => {
                out.record_written();
                written.push(std::path::PathBuf::from(&file_name));
            }
            // Neither written nor kept: the exclude update reads whose it is now.
            Ok(Refreshed::Changed) => {
                info!(
                    "fleet_commands: keeping {} - {CHANGED_DURING_PASS}",
                    dst.display()
                );
                out.skip(
                    file_name,
                    capability_manifest::SkipReason::OperatorAuthored(
                        CHANGED_DURING_PASS.to_string(),
                    ),
                );
            }
            // MUTANT P5: one failed write ends the pass.
            Err(e) => return Err(e),
        }
    }
    // Keep what this pass wrote out of the checkout's `git status`, so a
    // session cwd that is a git checkout does not read dirty (see
    // `crate::provision_exclude`). Best-effort: never fails the pass. A kept file
    // loses the line an earlier pass wrote for it: it is the user's now, and git
    // must name it as not committed.
    crate::provision_exclude::exclude_written_paths(
        "fleet_commands",
        commands_dir,
        &written,
        &kept,
        &tracked,
        Some(OWNER),
    );
    // Built after the loop rather than at construction so it can carry the
    // count of kept files; a pass that kept none reads as before.
    let mut detail = format!(
        "{} embedded default(s), {} canonical body(ies), {} account override(s)",
        registry.builtin_count(),
        registry.canonical_count(),
        registry.override_count()
    );
    if !kept.is_empty() {
        detail.push_str(&format!(
            "; kept {} file(s) that are the user's own",
            kept.len()
        ));
    }
    out = out.with_detail(detail);
    // Nothing landed at all, so no rung answered for this session — a stated
    // outcome rather than a claim that the embedded floor delivered.
    if out.written == 0 {
        out.set_rung(capability_manifest::Rung::Unresolved);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_commands::CommandSource;
    use crate::provenance::{git_blob_id, provenance_consistent, PROVENANCE_KEY, RUNNER_BUILD};

    #[test]
    fn provisions_every_embedded_command_into_dir() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        let registry = AgentCommandRegistry::new();

        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");
        assert_eq!(
            out.written,
            FLEET_COMMANDS.len(),
            "should provision every embedded command"
        );
        assert!(out.skipped.is_empty(), "nothing here is git-tracked");
        assert!(out.is_complete(), "a full pass must not read as degraded");

        // Every embedded default lands, byte-identically to what
        // `include_str!` embedded.
        for (name, body) in FLEET_COMMANDS {
            let path = commands_dir.join(format!("{name}.md"));
            assert!(path.exists(), "{name}.md should exist");
            let on_disk = std::fs::read_to_string(&path).expect("read command");
            assert!(!on_disk.is_empty(), "{name}.md should be non-empty");
            let (line, stripped) =
                strip_provenance(&on_disk).expect("every written body carries provenance");
            assert_eq!(
                &stripped, body,
                "{name}.md minus its provenance line must be byte-identical to the embedded default"
            );
            assert_eq!(line.source, "builtin");
        }

        // Substrings verified present near the top of each bundled file
        // (the `# Vet Plan` / `# Implement Plan` H1 headings).
        let vet_body = std::fs::read_to_string(commands_dir.join("vet-plan.md")).unwrap();
        let implement_body =
            std::fs::read_to_string(commands_dir.join("implement-plan.md")).unwrap();
        assert!(
            vet_body.contains("Vet Plan"),
            "vet-plan.md should contain 'Vet Plan'"
        );
        assert!(
            implement_body.contains("Implement Plan"),
            "implement-plan.md should contain 'Implement Plan'"
        );
    }

    #[test]
    fn provision_is_idempotent_overwrite() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        let registry = AgentCommandRegistry::new();

        assert_eq!(
            provision_fleet_commands_into(&commands_dir, &registry)
                .unwrap()
                .written,
            FLEET_COMMANDS.len()
        );
        // Second run over the same dir must succeed (overwrite, not error).
        assert_eq!(
            provision_fleet_commands_into(&commands_dir, &registry)
                .unwrap()
                .written,
            FLEET_COMMANDS.len()
        );
    }

    /// An account override must land INSTEAD of the same-named default — one
    /// file per name, carrying the override's body.
    #[test]
    fn override_is_provisioned_in_place_of_the_default() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");

        let (name, default_body) = FLEET_COMMANDS[0];
        let mut registry = AgentCommandRegistry::new();
        registry.set_overrides(
            vec![qontinui_types::agent_commands::AgentCommand {
                id: "id-1".to_string(),
                organization_id: Some("org-1".to_string()),
                created_by_user_id: None,
                name: name.to_string(),
                body: "# my own procedure\n".to_string(),
                checksum: None,
                is_shared: false,
                current_version: 1,
                created_at: "2026-08-04T00:00:00Z".to_string(),
                updated_at: "2026-08-04T00:00:00Z".to_string(),
            }],
            crate::agent_commands::CommandSource::Served,
        );

        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");
        assert_eq!(
            out.written,
            FLEET_COMMANDS.len(),
            "an override replaces a default; it does not add a file"
        );
        let on_disk = std::fs::read_to_string(commands_dir.join(format!("{name}.md"))).unwrap();
        let (_, on_disk) = strip_provenance(&on_disk).expect("provenance line");
        assert_eq!(on_disk, "# my own procedure\n");
        assert_ne!(on_disk, default_body);
    }

    /// A fresh checkout used as a session cwd must not read dirty after a
    /// provisioning pass: every command written gets its own anchored line in
    /// the repo's `info/exclude` (never a blanket `.claude/commands/`), and a
    /// second pass leaves that file byte-identical.
    #[test]
    fn provisioned_commands_do_not_dirty_the_checkout() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        crate::provision_guard::test_support::git_init(tmp.path());

        let registry = AgentCommandRegistry::new();
        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");
        assert_eq!(out.written, FLEET_COMMANDS.len());
        let o = crate::process_helpers::no_window("git")
            .arg("-C")
            .arg(tmp.path())
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .expect("git status");
        assert!(o.status.success());
        assert_eq!(
            String::from_utf8(o.stdout).unwrap(),
            "",
            "nothing reads untracked"
        );

        let exclude = tmp.path().join(".git").join("info").join("exclude");
        let first = std::fs::read_to_string(&exclude).unwrap();
        for (name, _) in FLEET_COMMANDS {
            assert!(
                first
                    .lines()
                    .any(|l| l == format!("/.claude/commands/{name}.md")),
                "{name} has its own line"
            );
        }
        assert!(!first.lines().any(|l| l.trim() == "/.claude/commands/"));
        provision_fleet_commands_into(&commands_dir, &registry).expect("provision again");
        assert_eq!(std::fs::read_to_string(&exclude).unwrap(), first);
    }

    /// A command excluded by one pass whose directory the repository then
    /// starts versioning is HELD BACK (`RootVersioned`) by the next pass, and
    /// that pass drops its stale exclude line — otherwise the line would hide a
    /// file a person later creates at that path. A person's own line outside
    /// the runner's marker block naming the same path is never touched.
    #[test]
    fn a_held_back_command_loses_its_exclude_line() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        crate::provision_guard::test_support::git_init(tmp.path());
        let registry = AgentCommandRegistry::new();
        provision_fleet_commands_into(&commands_dir, &registry).expect("first pass");

        let (vendored, _) = FLEET_COMMANDS[0];
        let (held, _) = FLEET_COMMANDS[1];
        let held_line = format!("/.claude/commands/{held}.md");
        let exclude = tmp.path().join(".git").join("info").join("exclude");
        let first = std::fs::read_to_string(&exclude).unwrap();
        assert!(first.lines().any(|l| l == held_line), "{first}");
        // A person's own line naming the same path, ABOVE the runner's block.
        std::fs::write(&exclude, format!("# mine\n{held_line}\n{first}")).unwrap();

        // The repository starts versioning the commands dir: it stages one
        // builtin, and `held` is not on disk (upstream has not delivered it).
        let git = |args: &[&str]| {
            let ok = crate::process_helpers::no_window("git")
                .arg("-C")
                .arg(tmp.path())
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("run git")
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["add", "-f", &format!(".claude/commands/{vendored}.md")]);
        std::fs::remove_file(commands_dir.join(format!("{held}.md"))).unwrap();

        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("second pass");
        let held_skip = out
            .skipped
            .iter()
            .find(|s| s.unit == format!("{held}.md"))
            .expect("the absent builtin is held back");
        assert_eq!(
            held_skip.reason,
            capability_manifest::SkipReason::RootVersioned
        );

        let text = std::fs::read_to_string(&exclude).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let held_positions: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter(|(_, l)| **l == held_line)
            .map(|(i, _)| i)
            .collect();
        assert_eq!(
            held_positions,
            vec![1],
            "only the person's line survives: {text}"
        );
        assert!(
            !lines
                .iter()
                .any(|l| *l == format!("/.claude/commands/{vendored}.md")),
            "the now-tracked command's line is dropped too: {text}"
        );
        // Every command the second pass still wrote keeps its line, so the
        // prune is not a wipe, and nothing but the staged builtin shows.
        for (name, _) in &FLEET_COMMANDS[2..] {
            assert!(
                lines
                    .iter()
                    .any(|l| *l == format!("/.claude/commands/{name}.md")),
                "{name} keeps its line: {text}"
            );
        }
        let porcelain = |dir: &std::path::Path| {
            let o = crate::process_helpers::no_window("git")
                .arg("-C")
                .arg(dir)
                .args(["status", "--porcelain", "--untracked-files=all"])
                .output()
                .expect("git status");
            String::from_utf8(o.stdout).unwrap()
        };
        assert_eq!(
            porcelain(tmp.path()),
            format!("A  .claude/commands/{vendored}.md\n"),
            "only the staged builtin shows"
        );
        // Remove the person's line: a file they now create at the held path
        // is visible to `git status`, because no runner line hides it.
        std::fs::write(
            &exclude,
            text.replacen(&format!("# mine\n{held_line}\n"), "", 1),
        )
        .unwrap();
        std::fs::write(commands_dir.join(format!("{held}.md")), b"mine\n").unwrap();
        let o = crate::process_helpers::no_window("git")
            .arg("-C")
            .arg(tmp.path())
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .expect("git status");
        let status = String::from_utf8(o.stdout).unwrap();
        assert!(
            status.contains(&format!("?? .claude/commands/{held}.md")),
            "{status}"
        );
    }

    /// A destination that is TRACKED by the enclosing git repository must be
    /// left alone. `qontinui-claude-config` and `qontinui-dev-notes` both track
    /// exactly `.claude/commands/vet-plan.md` and `implement-plan.md`; spawning
    /// a session with either as its cwd used to replace the repo's own content
    /// with this binary's embedded copy and leave the tree dirty.
    #[test]
    fn a_git_tracked_destination_is_skipped_not_clobbered() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        // One command file is the repo's own, tracked content.
        let (tracked_name, _) = FLEET_COMMANDS[0];
        let tracked = commands_dir.join(format!("{tracked_name}.md"));
        std::fs::write(&tracked, b"# the repo's own body\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &tracked);

        let registry = AgentCommandRegistry::new();
        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");

        // The REASON is the deliverable: a bare count is the same unreadable
        // signal the `warn!` this report replaces already was.
        let tracked_skip = out
            .skipped
            .iter()
            .find(|s| s.unit == format!("{tracked_name}.md"))
            .expect("the tracked file is skipped");
        assert_eq!(
            tracked_skip.reason,
            crate::capability_manifest::SkipReason::GitTracked
        );
        assert!(out.is_degraded(), "a skipped unit means the pass degraded");
        // The repo now VERSIONS `.claude/commands`, so every OTHER command is
        // absent and untracked there and is not created (plan
        // 2026-11-09-a-provisioned-copy-of-an-upstream-added-file-wedges-the-served-checkout-fast-forward
        // Phase 2) — see `an_upstream_added_command_is_not_created_in_a_root_versioned_checkout`.
        assert_eq!(out.skipped.len(), FLEET_COMMANDS.len());
        assert_eq!(out.written, 0);
        assert_eq!(
            std::fs::read_to_string(&tracked).unwrap(),
            "# the repo's own body\n",
            "a tracked destination must keep the repo's content, not the embedded copy"
        );
    }

    /// Entering where a spawn enters: inside a repository whose git cannot be
    /// asked (a linked-worktree `.git` FILE pointing at a gitdir that does not
    /// exist), an EXISTING command file is kept with
    /// [`SkipReason::ProbeUnknownInRepo`] and every absent one is still written.
    /// Before plan `2026-10-04-shared-checkouts-pull-deterministically` Phase 2
    /// the failed probe read "nothing tracked" and the existing file was
    /// overwritten.
    ///
    /// [`SkipReason::ProbeUnknownInRepo`]: crate::capability_manifest::SkipReason::ProbeUnknownInRepo
    #[test]
    fn an_unanswered_probe_inside_a_repo_keeps_existing_commands() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::assert_not_in_any_repo(tmp.path());
        std::fs::write(
            tmp.path().join(".git"),
            b"gitdir: /nonexistent/qontinui-fleet-commands-test\n",
        )
        .unwrap();
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();

        let (existing_name, _) = FLEET_COMMANDS[0];
        let existing = commands_dir.join(format!("{existing_name}.md"));
        std::fs::write(&existing, b"# a body git could not vouch for\n").unwrap();

        let registry = AgentCommandRegistry::new();
        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");

        assert_eq!(out.skipped.len(), 1, "only the existing file is kept");
        assert_eq!(
            out.skipped[0].reason,
            crate::capability_manifest::SkipReason::ProbeUnknownInRepo
        );
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "# a body git could not vouch for\n",
            "an existing file must not be overwritten when git could not be asked"
        );
        assert_eq!(
            out.written,
            FLEET_COMMANDS.len() - 1,
            "every absent command is still written"
        );
    }

    /// Plan `2026-11-09-a-provisioned-copy-of-an-upstream-added-file-wedges-the-served-checkout-fast-forward`
    /// Phase 2, entering where a session spawn enters: a STALE claude-config
    /// checkout tracks every bundled command but one, which upstream added
    /// after this checkout's HEAD. Writing that one as an untracked file is what
    /// wedged the checkout's `git merge --ff-only` (git refuses an untracked file
    /// at an incoming path even when its bytes are identical), so it must not
    /// be created; a command the checkout tracks but the user deleted is still
    /// written, as before.
    #[test]
    fn an_upstream_added_command_is_not_created_in_a_root_versioned_checkout() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        assert!(FLEET_COMMANDS.len() >= 3, "fixture needs three commands");
        let (added, _) = FLEET_COMMANDS[0];
        let (deleted, deleted_body) = FLEET_COMMANDS[1];
        for (name, _) in &FLEET_COMMANDS[1..] {
            let dst = commands_dir.join(format!("{name}.md"));
            std::fs::write(&dst, format!("# repo body for {name}\n")).unwrap();
            crate::provision_guard::test_support::git_add(tmp.path(), &dst);
        }
        std::fs::remove_file(commands_dir.join(format!("{deleted}.md"))).unwrap();

        let out = provision_fleet_commands_into(&commands_dir, &AgentCommandRegistry::new())
            .expect("provision");

        assert!(
            !commands_dir.join(format!("{added}.md")).exists(),
            "an upstream-added command must not be created in a checkout that versions the tree"
        );
        assert!(
            out.skipped.iter().any(|s| s.unit == format!("{added}.md")
                && s.reason == crate::capability_manifest::SkipReason::RootVersioned),
            "the skip is recorded as root_versioned, got {:?}",
            out.skipped
        );
        assert_eq!(
            strip_provenance(
                &std::fs::read_to_string(commands_dir.join(format!("{deleted}.md"))).unwrap()
            )
            .expect("provenance line")
            .1,
            deleted_body,
            "a tracked-but-deleted command is still written"
        );
        assert_eq!(out.written, 1, "only the tracked-but-deleted one");
    }

    /// The root-versioned skip is confined to BUILTIN commands: an account
    /// command with no embedded counterpart is a path no commit of the repo
    /// will ever add, so it is still written in a checkout that versions the
    /// tree — while an absent builtin there is not.
    #[test]
    fn an_account_only_command_is_still_written_in_a_root_versioned_checkout() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        let (tracked_name, _) = FLEET_COMMANDS[0];
        let (absent_builtin, _) = FLEET_COMMANDS[1];
        let dst = commands_dir.join(format!("{tracked_name}.md"));
        std::fs::write(&dst, b"# the repo's own body\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &dst);

        let novel = "account-only-procedure";
        assert!(FLEET_COMMANDS.iter().all(|(n, _)| *n != novel));
        let mut registry = AgentCommandRegistry::new();
        registry.set_overrides(
            vec![qontinui_types::agent_commands::AgentCommand {
                id: "id-1".to_string(),
                organization_id: Some("org-1".to_string()),
                created_by_user_id: None,
                name: novel.to_string(),
                body: "# my own procedure\n".to_string(),
                checksum: None,
                is_shared: false,
                current_version: 1,
                created_at: "2026-11-09T00:00:00Z".to_string(),
                updated_at: "2026-11-09T00:00:00Z".to_string(),
            }],
            crate::agent_commands::CommandSource::Served,
        );

        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");

        assert_eq!(
            strip_provenance(
                &std::fs::read_to_string(commands_dir.join(format!("{novel}.md")))
                    .expect("the account-only command is written")
            )
            .expect("provenance line")
            .1,
            "# my own procedure\n"
        );
        assert!(
            !commands_dir.join(format!("{absent_builtin}.md")).exists(),
            "an absent builtin is still withheld in a versioned checkout"
        );
        assert!(
            !out.skipped.iter().any(|s| s.unit == format!("{novel}.md")),
            "the account-only command is not skipped, got {:?}",
            out.skipped
        );
    }

    /// A repository that tracks only a command of its OWN under
    /// `.claude/commands` does not version the bundle: every bundled command is
    /// still written.
    #[test]
    fn a_repo_tracking_only_its_own_command_still_gets_every_bundled_one() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());
        let own = commands_dir.join("repo-local-only-command.md");
        std::fs::write(&own, b"# mine\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &own);

        let out = provision_fleet_commands_into(&commands_dir, &AgentCommandRegistry::new())
            .expect("provision");

        assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        assert_eq!(out.written, FLEET_COMMANDS.len());
    }

    /// The blast radius the module doc names: a checkout that tracks EVERY
    /// bundled command provisions zero of them. `qontinui-claude-config` is
    /// exactly that repo (measured 2026-08-30: it tracks all seven), so this is
    /// the shipped behaviour there, not a corner case — and it is the one the
    /// single-file test above cannot show.
    #[test]
    fn a_checkout_tracking_every_command_provisions_none_of_them() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        for (name, _) in FLEET_COMMANDS {
            let dst = commands_dir.join(format!("{name}.md"));
            std::fs::write(&dst, format!("# repo body for {name}\n")).unwrap();
            crate::provision_guard::test_support::git_add(tmp.path(), &dst);
        }

        let registry = AgentCommandRegistry::new();
        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");

        assert_eq!(out.written, 0, "every destination is tracked");
        assert_eq!(out.skipped.len(), FLEET_COMMANDS.len());
        assert!(
            out.skipped
                .iter()
                .all(|s| s.reason == crate::capability_manifest::SkipReason::GitTracked),
            "every skip must carry the reason it was skipped for"
        );
        // Nothing landed, so no rung answered — stated, not assumed.
        assert_eq!(out.rung, crate::capability_manifest::Rung::Unresolved);
        for (name, _) in FLEET_COMMANDS {
            assert_eq!(
                std::fs::read_to_string(commands_dir.join(format!("{name}.md"))).unwrap(),
                format!("# repo body for {name}\n")
            );
        }
    }

    /// A tracked destination outranks an ACCOUNT OVERRIDE too. The override
    /// layer resolves first (`fresh fetch -> disk cache -> embedded default`),
    /// and this guard then skips whatever won — so in a tracked checkout the
    /// override is inert. That follows from the rule (an override written over
    /// tracked content dirties the tree exactly as a default would), but nothing
    /// in the log line says "an override lost", so it is pinned here.
    #[test]
    fn a_tracked_destination_outranks_an_account_override() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        let (name, _) = FLEET_COMMANDS[0];
        let dst = commands_dir.join(format!("{name}.md"));
        std::fs::write(&dst, b"# the repo's own body\n").unwrap();
        crate::provision_guard::test_support::git_add(tmp.path(), &dst);

        let mut registry = AgentCommandRegistry::new();
        registry.set_overrides(
            vec![qontinui_types::agent_commands::AgentCommand {
                id: "id-1".to_string(),
                organization_id: Some("org-1".to_string()),
                created_by_user_id: None,
                name: name.to_string(),
                body: "# my own procedure\n".to_string(),
                checksum: None,
                is_shared: false,
                current_version: 1,
                created_at: "2026-08-04T00:00:00Z".to_string(),
                updated_at: "2026-08-04T00:00:00Z".to_string(),
            }],
            crate::agent_commands::CommandSource::Served,
        );

        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");

        assert!(
            out.skipped.iter().any(|s| s.unit == format!("{name}.md")
                && s.reason == crate::capability_manifest::SkipReason::GitTracked),
            "the overridden command is skipped as tracked, got {:?}",
            out.skipped
        );
        assert_eq!(
            std::fs::read_to_string(&dst).unwrap(),
            "# the repo's own body\n",
            "the override must not be written over tracked content either"
        );
    }

    /// The untracked arm: same repo, same directory, but the file is not in the
    /// index — so the pre-existing overwrite behaviour is unchanged. This is the
    /// arm that keeps a fresh agent worktree (nothing tracked under `.claude/`)
    /// fully provisioned.
    #[test]
    fn an_untracked_destination_inside_a_repo_is_still_written() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        crate::provision_guard::test_support::git_init(tmp.path());

        let (name, body) = FLEET_COMMANDS[0];
        let dst = commands_dir.join(format!("{name}.md"));
        std::fs::write(&dst, b"stale, untracked\n").unwrap();
        // Deliberately NOT `git add`ed.

        let registry = AgentCommandRegistry::new();
        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");

        assert!(
            out.skipped.is_empty(),
            "nothing is tracked, so nothing is skipped"
        );
        assert_eq!(out.written, FLEET_COMMANDS.len());
        assert_eq!(
            &strip_provenance(&std::fs::read_to_string(&dst).unwrap())
                .expect("provenance line")
                .1,
            body,
            "an untracked destination is overwritten exactly as before"
        );
    }

    /// A provisioned command file, read back.
    fn provision_one(registry: &AgentCommandRegistry, name: &str) -> String {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        provision_fleet_commands_into(&commands_dir, registry).expect("provision");
        std::fs::read_to_string(commands_dir.join(format!("{name}.md"))).expect("read command")
    }

    fn embedded(name: &str) -> &'static str {
        FLEET_COMMANDS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, b)| *b)
            .unwrap_or_else(|| panic!("{name} is not bundled"))
    }

    fn override_registry(name: &str, body: &str, source: CommandSource) -> AgentCommandRegistry {
        let mut registry = AgentCommandRegistry::new();
        registry.set_overrides(
            vec![qontinui_types::agent_commands::AgentCommand {
                id: "id-1".to_string(),
                organization_id: Some("org-1".to_string()),
                created_by_user_id: None,
                name: name.to_string(),
                body: body.to_string(),
                checksum: None,
                is_shared: false,
                current_version: 1,
                created_at: "2026-08-04T00:00:00Z".to_string(),
                updated_at: "2026-08-04T00:00:00Z".to_string(),
            }],
            source,
        );
        registry
    }

    /// A body with no frontmatter gets a NEW block whose only line is the
    /// provenance key, and everything after the block is the body unchanged.
    #[test]
    fn a_plain_body_gets_a_new_frontmatter_block_holding_only_the_key() {
        let original = embedded("vet-plan");
        assert!(
            !original.starts_with("---"),
            "fixture must be frontmatter-free"
        );
        let on_disk = provision_one(&AgentCommandRegistry::new(), "vet-plan");

        let lines: Vec<&str> = on_disk.splitn(4, '\n').collect();
        assert_eq!(lines[0], "---");
        assert!(
            lines[1].starts_with(&format!("{PROVENANCE_KEY} source=builtin ")),
            "line 2 must be the provenance key, got {:?}",
            lines[1]
        );
        assert!(lines[1].contains("canonical=qontinui-claude-config:.claude/commands/vet-plan.md "));
        assert!(lines[1].ends_with(&format!(" runner_build={RUNNER_BUILD}")));
        assert_eq!(lines[2], "---");
        assert_eq!(
            lines[3], original,
            "the rest of the file is the body, unchanged"
        );
    }

    /// A body that already opens frontmatter keeps it parseable: `---` still at
    /// line 1, the key first inside the block, every original key after it and
    /// the closing `---` intact.
    #[test]
    fn a_frontmatter_body_keeps_its_keys_with_the_provenance_line_first() {
        let original = embedded("policy");
        assert!(
            original.starts_with("---\n"),
            "fixture must open frontmatter"
        );
        let on_disk = provision_one(&AgentCommandRegistry::new(), "policy");

        let mut lines = on_disk.lines();
        assert_eq!(lines.next(), Some("---"));
        assert!(lines.next().unwrap().starts_with(PROVENANCE_KEY));
        // Everything from the original's line 2 onward follows verbatim.
        let original_tail = original.split_once('\n').unwrap().1;
        let written_tail = on_disk
            .split_once('\n')
            .unwrap()
            .1
            .split_once('\n')
            .unwrap()
            .1;
        assert_eq!(written_tail, original_tail);
        // The original block's keys are still inside one frontmatter block.
        let block: Vec<&str> = on_disk
            .lines()
            .skip(1)
            .take_while(|l| *l != "---")
            .collect();
        assert!(block.iter().any(|l| l.starts_with("description:")));
        assert_eq!(
            on_disk.lines().filter(|l| *l == "---").count(),
            original.lines().filter(|l| *l == "---").count(),
            "no fence added or lost"
        );
    }

    /// `blob` is the git blob id of the body WITHOUT the key — for a builtin,
    /// the `git hash-object` of the vendored file itself.
    #[test]
    fn the_recorded_blob_is_the_git_blob_id_of_the_original_body() {
        for name in ["vet-plan", "policy"] {
            let on_disk = provision_one(&AgentCommandRegistry::new(), name);
            let (line, _) = strip_provenance(&on_disk).expect("provenance line");
            let expected =
                git2::Oid::hash_object(git2::ObjectType::Blob, embedded(name).as_bytes())
                    .unwrap()
                    .to_string();
            assert_eq!(line.blob, expected);
            assert_eq!(line.blob.len(), 40);
            assert!(line
                .blob
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            // The vendored file on disk, read independently of `include_str!`.
            let vendored = std::fs::read(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("src")
                    .join("fleet_commands")
                    .join(format!("{name}.md")),
            )
            .expect("read vendored file");
            assert_eq!(line.blob, git_blob_id(&vendored));
        }
    }

    /// `strip_provenance` is the exact inverse of `with_provenance` for every
    /// shape — including CRLF frontmatter and the empty-block edge case whose
    /// insertion would be ambiguous.
    #[test]
    fn strip_provenance_round_trips_every_shape() {
        let mut shapes: Vec<String> = vec![
            "# plain\nbody\n".to_string(),
            "---\ndescription: x\n---\n# body\n".to_string(),
            "---\r\ndescription: x\r\nname: y\r\n---\r\n# body\r\n".to_string(),
            "---\n---\n# empty block\n".to_string(),
            "---\r\n---\r\n# empty CRLF block\n".to_string(),
            "---\n".to_string(),
            "---".to_string(),
            String::new(),
            "no trailing newline".to_string(),
        ];
        shapes.extend(FLEET_COMMANDS.iter().map(|(_, b)| b.to_string()));
        for body in &shapes {
            for source in [
                CommandSource::Builtin,
                CommandSource::Served,
                CommandSource::DiskCache,
            ] {
                let written = with_provenance(&command_canonical("x"), body, source.as_str(), None);
                assert!(
                    written.starts_with("---"),
                    "frontmatter must start at line 1"
                );
                let (line, stripped) = strip_provenance(&written)
                    .unwrap_or_else(|| panic!("no provenance found in {written:?}"));
                assert_eq!(&stripped, body, "round trip of {body:?}");
                assert_eq!(line.source, source.as_str());
                assert_eq!(provenance_consistent(&written), Ok(line));
            }
        }
        // CRLF frontmatter keeps its own line endings on the inserted line.
        let crlf = with_provenance(
            &command_canonical("x"),
            "---\r\na: 1\r\n---\r\n",
            "builtin",
            None,
        );
        assert!(crlf
            .split_once("\r\n")
            .unwrap()
            .1
            .starts_with(PROVENANCE_KEY));
        assert!(!crlf.contains("\n---\n"), "no LF-only fence introduced");
        // A file with no provenance line is not mistaken for one.
        assert_eq!(strip_provenance("---\ndescription: x\n---\n"), None);
        assert_eq!(strip_provenance("# plain\n"), None);
    }

    /// The honest negative, detectable inside ONE file: change a single byte of
    /// a provisioned body and the recorded blob no longer matches.
    #[test]
    fn a_tampered_body_is_detected_from_the_file_alone() {
        for name in ["vet-plan", "policy"] {
            let on_disk = provision_one(&AgentCommandRegistry::new(), name);
            assert!(
                provenance_consistent(&on_disk).is_ok(),
                "untampered is consistent"
            );

            // Flip one byte of the body, well past the frontmatter.
            let mut bytes = on_disk.clone().into_bytes();
            let i = bytes
                .iter()
                .rposition(|b| b.is_ascii_alphanumeric())
                .expect("body has an ascii letter");
            bytes[i] = if bytes[i] == b'x' { b'y' } else { b'x' };
            let tampered = String::from_utf8(bytes).expect("ascii flip stays utf-8");
            match provenance_consistent(&tampered) {
                Err(ProvenanceError::BlobMismatch { recorded, actual }) => {
                    assert_ne!(recorded, actual)
                }
                other => panic!("{name}: a one-byte tamper must be a mismatch, got {other:?}"),
            }
        }
        assert_eq!(
            provenance_consistent("# no provenance\n"),
            Err(ProvenanceError::Missing)
        );
    }

    /// A canonical body is written with `source=canonical` and the 12-hex
    /// `canonical_sha` of the `qontinui-claude-config` commit it was read at,
    /// and the file stays self-consistent.
    #[test]
    fn a_canonical_body_is_stamped_with_its_snapshot() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let (name, _) = FLEET_COMMANDS[0];
        let path = format!(".claude/commands/{name}.md");
        let url = crate::canonical_corpus::test_support::remote_with(
            tmp.path(),
            &[(&path, "# canonical body\n")],
        );
        let mirror = crate::canonical_corpus::test_support::mirror(tmp.path(), &url);
        let snapshot = mirror.refresh().expect("refresh");
        let canonical = mirror.load(&snapshot, &[name], &[]).expect("load").commands;
        let (registry, _) = crate::agent_commands::resolve_with(
            crate::agent_commands::FetchOutcome::NoAccount,
            None,
            Some(&canonical),
        );
        let on_disk = provision_one(&registry, name);
        let line = provenance_consistent(&on_disk).expect("self-consistent");
        assert_eq!(line.source, "canonical");
        assert_eq!(line.canonical_sha.as_deref(), Some(snapshot.short()));
        assert_eq!(line.canonical, command_canonical(name));
        assert_eq!(strip_provenance(&on_disk).unwrap().1, "# canonical body\n");
        // A command the canonical rung did not supply carries no canonical_sha.
        let (other, _) = FLEET_COMMANDS[1];
        let other_line = provenance_consistent(&provision_one(&registry, other)).unwrap();
        assert_eq!(other_line.source, "builtin");
        assert_eq!(other_line.canonical_sha, None);
    }

    /// `source=` names the layer that actually supplied the body.
    #[test]
    fn an_override_is_stamped_with_its_own_source() {
        let (name, _) = FLEET_COMMANDS[0];
        for source in [CommandSource::Served, CommandSource::DiskCache] {
            let registry = override_registry(name, "# my own procedure\n", source);
            let on_disk = provision_one(&registry, name);
            let (line, body) = strip_provenance(&on_disk).expect("provenance line");
            assert_eq!(line.source, source.as_str());
            assert_eq!(body, "# my own procedure\n");
            assert_eq!(line.blob, git_blob_id(b"# my own procedure\n"));
            assert_eq!(
                line.canonical,
                format!("qontinui-claude-config:.claude/commands/{name}.md")
            );
            // Commands the override did not touch still say builtin.
            let (other, _) = FLEET_COMMANDS[1];
            let (other_line, _) = strip_provenance(&provision_one(&registry, other)).unwrap();
            assert_eq!(other_line.source, "builtin");
        }
    }

    /// The gate-registration mechanics every bundled command that teaches
    /// registration must carry, as `(token, why it is load-bearing)`.
    ///
    /// These reached the bundle late (2026-08-08) and only after a lint in a
    /// DIFFERENT repository — `qontinui-claude-config`'s
    /// `lint-command-frontmatter.py` check #15b — was pointed at this tree by
    /// hand. That guard cannot hold the line here: it needs a
    /// `qontinui-claude-config` checkout to exist and be current, and no job in
    /// this repo's CI runs it. Since these bodies are what actually ship (see
    /// the module doc), the invariant is asserted where the files live.
    const GATE_REGISTRATION_MECHANICS: &[(&str, &str)] = &[
        (
            "gate_class",
            "decides WHO MAY CLEAR the gate (coord's per-tenant `gate_clearance` \
             matrix); a copy that omits it teaches sessions to register \
             unclassified gates, which is how the matrix stayed dark fleet-wide",
        ),
        (
            "initial_verdict_reason",
            "how a session tells a REGISTERED-BUT-NOT-USABLE gate from a usable \
             one; without it a returned `gate_id` reads as sufficient and an \
             unevaluable gate rots `open` with nothing escalating on it",
        ),
    ];

    /// A destination this provisioner wrote and NOBODY touched classifies as
    /// pristine, so the ordinary re-provision says nothing.
    #[test]
    fn a_reprovisioned_untouched_destination_classifies_as_pristine() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        let registry = AgentCommandRegistry::new();
        provision_fleet_commands_into(&commands_dir, &registry).expect("first pass");

        let (name, _) = FLEET_COMMANDS[0];
        let dst = commands_dir.join(format!("{name}.md"));
        assert!(matches!(
            classify_existing(&dst),
            Some(Existing::Pristine { .. })
        ));

        // And the second pass reports no clobbered edits.
        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("second pass");
        assert_eq!(out.written, FLEET_COMMANDS.len());
        assert!(
            !out.detail.unwrap_or_default().contains("kept"),
            "an untouched re-provision must not claim it kept a file"
        );
    }

    /// A provisioned file someone EDITED is theirs from then on: the next pass
    /// keeps it, names it, and counts it.
    #[test]
    fn a_hand_edited_destination_is_kept_and_reported() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        let registry = AgentCommandRegistry::new();
        provision_fleet_commands_into(&commands_dir, &registry).expect("first pass");

        let (name, _) = FLEET_COMMANDS[0];
        let dst = commands_dir.join(format!("{name}.md"));
        let written = std::fs::read_to_string(&dst).expect("read provisioned");
        let (line, _) = strip_provenance(&written).expect("provenance line");
        std::fs::write(&dst, format!("{written}\nhand-written addition\n")).expect("edit it");

        match classify_existing(&dst) {
            Some(Existing::Edited(e)) => {
                // The recorded blob is the one the file's own line carries, and
                // the actual differs precisely because it was edited.
                assert_eq!(e.recorded, line.blob);
                assert_ne!(e.actual, e.recorded);
                assert_eq!(e.source, "builtin");
                assert_eq!(e.runner_build, line.runner_build);
                assert_eq!(
                    e.canonical,
                    format!("qontinui-claude-config:.claude/commands/{name}.md"),
                    "the reason must point at the canonical file, not the vendored copy"
                );
            }
            other => panic!("an edited file must classify as Edited, got {other:?}"),
        }

        let edited = std::fs::read_to_string(&dst).expect("read the edit");
        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("second pass");
        assert_eq!(out.written, FLEET_COMMANDS.len() - 1);
        assert_eq!(std::fs::read_to_string(&dst).expect("read again"), edited);
        assert!(
            out.detail
                .as_deref()
                .unwrap_or_default()
                .contains("kept 1 file(s)"),
            "the report must count the kept file, got {:?}",
            out.detail
        );
    }

    /// Somebody's own command with a name this runner also ships is kept.
    #[test]
    fn a_users_own_command_is_never_overwritten() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).expect("mkdir");
        let dst = commands_dir.join(format!("{}.md", FLEET_COMMANDS[0].0));
        std::fs::write(&dst, "My own command.\n").expect("write mine");

        let out = provision_fleet_commands_into(&commands_dir, &AgentCommandRegistry::new())
            .expect("provision");
        assert_eq!(out.written, FLEET_COMMANDS.len() - 1);
        assert_eq!(
            std::fs::read_to_string(&dst).expect("read mine"),
            "My own command.\n"
        );
    }

    /// A command is replaced by a rename, so a crash leaves the old text or the
    /// new one and never a part of it, which would read as the user's edit. A hard
    /// link shows which it was: written in place, the other name would change too.
    /// The temporary file a crash leaves is no `*.md`, and git does not list it.
    #[test]
    fn a_command_is_replaced_whole_and_a_leftover_temp_file_is_hidden() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        let dst = commands_dir.join("fix.md");
        let old = with_provenance(
            &command_canonical("fix"),
            "An older text.\n",
            "builtin",
            None,
        );
        std::fs::write(&dst, &old).unwrap();
        let other_name = tmp.path().join(".git").join("other-name");
        std::fs::hard_link(&dst, &other_name).unwrap();
        // Left by a pass that crashed before its rename.
        let (_, leftover) = crate::fleet_agents::temp_file_beside(&dst)
            .unwrap()
            .keep()
            .unwrap();

        let out = provision_fleet_commands_into(&commands_dir, &AgentCommandRegistry::new())
            .expect("provision");

        assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        assert_ne!(std::fs::read_to_string(&dst).unwrap(), old);
        assert_eq!(std::fs::read_to_string(&other_name).unwrap(), old);
        assert!(leftover.exists());
        assert_ne!(leftover.extension(), Some("md".as_ref()));
        assert_eq!(
            crate::provision_exclude::test_support::porcelain(tmp.path()),
            ""
        );
    }

    /// A file that carries no provenance line at all — a pre-provenance runner
    /// build, or something that is not this provisioner — is `Unstamped`, not
    /// mistaken for an edit.
    #[test]
    fn an_unstamped_destination_is_not_reported_as_an_edit() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).expect("mkdir");

        let (name, body) = FLEET_COMMANDS[0];
        let dst = commands_dir.join(format!("{name}.md"));
        std::fs::write(&dst, body).expect("write an unstamped body");
        assert_eq!(classify_existing(&dst), Some(Existing::Unstamped));

        let registry = AgentCommandRegistry::new();
        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("provision");
        assert_eq!(
            out.written,
            FLEET_COMMANDS.len(),
            "an unmarked file that already reads as the shipped text may be written"
        );
        assert!(matches!(
            classify_existing(&dst),
            Some(Existing::Pristine { .. })
        ));
    }

    /// One command that cannot be written costs the session that command, not the
    /// ones after it, and the exclude update still runs: what was written is
    /// hidden and a kept file shows.
    #[test]
    fn a_failed_write_is_recorded_and_the_pass_goes_on() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let commands_dir = tmp.path().join(".claude").join("commands");
        let registry = AgentCommandRegistry::new();
        provision_fleet_commands_into(&commands_dir, &registry).expect("first pass");
        std::fs::write(commands_dir.join("fix.md"), "My own fix.\n").expect("write mine");
        // The first command this pass comes to, so every other one is after it.
        let first = registry.all()[0].file_name();
        assert_ne!(first, "fix.md");
        std::fs::remove_file(commands_dir.join(&first)).unwrap();
        std::fs::remove_file(commands_dir.join("policy.md")).unwrap();

        let failing: &'static str = Box::leak(first.clone().into_boxed_str());
        let out = crate::fleet_agents::test_support::failing_writes(failing, || {
            provision_fleet_commands_into(&commands_dir, &registry).expect("the pass goes on")
        });

        let skip = out.skipped.iter().find(|s| s.unit == first).expect("a row");
        assert!(matches!(
            &skip.reason,
            capability_manifest::SkipReason::WriteFailed(why) if why.contains("injected")
        ));
        assert!(!commands_dir.join(&first).exists());
        assert!(commands_dir.join("policy.md").exists());
        assert_eq!(out.written, FLEET_COMMANDS.len() - 2);
        assert_eq!(git_status(tmp.path()), "?? .claude/commands/fix.md\n");
    }

    /// One of the runner's own files under another command's name is the user's
    /// choice, although its mark is intact.
    #[test]
    fn a_shipped_command_copied_over_another_name_is_kept() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        let registry = AgentCommandRegistry::new();
        provision_fleet_commands_into(&commands_dir, &registry).expect("first pass");
        let fix = std::fs::read(commands_dir.join("fix.md")).unwrap();
        std::fs::write(commands_dir.join("audit.md"), &fix).unwrap();

        let out = provision_fleet_commands_into(&commands_dir, &registry).expect("second pass");

        assert_eq!(std::fs::read(commands_dir.join("audit.md")).unwrap(), fix);
        assert_eq!(out.skipped.len(), 1, "got {:?}", out.skipped);
        assert_eq!(out.skipped[0].unit, "audit.md");
        assert!(matches!(
            &out.skipped[0].reason,
            capability_manifest::SkipReason::OperatorAuthored(why) if why.contains("commands/fix.md")
        ));
    }

    /// A command whose LF became CRLF is still the runner's and follows the next
    /// version.
    #[test]
    fn a_command_with_other_line_ends_is_refreshed() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        let old = with_provenance(
            &command_canonical("fix"),
            "An older text.\n",
            "builtin",
            None,
        );
        let dst = commands_dir.join("fix.md");
        std::fs::write(&dst, old.replace('\n', "\r\n")).unwrap();

        let out = provision_fleet_commands_into(&commands_dir, &AgentCommandRegistry::new())
            .expect("provision");

        assert!(out.skipped.is_empty(), "got {:?}", out.skipped);
        assert!(!std::fs::read_to_string(&dst).unwrap().contains("older"));
    }

    /// What the user saves while the pass is running stays, over an old file and
    /// where there was none, and git shows it.
    #[test]
    fn a_command_saved_during_the_pass_is_kept() {
        for there_before in [true, false] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            crate::provision_guard::test_support::git_init(tmp.path());
            let commands_dir = tmp.path().join(".claude").join("commands");
            std::fs::create_dir_all(&commands_dir).unwrap();
            let dst = commands_dir.join("fix.md");
            if there_before {
                let canonical = command_canonical("fix");
                let old = with_provenance(&canonical, "An older text.\n", "builtin", None);
                std::fs::write(&dst, old).unwrap();
            }
            let out = crate::fleet_agents::test_support::before_each_rename(
                |dst| {
                    if dst.ends_with("fix.md") {
                        std::fs::write(dst, "My own fix.\n")?;
                    }
                    Ok(())
                },
                || provision_fleet_commands_into(&commands_dir, &AgentCommandRegistry::new()),
            )
            .expect("provision");

            assert_eq!(std::fs::read_to_string(&dst).unwrap(), "My own fix.\n");
            assert_eq!(out.skipped.len(), 1, "got {:?}", out.skipped);
            assert!(matches!(
                &out.skipped[0].reason,
                capability_manifest::SkipReason::OperatorAuthored(why) if why == CHANGED_DURING_PASS
            ));
            assert_eq!(git_status(tmp.path()), "?? .claude/commands/fix.md\n");
        }
    }

    /// A command that is no longer bundled gets no pass of its own, so the exclude
    /// update looks at its mark: untouched it stays hidden, edited or replaced it
    /// shows. The block is one an older version left, without an end, so a line in
    /// it may be a person's: that one stays, for their own command and its name.
    #[test]
    fn an_edited_command_that_is_no_longer_bundled_shows_in_git_status() {
        let canonical = command_canonical("scout");
        let old = with_provenance(&canonical, "Once shipped.\n", "builtin", None);
        for (now, status) in [
            (old.clone(), ""),
            (format!("{old}mine\n"), "?? .claude/commands/scout.md\n"),
            ("No mark.\n".to_string(), "?? .claude/commands/scout.md\n"),
        ] {
            let tmp = tempfile::tempdir().expect("create tempdir");
            crate::provision_guard::test_support::git_init(tmp.path());
            let commands_dir = tmp.path().join(".claude").join("commands");
            std::fs::create_dir_all(&commands_dir).unwrap();
            std::fs::write(commands_dir.join("scout.md"), &now).unwrap();
            std::fs::write(commands_dir.join("private.md"), "A person's.\n").unwrap();
            let info = tmp.path().join(".git").join("info");
            std::fs::create_dir_all(&info).unwrap();
            let block = format!(
                "{}\n/.claude/commands/scout.md\n/.claude/commands/private.md\n",
                crate::provision_exclude::PROVISIONED_EXCLUDE_MARKER
            );
            std::fs::write(info.join("exclude"), block).unwrap();

            for _ in 0..2 {
                provision_fleet_commands_into(&commands_dir, &AgentCommandRegistry::new())
                    .expect("a pass");
                assert_eq!(git_status(tmp.path()), status, "{now}");
            }
        }
    }

    /// A retired name is none that is still bundled.
    #[test]
    fn no_retired_command_is_bundled() {
        for (name, _) in FLEET_COMMANDS {
            assert!(!RETIRED_COMMANDS.contains(name), "{name}");
        }
    }

    /// The same bytes as the copy this pass wrote are the runner's without a look
    /// at the mark: that is what makes the look at other worktrees cheap.
    #[test]
    fn a_command_equal_to_the_one_just_written_is_ours() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let [here, there] = ["here", "there"].map(|d| tmp.path().join(d));
        for dir in [&here, &there] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("x.md"), "no mark\n").unwrap();
        }
        let x = Path::new("x.md");
        assert!(!is_ours(&there, x, None));
        assert!(is_ours(&there, x, Some(&here)));
        std::fs::write(there.join("x.md"), "no marK\n").unwrap();
        assert!(!is_ours(&there, x, Some(&here)));
    }

    /// Linked worktrees share one exclude file. A command the user changed in one
    /// of them stays visible there whichever worktree a session starts in next,
    /// and once it is gone the line comes back.
    #[test]
    fn a_command_kept_in_another_worktree_stays_visible_there() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let (main, linked) = crate::provision_exclude::test_support::linked_worktree(tmp.path());
        let registry = AgentCommandRegistry::new();
        let pass = |worktree: &Path| {
            let commands_dir = worktree.join(".claude").join("commands");
            provision_fleet_commands_into(&commands_dir, &registry).expect("a pass");
        };
        pass(&main);
        pass(&linked);
        assert_eq!(git_status(&main) + &git_status(&linked), "");

        let mine = main.join(".claude").join("commands").join("fix.md");
        std::fs::write(&mine, "My own fix.\n").unwrap();
        // The linked worktree's pass alone takes the line away, and main's pass
        // and another one there leave it so.
        for worktree in [&linked, &main, &linked] {
            pass(worktree);
            assert_eq!(git_status(&main), "?? .claude/commands/fix.md\n");
        }
        std::fs::remove_file(&mine).unwrap();
        pass(&main);
        assert_eq!(git_status(&main) + &git_status(&linked), "");
    }

    /// What `git status` says about untracked files, one line each.
    fn git_status(dir: &Path) -> String {
        let o = crate::process_helpers::no_window("git")
            .arg("-C")
            .arg(dir)
            .args(["status", "--porcelain", "--untracked-files=all"])
            .output()
            .expect("git status");
        String::from_utf8(o.stdout).unwrap()
    }

    /// The runner told git to ignore each file it wrote. Once the user changes
    /// one it is theirs, and git must name it as not committed.
    #[test]
    fn a_kept_command_shows_in_git_status() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        crate::provision_guard::test_support::git_init(tmp.path());
        let commands_dir = tmp.path().join(".claude").join("commands");
        let registry = AgentCommandRegistry::new();
        provision_fleet_commands_into(&commands_dir, &registry).expect("first pass");
        assert_eq!(git_status(tmp.path()), "");

        std::fs::write(commands_dir.join("fix.md"), "My own fix.\n").expect("write mine");
        assert_eq!(git_status(tmp.path()), "", "the first pass's line hides it");
        provision_fleet_commands_into(&commands_dir, &registry).expect("second pass");
        assert_eq!(git_status(tmp.path()), "?? .claude/commands/fix.md\n");
    }

    /// Anything at the destination that is not a readable regular file is kept.
    #[cfg(unix)]
    #[test]
    fn a_link_a_directory_and_unreadable_text_are_kept() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        let commands_dir = tmp.path().join(".claude").join("commands");
        std::fs::create_dir_all(commands_dir.join("fix.md")).expect("a directory");
        let target = tmp.path().join("mine.md");
        std::fs::write(&target, "Mine, behind a link.\n").expect("write the target");
        std::os::unix::fs::symlink(&target, commands_dir.join("audit.md")).expect("link");
        std::os::unix::fs::symlink(tmp.path().join("gone"), commands_dir.join("name.md"))
            .expect("dangling link");
        std::fs::write(commands_dir.join("clean.md"), b"\xff\xfe").expect("not UTF-8");

        let out = provision_fleet_commands_into(&commands_dir, &AgentCommandRegistry::new())
            .expect("provision");
        let mut kept: Vec<&str> = out.skipped.iter().map(|s| s.unit.as_str()).collect();
        kept.sort_unstable();
        assert_eq!(kept, ["audit.md", "clean.md", "fix.md", "name.md"]);
        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "Mine, behind a link.\n"
        );
        assert!(!tmp.path().join("gone").exists());
        assert_eq!(
            std::fs::read(commands_dir.join("clean.md")).unwrap(),
            b"\xff\xfe"
        );
    }

    /// Classification is fail-soft: an absent path is `None`, and `None` writes
    /// exactly as before. A missing destination is the normal first-pass case
    /// and must never read as a finding.
    #[test]
    fn an_absent_destination_classifies_as_nothing_at_all() {
        let tmp = tempfile::tempdir().expect("create tempdir");
        assert_eq!(classify_existing(&tmp.path().join("not-there.md")), None);
    }

    /// The ONE statement of the REGISTERED-BUT-NOT-USABLE test, interpolated
    /// into the assertion messages below so the rule is written down once.
    ///
    /// The `qontinui-claude-config` twin of these guards learned this the hard
    /// way on 2026-08-31: the rule had been hand-copied into three runtime
    /// sites of `lint-registration-warnings-honesty.py`, the narrowing updated
    /// one of them, and the check then fired and instructed the author to write
    /// back the exact test the narrowing had just removed. That was closed by
    /// `qontinui-claude-config#531`, which states the rule once as a constant
    /// interpolated into all three sites. This is the same mechanism on the
    /// Rust side: the guards below cite the rule from here, so no copy of it
    /// can age separately from another.
    const NOT_USABLE_TEST: &str = "a returned `gate_id` is REGISTERED-BUT-NOT-USABLE when \
         `initial_verdict_reason` says the predicate cannot be evaluated, or when \
         `initial_verdict` is a terminal state it can never clear from (`misconfigured` / \
         `failed`). A non-empty `warnings[]` is NOT that signal - read the warnings, do not \
         count them; that half of the rule was narrowed away as over-broad on 2026-08-31";

    /// Every bundled command that documents gate registration must teach the
    /// mechanics in [`GATE_REGISTRATION_MECHANICS`].
    ///
    /// Scoped by CONTENT, not by filename, so the guard covers whatever the
    /// bundle grows into — the module doc's "nothing may assume the bundle is
    /// two commands" applies to its tests too. A command that never registers a
    /// gate is simply not in scope.
    #[test]
    fn bundled_gate_registration_commands_teach_the_mechanics() {
        let mut checked = 0usize;
        for (name, contents) in FLEET_COMMANDS {
            if !contents.contains("coord_register_gate") {
                continue;
            }
            checked += 1;
            // Collapsed for uniformity with the other positive prose guards.
            // Both current tokens are single words, so this is a no-op today;
            // it makes a multi-word mechanic added later wrap-proof by default.
            let normalised = collapse_ws(contents);
            for (token, why) in GATE_REGISTRATION_MECHANICS {
                assert!(
                    normalised.contains(&collapse_ws(token)),
                    "bundled agent command {name} documents gate registration but never \
                     mentions {token:?} — {why}. This file is provisioned into every \
                     spawned session and on a device with no qontinui-claude-config \
                     checkout it is the ONLY copy, so a mechanic missing here is a \
                     mechanic the fleet does not have; add it in \
                     qontinui-claude-config .claude/commands/{name}.md (then re-vendor)"
                );
            }
        }
        assert!(
            checked > 0,
            "no bundled command mentions `coord_register_gate` — either the bundle lost \
             its gate-registration procedures or this guard's content probe went stale"
        );
    }

    /// Token presence is a floor, not proof of coverage: a file can mention a
    /// mechanic once and still leave a whole registration path teaching the
    /// superseded rule. That is exactly what happened — the 2026-08-08 carry
    /// satisfied a token-presence lint with a single mention while `vet-plan`'s
    /// flagged-items path still said a returned `gate_id` was the test.
    ///
    /// So assert it structurally: each "Masked-tool honesty" block that is
    /// about REGISTRATION must also carry the warnings rule. The two are the
    /// same class of false positive — a call that looks like it registered a
    /// gate and did not — and a path that teaches one without the other tells a
    /// session to report an unclearable gate as gated.
    ///
    /// Blocks are delimited by the next such bullet so an attest-side block
    /// (`coord_attest_gate`, which has no registration warnings) stays out of
    /// scope on its own content.
    ///
    /// SCOPE, stated so it is not mistaken for whole-bundle coverage: only
    /// `vet-plan` (twice) and `implement-plan` state the rule inside a
    /// "Masked-tool honesty" block, so exactly three blocks are in scope here.
    /// `blocked` and `gate` carry the rule outside such a block and are covered
    /// instead by
    /// [`tests::no_bundled_command_revives_the_retired_warnings_emptiness_test`],
    /// which is file-scoped over the whole bundle.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn every_registration_honesty_block_carries_the_warnings_rule() {
        const HONESTY: &str = "**Masked-tool honesty";
        let mut checked = 0usize;
        for (name, contents) in FLEET_COMMANDS {
            let starts: Vec<usize> = contents.match_indices(HONESTY).map(|(i, _)| i).collect();
            for (n, &start) in starts.iter().enumerate() {
                let end = starts.get(n + 1).copied().unwrap_or(contents.len());
                let block = &contents[start..end];
                if !block.contains("coord_register_gate") {
                    continue; // attest-side, or some other honesty block
                }
                checked += 1;
                assert!(
                    block.contains("initial_verdict_reason"),
                    "bundled agent command {name}: the registration \"Masked-tool honesty\" \
                     block at byte {start} teaches that a returned `gate_id` is the test, \
                     but never states the discriminator that tells a usable gate from an \
                     unusable one. The rule: {NOT_USABLE_TEST}. Every registration path \
                     needs it, not just the file as a whole; add the Warnings-honesty \
                     bullet to this path in qontinui-claude-config .claude/commands/{name}.md (then re-vendor)"
                );
                // The SECOND arm of the narrowed rule. Keyed on the terminal
                // states rather than on an `initial_verdict` token, which would
                // be vacuous: `initial_verdict_reason` contains that token as a
                // substring, so the assertion above already satisfies it and a
                // block teaching only the first arm would still pass.
                assert!(
                    block.contains("misconfigured"),
                    "bundled agent command {name}: the registration \"Masked-tool honesty\" \
                     block at byte {start} states the `initial_verdict_reason` arm but not \
                     the terminal-`initial_verdict` arm, so it teaches a session to treat a \
                     gate born `misconfigured` / `failed` as live and wait on something that \
                     can never clear. The rule: {NOT_USABLE_TEST}. Add the missing arm in \
                     qontinui-claude-config .claude/commands/{name}.md (then re-vendor)"
                );
            }
        }
        // Non-vacuity floor, matching the sibling guard above. Without it a
        // drift in the HONESTY marker silently reduces this guard to scanning
        // zero blocks and passing.
        assert!(
            checked > 0,
            "no bundled command has a registration \"Masked-tool honesty\" block - either \
             the bundle lost its gate-registration procedures or this guard's {HONESTY:?} \
             marker went stale and it is now passing vacuously"
        );
    }

    /// The retired half of the rule must not come back.
    ///
    /// Until 2026-08-31 the rule read "a non-empty `warnings[]` **or** a
    /// 'cannot evaluate' `initial_verdict_reason` means
    /// REGISTERED-BUT-NOT-USABLE". The `warnings[]` half was narrowed away as
    /// over-broad: coord emits informational warnings freely, so counting them
    /// told sessions to withdraw and re-register gates coord was evaluating
    /// normally (`qontinui-runner#1245`, measured against live gates that
    /// carried warnings and were `verdict: open`).
    ///
    /// **Nothing guarded that narrowing, which is why this guard exists.** The
    /// two guards above key on the PRESENCE of `initial_verdict_reason` - a
    /// token the retired wording carries just as the corrected wording does.
    /// Replaying the pre-narrowing bodies (`546e9e024^`) through both
    /// predicates passes them clean, so a regression to the retired rule was
    /// invisible to this repo's CI. That is the same defect class the guard
    /// above documents from 2026-08-08: a token-presence floor cannot tell a
    /// corrected path from a superseded one.
    ///
    /// Detection is by PROXIMITY on normalized text, which separates the two
    /// wordings with a wide measured margin: in the retired bodies every
    /// "non-empty warnings" mention is followed by its not-usable verdict
    /// within 67-81 characters (five sites across four files), while in the
    /// corrected bodies no such mention has a verdict within 400. `WINDOW` sits
    /// between the two.
    ///
    /// ## This guard is already wrap-proof — audited 2026-09-20, do not "fix" it
    ///
    /// It normalizes before matching (below), so its `WINDOW` and those
    /// measured margins are both in NORMALIZED space and a re-wrap moves
    /// neither. It is the prior art [`collapse_ws`] generalized from, not a
    /// residue awaiting the same treatment. The audit that established this
    /// swept every negative `contains` in this file: this one already
    /// normalizes; `staged_fleet_commands_have_no_plan_path_hardcodes` and
    /// `staged_fleet_commands_have_no_operator_local_paths` match filesystem
    /// paths, which contain no whitespace and have no window; and the CRLF
    /// fence check asserts line endings deliberately. So **no negative prose
    /// guard in this file is wrap-sensitive**, and a wrapped violation cannot
    /// escape one. Normalizing here on top of its own stripping would change
    /// nothing except to make the margins above harder to re-derive.
    #[test]
    fn no_bundled_command_revives_the_retired_warnings_emptiness_test() {
        // Characters after a "non-empty warnings" mention within which a
        // not-usable verdict means the mention is ASSERTING the retired test
        // rather than demoting it. Measured margin: retired 67-81, corrected
        // none within 400.
        const WINDOW: usize = 200;
        const TRIGGER: &str = "non-empty warnings";
        const VERDICTS: &[&str] = &[
            "registered-but-not-usable",
            "not a registered gate",
            "can never clear",
        ];
        // The retired section heading, which asserts the same test without
        // using the trigger phrase. Superseded by "a `gate_id` with a DEAD
        // VERDICT is not a registered gate".
        const RETIRED_HEADING: &str = "gate_id with warnings is not a registered gate";

        for (name, contents) in FLEET_COMMANDS {
            // Strip the markdown emphasis and collapse whitespace so the rule
            // is matched as prose rather than as one particular line-wrapping
            // of it.
            let stripped: String = contents
                .chars()
                .filter(|c| *c != '*' && *c != '`')
                .collect();
            let norm = stripped
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();

            assert!(
                !norm.contains(RETIRED_HEADING),
                "bundled agent command {name} revives the RETIRED gate-warnings heading \
                 (\"a `gate_id` with WARNINGS is not a registered gate\"). The rule is now: \
                 {NOT_USABLE_TEST}. Fix qontinui-claude-config .claude/commands/{name}.md (then re-vendor)"
            );

            let chars: Vec<char> = norm.chars().collect();
            let trigger: Vec<char> = TRIGGER.chars().collect();
            for i in 0..chars.len().saturating_sub(trigger.len()) {
                if chars[i..i + trigger.len()] != trigger[..] {
                    continue;
                }
                let from = i + trigger.len();
                let to = (from + WINDOW).min(chars.len());
                let window: String = chars[from..to].iter().collect();
                for verdict in VERDICTS {
                    assert!(
                        !window.contains(verdict),
                        "bundled agent command {name} revives the RETIRED half of the \
                         gate-warnings rule: a {TRIGGER:?} mention is followed within \
                         {WINDOW} characters by the not-usable verdict {verdict:?}, which is \
                         the superseded wording that COUNTS warnings instead of reading \
                         them. The rule is now: {NOT_USABLE_TEST}. Fix \
                         the canonical body qontinui-claude-config/.claude/commands/{name}.md and \
                         re-vendor it here - editing the bundled copy alone is what reddens \
                         check #15c on qontinui-claude-config `main`. And if the demotion is \
                         genuinely being restated next to a verdict, reword it rather than \
                         widen this guard. Offending window: {window:?}"
                    );
                }
            }
        }
    }

    /// The bundled commands must never acquire the operator's absolute plan
    /// paths. Scope to the specific hardcode patterns that were neutralized —
    /// NOT bare `qontinui-dev-notes`, which legitimately appears as a repo name.
    ///
    /// This guard is independent of where the bodies come from, and it got MORE
    /// load-bearing once these files became the user-facing embedded
    /// defaults: whatever is vendored here ships to every fleet device.
    #[test]
    fn staged_fleet_commands_have_no_plan_path_hardcodes() {
        const FORBIDDEN: &[&str] = &[
            "qontinui-dev-notes/plans",
            "qontinui-root/plans",
            "D:/qontinui-root",
        ];
        for (name, contents) in FLEET_COMMANDS {
            for pat in FORBIDDEN {
                assert!(
                    !contents.contains(pat),
                    "bundled agent command {name} contains forbidden plan-path hardcode \
                     {pat:?} — an operator-local absolute path must never ship to a fleet \
                     device; fix it in qontinui-claude-config .claude/commands/{name}.md and re-vendor"
                );
            }
        }
    }

    /// What the UNPREFIXED `POST /coord/gates/:gate_id/<verb>` is, for a verb
    /// whose device-authed twin sits under the `/agent/` INFIX
    /// (`POST /coord/gates/:gate_id/agent/<verb>`). Either way an agent sent to
    /// the bare path fails; only the status it gets differs.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum BareRoute {
        /// The OPERATOR door: a device or agent JWT gets
        /// `401 operator context missing; SSO required`.
        Operator401,
        /// No such route at all. coord built only the `/agent/` form, so the
        /// bare path falls through to `doors::no_such_route` and answers 404.
        Absent404,
    }

    /// Every gate verb with an `/agent/` twin, each with the class of its bare
    /// route. One table, so a verb cannot be added without a class, and the
    /// violation message cannot default a 404 verb to the 401 text.
    ///
    /// Ported from `qontinui-claude-config`'s `scripts/lint-gate-route-tier.py`
    /// (check #21, its `TWIN_VERBS`), which cannot hold the line here: it needs a
    /// `qontinui-claude-config` checkout to exist and be current, and no job in
    /// this repo's CI runs it. Same reasoning as
    /// [`bundled_gate_registration_commands_teach_the_mechanics`] — these bodies
    /// are what actually ship, so the invariant is asserted where the files
    /// live.
    ///
    /// **Nothing here checks this table against `TWIN_VERBS`.** Check #32
    /// (`lint-coord-door-parity.py`) holds `TWIN_VERBS` against its own door
    /// table, but no check reads this file, so a verb check #21 gains has to be
    /// added here by hand. That is how `repoint` and `correct` were missing.
    const GATE_TWIN_VERBS: &[(&str, BareRoute)] = &[
        ("reject", BareRoute::Operator401),
        ("reopen", BareRoute::Operator401),
        ("mute", BareRoute::Operator401),
        ("unmute", BareRoute::Operator401),
        ("snooze", BareRoute::Operator401),
        ("continuation-cancel", BareRoute::Operator401),
        ("force-clear", BareRoute::Operator401),
        ("audience", BareRoute::Operator401),
        // No operator half: the registrant rule fails closed for an operator
        // bearer, so only `/agent/repoint` exists (qontinui-coord#2056).
        ("repoint", BareRoute::Absent404),
        // No operator half: an insert-only annotation of a CLEARED gate, built
        // at `/agent/correct` only (qontinui-coord#3047).
        ("correct", BareRoute::Absent404),
    ];

    /// Gate verbs with NO `/agent/` twin, whose bare path is legitimately what
    /// an agent (or nobody) uses: `approve` is operator-only; `attest` and
    /// `withdraw` are device-authed on the bare path; the two continuation acks
    /// are unauthenticated runner data-plane routes. The union of check #21's
    /// `OPERATOR_ONLY_VERBS`, `BARE_PATH_DEVICE_AUTHED` and
    /// `UNAUTHENTICATED_RUNNER_ACK`. None may ever be flagged.
    const GATE_VERBS_WITHOUT_TWIN: &[&str] = &[
        "approve",
        "attest",
        "withdraw",
        "continuation-consumed",
        "continuation-deferred",
    ];

    /// Same-line exemption marker, spelled exactly as the Python linter spells
    /// it so a body can carry one marker that satisfies both guards.
    const ROUTE_TIER_ALLOW_MARKER: &str = "lint-gate-route-tier: allow";

    /// True when line `line` earns an exemption for a candidate on it.
    ///
    /// **SAME LINE ONLY.** The Python original tried the preceding line too and
    /// the docstring records why that was reverted: these bodies say "operator"
    /// dozens of times per section, so an unrelated sentence above a genuine
    /// defect exempted it. A prose case that genuinely spans lines carries the
    /// explicit marker instead — an intentional exemption should be legible as
    /// one.
    fn route_tier_line_is_exempt(line: &str) -> bool {
        if line.contains(ROUTE_TIER_ALLOW_MARKER) {
            return true;
        }
        // Case-insensitive WHOLE-WORD `operator`: a line documenting the
        // operator's own door, or contrasting the two tiers.
        let lower = line.to_ascii_lowercase();
        lower.match_indices("operator").any(|(i, _)| {
            let before_ok = i == 0
                || !lower.as_bytes()[i - 1].is_ascii_alphanumeric()
                    && lower.as_bytes()[i - 1] != b'_';
            let end = i + "operator".len();
            let after_ok = end >= lower.len()
                || !lower.as_bytes()[end].is_ascii_alphanumeric() && lower.as_bytes()[end] != b'_';
            before_ok && after_ok
        })
    }

    /// No bundled command may instruct an agent to POST the bare route of a gate
    /// verb that HAS a device-authed `/agent/` twin — the operator's door (401)
    /// for most of them, a route that does not exist (404) for the rest. The
    /// name predates the 404 class.
    ///
    /// On 2026-08-20 gate `7902e457` spawned a redundant terminal against a plan
    /// already stamped SHIPPED, because the shipped bodies told agents to POST
    /// the operator `continuation-cancel` route and documented the resulting 401
    /// as EXPECTED. The agent twin had existed for over a week. A whole session
    /// was burned re-doing finished work.
    ///
    /// ## Limitation — read before trusting a green run
    ///
    /// This guards the ROUTE-TIER CLASS ONLY. It is purely textual and keys on
    /// route literals, so it does NOT detect:
    ///
    /// - bundle staleness in general — a body may be arbitrarily far behind
    ///   `qontinui-claude-config`'s canonical copy and still pass;
    /// - a prose claim about reachability ("the cancel below stays
    ///   operator-only") sitting near a correct route — that is the belief that
    ///   actually cost the session, and it needs a reader;
    /// - coord adding a NEW twin no bundled body mentions — this test does not
    ///   read coord's `routes.rs`, deliberately, since a cross-repo checkout
    ///   would give it a second way to go stale;
    /// - the SKILL bundle. This scans [`FLEET_COMMANDS`] only, while
    ///   `crate::fleet_skills` ships `.claude/skills/**` on the same "on a device
    ///   with no checkout this is the only copy" argument, so the same defect
    ///   class is unguarded there. Measured 2026-08-30: zero operator-tier route
    ///   literals across the 13 embedded skill files, so this is latent rather
    ///   than live — but the `correct_uses > 0` staleness floor below says
    ///   nothing about the half of the bundle it never reads.
    ///
    /// The correct-usage counter below exists because a guard that has stopped
    /// matching reports clean forever.
    #[test]
    fn bundled_commands_never_send_agents_to_operator_tier_gate_routes() {
        let verb_alt = GATE_TWIN_VERBS
            .iter()
            .map(|(v, _)| regex::escape(v))
            .collect::<Vec<_>>()
            .join("|");
        // `/coord/gates/<anchor>/<twin verb>`.
        //
        // **What actually discriminates the twin form is the ANCHOR CLASS.**
        // `[^/\s`]+` cannot cross a `/`, so the verb must sit in the segment
        // immediately after the gate id; `/coord/gates/<id>/agent/mute` fails to
        // match because `agent` is not a twin verb and there is no second
        // `/coord/gates/` to re-anchor on.
        //
        // The Python original then layers a `(?<!/agent)` lookbehind covering
        // exactly one residual case — a gate id literally spelled `agent`
        // (`/coord/gates/agent/mute`). Rust's `regex` crate has NO lookbehind,
        // so that guard is implemented explicitly below by rejecting an anchor
        // capture equal to `agent`. BOTH are preserved: loosening the anchor
        // class would make the `agent`-anchor rejection load-bearing.
        let candidate = regex::Regex::new(&format!(
            r"/coord/gates/(?P<anchor>[^/\s`]+)/(?P<verb>{verb_alt})\b"
        ))
        .expect("route-tier candidate pattern compiles");
        let correct_twin = regex::Regex::new(r"/coord/gates/[^/\s`]+/agent/")
            .expect("route-tier twin pattern compiles");

        // Self-test: a guard that has stopped matching reports clean forever.
        assert!(
            candidate.is_match("POST $COORD_HTTP_URL/coord/gates/<gate_id>/continuation-cancel"),
            "route-tier pattern no longer matches the defect shape it exists for"
        );
        assert!(
            !candidate.is_match("POST $COORD_HTTP_URL/coord/gates/<gate_id>/agent/mute"),
            "route-tier pattern flags the CORRECT twin form"
        );
        for (verb, _) in GATE_TWIN_VERBS {
            assert!(
                candidate.is_match(&format!("POST /coord/gates/<id>/{verb}")),
                "route-tier pattern misses the bare {verb:?} route"
            );
            assert!(
                !candidate.is_match(&format!("POST /coord/gates/<id>/agent/{verb}")),
                "route-tier pattern flags the CORRECT twin form of {verb:?}"
            );
            assert!(
                !GATE_VERBS_WITHOUT_TWIN.contains(verb),
                "{verb:?} is listed both as a twin verb and as a verb with no twin"
            );
        }
        for verb in GATE_VERBS_WITHOUT_TWIN {
            assert!(
                !candidate.is_match(&format!("POST /coord/gates/<id>/{verb}")),
                "route-tier pattern flags {verb:?}, a verb with no `/agent/` twin"
            );
        }
        // The one case the explicit `agent`-anchor rejection covers.
        {
            let m = candidate
                .captures("POST /coord/gates/agent/mute")
                .expect("anchor class matches a gate id spelled `agent`");
            assert_eq!(
                &m["anchor"], "agent",
                "the /agent/-anchor guard has rotted: it no longer sees this shape"
            );
        }
        assert!(
            route_tier_line_is_exempt("| Operator | `POST /coord/gates/:id/mute` |"),
            "operator-context exemption stopped working"
        );
        assert!(
            route_tier_line_is_exempt(&format!(
                "POST /coord/gates/:id/mute <!-- {ROUTE_TIER_ALLOW_MARKER} -->"
            )),
            "allow-marker exemption stopped working"
        );
        assert!(
            !route_tier_line_is_exempt("POST /coord/gates/:id/mute"),
            "exemption fires on a line that earns no exemption"
        );
        assert!(
            !route_tier_line_is_exempt("cooperatorship"),
            "the `operator` exemption is whole-word, not a substring match"
        );

        let mut violations: Vec<String> = Vec::new();
        let mut correct_uses = 0usize;
        for (name, contents) in FLEET_COMMANDS {
            for (idx, line) in contents.lines().enumerate() {
                correct_uses += correct_twin.find_iter(line).count();
                for caps in candidate.captures_iter(line) {
                    // The Python `(?<!/agent)` lookbehind, spelled out: a gate
                    // id literally `agent` means the line already reads
                    // `/coord/gates/agent/<verb>`, i.e. the twin form.
                    if &caps["anchor"] == "agent" {
                        continue;
                    }
                    if route_tier_line_is_exempt(line) {
                        continue;
                    }
                    let verb = &caps["verb"];
                    let bare = GATE_TWIN_VERBS
                        .iter()
                        .find(|(v, _)| *v == verb)
                        .map(|(_, bare)| *bare)
                        .expect("the candidate pattern is built from GATE_TWIN_VERBS");
                    // A 404 verb has no operator door, so the `operator`
                    // exemption is never the fix for it: that would silence a
                    // real defect. Only the explicit marker is offered; the
                    // exemption itself still fires for every class, in parity
                    // with check #21.
                    let tail = match bare {
                        BareRoute::Operator401 => format!(
                            "the unprefixed route is the operator's and answers an agent \
                             401. If this line IS documenting the operator door, say \
                             'operator' on it (or add '{ROUTE_TIER_ALLOW_MARKER}')."
                        ),
                        BareRoute::Absent404 => format!(
                            "the unprefixed route does not exist and answers 404; there is \
                             no operator door to document. If this line deliberately names \
                             the missing bare path, add '{ROUTE_TIER_ALLOW_MARKER}'."
                        ),
                    };
                    violations.push(format!(
                        "  qontinui-claude-config/.claude/commands/{name}.md (bundled here as \
                         src-tauri/src/fleet_commands/{name}.md):{}: `{}` — `{verb}` has a \
                         device-authed twin. An agent must POST \
                         /coord/gates/<id>/agent/{verb}; {tail}",
                        idx + 1,
                        &caps[0],
                    ));
                }
            }
        }

        assert!(
            violations.is_empty(),
            "bundled agent command(s) send AGENTS to the bare route of a gate verb that has an \
             `/agent/` twin — the twin sits one path segment away, and the bare route's 401 \
             has already cost a real session (gate 7902e457, 2026-08-20); a 404 verb fails \
             the same way. {} violation(s):\n{}",
            violations.len(),
            violations.join("\n")
        );
        assert!(
            correct_uses > 0,
            "no bundled command uses the `/coord/gates/<id>/agent/` twin form at all — this \
             guard is matching nothing, which reads as clean forever; re-derive the route \
             model before trusting it"
        );
    }

    /// The bundled commands must never acquire a genuinely OPERATOR-LOCAL
    /// absolute path (a Windows user profile, a specific machine's home
    /// directory). Mirrors `fleet_skills::tests::bundled_skills_have_no_operator_local_paths`
    /// one module over: these bodies ship to every fleet device the same way
    /// the embedded skills do, so a path rooted on one operator's machine is a
    /// dead pointer on every other one. No bundled command is exempt.
    #[test]
    fn staged_fleet_commands_have_no_operator_local_paths() {
        const FORBIDDEN: &[&str] = &[
            "D:/qontinui-root",
            "D:\\qontinui-root",
            "C:/Users/",
            "/home/",
        ];
        let mut checked = 0usize;
        for (name, contents) in FLEET_COMMANDS {
            checked += 1;
            for pat in FORBIDDEN {
                assert!(
                    !contents.contains(pat),
                    "bundled agent command {name} contains forbidden operator-local absolute \
                     path {pat:?} — a path rooted on one operator's machine is a dead pointer \
                     on every other fleet device; rewrite it in \
                     qontinui-claude-config .claude/commands/{name}.md (then re-vendor)"
                );
            }
        }
        assert!(
            checked > 0,
            "no bundled command was checked — the bundle is empty; check FLEET_COMMANDS"
        );
    }

    /// Collapse every run of ASCII whitespace to a single space.
    ///
    /// The bundled bodies are hard-wrapped markdown at ~80 columns, while the
    /// prose these guards match is multi-word. A pure re-wrap — an edit that
    /// changes **no words at all** — therefore splits a phrase across a line
    /// break and a raw `contains` stops seeing it. That is not hypothetical:
    /// `qontinui-claude-config#1027` re-wrapped a paragraph of `vet-imp.md` and
    /// split three distinct phrases (the `IN PROGRESS` disposition anchor twice,
    /// the arm-table order `4, 3, 2, 1, 5, then 6`, and `route to closeout`), so
    /// a BYTE-FAITHFUL re-vendor of the canonical body fails guards here with
    /// messages describing removals that never happened.
    ///
    /// Applied to BOTH haystack and needle, this makes the positive prose
    /// guards match the rule rather than one particular line-wrapping of it.
    /// [`no_bundled_command_revives_the_retired_warnings_emptiness_test`] has
    /// done exactly this since it was written; these guards are catching up.
    ///
    /// **Whitespace only — markup is deliberately NOT stripped.** The wrapped
    /// citations carry their backticks on both sides of the break, so collapsing
    /// whitespace is sufficient. Stripping `` ` `` or `*` as well would widen
    /// matching beyond the invariant, admitting a body that says the words
    /// without marking them up as the anchor.
    fn collapse_ws(s: &str) -> String {
        s.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The gate on [`collapse_ws`] — and its CONTROL.
    ///
    /// Clause (a) is the point of the change: a body whose phrase is split
    /// across a newline satisfies the guard. Clause (b) is what makes (a)
    /// meaningful — a body genuinely missing the phrase must still FAIL.
    /// **Without (b) this normalisation is indistinguishable from deleting the
    /// guards**, which is the one way a fix for a false failure becomes a
    /// silent false pass.
    ///
    /// Two bounds on what this test covers, stated so it is not over-read:
    ///
    /// - It exercises [`collapse_ws`] **in isolation**, never a guard site, so
    ///   it would not catch a site that collapsed only one side. No site is at
    ///   risk today — every needle is a source literal with single spaces and
    ///   no newlines, so collapsing the needle is a no-op there — but a needle
    ///   that ever gains a newline makes one-sided collapse a real bug this
    ///   test is blind to.
    /// - `split_ascii_whitespace` is ASCII-only: it does not collapse a
    ///   non-breaking space (`U+00A0`), a thin space, or `U+2028`. None of the
    ///   bundled bodies contains whitespace outside `[ \t\n\r]` today, so this
    ///   is latent — but an editor that inserts an NBSP re-arms the original
    ///   defect with the same misleading message.
    #[test]
    fn collapsing_whitespace_survives_a_rewrap_and_still_fails_a_real_removal() {
        // The real anchor, and the real wrap that hid it: `qontinui-claude-config`'s
        // `vet-imp.md` carries this citation broken after "CONDITIONALLY".
        let needle = collapse_ws("`IN PROGRESS` is CONDITIONALLY overwritable");

        let one_line = "see `/vet-plan` §5 (\"`IN PROGRESS` is CONDITIONALLY overwritable\") for\nthe disposition.\n";
        let rewrapped = "see `/vet-plan` §5 (\"`IN PROGRESS` is CONDITIONALLY\noverwritable\") for the disposition.\n";
        // Indentation after the break, i.e. a wrap inside a list item or a
        // blockquote — the run of whitespace is more than one character.
        let rewrapped_indented =
            "- see `/vet-plan` §5 (\"`IN PROGRESS` is CONDITIONALLY\n      overwritable\") for it.\n";

        for (label, body) in [
            ("unwrapped", one_line),
            ("rewrapped", rewrapped),
            ("rewrapped+indented", rewrapped_indented),
        ] {
            assert!(
                collapse_ws(body).contains(&needle),
                "(a) a {label} body carrying every word of the anchor must SATISFY the \
                 guard — a pure re-wrap changes no words and must not read as a removal"
            );
        }

        // (b) THE CONTROL. Each of these is genuinely missing something; none
        // may pass, or the guards above assert nothing at all.
        let genuinely_absent = [
            // the disposition removed outright
            (
                "phrase deleted",
                "see `/vet-plan` §5 for the disposition.\n",
            ),
            // a word dropped from the middle
            (
                "word dropped",
                "see (\"`IN PROGRESS` is overwritable\") for the disposition.\n",
            ),
            // the load-bearing qualifier inverted
            (
                "qualifier changed",
                "see (\"`IN PROGRESS` is FREELY overwritable\") for the disposition.\n",
            ),
            // right words, wrong order
            (
                "reordered",
                "see (\"overwritable CONDITIONALLY is `IN PROGRESS`\") here.\n",
            ),
            // A word split in half. Genuinely absent under a correct
            // implementation — and THE case that discriminates against the one
            // over-collapse mutation the rest of this block is blind to: a
            // `collapse_ws` that joined with "" instead of " " would fabricate
            // the word boundary and match here. Without this case every
            // assertion above passes under that mutation, and only the
            // `assert_eq!` below catches it — which reads like a redundant unit
            // check a later author may delete as noise.
            (
                "word split in half",
                "see (\"`IN PROGRESS` is CONDITIONALLY over writable\") here.\n",
            ),
        ];
        for (label, body) in genuinely_absent {
            assert!(
                !collapse_ws(body).contains(&needle),
                "(b) CONTROL FAILED for {label:?}: a body genuinely missing the anchor \
                 still matched, so whitespace collapsing has widened these guards into \
                 asserting nothing. Narrow it back — the control is what separates this \
                 change from deleting the guard"
            );
        }

        // The deliberate bound: whitespace only. Markup is NOT stripped, so a
        // body that says the words without marking them up as the anchor is
        // still out of scope — matching them would widen the guards past the
        // invariant they exist to assert.
        assert!(
            !collapse_ws("see IN PROGRESS is CONDITIONALLY overwritable here.\n").contains(&needle),
            "collapse_ws must not strip markup: the backticked anchor and the bare \
             words are different claims, and conflating them widens every guard that \
             matches an anchor"
        );
        assert_eq!(
            collapse_ws("a\t \n b  c\r\n"),
            "a b c",
            "every run of ASCII whitespace — tabs, CR, LF, multiple spaces — collapses \
             to exactly one space, and the result is trimmed at both ends"
        );
    }

    /// Content probe selecting the bundled commands that RESTATE `/vet-plan`'s
    /// delivery **arm table**, and so must carry its clauses.
    ///
    /// Scoped by CONTENT rather than by filename, for the same reason
    /// [`bundled_gate_registration_commands_teach_the_mechanics`] is — the
    /// module doc's "nothing may assume the bundle is two commands" applies to
    /// its tests too. Today this selects exactly `/vet-plan`, `/implement-plan`
    /// and `/vet-imp`; a fourth command that grows the guard is covered the day
    /// it does.
    const ARM_TABLE_READ: &str = "coord_work_unit_list_citations";

    /// Every door a bundled body may read delivery state through.
    ///
    /// **This is the half [`ARM_TABLE_READ`] used to do as well, and could
    /// not.** One constant was answering two different questions — *"does this
    /// body teach the delivery guard?"* and *"does this body restate the arm
    /// table?"* — which is fine only while every body that reads delivery reads
    /// it through the same tool. `verify-plan-status` does not: it reads
    /// delivery through `coord_query_delivery` / `GET
    /// /coord/twin/delivery/verdict`, and carries its own four-branch
    /// disposition table whose divergence from `/vet-plan`'s is deliberate and
    /// documented in its own body (*"Deliberate divergence, do not 'restore
    /// consistency'"* — `/vet-plan` may write only `VETTED`, while `SHIPPED` is
    /// that command's own state to write).
    ///
    /// So the clause loops keep asking the narrow question against
    /// [`ARM_TABLE_READ`], while the cross-check below admits `ARM_TABLE_READ`
    /// unconditionally and [`DIVERGENT_TABLE_DOOR`] only alongside a
    /// [`DECLARED_DIVERGENCE`]. This set is what the failure message
    /// ENUMERATES; it is not itself the predicate. Collapsing the two
    /// questions back together would force a choice between two wrong answers:
    /// writing a tool name into a body that does not use it purely to satisfy
    /// a token probe, or deleting a true and useful cross-reference.
    ///
    /// Both entries are const references rather than repeated literals, so the
    /// message cannot advertise a route the predicate does not honour — the
    /// hand-copied-rule defect `NOT_USABLE_TEST`'s doc comment records this
    /// file already paying for once.
    const DELIVERY_GUARD_DOORS: &[&str] = &[ARM_TABLE_READ, DIVERGENT_TABLE_DOOR];

    /// The one door a body may read delivery through WITHOUT restating the arm
    /// table — admitted only alongside [`DECLARED_DIVERGENCE`].
    const DIVERGENT_TABLE_DOOR: &str = "coord_query_delivery";

    /// What a body must DECLARE to cite the shared disposition section without
    /// restating `/vet-plan`'s arm table.
    ///
    /// [`DELIVERY_GUARD_DOORS`] alone would be an escape hatch: swapping
    /// `coord_work_unit_list_citations` for `coord_query_delivery` in any body
    /// would satisfy the cross-check while silently dropping that body out of
    /// both clause loops. Requiring the divergence to be STATED makes the broad
    /// door cost something — a body claiming its own table has to say so where
    /// a reader will see it, which `verify-plan-status` already does.
    /// **Known bound, recorded rather than papered over:** this is a prose key,
    /// so a re-wording ("Divergence is deliberate") breaks it and the body would
    /// have to restate the arm table or re-declare. A LONGER literal would be
    /// more fragile, not less; the durable fix is a machine-stable marker in the
    /// canonical qontinui-claude-config body (an HTML comment or a frontmatter
    /// key), which is a change to that repo and out of this guard's scope.
    /// Case is normalised away, and so is wrapping, so the two ways this file
    /// has already been bitten cannot re-arm on it.
    const DECLARED_DIVERGENCE: &str = "Deliberate divergence";

    /// The fail-closed clauses of the `IN PROGRESS` delivery guard, as
    /// `(token, why it is load-bearing)`.
    ///
    /// Every one of these was added by a LATER REVIEW ROUND than the one that
    /// shipped the guard, and each closed a hole that read as complete prose
    /// until someone traced one concrete response shape through it. Nothing but
    /// a reader's care has held them in place since — and `implement-plan.md`'s
    /// own "keep the two in sync" instruction had no enforcement at all, which
    /// is the gap this test closes.
    ///
    /// Matched case-insensitively, unlike its case-sensitive neighbour above.
    /// These tokens are prose, and the two bodies do differ on sentence
    /// position (`Arm 6 is the DEFAULT` where the table introduces it, `arm 6
    /// is the DEFAULT` mid-sentence where the other file cites it). Both files
    /// happen to also carry a lowercase occurrence today, so this is defensive
    /// rather than currently load-bearing — but capitalisation at a sentence
    /// start is not part of the rule, and a guard that fired on it would be
    /// asserting prose style instead of the invariant.
    const IN_PROGRESS_DELIVERY_GUARD_CLAUSES: &[(&str, &str)] = &[
        (
            "4, 3, 2, 1, 5, then 6",
            "the arm table's EVALUATION ORDER. Several responses match more than one \
             row, and the conclusive, permissive arms are 1 and 5 — so a reader taking \
             the table top-down reaches \"proceed to vet\" before ever reaching the \
             UNKNOWN arms, which turns a degraded read into a confident observation of \
             not-delivered",
        ),
        (
            "arm 6",
            "the fail-closed DEFAULT arm. Written first as \"anything else\" on arm 5, it \
             put coord being down, a dead transport, and the superset route's degraded \
             200 all onto \"a clean, complete observation of not delivered -> proceed\" \
             — the exact inversion of `verification-and-evidence` \
             `unknown-must-not-render-as-a-default`, applied to the fleet's \
             highest-base-rate failure",
        ),
        (
            "unidentified default",
            "the STOP for an `IN PROGRESS` stamp carrying no session marker, or one that \
             cannot be positively attributed to the reading session. Without it an \
             unmarked stamp — hand-written, operator-written, or predating the marker \
             convention — matches no case and falls back to overwrite, which is \
             verbatim the regression the section opens by forbidding",
        ),
        (
            "route to closeout",
            "arm 1's terminal disposition — the one arm that stops a run whose work has \
             ALREADY LANDED. Without it a shipped plan is re-vetted and its phase agents \
             re-run against `main`, which is how PR #479 came to be built against work \
             PR #468 had already merged",
        ),
    ];

    /// Every bundled command that teaches the `IN PROGRESS` delivery guard must
    /// carry all of [`IN_PROGRESS_DELIVERY_GUARD_CLAUSES`].
    ///
    /// These bodies are what actually ship (see the module doc): on a device
    /// with no `qontinui-claude-config` checkout they are the ONLY copy, so a
    /// clause missing here is a clause the fleet does not have.
    #[test]
    fn bundled_delivery_guard_commands_carry_the_fail_closed_clauses() {
        let mut checked = 0usize;
        for (name, contents) in FLEET_COMMANDS {
            if !contents.contains(ARM_TABLE_READ) {
                continue;
            }
            checked += 1;
            // Whitespace-collapsed, so a hard-wrap that splits a clause across a
            // line break is not read as the clause having been removed. Two of
            // these clauses were split by a pure re-wrap in
            // `qontinui-claude-config#1027`; ALL FOUR are multi-word and so
            // wrap-sensitive. See [`collapse_ws`].
            let haystack = collapse_ws(contents).to_lowercase();
            for (token, why) in IN_PROGRESS_DELIVERY_GUARD_CLAUSES {
                assert!(
                    haystack.contains(&collapse_ws(token).to_lowercase()),
                    "bundled agent command {name} teaches the `IN PROGRESS` delivery \
                     guard (it names {ARM_TABLE_READ}) but never mentions {token:?} — \
                     {why}. Without it this command's copy of the guard fails OPEN, and \
                     the failure is silent: the prose still reads complete. Add it in \
                     qontinui-claude-config .claude/commands/{name}.md (then re-vendor). \
                     Note the match is whitespace-insensitive, so a line break inside \
                     the phrase is NOT what this is reporting — the words are genuinely \
                     absent"
                );
            }
        }
        // A command can leave this guard's scope SILENTLY: drop the delivery
        // read from `implement-plan.md` while keeping its pointer sentence and
        // `checked` falls to 1 with every assertion above still green. So close
        // the loop from the other side — anything that CITES the shared section
        // must also name a delivery read. That is exactly the
        // "keep the two in sync" instruction the files state and could not
        // enforce, and unlike a `checked >= 2` floor it assumes nothing about
        // how many commands are in the bundle.
        //
        // The anchor is multi-word prose matched against hard-wrapped markdown,
        // so BOTH sides are whitespace-collapsed: a body whose citation is
        // wrapped is in scope exactly as one whose citation fits on a line.
        // Before that, `verify-plan-status` cited this anchor across a line
        // break and was therefore invisible here — outside the guard's scope
        // while still telling readers to apply the section's disposition, which
        // is verbatim the state this assertion's own message exists to prevent.
        //
        // ⚠️ The satisfier is DELIVERY_GUARD_DOORS **conditionally**, not
        // unconditionally, and the condition is the whole point. Closing this
        // loop worked originally because the satisfier and the clause-loop
        // SELECTOR were one constant: anything citing the anchor had to name
        // `coord_work_unit_list_citations`, which is exactly what puts it back
        // in the clause loop above. Splitting the constant catches the DROP
        // case but would let the SWAP case through — replace that one token
        // with `coord_query_delivery` and a body leaves both clause loops
        // silently, `checked` falls, and the `checked > 0` floor still passes.
        //
        // So a body qualifies on the broad door only while it PROVES it owns a
        // divergent disposition table of its own, by declaring the divergence
        // in as many words. That is what `verify-plan-status` genuinely does;
        // a body that merely swaps the token does not, and still fails here.
        for (anchor, _) in CROSS_COMMAND_SECTION_ANCHORS {
            let needle = collapse_ws(anchor);
            // Lowercased for the same reason the clause loop above is, and
            // stated there: capitalisation at a sentence start is not part of
            // the rule, and a guard that fired on it would be asserting prose
            // style. The declaration sits at the start of a bolded run in a
            // table cell today, so moving it mid-sentence must not fire this.
            let divergence = collapse_ws(DECLARED_DIVERGENCE).to_lowercase();
            for (name, contents) in FLEET_COMMANDS {
                let normalised = collapse_ws(contents);
                let restates_the_table = contents.contains(ARM_TABLE_READ);
                let owns_a_divergent_table = contents.contains(DIVERGENT_TABLE_DOOR)
                    && normalised.to_lowercase().contains(&divergence);
                assert!(
                    !normalised.contains(&needle) || restates_the_table || owns_a_divergent_table,
                    "bundled agent command {name} points readers at the {anchor:?} \
                     section but neither names {ARM_TABLE_READ} nor declares a \
                     divergent disposition table of its own ({DELIVERY_GUARD_DOORS:?} \
                     plus {DECLARED_DIVERGENCE:?}), so it has dropped out \
                     of this guard's scope while still telling a reader to apply that \
                     section's disposition — the clauses above stop being checked for \
                     it and nothing else notices. Restore the delivery read in \
                     the canonical body qontinui-claude-config/.claude/commands/{name}.md \
                     and re-vendor it here (editing the bundled copy alone is what \
                     reddens check #15c on qontinui-claude-config `main`), or remove the \
                     pointer"
                );
            }
        }
        assert!(
            checked > 0,
            "no bundled command mentions {ARM_TABLE_READ:?} — either the bundle lost its \
             `IN PROGRESS` delivery guard entirely or this guard's content probe went \
             stale. Both need a human look; neither is a passing test"
        );
    }

    /// Cross-command section pointers, as `(anchor text, the command that
    /// defines it)`.
    ///
    /// `/implement-plan` does not restate the disposition table — it points at
    /// `/vet-plan`'s section by heading text. That is the deliberate design
    /// (the section was made explicitly shared across commands rather than
    /// duplicated), which makes the pointer a wiring edge like any other.
    const CROSS_COMMAND_SECTION_ANCHORS: &[(&str, &str)] =
        &[("`IN PROGRESS` is CONDITIONALLY overwritable", "vet-plan")];

    /// A bundled command's pointer at another bundled command's section must
    /// resolve inside the bundle.
    ///
    /// Renaming the heading would leave the pointer dangling with nothing
    /// failing: the reader who follows it finds no such section and falls back
    /// to the pre-guard behaviour, which is overwrite. On a device with no
    /// `qontinui-claude-config` checkout there is no second place the reader
    /// could resolve it from.
    #[test]
    fn cross_command_section_pointers_resolve_within_the_bundle() {
        assert!(
            !CROSS_COMMAND_SECTION_ANCHORS.is_empty(),
            "CROSS_COMMAND_SECTION_ANCHORS is empty, so this test asserts nothing. The \
             bundle's cross-command pointers did not stop existing; the table did"
        );
        for (anchor, target) in CROSS_COMMAND_SECTION_ANCHORS {
            let needle = collapse_ws(anchor);
            let mut defined = false;
            let mut citers: Vec<&&str> = Vec::new();
            for (name, contents) in FLEET_COMMANDS {
                // Whitespace-collapsed on both sides: a citation the author
                // hard-wrapped is still a citation, and reading it as absent is
                // what let this edge go unwatched. See [`collapse_ws`].
                let normalised = collapse_ws(contents);
                if !normalised.contains(&needle) {
                    continue;
                }
                if name == target {
                    // `# ` + the anchor matches the heading at ANY level and
                    // does NOT match a prose mention, so a heading renamed while
                    // the old wording survives elsewhere in the file still fails
                    // — the case that would otherwise dangle the pointer silently.
                    //
                    // ⚠️ RAW on purpose, unlike the citation scan above. A
                    // markdown heading cannot wrap, so collapsing buys nothing
                    // here and COSTS the strictness the comment claims: against
                    // a collapsed haystack a bare `#` ending any line (a closed
                    // ATX heading, a fenced block, a table cell) followed by a
                    // prose mention would satisfy it with the real heading gone.
                    defined = contents.contains(&format!("# {anchor}"));
                } else {
                    citers.push(name);
                }
            }
            // Checked first: with no citer left there is no edge to dangle, and
            // the honest failure is that this guard went stale — not that the
            // target dropped a heading nobody points at any more.
            assert!(
                !citers.is_empty(),
                "no bundled command cites {anchor:?}, so this guard is watching an edge \
                 that no longer exists. Drop the row from \
                 CROSS_COMMAND_SECTION_ANCHORS, or restore the citation that was lost"
            );
            assert!(
                defined,
                "bundled agent command(s) {citers:?} point readers at {target}'s \
                 {anchor:?} section, but {target} no longer contains that text. Either \
                 restore the heading in the canonical body \
                 qontinui-claude-config/.claude/commands/{target}.md and re-vendor it \
                 here (editing the bundled copy alone is what reddens check #15c on \
                 qontinui-claude-config `main`) or \
                 update every citation of it — a dangling pointer here drops the reader \
                 back to the behaviour the section exists to forbid"
            );
        }
    }

    /// The two UNKNOWN arms that a degraded delivery read makes LOOK CLEAN, as
    /// `(token, why it is load-bearing)`.
    ///
    /// [`IN_PROGRESS_DELIVERY_GUARD_CLAUSES`] covers the arms whose absence a
    /// reader would notice: the evaluation order, the fail-closed default, the
    /// unidentified-stamp STOP, arm 1's closeout route. These two are different
    /// in kind — **neither is error-shaped**. Both answer `200` with a
    /// parseable `delivery` and no `citations_error`, so arm 6's enumeration
    /// (errors, unparseable or non-2xx bodies, an absent `delivery`, a dead
    /// transport) does not reach them, and a copy carrying arm 6 alone still
    /// scores a degraded window as arm 5 — "a clean, complete observation of
    /// not delivered".
    ///
    /// They were the last thing to reach the copies: `implement-plan.md`
    /// carried the arm order and arm 6 but named neither of these until the
    /// follow-up that added this guard.
    const CLEAN_LOOKING_UNKNOWN_ARMS: &[(&str, &str)] = &[
        (
            "evidence_complete",
            "arm 2's only discriminator, and it must NOT be keyed on `shipped`: the two \
             derive independently (`shipped = inputs.delivered`, `evidence_complete = \
             evidence_gaps.is_empty()`) and the merged-predicate-degraded gap is \
             unit-independent, so `shipped: true` with `evidence_complete: false` is \
             reachable and falls through to the permissive arm without it",
        ),
        (
            "merged_degraded_reason",
            "arm 3, evaluated ahead of every arm but 4. It sits BESIDE `delivery` and is \
             present even when the verdict could not be derived at all, so while it is \
             set every citation's `merged: false` is UNKNOWN rather than an observation \
             — and nothing about the response looks like an error",
        ),
        (
            "unknown-must-not-render-as-a-default",
            "the served `verification-and-evidence` clause both arms exist to satisfy. A \
             copy that drops the citation keeps the arms but loses the reason, which is \
             what invites the next editor to collapse them back into `not shipped`",
        ),
    ];

    /// Every command in the scope of
    /// [`bundled_delivery_guard_commands_carry_the_fail_closed_clauses`] must
    /// also name [`CLEAN_LOOKING_UNKNOWN_ARMS`].
    ///
    /// Same scope probe ([`ARM_TABLE_READ`]) and the same reasoning, so the two
    /// compose: that guard keeps the arms a reader would miss, this one keeps
    /// the arms a reader would not.
    #[test]
    fn bundled_delivery_guard_commands_name_the_clean_looking_unknown_arms() {
        let mut checked = 0usize;
        for (name, contents) in FLEET_COMMANDS {
            if !contents.contains(ARM_TABLE_READ) {
                continue;
            }
            checked += 1;
            // Collapsed for uniformity with its sibling guard. Every token here
            // is currently a single word, so this is a no-op today -- it is the
            // shape that matters: a multi-word arm added later is wrap-proof by
            // construction rather than by the next author remembering.
            let normalised = collapse_ws(contents);
            for (token, why) in CLEAN_LOOKING_UNKNOWN_ARMS {
                assert!(
                    normalised.contains(&collapse_ws(token)),
                    "bundled agent command {name} teaches the `IN PROGRESS` delivery \
                     guard (it names {ARM_TABLE_READ}) but never mentions {token:?} — \
                     {why}. A copy missing it fails OPEN on the one response shape that \
                     reads as a clean observation, and on a device with no \
                     qontinui-claude-config checkout this file is the ONLY copy; add it \
                     in qontinui-claude-config .claude/commands/{name}.md (then re-vendor)"
                );
            }
        }
        assert!(
            checked > 0,
            "no bundled command mentions {ARM_TABLE_READ:?} — either the bundle lost its \
             `IN PROGRESS` delivery guard entirely or this guard's content probe went \
             stale. Both need a human look; neither is a passing test"
        );
    }

    /// A command may not teach the do-not-overwrite lifecycle tokens and then
    /// OMIT `IN PROGRESS`.
    ///
    /// This is the original defect, encoded. The two guards above are scoped by
    /// [`ARM_TABLE_READ`], so they say nothing about a command that teaches the
    /// lifecycle list while carrying no delivery guard AT ALL — which is
    /// exactly the state `/vet-plan` was in: `SHIPPED` / `SUPERSEDED` /
    /// `OBSOLETE` listed as protected, `IN PROGRESS` simply absent, and a vet
    /// pass free to re-stamp a plan whose work had landed, satisfy its own
    /// VETTED gate with the stamp it had just written, and re-run phase agents
    /// against `main`.
    ///
    /// The probe is the CO-OCCURRENCE of two of the trio rather than one token:
    /// the two spellings in the bundle punctuate the list differently
    /// (`` `SHIPPED` / `SUPERSEDED` / `OBSOLETE` `` against `` `SHIPPED`,
    /// `SUPERSEDED` or `OBSOLETE` ``), so no single literal matches both, and
    /// `SUPERSEDED` alone is an ordinary English word a later command could use
    /// in prose having nothing to do with a plan stamp.
    #[test]
    fn bundled_lifecycle_commands_dispose_of_in_progress() {
        let mut checked = 0usize;
        for (name, contents) in FLEET_COMMANDS {
            if !(contents.contains("SUPERSEDED") && contents.contains("OBSOLETE")) {
                continue; // not a command that disposes of a plan lifecycle stamp
            }
            checked += 1;
            // Whitespace-collapsed: this phrase is multi-word, and a pure
            // re-wrap of the canonical body in qontinui-claude-config splits it
            // without changing a single word. See [`collapse_ws`].
            assert!(
                collapse_ws(contents).contains(&collapse_ws("is CONDITIONALLY overwritable")),
                "bundled agent command {name} teaches the do-not-overwrite lifecycle \
                 tokens but never says what to do with an `IN PROGRESS` stamp. That \
                 exact omission is what let a vet pass overwrite a plan whose work had \
                 already landed and then re-implement it; restore the \"`IN PROGRESS` is \
                 CONDITIONALLY overwritable\" disposition in \
                 qontinui-claude-config .claude/commands/{name}.md (then re-vendor)"
            );
        }
        assert!(
            checked > 0,
            "no bundled command mentions both `SUPERSEDED` and `OBSOLETE` — either the \
             bundle lost its plan-lifecycle procedures or this guard's content probe \
             went stale"
        );
    }

    /// The two `/health` keys the default-tenant card READS, spelled exactly as
    /// `crate::mcp_api`'s health handler serves them.
    ///
    /// The PRODUCER half of this contract is already pinned from both ends in
    /// `mcp_api.rs` — `health_active_tenant_fields_render_all_three_pins` over
    /// the pure renderer, and `the_health_handler_emits_the_active_tenant_fields`
    /// over the handler's own source. The CONSUMER half had nothing. Renaming a
    /// key would redden `mcp_api.rs` and leave this card green while it silently
    /// degrades to "build predates the field" — a clean-looking WRONG answer,
    /// not an error, which is the same failure class
    /// [`CLEAN_LOOKING_UNKNOWN_ARMS`] exists for one subsystem over.
    const ACTIVE_TENANT_HEALTH_KEYS: [&str; 2] = ["activeTenantId", "activeTenantPin"];

    /// Every arm the default-tenant card can print, as `(row, why it is
    /// load-bearing)`.
    ///
    /// The card ships TWO readers of the same `/health` body — a bash one in
    /// Step 4 and a PowerShell twin further down — so each of these appears
    /// exactly twice in the canonical body, and the guard below asserts that
    /// COUNT rather than mere presence. A re-vendor that updates one twin and
    /// not the other is the drift this catches: both halves keep printing, the
    /// prose still reads complete, and the two platforms quietly answer
    /// differently about which tenant a `--tenant`-less `/findings-steward`
    /// cycle would run against.
    const DEFAULT_TENANT_CARD_ARMS: &[(&str, &str)] = &[
        (
            "default tenant UNKNOWN - /health did not answer",
            "the no-body arm. Without it an unreachable runner falls through to the \
             pin-value match, whose empty-string arm reports `activeTenantPin` as \
             ABSENT — a statement about the runner's BUILD derived from a request that \
             never arrived",
        ),
        (
            "default tenant pinned",
            "the arm that names a tenant. It is the only row a reader can act on, and \
             the only one that must carry the uuid rather than describe it",
        ),
        (
            "unpinned (single-tenant; a --tenant-less /findings-steward reads its own \
             door: default_source=session-binding)",
            "`unpinned` is the LEGITIMATE single-tenant shape (the key absent, or an \
             explicit JSON null), not a fault — see `crate::session::tenant_pin`, whose \
             whole reason for being a type is that this arm and the next one were once \
             one `None`. The parenthetical is what stops a reader reading a correct \
             machine as a broken one, and it is where the steward's `default_source` \
             for this arm is actually named",
        ),
        (
            "unresolvable - machine.json is missing, unreadable, not JSON, or \
             active_tenant_id is not a UUID; a --tenant-less /findings-steward STOPS \
             UNKNOWN",
            "`unresolvable` is the fail-closed arm, and the reason must travel with it: \
             the row states WHICH four conditions produce it, so it cannot be read as \
             the benign `unpinned` above, and it states that a cycle STOPS rather than \
             running against a guessed tenant",
        ),
        (
            "activeTenantPin is present but this reader could not parse a value out of it",
            "present-but-unparsed. Folding it into the absent arm below would report a \
             READER defect as a statement about the runner's build — the same split the \
             `coord cred (now)` row one screen up makes, for the same reason",
        ),
        (
            "no activeTenantPin key in this /health body (build predates the field)",
            "key-absent, the other side of that split. This is the ONLY arm entitled to \
             blame the runner's build, and it is reachable today: a box running a build \
             from before the field landed serves a body carrying neither key",
        ),
        (
            "is not a value this reader knows",
            "the unrecognised-value arm. `activeTenantPin` is a three-way enum; a fourth \
             variant added server-side must read as UNKNOWN here, never fall through to \
             a default. Served policy `verification-and-evidence` \
             `unknown-must-not-render-as-a-default`",
        ),
    ];

    /// Every bundled command that reads `/health`'s `activeTenantPin` must keep
    /// all of [`DEFAULT_TENANT_CARD_ARMS`], in BOTH of its platform twins, and
    /// must spell the [`ACTIVE_TENANT_HEALTH_KEYS`] the runner actually serves.
    ///
    /// These bodies are what ships (see the module doc): on a device with no
    /// `qontinui-claude-config` checkout they are the ONLY copy, so an arm lost
    /// in a re-vendor is an arm the fleet does not have. That is not
    /// hypothetical in this directory — #1619 re-vendors 11 byte-drifted bodies
    /// and #1658 exists to restore rows an earlier re-vendor silently reverted.
    #[test]
    fn bundled_default_tenant_cards_keep_every_arm_in_both_twins() {
        let mut checked = 0usize;
        for (name, contents) in FLEET_COMMANDS {
            // Scope probe: the card is defined by READING the pin key, not by
            // being named `whereami` — a second command that grows this row is
            // in scope the moment it does.
            if !contents.contains("activeTenantPin") {
                continue;
            }
            checked += 1;

            for key in ACTIVE_TENANT_HEALTH_KEYS {
                assert!(
                    contents.contains(key),
                    "bundled agent command {name} reads the runner's default-tenant \
                     fields but never names {key:?}. `/health` serves `activeTenantId` \
                     and `activeTenantPin` together (`mcp_api.rs`, \
                     `active_tenant_health_fields`); a card that parses only one of them \
                     cannot tell `unpinned` from `unresolvable`, because the id is null \
                     for BOTH"
                );
            }

            // Whitespace-collapsed on both sides: these arms are long, and a
            // pure re-wrap of the canonical body splits them without changing a
            // word. See [`collapse_ws`]. Case-insensitive for the same reason
            // the neighbouring clause guard is — the words are the invariant,
            // their capitalisation is prose style.
            let haystack = collapse_ws(contents).to_lowercase();
            for (arm, why) in DEFAULT_TENANT_CARD_ARMS {
                let needle = collapse_ws(arm).to_lowercase();
                let seen = haystack.matches(&needle).count();
                assert!(
                    seen >= 2,
                    "bundled agent command {name} prints the default-tenant row {arm:?} \
                     {seen} time(s), not the 2 the card needs — {why}. The card carries \
                     a bash reader AND a PowerShell twin of the same `/health` body, so \
                     each arm is written twice; one occurrence means a re-vendor updated \
                     one twin and left the other behind, and the two platforms now \
                     disagree about this runner's default tenant. Restore it in \
                     qontinui-claude-config .claude/commands/{name}.md (then re-vendor). \
                     The match is whitespace- and case-insensitive, so neither a line \
                     break inside the phrase nor a capitalisation change is what this is \
                     reporting"
                );
            }

            // The three-way split is the entire reason `TenantPin` is a type
            // rather than an `Option<Uuid>`; a card that drops this sentence
            // keeps all three arms and loses the one thing that stops the next
            // editor collapsing `unresolvable` back into "unset".
            assert!(
                haystack.contains(&collapse_ws("is NOT \"unset\"").to_lowercase()),
                "bundled agent command {name} prints all three `activeTenantPin` arms \
                 but never says that `unresolvable` is NOT \"unset\". `unpinned` IS \
                 unset; `unresolvable` is a machine that tried to state its tenant and \
                 produced garbage, and `activeTenantId` is null for both — so a reader \
                 who loses that sentence has no way left to tell a correctly-configured \
                 single-tenant box from a broken one. `mcp_api.rs`'s \
                 `health_active_tenant_fields_render_all_three_pins` asserts the same \
                 invariant on the producing side"
            );

            // The REACHABILITY template is what a reader renders the card from.
            // Dropping the row there while keeping both readers leaves the row
            // printed but undocumented — and an undocumented row is the one a
            // summariser drops.
            assert!(
                collapse_ws(contents).contains(&collapse_ws(
                    "default tenant      pinned <uuid> | unpinned (...) | \
                     unresolvable - <why> | UNKNOWN - <why>"
                )),
                "bundled agent command {name} reads `activeTenantPin` but its \
                 REACHABILITY output template no longer lists the `default tenant` row \
                 with all four of its shapes. The template is the copy a reader renders \
                 from; a row missing there is a row that gets summarised away even while \
                 the readers above still print it"
            );
        }
        assert!(
            checked > 0,
            "no bundled command reads `/health`'s `activeTenantPin` — either the bundle \
             lost the default-tenant card (qontinui-claude-config#1088, plan \
             2026-09-17-findings-carry-a-triage-stamp-and-the-steward-reads-since-last-run \
             Phase 5) or this guard's content probe went stale. Both are findings; \
             neither is a pass"
        );
    }

    /// The bundled `/unattended` closes every session by running
    /// `/finish-session`, so the bundle must carry `/finish-session` too.
    ///
    /// Before plan
    /// `2026-10-29-bundle-finish-session-so-every-dispatched-session-can-record-finished`
    /// (Phase 3) it did not: a runner-dispatched session on a device with no
    /// fleet `.claude` tree was told to run a command its workdir never had, so
    /// it could not record `session_status=finished` and a rebuilt runner kept
    /// offering it for resume. Literals are spelled here on purpose — this test
    /// must fail if the roster line is dropped, not follow it.
    #[test]
    fn bundle_carries_finish_session_beside_unattended() {
        let roster: Vec<&str> = FLEET_COMMANDS.iter().map(|(n, _)| *n).collect();
        assert!(
            roster.contains(&"finish-session"),
            "FLEET_COMMANDS has no \"finish-session\" entry, but the bundled \
             /unattended ends every session with /finish-session — a dispatched \
             session on a device without a fleet .claude tree cannot record \
             finished. Restore (\"finish-session\", FINISH_SESSION) in FLEET_COMMANDS"
        );
        let unattended = FLEET_COMMANDS
            .iter()
            .find(|(n, _)| *n == "unattended")
            .map(|(_, b)| *b)
            .expect("the bundle carries \"unattended\"");

        // Every `/finish-session` reference, read as the whole slash-command
        // token it starts (so `/finish-session-foo` would be read as
        // `finish-session-foo`, not as a hit on the roster name).
        // Split on `/` rather than byte-slicing after a match, so no index can
        // land inside a UTF-8 character (the bodies are full of em dashes).
        let mut references = 0usize;
        for after_slash in unattended.split('/').skip(1) {
            let token: String = after_slash
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            if !token.starts_with("finish-session") {
                continue;
            }
            assert!(
                roster.contains(&token.as_str()),
                "the bundled /unattended references /{token}, which is not a bundled \
                 command name — the reference dangles on any device whose workdir \
                 only has the bundle. Bundled names: {roster:?}"
            );
            references += 1;
        }
        assert!(
            references > 0,
            "the bundled /unattended no longer references /finish-session, so this \
             guard watches an edge that no longer exists. Re-read the plan before \
             dropping finish-session from the bundle"
        );
    }

    /// `/whereami` documents the `[provisioned: …]` token's
    /// `skipped-<reason>=<n>` spellings as a closed list, and the renderer
    /// (`served_corpus::Provisioned::render`) emits one per `SkipReason::wire()`
    /// with `_` spelled `-`. A reason added without its doc entry renders a
    /// token the card's reader has never been told about — which is how
    /// `probe_unknown_in_repo` (qontinui-runner#2304) shipped.
    ///
    /// The `match` below is exhaustive, so a new variant fails to compile here
    /// until it gets an arm. That is a PROMPT to add it to `roster` too, not a
    /// guarantee: an arm added without a roster entry still compiles. The
    /// search is confined to the `provisioned` row, so a spelling mentioned
    /// elsewhere in the card cannot satisfy it.
    #[test]
    fn whereami_names_every_skip_reason_the_provisioned_token_can_render() {
        use crate::capability_manifest::SkipReason;
        let row = WHEREAMI
            .lines()
            .find(|l| l.starts_with("| `provisioned` |"))
            .expect("whereami.md has a `provisioned` row in its token table");
        let roster = [
            SkipReason::GitTracked,
            SkipReason::ProbeUnknownInRepo,
            SkipReason::RootVersioned,
            SkipReason::WriteFailed(String::new()),
            SkipReason::Unresolved(String::new()),
            SkipReason::Rejected(String::new()),
            SkipReason::RepoAuthored,
            SkipReason::OperatorAuthored(String::new()),
            SkipReason::ServedInPlace,
        ];
        for reason in &roster {
            match reason {
                SkipReason::GitTracked
                | SkipReason::ProbeUnknownInRepo
                | SkipReason::RootVersioned
                | SkipReason::WriteFailed(_)
                | SkipReason::Unresolved(_)
                | SkipReason::Rejected(_)
                | SkipReason::RepoAuthored
                | SkipReason::OperatorAuthored(_)
                | SkipReason::ServedInPlace => {}
            }
            let spelled = format!("`{}`", reason.wire().replace('_', "-"));
            assert!(
                row.contains(&spelled),
                "whereami.md's `provisioned` row does not name {spelled}; add it there \
                 (canonical: qontinui-claude-config .claude/commands/whereami.md) and re-vendor"
            );
        }
    }
}
