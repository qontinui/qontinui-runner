//! TerminalManager — registry of active terminal sessions.
//!
//! Follows the same HashMap-based manager pattern as `claude_session::SessionManager`.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tauri::{AppHandle, Emitter};
use tracing::{debug, error, info, warn};

use super::interceptor::OutputInterceptor;
use super::session::TerminalSession;
use super::spawn_refusal::SpawnFailure;
use super::types::{TerminalId, TerminalInfo};
use crate::coord_drain_state::SpawnOrigin;

/// The `terminal-created` event payload: the session's [`TerminalInfo`] plus
/// the runner-local `surface` hint (plan
/// `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`,
/// D3). `surface` says whether the frontend should SELECT the new tab; it is
/// [`super::focus_coalescer::decide_for_create`]'s verdict for the spawn's
/// origin — always `true` for an operator-created tab; for unattended ones
/// coalesced per window (one window shared by the view-switching origins, a
/// separate one for the tab-only origins). Flattened beside the info rather than added to
/// `TerminalInfo`, which is the cross-repo wire schema (`qontinui-schemas`,
/// `deny_unknown_fields`) — the same reasoning that keeps the bypass hint a
/// separate event.
#[derive(serde::Serialize)]
pub(crate) struct TerminalCreatedEvent<'a> {
    #[serde(flatten)]
    pub(crate) info: &'a TerminalInfo,
    pub(crate) surface: bool,
}

/// Emit `terminal-created` for `info`, deciding its `surface` for `origin`.
fn emit_terminal_created(emitter: &AppHandle, info: &TerminalInfo, origin: SpawnOrigin) {
    let surface = super::focus_coalescer::decide_for_create(origin, &info.id);
    if let Err(e) = emitter.emit("terminal-created", &TerminalCreatedEvent { info, surface }) {
        error!("Failed to emit terminal-created: {}", e);
    }
}
use crate::claude_session::SessionManager;

/// Manages all active terminal sessions.
pub struct TerminalManager {
    sessions: Mutex<HashMap<TerminalId, Arc<TerminalSession>>>,
    interceptor: Arc<OutputInterceptor>,
    /// Remote identity per LOCAL terminal id, for tabs opened by
    /// `terminal_attach_remote` (Phase 4). Kept beside the session rather
    /// than on it because `TerminalInfo` is a shared-schema type that cannot
    /// carry it; removed with the session in [`Self::close`].
    remote_identities: Mutex<HashMap<TerminalId, super::types::RemoteTabIdentity>>,
    /// The `RemotePaneIo` behind each remote tab, keyed like
    /// `remote_identities`. The attach client's routing table drops a pane
    /// the moment its remote side exits, but the DEAD tab stays open and is
    /// closed later — this is what lets that close still report the detach
    /// it queued (plan
    /// `2026-09-16-remote-tab-cannot-be-released-so-the-target-terminal-stays-claimed`).
    /// Removed with the session in [`Self::close`].
    remote_panes: Mutex<HashMap<TerminalId, Arc<super::remote_pane_io::RemotePaneIo>>>,
    /// Told `(pinned harness id, terminal id, coord session id)` every time a
    /// terminal is wired to its coord session row
    /// ([`Self::bind_coord_session`]). main.rs
    /// attaches the finished-marker late delivery here, so a mark made before
    /// the terminal had a coord row is not stranded local-only. Unattached →
    /// binding just sets the id.
    coord_bind_observer: OnceLock<CoordBindObserver>,
    /// Terminal ids being BUILT right now — by [`Self::create`] (whose holder
    /// pane exists before its session is inserted) or by
    /// [`Self::adopt_holder_pane`]. Claimed under the sessions lock together
    /// with the "not already open" check ([`Self::claim_in_flight`]), so no
    /// build can insert over another (orphaning a session, unlisted but
    /// running), and the boot sweep skips them.
    in_flight: Mutex<HashSet<String>>,
    /// The runner-shutdown latch: set at the top of [`Self::close_all`],
    /// before anything is drained or killed. While set,
    /// `terminal_session_record_close` refuses a `pty-exit` close, so a
    /// lifecycle row's state after a runner shutdown is decided HERE — by the
    /// backend — and never by whether the webview could still service an
    /// `invoke` (plan `2026-10-28-force-exited-runner-restore-set-follow-ups`,
    /// Phase 6).
    ///
    /// It is never cleared: `close_all` runs only on the way to process exit.
    /// The known cost is that a PTY the user ends during the teardown window
    /// also leaves its row `open`, which restores it — the safe direction.
    shutting_down: AtomicBool,
}

/// How [`TerminalManager::close_all`] treats the panes at shutdown — STATED by
/// the door that started the teardown, never inferred: a close request states
/// it in its body ([`CloseMode::from_request_body`]); the runner upgrade's
/// handoff exit and a SIGTERM / SIGHUP each state [`CloseMode::Handoff`]
/// (`crate::runner_upgrade::routes`, `crate::shutdown_signals`).
/// Plan `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`, D1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CloseMode {
    /// Quit: every pane's process is ended. The window X, and any close
    /// request that did not ask for a handoff.
    #[default]
    Kill,
    /// Restart or stop: a holder-backed pane is DETACHED and its process left
    /// running for the next runner's boot sweep to adopt; an in-process pane
    /// is still killed. A close request asks for it only with an explicit
    /// `{"handoff":"holders"}`; the runner upgrade's handoff exit runs it; a
    /// SIGTERM / SIGHUP always runs it, because a signal death never ended a
    /// holder running in its own scope or session (one that fell back into
    /// the unit's cgroup dies with the unit either way). A successor is NOT
    /// implied: after a plain `systemctl --user stop` the detached panes wait
    /// for whichever runner next boots on this instance.
    Handoff,
}

impl CloseMode {
    /// The mode a close-request body asks for: `{"handoff": "holders"}` is
    /// [`CloseMode::Handoff`]; an absent field, any other value, or no body
    /// at all is a normal close (D1 — a handoff is never inferred).
    pub fn from_request_body(body: Option<&serde_json::Value>) -> Self {
        match body.and_then(|b| b.get("handoff")).and_then(|h| h.as_str()) {
            Some("holders") => CloseMode::Handoff,
            _ => CloseMode::Kill,
        }
    }
}

/// The ONE-SHOT slot that carries a close request's [`CloseMode`] from the
/// HTTP door to the `CloseRequested` worker that runs the teardown (D1). The
/// door only calls `window.close()`; the worker the window X shares is what
/// runs `run_teardown`, so the mode has to travel beside the event.
///
/// One-shot on both ends: [`Self::arm`] hands back a guard that CLEARS the
/// slot unless [`ArmedClose::commit`] is called (a refused close leaves no
/// mode behind), and [`Self::take`] empties it, so a later X click can never
/// inherit a handoff.
#[derive(Debug, Default)]
pub struct PendingCloseMode(Mutex<Option<CloseMode>>);

impl PendingCloseMode {
    /// Stage `mode` for the close about to be requested.
    pub fn arm(&self, mode: CloseMode) -> ArmedClose<'_> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(mode);
        ArmedClose {
            slot: self,
            committed: false,
        }
    }

    /// Take the staged mode, leaving the slot empty; [`CloseMode::Kill`] when
    /// none was staged (the window X).
    pub fn take(&self) -> CloseMode {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
            .unwrap_or_default()
    }

    fn clear(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }
}

/// A staged [`PendingCloseMode`]; dropped without [`Self::commit`] it clears
/// the slot.
#[must_use = "an armed close mode is cleared on drop unless committed"]
pub struct ArmedClose<'a> {
    slot: &'a PendingCloseMode,
    committed: bool,
}

impl ArmedClose<'_> {
    /// The close was requested: leave the mode for the worker to take.
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for ArmedClose<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.slot.clear();
        }
    }
}

/// What [`TerminalManager::close_all`] did: whether the teardown was
/// complete, and (for [`CloseMode::Handoff`]) the per-pane handoff counts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CloseAllOutcome {
    /// No terminal fell to the kill-only fallback (and the sessions lock was
    /// readable). The shutdown marker's `teardown_complete` bit.
    pub complete: bool,
    /// The handoff counts; all zero for a [`CloseMode::Kill`] teardown.
    pub handoff: HandoffSummary,
}

/// How long `close_all(_, Handoff)` keeps releasing holder panes past its
/// global deadline before it abandons the rest unreleased (counted
/// unconfirmed). Comfortably inside the teardown's force-exit margin, so the
/// handoff can never be what trips the force-exit watchdog
/// (`handoff_late_release_budget_fits_inside_the_force_exit_margin`).
pub const HANDOFF_LATE_RELEASE_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// What a [`CloseMode::Handoff`] `close_all` did, pane by pane — the counts
/// its one summary line reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HandoffSummary {
    /// Detached; the holder took the detach — the process survives.
    pub detached: usize,
    /// In-process panes, killed.
    pub killed_in_process: usize,
    /// Released, detach not confirmed — may survive.
    pub unconfirmed: usize,
    /// Detached, but the holder dies with the runner's unit cgroup.
    pub killed_unprotected: usize,
}

impl HandoffSummary {
    fn count(&mut self, outcome: &super::session::HandoffOutcome) {
        use super::session::HandoffOutcome as O;
        match outcome {
            O::Detached { .. } => self.detached += 1,
            O::KilledInProcess => self.killed_in_process += 1,
            O::Unconfirmed { .. } => self.unconfirmed += 1,
            O::KilledUnprotected { .. } => self.killed_unprotected += 1,
        }
    }

    /// The teardown's one summary line.
    pub fn line(&self) -> String {
        let mut line = format!(
            "handoff: {} detached, {} killed (in-process), {} unconfirmed",
            self.detached, self.killed_in_process, self.unconfirmed
        );
        if self.killed_unprotected > 0 {
            line.push_str(&format!(
                ", {} killed ({})",
                self.killed_unprotected,
                super::session::HandoffOutcome::UNPROTECTED_CGROUP
            ));
        }
        line
    }
}

/// Why [`TerminalManager::adopt_holder_pane`] adopted nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptError {
    /// The terminal id is already open or being built: another path owns it.
    Claimed(String),
    /// The attach to the holder failed — definitively or not
    /// ([`super::daemon_pane_io::AttachError::definitive`]).
    Attach(super::daemon_pane_io::AttachError),
    /// The session could not be built around the attached pane, which was
    /// detached again (the holder keeps its child).
    Session(String),
}

impl std::fmt::Display for AdoptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdoptError::Claimed(m) => write!(f, "{m}"),
            AdoptError::Attach(e) => write!(f, "{e}"),
            AdoptError::Session(m) => write!(f, "session: {m}"),
        }
    }
}

/// A [`TerminalManager::claim_in_flight`] claim, released on drop.
struct InFlightClaim<'a> {
    manager: &'a TerminalManager,
    id: String,
}

impl Drop for InFlightClaim<'_> {
    fn drop(&mut self) {
        self.manager
            .in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
    }
}

/// See [`TerminalManager::coord_bind_observer`].
type CoordBindObserver = Box<dyn Fn(&str, &str, uuid::Uuid) + Send + Sync>;

/// Whether opening a terminal in `dir` should pre-accept Claude's workspace
/// trust for it, and under which scope rule — `None` means out of scope.
///
/// Trust is what stops a directory's `.claude/settings.json` hooks and
/// `.mcp.json` servers from auto-executing, so granting it is a real decision —
/// and creating a terminal is NOT by itself a request to make that decision for
/// an arbitrary directory. Without this gate, opening a plain shell anywhere on
/// the machine would permanently mark that directory trusted in every account,
/// including the operator's own later interactive sessions.
///
/// Three populations are in scope:
///
/// - the workspace root and everything beneath it. This is the folder found from
///   the runner's own binary (`mcp::shared::current_project_path`), so it holds
///   the managed repos where the runner runs out of its own checkout, and not
///   where it is installed or was built in a worktree;
/// - for a spawn whose account is known ([`TrustArm::Pinned`]), the allocated
///   agent worktrees, by
///   [`allocated_worktree`](crate::claude_session::trust_gate::allocated_worktree):
///   the linked worktrees beneath one of
///   [`agent_worktree_roots`](crate::claude_session::trust_gate::agent_worktree_roots).
///   A root is named beneath the workspace root of the SETTINGS
///   (`workspace_paths::runner_workspace_root`), or by `QONTINUI_WORKTREE_ROOT`
///   or `COORD_WORKTREE_ROOT`, and may lead to another place, where its trees
///   then resolve. The first rule alone read such trees as nobody's: on a box
///   whose checkouts had moved, every terminal spawn into one skipped the trust
///   arm, and an interactive `claude` under an account that did not trust the
///   repository yet stopped at a dialog nobody answered (coord finding
///   `72053d0a-d337-428d-8069-34f305ece8bb`);
/// - the runner's OWN looping-agent home dirs
///   (`qontinui_runner_lib::looping_agent::home_root()`), which the runner
///   creates and provisions itself and which sit under the runner data dir,
///   outside the workspace root. Leaving them out was coord finding
///   `9089767f`: the Merge Shepherd's spawn skipped the trust gate silently,
///   its interactive `claude` raised the trust dialog, and the supervisor's
///   nudge answered it "No, exit".
///
/// Being in scope only means the trust ARM runs — on the pinned arm that is
/// the trust gate, so the tenant's autonomy dial still decides whether trust
/// is minted, and where it may not be the gate REFUSES the spawn; on the other
/// it is the mint for every known account ([`TrustArm::AccountChosenLater`]).
/// That mint asks no dial, so it does not extend to the worktrees that only the
/// second rule names. Anything outside all three keeps the dialog, which is the
/// correct default for a directory nobody has vouched for.
fn workspace_trust_scope(dir: &str, trust: &TrustArm) -> Option<&'static str> {
    trust_scope_for(
        dir,
        crate::mcp::shared::current_project_path().as_deref(),
        || worktree_roots_for(trust),
        &qontinui_runner_lib::looping_agent::home_root(),
    )
}

/// The agent-worktree roots both fences extend to on this arm: none where the
/// mint asks no dial ([`workspace_trust_scope`]).
fn worktree_roots_for(trust: &TrustArm) -> Vec<(String, std::path::PathBuf)> {
    match trust {
        TrustArm::Pinned(_) => crate::claude_session::trust_gate::agent_worktree_roots(),
        TrustArm::AccountChosenLater => Vec::new(),
    }
}

/// The pure rule behind [`workspace_trust_scope`], over injected roots.
/// `workspace_root` is `None` when no workspace root resolved — then only the
/// other roots can bring a directory in scope. The worktree roots are asked for
/// last, because naming them loads the settings.
fn trust_scope_for(
    dir: &str,
    workspace_root: Option<&str>,
    agent_worktree_roots: impl FnOnce() -> Vec<(String, std::path::PathBuf)>,
    looping_agent_root: &std::path::Path,
) -> Option<&'static str> {
    if workspace_root.is_some_and(|root| is_within(dir, root)) {
        return Some("workspace-root");
    }
    // A STRICT child only: the root itself holds every agent's home, and a
    // trust grant on it would reach all of them through Claude's
    // parent-directory inheritance.
    let la_root = looping_agent_root.to_string_lossy();
    if is_within(dir, &la_root) && !is_within(&la_root, dir) {
        return Some("looping-agent-home");
    }
    // Only a worktree is allocated, so the root itself, an allocation's own
    // directory and anything else kept there stay out.
    let roots = agent_worktree_roots();
    if roots.is_empty() {
        // The caller extends this rule to no root, so there is nothing to log.
        return None;
    }
    match crate::claude_session::trust_gate::allocated_worktree(std::path::Path::new(dir), &roots) {
        Ok(()) => Some("agent-worktree"),
        Err(reason) => {
            info!(dir = %dir, reason = %reason, "terminal: not an allocated agent worktree");
            None
        }
    }
}

/// How [`TerminalManager::create`] establishes Claude workspace trust for the
/// PTY's directory — STATED by the caller, never inferred.
///
/// Stated rather than derived from `extra_env` for the reason `resource_override`
/// is a required parameter on the same function: a default would let the next
/// spawn surface inherit an answer nobody chose. The two arms differ in who
/// knows the account, and therefore in whether the trust write can be derived
/// at all (conjunct 3 of `claude_session::trust_gate` — "the write targets the
/// exact `CLAUDE_CONFIG_DIR` the spawn will use").
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustArm {
    /// The caller has RESOLVED the account the child runs under — `None` is
    /// the ambient default (`~/.claude.json`), a value and not an absence —
    /// and pins it onto the PTY. Every backend spawn is this: the
    /// gate-continuation and condition-check terminals, a looping agent, an
    /// account-migration respawn, `POST /terminals` with `account`. These exec
    /// `claude` INTERACTIVELY, the one child shape that hangs on the trust
    /// dialog, and the coord-driven ones are unattended by construction. Trust
    /// is DERIVED for that one account through the trust gate at the tenant's
    /// dial strength (`SpawnSurface::InteractivePty`, so a withheld mint is a
    /// refusal rather than a hang); a refusal refuses the spawn, as the gate's
    /// own `spawn_blocked …` text.
    Pinned(Option<String>),
    /// The account is chosen AFTER this point — the frontend types
    /// `CLAUDE_CONFIG_DIR=… claude …` into the PTY, or nothing Claude-shaped is
    /// ever typed. Conjunct 3 is unanswerable by construction, so the write is
    /// the documented every-account best-effort mint
    /// (`TrustTargets::EveryKnownAccount`), never fatal. Conjunct 2 (parent
    /// repo already trusted) is not enforced on this arm.
    AccountChosenLater,
}

/// The production fence for an `--add-dir` sibling: [`add_dir_scope_for`]
/// over the roots [`workspace_trust_scope`] reads.
fn add_dir_trust_scope(dir: &str, trust: &TrustArm) -> Option<&'static str> {
    add_dir_scope_for(
        dir,
        crate::mcp::shared::current_project_path().as_deref(),
        || worktree_roots_for(trust),
        &qontinui_runner_lib::looping_agent::home_root(),
    )
}

/// The scope fence for an `--add-dir` target: [`trust_scope_for`], except that
/// the workspace root itself (or an ancestor of it) is NOT in scope. The cwd of
/// a spawn may legitimately be the root, but a sibling directory handed to the
/// CLI must be a STRICT child — trust on the root would reach every plain
/// directory beneath it through the CLI's parent-directory inheritance, the same
/// reason the looping-agent root is excluded in [`trust_scope_for`]. A worktree
/// whose primary checkout is the workspace root stays in scope all the same, and
/// the gate may then trust that root too: without it the spawn stops at the CLI's
/// dialog.
fn add_dir_scope_for(
    dir: &str,
    workspace_root: Option<&str>,
    agent_worktree_roots: impl FnOnce() -> Vec<(String, std::path::PathBuf)>,
    looping_agent_root: &std::path::Path,
) -> Option<&'static str> {
    if workspace_root.is_some_and(|root| is_within(root, dir)) {
        return None;
    }
    trust_scope_for(
        dir,
        workspace_root,
        agent_worktree_roots,
        looping_agent_root,
    )
}

/// Apply one [`TrustArm`] to `working_dir`, BEFORE the PTY exists.
///
/// `child_pin` is the `CLAUDE_CONFIG_DIR` the caller actually put on the PTY
/// env (read by the one shared reader, `TerminalSession::caller_pinned_config_dir`).
/// On the pinned arm it must agree with the arm's own account: the two come from
/// the same field at every call site today, and a disagreement is the runner's
/// own drift — the write would land in one account while the child reads
/// another, the silent no-op the gate's conjunct 3 exists to catch — so it is
/// refused outright rather than gated.
///
/// Extracted from `create` so the arm selection — the load-bearing decision on
/// this seam — is testable without opening a PTY.
fn apply_trust_arm(
    working_dir: &str,
    trust: &TrustArm,
    child_pin: Option<&str>,
) -> Result<(), String> {
    match trust {
        TrustArm::Pinned(account) => {
            let account = pinned_derivation_account(child_pin, account.as_deref())?;
            let gate = crate::claude_session::trust_gate::pre_accept_for_account_sync(
                working_dir,
                account,
                crate::claude_session::trust_gate::SpawnSurface::InteractivePty,
            );
            match gate.decision.refusal() {
                Some(refusal) => Err(refusal),
                None => Ok(()),
            }
        }
        TrustArm::AccountChosenLater => {
            crate::claude_session::workspace_trust::ensure_workspace_trusted(
                working_dir,
                crate::claude_session::workspace_trust::TrustTargets::EveryKnownAccount,
            );
            Ok(())
        }
    }
}

/// The account a pinned arm derives trust IN: the account the child will
/// actually read. Shared by the cwd and the `--add-dir` arms so neither can
/// derive trust for an account the child will not read.
///
/// - The stated account and the PTY's pin disagree → refused outright (see
///   [`apply_trust_arm`]): the runner's own drift, not a trust verdict.
/// - The arm states `None` (the ambient default) but the PTY env pins
///   `CLAUDE_CONFIG_DIR` → the PIN, because that is the config the child reads;
///   deriving in the ambient default would write trust the child never sees
///   and leave it facing the dialog.
/// - Otherwise the stated account (`None` = the ambient default, with no pin
///   on the PTY either, so the child reads the default too).
fn pinned_derivation_account<'a>(
    child_pin: Option<&'a str>,
    account: Option<&'a str>,
) -> Result<Option<&'a str>, String> {
    match (child_pin, account) {
        (Some(pinned), Some(stated)) if pinned != stated => Err(format!(
            "terminal trust arm names account {stated} but the PTY is pinned to \
             {pinned}; refusing rather than deriving trust for an account the \
             child will not read"
        )),
        (pin, None) => Ok(pin),
        (_, stated) => Ok(stated),
    }
}

/// Apply one [`TrustArm`] to an `--add-dir` sibling of the spawn, BEFORE the PTY
/// exists.
///
/// On the pinned arm this is the trust gate's sibling derivation
/// ([`crate::claude_session::trust_gate::pre_accept_add_dir_sibling_sync`]): the
/// key the CLI consults for an `--add-dir` directory is its PRIMARY checkout's,
/// and an interactive `claude` whose account lacks it parks on the "Adding a new
/// directory … Yes, add it" dialog at startup with nobody to answer. A sibling
/// whose grant does not land refuses the spawn with the gate's own
/// `spawn_blocked …` text, exactly as the cwd arm does.
///
/// On [`TrustArm::AccountChosenLater`] no account is known, so nothing can be
/// derived for it; the every-account mint is deliberately NOT extended to
/// siblings (it writes worktree keys, not the primary key this dialog reads,
/// and would widen the ambient grant the gate exists to replace). Logged, never
/// silent.
fn apply_sibling_trust_arm(
    sibling: &str,
    trust: &TrustArm,
    child_pin: Option<&str>,
) -> Result<(), String> {
    match trust {
        TrustArm::Pinned(account) => {
            let account = pinned_derivation_account(child_pin, account.as_deref())?;
            let gate = crate::claude_session::trust_gate::pre_accept_add_dir_sibling_sync(
                sibling,
                account,
                crate::claude_session::trust_gate::SpawnSurface::InteractivePty,
            );
            match gate.decision.refusal() {
                Some(refusal) => Err(refusal),
                None => Ok(()),
            }
        }
        TrustArm::AccountChosenLater => {
            info!(
                sibling = %sibling,
                "terminal: add-dir sibling trust NOT derived — the account is chosen after \
                 this point, so there is no account to derive it for; an interactive `claude` \
                 may raise the add-dir dialog for this directory"
            );
            Ok(())
        }
    }
}

/// Every `--add-dir` directory a launch argv names, in order, deduplicated.
///
/// Both spellings the CLI accepts: the attached `--add-dir=<dir>` form every
/// runner launch emits
/// ([`crate::agent_worktree::isolated_edit::claude_add_dir_args`]), and the
/// variadic `--add-dir <dir>...` form a launch template may carry, whose values
/// run until the next flag. Parsing stops at the `--` terminator, after which
/// everything is the prompt.
fn add_dir_siblings(command: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |dir: &str| {
        if dir.is_empty() || out.iter().any(|d| d == dir) {
            return;
        }
        // Only an absolute path names a trust key; a relative one would be
        // resolved against the RUNNER's cwd here, not the child's, and a bare
        // token after a spaced `--add-dir` may be the prompt. Never silent: the
        // CLI may still raise its dialog for it.
        if !std::path::Path::new(dir).is_absolute() {
            debug!(add_dir = %dir, "terminal: relative --add-dir target not pre-accepted");
            return;
        }
        out.push(dir.to_string());
    };
    let mut in_variadic = false;
    for arg in command {
        if arg == "--" {
            break;
        }
        if let Some(dir) = arg.strip_prefix("--add-dir=") {
            in_variadic = false;
            push(dir);
        } else if arg == "--add-dir" {
            in_variadic = true;
        } else if arg.starts_with('-') {
            in_variadic = false;
        } else if in_variadic {
            push(arg);
        }
    }
    out
}

/// Establish Claude workspace trust for everything a spawn's child will read
/// trust for — the cwd and every `--add-dir` sibling named in `command` —
/// BEFORE the PTY exists. The one call [`TerminalManager::create`] makes.
///
/// Each directory is first put through its scope fence — the cwd through
/// `scope` ([`workspace_trust_scope`] in production), each sibling through the
/// stricter `sibling_scope` ([`add_dir_trust_scope`], which also excludes the
/// workspace root itself and its ancestors). Both are asked for `trust`, the arm
/// that then runs, and both are injected by tests. In scope, the trust arm runs
/// and a refusal refuses the spawn; out of scope, the skip is logged — at `info`
/// on the pinned arm, where it is an unattended interactive `claude` that may
/// raise a dialog nobody answers (coord finding `9089767f`), at `debug` for an
/// operator shell.
fn establish_spawn_trust(
    working_dir: &str,
    command: Option<&[String]>,
    trust: &TrustArm,
    child_pin: Option<&str>,
    scope: impl Fn(&str, &TrustArm) -> Option<&'static str>,
    sibling_scope: impl Fn(&str, &TrustArm) -> Option<&'static str>,
) -> Result<(), String> {
    let out_of_scope = |dir: &str, role: &'static str| match trust {
        TrustArm::Pinned(account) => info!(
            dir = %dir,
            role,
            account = account.as_deref().unwrap_or("<ambient default>"),
            "terminal: workspace trust NOT pre-accepted — the directory is outside the \
             trust scope (outside the workspace root and the runner's looping-agent homes, \
             and not shown to be a worktree under an agent-worktree root, or, for an add-dir \
             sibling, the workspace root itself or an ancestor of it), \
             so the trust gate did not run; an interactive `claude` here may raise the \
             workspace-trust dialog"
        ),
        TrustArm::AccountChosenLater => debug!(
            dir = %dir,
            role,
            "terminal: workspace trust NOT pre-accepted — the directory is outside the \
             trust scope"
        ),
    };

    match scope(working_dir, trust) {
        Some(scope) => {
            debug!(
                working_dir = %working_dir,
                scope,
                trust_arm = ?trust,
                "terminal: workspace trust in scope — applying the trust arm"
            );
            apply_trust_arm(working_dir, trust, child_pin)?;
        }
        None => out_of_scope(working_dir, "working_dir"),
    }

    for sibling in command.map(add_dir_siblings).unwrap_or_default() {
        if sibling == working_dir {
            continue;
        }
        match sibling_scope(&sibling, trust) {
            Some(scope) => {
                debug!(
                    sibling = %sibling,
                    scope,
                    trust_arm = ?trust,
                    "terminal: add-dir sibling in trust scope — applying the trust arm"
                );
                apply_sibling_trust_arm(&sibling, trust, child_pin)?;
            }
            None => out_of_scope(&sibling, "add_dir_sibling"),
        }
    }
    Ok(())
}

/// Containment test on canonicalized paths, so `..` segments and Windows
/// short/verbatim spellings cannot walk out of the root. Case-insensitive on
/// Windows, where the filesystem is.
fn is_within(dir: &str, root: &str) -> bool {
    let canon = |p: &str| {
        std::fs::canonicalize(p)
            .ok()
            .map(|c| c.to_string_lossy().replace('\\', "/"))
    };
    let (Some(d), Some(r)) = (canon(dir), canon(root)) else {
        return false;
    };
    #[cfg(windows)]
    let (d, r) = (d.to_lowercase(), r.to_lowercase());
    let r_prefix = if r.ends_with('/') {
        r.clone()
    } else {
        format!("{r}/")
    };
    d == r || d.starts_with(&r_prefix)
}

/// The rule behind [`TerminalManager::coord_session_id_for_pinned`], over
/// `(pinned harness id, (coord session id, bind order))` for every live
/// terminal — pure so the production rule is unit-testable without a PTY: the
/// coord row of a live terminal PINNED to `claude_session_id` that has one.
///
/// When several live terminals are pinned to the id (a respawn or account
/// migration whose old pane has not closed yet), the MOST RECENTLY BOUND one
/// wins (largest bind order, [`super::session::TerminalSession::coord_binding`]):
/// every pane spawn mints a fresh coord row, and the newest is the live one.
/// The iteration order of the manager's map never decides it (plan
/// `2026-11-07-a-runner-finish-is-addressed-to-a-stale-coord-row-after-a-pane-respawn`).
///
/// It resolves by pinned id ONLY. A session the provider adopted onto a
/// terminal (`/clear`) resolves through its predecessor's id instead
/// (`TerminalSessionRecord::adopted_from`), never through whatever terminal it
/// happens to name: a typed `claude --resume X` names a pane pinned to some
/// other id, and that pane's row is not X's.
pub(crate) fn resolve_pinned_coord<'a>(
    terminals: impl Iterator<Item = (&'a str, Option<(uuid::Uuid, u64)>)>,
    claude_session_id: &str,
) -> Option<uuid::Uuid> {
    terminals
        .filter(|(pinned, _)| *pinned == claude_session_id)
        .filter_map(|(_, binding)| binding)
        .max_by_key(|(_, bound_seq)| *bound_seq)
        .map(|(coord, _)| coord)
}

impl TerminalManager {
    /// Create a new terminal manager with an empty interceptor pipeline.
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            interceptor: Arc::new(OutputInterceptor::new()),
            remote_identities: Mutex::new(HashMap::new()),
            remote_panes: Mutex::new(HashMap::new()),
            coord_bind_observer: OnceLock::new(),
            in_flight: Mutex::new(HashSet::new()),
            shutting_down: AtomicBool::new(false),
        }
    }

    /// Attach the coord-bind observer (once, at startup). See
    /// [`Self::coord_bind_observer`].
    pub fn attach_coord_bind_observer(
        &self,
        f: impl Fn(&str, &str, uuid::Uuid) + Send + Sync + 'static,
    ) {
        if self.coord_bind_observer.set(Box::new(f)).is_err() {
            warn!("terminal manager: coord-bind observer already attached — ignoring");
        }
    }

    /// Wire `session` to its coord session row — the ONE door every create
    /// path uses instead of calling [`TerminalSession::set_coord_session_id`]
    /// directly, so the coord-bind observer sees every binding.
    ///
    /// The observer runs with no manager lock held: the production observer
    /// resolves through [`Self::coord_session_id_for_pinned`] (the `sessions`
    /// lock) and takes the lifecycle store's `finish_forward`, so this must
    /// never be called while holding `sessions` or from a finish observer.
    pub fn bind_coord_session(&self, session: &TerminalSession, coord_id: uuid::Uuid) {
        session.set_coord_session_id(coord_id);
        if let Some(obs) = self.coord_bind_observer.get() {
            obs(session.pinned_session_id(), session.id(), coord_id);
        }
    }

    /// The coord session id of the live terminal whose pinned harness id is
    /// `pinned_session_id` — the id a terminal-hosted `claude` runs under and
    /// that its coord row is registered by. `None` when no live terminal is
    /// pinned to it, or that terminal has no coord row yet. See
    /// [`resolve_pinned_coord`].
    pub fn coord_session_id_for_pinned(&self, pinned_session_id: &str) -> Option<uuid::Uuid> {
        let sessions = self.sessions.lock().ok()?;
        resolve_pinned_coord(
            sessions
                .values()
                .map(|s| (s.pinned_session_id(), s.coord_binding())),
            pinned_session_id,
        )
    }

    /// When the live terminal holding coord row `row` was bound to it, as
    /// `(unix milliseconds, bind sequence)`: `Some(Some((at, seq)))`;
    /// `Some(None)` when no live terminal
    /// holds the row; `None` when the terminal map, or any terminal's coord
    /// slot, could not be read (a poisoned lock) and no readable terminal
    /// holds the row — UNKNOWN, never "gone". The newest bind by SEQUENCE
    /// (never by the wall clock) wins if several hold the row. Read by the registrar's live-pane-row lookup
    /// (plan `2026-11-12-transcript-autobind-adopts-a-previous-boot-row-that-a-live-pane-has-replaced`).
    pub fn coord_row_bound_at(&self, row: uuid::Uuid) -> Option<Option<(i64, u64)>> {
        let sessions = self.sessions.lock().ok()?;
        let mut unreadable = false;
        let mut newest: Option<(i64, u64)> = None;
        for s in sessions.values() {
            match s.coord_row_with_bound_at() {
                None => unreadable = true,
                Some(Some((r, at, seq))) if r == row => {
                    if newest.is_none_or(|(_, n)| seq > n) {
                        newest = Some((at, seq));
                    }
                }
                Some(_) => {}
            }
        }
        match (newest, unreadable) {
            (Some(binding), _) => Some(Some(binding)),
            (None, true) => None,
            (None, false) => Some(None),
        }
    }

    /// Record the pane behind a remote tab (see `remote_panes`).
    pub fn set_remote_pane(&self, id: &str, pane: Arc<super::remote_pane_io::RemotePaneIo>) {
        if let Ok(mut map) = self.remote_panes.lock() {
            map.insert(id.to_string(), pane);
        }
    }

    /// The pane behind a remote tab, if it is one.
    pub fn remote_pane(&self, id: &str) -> Option<Arc<super::remote_pane_io::RemotePaneIo>> {
        self.remote_panes.lock().ok()?.get(id).cloned()
    }

    /// Record which remote session a local terminal mirrors (Phase 4).
    pub fn set_remote_identity(&self, id: &str, identity: super::types::RemoteTabIdentity) {
        if let Ok(mut map) = self.remote_identities.lock() {
            map.insert(id.to_string(), identity);
        }
    }

    /// The remote identity of a local terminal, if it is a remote tab.
    pub fn remote_identity(&self, id: &str) -> Option<super::types::RemoteTabIdentity> {
        self.remote_identities.lock().ok()?.get(id).cloned()
    }

    /// Every live remote tab's identity keyed by local terminal id — what a
    /// reconnecting webview reads to re-badge tabs `terminal_list` cannot.
    ///
    /// `last_reattach` is read from each tab's pane NOW, not from the
    /// identity recorded at attach: a reattach happens later, on every relay
    /// reconnect, and only the pane knows the latest one.
    pub fn remote_identities(&self) -> HashMap<TerminalId, super::types::RemoteTabIdentity> {
        let mut map = self
            .remote_identities
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default();
        if let Ok(panes) = self.remote_panes.lock() {
            for (id, identity) in map.iter_mut() {
                if let Some(pane) = panes.get(id) {
                    identity.last_reattach = pane.last_reattach();
                }
            }
        }
        map
    }

    /// Create a new terminal session, returning its info.
    ///
    /// `command` is an optional program+args override (Decision 3) forwarded to
    /// [`TerminalSession::spawn`]: `Some([program, args…])` runs that program as
    /// the PTY child (the gate-continuation terminal branch launches `claude`
    /// this way); `None` keeps the interactive-shell behavior every
    /// operator-opened terminal uses.
    ///
    /// `extra_env` (Phase 2c) is an optional set of `(key, value)` env vars
    /// exported onto the PTY child in addition to the built-in runner vars —
    /// the launch surfaces use it to carry `QONTINUI_SESSION_WORKTREES` (the
    /// agent-agnostic pointer to every materialized sibling worktree).
    ///
    /// `resource_override` is forwarded verbatim to [`TerminalSession::spawn`]'s
    /// spawn-time resource gate. It is a required parameter rather than a
    /// defaulted one on purpose: every spawn surface has to state whether it is
    /// an attended spawn (an operator who can be shown a dialog and asked) or an
    /// unattended one, and a default would let the next surface inherit an
    /// answer nobody chose. See [`crate::resource_guard`].
    ///
    /// `trust` is the same kind of parameter for the same reason: every surface
    /// states whether it has resolved the account the child runs under
    /// ([`TrustArm::Pinned`] — trust is derived for that account and a refusal
    /// refuses the spawn) or whether the account is chosen later
    /// ([`TrustArm::AccountChosenLater`] — the every-account best-effort mint).
    ///
    /// `spawn_tenant` is the tenant the caller chose for this session, forwarded
    /// to [`TerminalSession::spawn`], whose identity seam issues the session's
    /// coord-mcp credential for it or refuses the spawn. `None` — every surface
    /// that does not offer a tenant choice — keeps the machine pin.
    ///
    /// `origin` is why this terminal is being spawned. It decides whether the
    /// frontend selects the new tab (`terminal-created` `surface`): operator
    /// origins always do, unattended ones are coalesced
    /// ([`super::focus_coalescer`]). Required for the same reason
    /// `resource_override` is: a default would answer for a surface nobody
    /// asked.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        &self,
        title: Option<String>,
        working_dir: Option<String>,
        page_id: Option<String>,
        cols: Option<u16>,
        rows: Option<u16>,
        app_handle: AppHandle,
        command: Option<Vec<String>>,
        extra_env: Option<Vec<(String, String)>>,
        resource_override: bool,
        trust: TrustArm,
        spawn_tenant: Option<uuid::Uuid>,
        origin: SpawnOrigin,
    ) -> Result<TerminalInfo, SpawnFailure> {
        let id = uuid::Uuid::new_v4().to_string();
        // Claimed until the session is inserted (the claim drops at return):
        // the boot sweep never probes or adopts this pane meanwhile.
        let _building = self
            .claim_in_flight(&id)
            .map_err(SpawnFailure::before_child)?;
        let title = title.unwrap_or_else(|| format!("Terminal {}", self.count() + 1));
        let working_dir = working_dir
            .filter(|d| !d.is_empty())
            .or_else(|| {
                // Default to workspace root (parent of qontinui-runner)
                crate::mcp::shared::current_project_path()
            })
            .unwrap_or_default();

        // Establish Claude workspace trust for this directory before anything
        // can be typed into the PTY. This is the drift-proof seam for it:
        // several launch surfaces have the FRONTEND compose the
        // `CLAUDE_CONFIG_DIR=… claude …` line and type it in, so the launch-spec
        // builder is not a complete chokepoint, but every one of them first
        // creates a terminal here. WHICH arm runs is the caller's statement
        // (`trust`, see [`TrustArm`]); the scope fence confines both arms to
        // the directories [`workspace_trust_scope`] names.
        //
        // Until the follow-up to `2026-08-20-worktree-spawn-autonomy-and-trust-
        // preconditions` this seam was the one minting site NOT routed through
        // `claude_session::trust_gate`, on the premise that it was
        // operator-attended with no resolved account. That held for the
        // operator's shells and was false for every backend spawn, which pins
        // the account it resolved and execs an interactive `claude` — the one
        // path that actually hangs on the dialog — so those fell through to the
        // every-account mint, the ambient grant the plan names as its top risk.
        // A refusal on the pinned arm is returned as the gate's own
        // `spawn_blocked …` text, which the lifecycle-posting caller classifies
        // with `trust_gate::is_spawn_blocked_refusal` rather than reporting a
        // child that never existed as `exited`.
        //
        // The cwd is not the only directory the child reads trust for: every
        // `--add-dir` sibling of a multi-worktree launch raises its own startup
        // dialog when the account lacks its primary checkout's key, so
        // [`establish_spawn_trust`] gates the siblings named in `command` too —
        // one call, covering every surface that passes `--add-dir` in its argv.
        establish_spawn_trust(
            &working_dir,
            command.as_deref(),
            &trust,
            TerminalSession::caller_pinned_config_dir(extra_env.as_deref()),
            workspace_trust_scope,
            add_dir_trust_scope,
        )
        .map_err(SpawnFailure::before_child)?;

        let page_id = self.resolve_page_id(
            page_id,
            super::page_placement::lifecycle_store(&app_handle).as_deref(),
        );
        let cols = cols.unwrap_or(120);
        let rows = rows.unwrap_or(30);

        // Bypass-aware needs-input detection (plan
        // `2026-06-07-runner-continuation-defer-and-phantom-needs-input.md`,
        // Defect B): command-sniff whether this PTY child is a Claude session
        // launched with permissions bypassed. The runner-spawned gate
        // continuation injects `--dangerously-skip-permissions`
        // (`agent_runtime.rs:1309`); operator resumes use
        // `--permission-mode bypassPermissions`. A bypass session can never
        // await *tool* approval, so the frontend must skip approval-shaped
        // patterns for it (the 12-min `rm -rf` phantom, 2026-06-07). We carry
        // this as a dedicated `terminal-bypass-permissions` Tauri event keyed
        // by terminal id rather than a new `TerminalInfo` field, because
        // `TerminalInfo` is the cross-repo wire schema
        // (`qontinui-schemas`, `#[schemars(deny_unknown_fields)]`, published
        // `@qontinui/shared-types`) and a runner-local UI hint does not belong
        // on the wire contract.
        let bypass_permissions = command
            .as_deref()
            .is_some_and(command_implies_bypass_permissions);

        let emitter = app_handle.clone();
        // W-B: taken BEFORE the spawn, so the spawn-default stamp below can tell
        // a record this spawn created from one a resume/restore re-opened.
        let spawn_started_ms = chrono::Utc::now().timestamp_millis();
        let session = TerminalSession::spawn(
            id.clone(),
            title,
            working_dir,
            page_id,
            cols,
            rows,
            app_handle,
            self.interceptor.clone(),
            command,
            extra_env,
            resource_override,
            spawn_tenant,
        )?;

        let info = session.info();
        let session = Arc::new(session);

        // AFTER a successful spawn: the child is running, and a `LocalPty` has
        // no kill on drop, so it can outlive this failure (plan
        // `2026-11-08-…-leaves-the-tree-on-disk`, Why #5).
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|e| SpawnFailure::after_child(format!("Sessions lock poisoned: {}", e)))?;
        sessions.insert(id, session);

        // Notify frontend so externally-created terminals get a UI tab
        emit_terminal_created(&emitter, &info, origin);

        // D1: the same bypass fact, made DURABLE on the session's lifecycle
        // record. The event below is process-lifetime UI state; the record has
        // to answer "did this session run with permissions bypassed?" after a
        // restart, and that is a safety-relevant question.
        //
        // Stamped for BOTH answers, not only `true`: the runner built this
        // spawn's argv, so `false` here is knowledge ("this spawn carried no
        // bypass flag"), not absence. Reserving `None` for genuine absence is
        // what keeps "unknown" and "not bypassed" distinguishable on the
        // record. A later typed `claude --dangerously-skip-permissions` in the
        // same PTY re-stamps `true` from the resume sniff (last write wins).
        //
        // The record already exists: `TerminalSession::spawn` records the
        // pre-pinned session synchronously through the identity seam before it
        // returns.
        //
        // The spawn tenant is made durable in the same write (D1), and HERE —
        // the one chokepoint every tenant-offering surface reaches — rather than
        // in one caller, so the session-info tenancy report reads the tenant the
        // session was spawned for whichever door spawned it. Only stamped when
        // the caller chose one: `None` means "the device default", and copying a
        // default nobody resolved here would be an invented value.
        {
            use tauri::Manager;
            if let Some(store) = emitter
                .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
            {
                store.update_identity_by_terminal(
                    &info.id,
                    &spawn_identity_update(bypass_permissions, spawn_tenant),
                );
                // W-B (plan 2026-09-10-spawn-tenant-never-reaches-the-session-
                // coord-credential): the device default the identity seam read
                // for THIS spawn, made durable so a restart compares a restored
                // tenant-less session against it rather than against whatever
                // the default is at restore. Set-once, and only onto a record
                // this spawn created.
                if let Some(sample) = crate::coord_mcp::terminal_spawn_default_tenant(&info.id) {
                    use crate::coord_mcp::SpawnDefaultSample;
                    store.record_spawn_device_default(
                        &info.id,
                        crate::session::session_lifecycle_store::SpawnDeviceDefault {
                            tenant_id: match sample {
                                SpawnDefaultSample::Named(t) => Some(t.to_string()),
                                SpawnDefaultSample::NoDefault
                                | SpawnDefaultSample::Unresolvable => None,
                            },
                            // An unreadable pin is recorded as UNKNOWN, not as
                            // "no default".
                            unresolvable: sample == SpawnDefaultSample::Unresolvable,
                        },
                        spawn_started_ms,
                    );
                }
            }
        }

        // Bypass-aware needs-input hint — emitted only when the spawn command
        // implies bypassed permissions. Emitted AFTER `terminal-created`; the
        // frontend listener buffers a bypass mark whose tab record hasn't
        // landed yet (the same race buffer the deleted `worker-registered`
        // emit relied on), so either delivery order is safe.
        if bypass_permissions {
            if let Err(e) = emitter.emit(
                "terminal-bypass-permissions",
                serde_json::json!({ "id": info.id }),
            ) {
                error!("Failed to emit terminal-bypass-permissions: {}", e);
            }
        }

        Ok(info)
    }

    /// Create a terminal session around an already-built [`PaneIo`] — the
    /// remote-pane twin of [`Self::create`] (plan
    /// `2026-08-31-remote-session-tabs-in-runner-terminal`, Phase 3c, D1).
    ///
    /// Everything [`Self::create`] does that is a property of spawning a LOCAL
    /// child is deliberately absent here: no workspace-trust pre-accept (no
    /// shell starts in `working_dir` on this machine), no resource-guard
    /// admission (no process is spawned), no bypass-permissions sniff (there
    /// is no argv), no isolated-worktree acquisition. What remains is the
    /// registry insert and the `terminal-created` emit — the two things that
    /// make the pane an ordinary tab to the frontend.
    ///
    /// `pinned_session_id` is what [`TerminalSession::spawn_with_io`] records
    /// as the pane's harness session id; a remote pane passes the TARGET's
    /// coord session id so status readers can name the session it mirrors.
    #[allow(clippy::too_many_arguments)]
    pub fn create_with_io(
        &self,
        title: String,
        working_dir: String,
        page_id: Option<String>,
        cols: u16,
        rows: u16,
        app_handle: AppHandle,
        io: Arc<dyn super::pane_io::PaneIo>,
        pinned_session_id: String,
        origin: SpawnOrigin,
    ) -> Result<TerminalInfo, String> {
        self.insert_with_io(
            uuid::Uuid::new_v4().to_string(),
            title,
            working_dir,
            page_id,
            cols,
            rows,
            app_handle,
            io,
            pinned_session_id,
            origin,
            // A remote mirror: the holder question is the target device's.
            None,
        )
    }

    /// Re-adopt a terminal whose PTY a holder kept alive across a runner
    /// restart (plan `2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions`,
    /// D14): attach a FRESH consumer to holder pane `terminal_id` — restore
    /// envelope and size nudge included ([`DaemonPaneIo::attach_existing`]) —
    /// and build the session around it under that same id (the pane id is the
    /// local correlation key). The tab's title and working directory come from
    /// the holder's restore metadata ([`DaemonPaneIo::session_identity`]): the
    /// remote path passes `""` for a cwd it cannot know, a local holder can.
    ///
    /// `from_offset` is the first byte this runner already holds for the pane
    /// (`None`: none — the ring's tail); `size` is the consumer's fitted size,
    /// or `None` to keep the PTY's own (the boot sweep adopts before any
    /// webview has fit a tab). `pinned_session_id` is the harness session id
    /// the caller resolved for the pane (the holder does not carry one).
    ///
    /// [`DaemonPaneIo::attach_existing`]: super::daemon_pane_io::DaemonPaneIo::attach_existing
    /// [`DaemonPaneIo::session_identity`]: super::daemon_pane_io::DaemonPaneIo::session_identity
    #[allow(clippy::too_many_arguments)]
    pub fn adopt_holder_pane(
        &self,
        terminal_id: &str,
        from_offset: Option<u64>,
        page_id: Option<String>,
        size: Option<(u16, u16)>,
        app_handle: AppHandle,
        pinned_session_id: String,
    ) -> Result<TerminalInfo, AdoptError> {
        // Insert-if-absent: never over an open terminal, and never over one
        // being built (inserting under a live id would orphan that session —
        // still running, no longer listed).
        let _building = self
            .claim_in_flight(terminal_id)
            .map_err(AdoptError::Claimed)?;
        let pane = Arc::new(
            super::daemon_pane_io::reattach_holder_pane(terminal_id, from_offset, size)
                .map_err(AdoptError::Attach)?,
        );
        let (title, cwd) = pane.session_identity();
        let (cols, rows) = pane.dims();
        // Adoption measured the holder's cgroup against this runner's unit
        // (`DaemonPaneIo::attach_existing`). One whose cgroup could not be
        // read is NOT upgrade-safe: surviving a runner exit says nothing,
        // since a self-managed upgrade replaces the runner without stopping
        // its unit.
        let holder_state =
            super::daemon_pane_io::HolderState::adopted(pane.unprotected(), pane.cgroup_measured());
        let io: Arc<dyn super::pane_io::PaneIo> = pane.clone();
        self.insert_with_io(
            terminal_id.to_string(),
            title,
            cwd,
            page_id,
            cols,
            rows,
            app_handle,
            io,
            pinned_session_id,
            // A holder pane re-adopted at boot: coalesced like any other
            // boot-time resume, so a sweep of N panes selects at most one.
            SpawnOrigin::BootResume,
            Some(holder_state),
        )
        .map_err(|e| {
            // The session could not be built around the attached pane. DETACH
            // it, so that dropping it does not kill the live session: the
            // holder keeps the child for a retry.
            let _ = super::pane_io::PaneIo::release(
                pane.as_ref(),
                super::daemon_pane_io::DETACH_FRAME_BUDGET,
            );
            AdoptError::Session(e)
        })
    }

    /// Claim `id` as being built: refused when it is already open or already
    /// claimed. The check and the claim are one step under the sessions lock.
    /// The claim is released when the returned guard drops.
    fn claim_in_flight(&self, id: &str) -> Result<InFlightClaim<'_>, String> {
        let sessions = self
            .sessions
            .lock()
            .map_err(|e| format!("Sessions lock poisoned: {}", e))?;
        let mut in_flight = self.in_flight.lock().unwrap_or_else(|p| p.into_inner());
        if sessions.contains_key(id) || !in_flight.insert(id.to_string()) {
            return Err(format!(
                "terminal {id} is already open or being built; not building it again"
            ));
        }
        Ok(InFlightClaim {
            manager: self,
            id: id.to_string(),
        })
    }

    /// Ids being built right now — a holder being spawned for one of them may
    /// not hold its lock yet, so a probe could steal it (the holder census
    /// skips these and counts them as unknown).
    pub fn in_flight_ids(&self) -> Vec<String> {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// Ids open now AND ids being built: what the boot sweep must not probe.
    pub fn open_or_in_flight_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.list().into_iter().map(|t| t.id).collect();
        ids.extend(
            self.in_flight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .cloned(),
        );
        ids
    }

    /// The terminal ids a session record may sit on while its pane is still
    /// (or about to be) live — the set the session binder judges a record's
    /// terminal GONE against before it evicts that record
    /// (`session::reconcile::identity_repair::is_gone_terminal`). One builder
    /// for both owners of that eviction (the identity repair's re-key and the
    /// provider rung's successor re-bind):
    ///
    /// - the holder panes the boot sweep still holds or is adopting
    ///   ([`super::holder_boot_sweep::live_holder_terminal_ids`]) — `None`
    ///   while its census is not in, and then this is `None` (unknown: nothing
    ///   is gone);
    /// - the ids being built ([`Self::in_flight_ids`]): a pane between its
    ///   identity seam's record write and its insert;
    /// - the open panes ([`Self::list`]).
    ///
    /// Read in that order: an id moves holder-pending → in flight → listed,
    /// and each later read sees where an earlier one missed it.
    ///
    /// NOT in it, by design: a Phase-2 worker record's terminal id (its
    /// `task_run_id`, no PTY at all). The store never evicts a record carrying
    /// `task_run_id`, so the set does not need to name them.
    pub fn rebind_live_terminal_ids(&self) -> Option<std::collections::HashSet<String>> {
        let mut ids: std::collections::HashSet<String> =
            super::holder_boot_sweep::live_holder_terminal_ids()?
                .into_iter()
                .collect();
        ids.extend(self.in_flight_ids());
        ids.extend(self.list().into_iter().map(|t| t.id));
        Some(ids)
    }

    /// The registry half of [`Self::create_with_io`] and
    /// [`Self::adopt_holder_pane`]: build the session around `io` under `id`,
    /// insert it, emit `terminal-created`.
    #[allow(clippy::too_many_arguments)]
    fn insert_with_io(
        &self,
        id: String,
        title: String,
        working_dir: String,
        page_id: Option<String>,
        cols: u16,
        rows: u16,
        app_handle: AppHandle,
        io: Arc<dyn super::pane_io::PaneIo>,
        pinned_session_id: String,
        origin: SpawnOrigin,
        holder_state: Option<super::daemon_pane_io::HolderState>,
    ) -> Result<TerminalInfo, String> {
        let page_id = page_id.unwrap_or_else(|| "default".to_string());

        let emitter = app_handle.clone();
        // A remote pane's child is on another machine: its exit is not an
        // AI-session failure this runner can recover, and its cell stays empty.
        // An adopted holder pane's child is LOCAL, and is identified below.
        let pane_cli = crate::session::failure_recovery::PaneCliCell::default();
        let adopted_child = holder_state.is_some().then(|| io.pid()).flatten();
        let session = TerminalSession::spawn_with_io(
            id.clone(),
            title,
            working_dir,
            page_id,
            cols,
            rows,
            app_handle,
            self.interceptor.clone(),
            io,
            pinned_session_id,
            pane_cli.clone(),
        )?;
        crate::session::failure_recovery::identify_adopted_child(
            pane_cli,
            id.clone(),
            adopted_child,
        );

        if let Some(state) = holder_state {
            session.set_holder_state(state);
        }
        let info = session.info();
        let session = Arc::new(session);

        // The terminal id is live in THIS runner now (an adopted holder pane
        // reuses its id): a handoff mark left on it by an earlier close in this
        // process must not refuse its later legitimate close.
        {
            use tauri::Manager;
            if let Some(store) = emitter
                .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
            {
                store.unmark_terminal_handed_off(&id);
            }
        }

        let mut sessions = self
            .sessions
            .lock()
            .map_err(|e| format!("Sessions lock poisoned: {}", e))?;
        sessions.insert(id, session);
        drop(sessions);

        emit_terminal_created(&emitter, &info, origin);

        Ok(info)
    }

    /// Get a terminal session by ID.
    pub fn get(&self, id: &str) -> Option<Arc<TerminalSession>> {
        self.sessions.lock().ok().and_then(|s| s.get(id).cloned())
    }

    /// The page [`Self::create`] puts a new terminal on: the caller's page when
    /// it names one, else the one page-capacity rule
    /// ([`super::page_placement::pick_page_for_new_session`]) over this
    /// manager's live terminals and `store`'s rows awaiting restore. So no
    /// unpaged caller — `POST /terminals` without `pageId`, the tauri_proxy
    /// create, the web-relay create, the SessionRegistry transports — can pile onto
    /// `default` past the ceiling, or onto a typed spawn page
    /// ([`super::spawn_pages`]; stewards and the other autonomous spawns pass
    /// their typed page explicitly). `None` here always means "place
    /// automatically": the operator-attended `terminal_create` command maps
    /// the webview's null-for-default to `"default"` first
    /// ([`super::page_placement::operator_page`]). Adoption (`insert_with_io`)
    /// keeps the recorded page and never comes here.
    pub(crate) fn resolve_page_id(
        &self,
        page_id: Option<String>,
        store: Option<&crate::session::session_lifecycle_store::SessionLifecycleStore>,
    ) -> String {
        page_id.unwrap_or_else(|| super::page_placement::pick_page_for_new_session(self, store))
    }

    /// The grid page the LIVE pane `id` sits on right now, or `None` when no
    /// such pane is held or its process has exited.
    ///
    /// This is the page `GET /terminals` reports, and the one a lifecycle
    /// record bound to the pane must carry: a rebind or a SessionStart hook
    /// that keeps a prior record's page instead leaves `/sessions/history`
    /// naming a page the pane is not on. A dead pane answers `None` so callers
    /// fall back to what they knew before rather than trusting a corpse.
    pub fn live_page_of(&self, id: &str) -> Option<String> {
        self.get(id)
            .filter(|session| session.is_alive())
            .map(|session| session.page_id())
    }

    /// Test seam: mark `id` as being built, as `create` does for the length
    /// of a spawn.
    #[cfg(test)]
    pub(crate) fn mark_in_flight_for_test(&self, id: &str) {
        self.in_flight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id.to_string());
    }

    /// Test seam: hold `session` under `id` without spawning a PTY.
    #[cfg(test)]
    pub(crate) fn insert_for_test(&self, id: &str, session: Arc<TerminalSession>) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.insert(id.to_string(), session);
        }
    }

    /// Record a terminal's OSC-0/2 current-activity title and emit a
    /// `terminal-title-changed` event (`{id, activityTitle}`) so other webview
    /// windows (and the backend relay's WS subscribers) stay in sync.
    ///
    /// Phase 2 of the bi-directional title sync (plan
    /// `2026-05-11-runner-dispatch-and-terminal-ux-fixes-plan.md`): the
    /// frontend's xterm.js `onTitleChange` callback invokes
    /// `terminal_set_title` with the title the child emits at runtime.
    ///
    /// Since plan
    /// `2026-10-27-click-resume-forks-a-live-conversation-and-pane-titles-hide-its-identity`
    /// D3 that title is the pane's ACTIVITY, not its identity. Current Claude
    /// Code CLIs emit their current activity (e.g. the description of the last
    /// subagent launched) as the OSC title, and mirroring it into the lifecycle
    /// record's `title` — as this method did from plan
    /// `2026-07-03-runner-session-tracking-drift-and-guardrails` Phase 3 item 4
    /// until 2026-10-27 — erased the conversation's name. So it is stored only
    /// as [`TerminalSession::activity_title`] and NEVER written into the
    /// record, whose `title` only `reconcile::refresh_titles` (the provider's
    /// name) writes.
    pub fn set_title(&self, id: &str, title: String, app_handle: &AppHandle) -> Result<(), String> {
        let session = self
            .get(id)
            .ok_or_else(|| format!("Terminal session not found: {}", id))?;
        let payload = Self::record_activity_title(&session, id, title);
        if let Err(e) = app_handle.emit("terminal-title-changed", &payload) {
            error!("Failed to emit terminal-title-changed: {}", e);
        }
        // Mirror to the backend WS relay so remote mobile viewers stay
        // consistent (same pattern as the reader thread's terminal-output
        // mirror in session.rs).
        crate::event_system::broadcast_ws_notification(
            app_handle,
            "terminal-title-changed",
            &payload,
        );
        Ok(())
    }

    /// The pure half of [`Self::set_title`]: store the activity title on the
    /// session and build the `terminal-title-changed` payload. Touches no
    /// lifecycle record — the property D3 rests on, pinned on the source by
    /// `osc_title_relay_never_writes_the_lifecycle_record`.
    fn record_activity_title(
        session: &TerminalSession,
        id: &str,
        title: String,
    ) -> serde_json::Value {
        session.set_activity_title(Some(title));
        serde_json::json!({ "id": id, "activityTitle": session.activity_title() })
    }

    /// Every live terminal's current-activity title, keyed by terminal id.
    /// Terminals whose child has emitted no OSC title are absent.
    pub fn activity_titles(&self) -> HashMap<String, String> {
        let sessions = match self.sessions.lock() {
            Ok(s) => s,
            Err(e) => {
                error!("Sessions lock poisoned: {}", e);
                return HashMap::new();
            }
        };
        sessions
            .iter()
            .filter_map(|(id, s)| s.activity_title().map(|t| (id.clone(), t)))
            .collect()
    }

    /// Move a terminal session onto a different page and emit a
    /// `terminal-page-changed` Tauri event so other webview windows (and the
    /// backend relay's WS subscribers) re-mount the tab under its new page.
    ///
    /// Phase 5 of the runner-API account-selection plan
    /// (`2026-07-18-runner-api-account-selection.md`): the
    /// `POST /terminals/{id}/move` surface routes here. Mirrors
    /// [`Self::set_title`] — same lookup / mutate / durable-flush / double-emit
    /// shape. The move is also flushed to the lifecycle registry so a restart
    /// restores the pane on its CURRENT page, not the spawn-time one.
    pub fn set_page(
        &self,
        id: &str,
        page_id: String,
        app_handle: &AppHandle,
    ) -> Result<(), String> {
        let session = self
            .get(id)
            .ok_or_else(|| format!("Terminal session not found: {}", id))?;
        session.set_page(page_id.clone());
        // Durable-page sync: mirror the move into the lifecycle registry so a
        // restart restores the pane under its CURRENT page. No-ops cleanly when
        // the terminal has no open record or the store isn't managed.
        {
            use tauri::Manager;
            if let Some(store) = app_handle
                .try_state::<Arc<crate::session::session_lifecycle_store::SessionLifecycleStore>>()
            {
                store.update_page_by_terminal(id, &page_id);
            }
        }
        let payload = serde_json::json!({ "id": id, "pageId": page_id });
        if let Err(e) = app_handle.emit("terminal-page-changed", &payload) {
            error!("Failed to emit terminal-page-changed: {}", e);
        }
        // Mirror to the backend WS relay so remote viewers stay consistent
        // (same pattern as set_title's terminal-title-changed mirror).
        crate::event_system::broadcast_ws_notification(
            app_handle,
            "terminal-page-changed",
            &payload,
        );
        // The session's page moved: post the census early (D7b).
        crate::session_placement::request_census_post();
        Ok(())
    }

    /// Remove and close a terminal session.
    pub fn close(&self, id: &str) -> Result<(), String> {
        // The whole close the operator waits for: the tree kill (its own
        // `terminal_close.kill` span, inside `PaneIo::kill`), the joins and the
        // writer/master release (plan
        // `2026-10-19-served-corpus-probe-budget-excludes-process-creation`).
        let _span = tracing::debug_span!("terminal_close", terminal_id = %id).entered();
        // A lost PTY holder's relaunch decision for this pane is moot once
        // the pane is closed (plan 2026-09-12 Phase 6; review r2, N2).
        super::holder_relaunch::cancel_for_terminal(id);
        let session = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|e| format!("Sessions lock poisoned: {}", e))?;
            sessions.remove(id)
        };

        if let Ok(mut map) = self.remote_identities.lock() {
            map.remove(id);
        }
        if let Ok(mut map) = self.remote_panes.lock() {
            map.remove(id);
        }

        if let Some(session) = session {
            session.close();
            // A terminal closed: its session leaves the census early (D7d).
            crate::session_placement::request_census_post();
            Ok(())
        } else {
            Err(format!("Terminal session not found: {}", id))
        }
    }

    /// Gracefully exit the `claude` in terminal `id`, then close the tab — the
    /// ONE public graceful-exit entry point (plan
    /// `2026-09-13-drained-runner-never-reaches-idle`, D5; protocol in
    /// [`crate::terminal::graceful_exit`]).
    ///
    /// Types `/exit` only at an empty prompt, waits up to `deadline` for every
    /// `claude` it saw to be gone from the whole process table, and only then
    /// removes the pane from this manager and closes it — without a kill when
    /// the pane's own process already exited. A `claude` that outlives the
    /// deadline is reported `ExitStuck` and LEFT RUNNING.
    ///
    /// The close itself may REFUSE: it re-proves the pane clear one last time
    /// immediately before removing it, so a `claude` relaunched in the window
    /// after the driver's last probe is not killed. That answers
    /// `CloseRefused`, never a false `Exited` — see
    /// `crate::terminal::graceful_exit::CloseTabResult`.
    ///
    /// **`authority`** (plan `2026-10-28-one-session-lifecycle-authority`,
    /// Phase 14 / R0a): once the probe has found a live `claude`, and before any
    /// byte is typed into it, a call presenting `None` is refused
    /// `NoCloseAuthority`, with nothing typed and nothing closed. Only the
    /// `finished_close` arm's `wind_down_exit` mints one, from the close guard's
    /// `Close` token (`CloseAuthority::for_finished_close`); every other caller
    /// passes `None` and is refused on any pane holding a live `claude`. A bare
    /// shell pane still answers
    /// `NoLiveClaude`, as before. See [`crate::terminal::close_authority`].
    ///
    /// **`exempt`** (plan
    /// `2026-11-08-wind-down-exempts-proven-strays-from-graceful-exit-child-refusal`):
    /// the child-gate policy. A direct child of the `claude` it admits — today
    /// only a recorded stray wait loop re-proven stray at the probe — is not
    /// counted against the close. It never moves the check above, and every
    /// caller but the wind-down `finished_close` arm passes
    /// [`ChildExemptions::none`]. The close-time re-probe below counts nothing
    /// and takes none.
    ///
    /// [`CloseAuthority`]: crate::terminal::close_authority::CloseAuthority
    /// [`ChildExemptions::none`]: crate::terminal::graceful_exit::ChildExemptions::none
    pub async fn graceful_exit(
        self: &std::sync::Arc<Self>,
        id: &str,
        deadline: std::time::Duration,
        authority: Option<crate::terminal::close_authority::CloseAuthority>,
        exempt: crate::terminal::graceful_exit::ChildExemptions,
    ) -> Result<crate::terminal::graceful_exit::GracefulExitOutcome, String> {
        let session = self
            .get(id)
            .ok_or_else(|| format!("Terminal session not found: {}", id))?;
        let manager = std::sync::Arc::clone(self);
        let terminal_id = id.to_string();
        let root_pid = session.pane_root_pid();
        Ok(session
            .graceful_exit_then(deadline, move || async move {
                use crate::terminal::graceful_exit::{ClaudeProbe, CloseTabResult};
                // ── The relaunch window (Phase 1 review, hazard 2) ──────────
                //
                // The driver proved the pane clear on two consecutive probes,
                // but between the last of those and this close something can
                // start a NEW `claude` in the pane — and looping and steward
                // panes, which the Phase 4 wind-down executor closes, are
                // exactly the kinds with an external relauncher. So re-prove it
                // HERE, as the last act before the pane is removed from the
                // manager, and refuse otherwise. FAIL-CLOSED: an unreadable
                // process table refuses too, because the invariant this guards
                // is "never kill a live `claude`", and an unreadable table is
                // not evidence that there is none. A refusal leaves the pane
                // exactly as it was (at worst a bare shell), which is cheap;
                // killing a live `claude` is not.
                //
                // NARROWER than the driver's own gone-gate on purpose: that
                // gate requires `subtree_claude.is_empty() &&
                // tracked_alive.is_empty()`, this one re-proves only the
                // subtree (the tracked set lives inside `drive_graceful_exit` and is not
                // reachable here). The scope is right for what this guard
                // protects — `close_inner`'s kill reaches the PANE's process
                // and nothing else, so a tracked `claude` that has drifted out
                // of the subtree is not something this close could kill. It is
                // narrower than the exit gate, which is why it is stated.
                match crate::terminal::graceful_exit::probe_claude_under(root_pid, Vec::new()).await
                {
                    ClaudeProbe::Readable(view) if view.subtree_claude.is_empty() => {}
                    ClaudeProbe::Readable(view) => {
                        let pids: Vec<u32> = view.subtree_claude.iter().map(|p| p.pid).collect();
                        return CloseTabResult::Refused {
                            reason: format!(
                                "a claude ({pids:?}) is in the pane again at the moment of the \
                                 close — nothing killed, tab left open"
                            ),
                        };
                    }
                    ClaudeProbe::Unreadable(detail) => {
                        return CloseTabResult::Refused {
                            reason: format!(
                                "the pane could not be re-proven clear before the close \
                                 ({detail}) — nothing killed, tab left open"
                            ),
                        };
                    }
                }
                let closing = terminal_id.clone();
                match qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
                    manager.close_after_graceful_exit(&closing)
                })
                .await
                {
                    Ok(Ok(())) => CloseTabResult::Closed,
                    // NOT a refusal. `close_after_graceful_exit` removes the
                    // pane from the manager BEFORE closing it, so once it has
                    // been entered nothing may claim the pane was left as it
                    // was — its own `Err` means the pane was already gone, and
                    // a `JoinError` means the closing task died somewhere
                    // inside. Both are UNKNOWN.
                    Ok(Err(e)) => {
                        tracing::warn!(terminal_id = %terminal_id, error = %e, "graceful_exit: tab close failed");
                        CloseTabResult::Unknown {
                            detail: format!("the tab close failed: {e}"),
                        }
                    }
                    Err(e) => {
                        tracing::warn!(terminal_id = %terminal_id, error = %e, "graceful_exit: tab close task failed");
                        CloseTabResult::Unknown {
                            detail: format!("the tab close task died: {e}"),
                        }
                    }
                }
                },
                authority,
                exempt,
            )
            .await)
    }

    /// [`Self::close`], but through `TerminalSession::close_after_graceful_exit`
    /// — reachable only from [`Self::graceful_exit`]'s gone arm. (The looping-agent
    /// supervisor closes an already-exited tab with plain [`Self::close`].)
    fn close_after_graceful_exit(&self, id: &str) -> Result<(), String> {
        let session = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|e| format!("Sessions lock poisoned: {}", e))?;
            sessions.remove(id)
        };

        // Both maps, exactly as [`Self::close`] and [`Self::close_all`] do.
        // `remote_panes` was missed here when the pane map was added, so every
        // remote tab torn down through `graceful_exit` leaked its
        // `Arc<RemotePaneIo>` for the life of the process.
        if let Ok(mut map) = self.remote_identities.lock() {
            map.remove(id);
        }
        if let Ok(mut map) = self.remote_panes.lock() {
            map.remove(id);
        }

        match session {
            Some(session) => {
                session.close_after_graceful_exit();
                crate::session_placement::request_census_post();
                Ok(())
            }
            None => Err(format!("Terminal session not found: {}", id)),
        }
    }

    /// List all terminal sessions with their info, sorted by creation time.
    /// Derived from [`Self::list_with_permission_request_hooks`], so the two
    /// listings cannot disagree on membership or order.
    pub fn list(&self) -> Vec<TerminalInfo> {
        self.list_with_permission_request_hooks()
            .into_iter()
            .map(|(info, _)| info)
            .collect()
    }

    /// [`Self::list`] with each terminal's `permissionRequestHook` beside its
    /// info, same order — for `GET /terminals` (plan
    /// `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`
    /// D7). Beside, not inside: `TerminalInfo` is the cross-repo wire schema and
    /// gains no runner-local field.
    pub fn list_with_permission_request_hooks(
        &self,
    ) -> Vec<(
        TerminalInfo,
        crate::session::claude_hook::PermissionRequestHook,
    )> {
        let sessions = match self.sessions.lock() {
            Ok(s) => s,
            Err(e) => {
                error!("Sessions lock poisoned: {}", e);
                return Vec::new();
            }
        };

        hook_rows(&sessions)
    }

    /// [`Self::list_with_permission_request_hooks`] and [`Self::holder_states`]
    /// read under ONE registry lock, so every listed row has its holder state
    /// and no pane inserted between two reads is served without one. `Err` on
    /// a poisoned registry, as for [`Self::holder_states`].
    #[allow(clippy::type_complexity)]
    pub fn list_with_permission_request_hooks_and_holder_states(
        &self,
    ) -> Result<
        (
            Vec<(
                TerminalInfo,
                crate::session::claude_hook::PermissionRequestHook,
            )>,
            std::collections::HashMap<String, Option<super::daemon_pane_io::HolderState>>,
        ),
        String,
    > {
        let sessions = self
            .sessions
            .lock()
            .map_err(|e| format!("terminal registry lock poisoned: {e}"))?;
        let rows = hook_rows(&sessions);
        let states = sessions
            .iter()
            .map(|(id, s)| (id.clone(), live_holder_state(s)))
            .collect();
        Ok((rows, states))
    }

    /// Every open terminal's [`HolderState`](super::daemon_pane_io::HolderState)
    /// by id, `None` for a pane with no local holder question (a remote
    /// mirror, or a pane whose process has exited and so has nothing left for
    /// a restart to lose). For `GET /terminals`, the `terminal_holder_states` command and
    /// `/restart-readiness` (plan
    /// `2026-11-24-runner-upgrades-itself-daily-keeping-sessions-alive-with-no-outage-and-automatic-rollback`
    /// D7).
    ///
    /// `Err` on a poisoned registry: an unreadable listing is never an empty
    /// one (a reader would take it for "no non-holder panes").
    pub fn holder_states(
        &self,
    ) -> Result<std::collections::HashMap<String, Option<super::daemon_pane_io::HolderState>>, String>
    {
        let sessions = self
            .sessions
            .lock()
            .map_err(|e| format!("terminal registry lock poisoned: {e}"))?;
        Ok(sessions
            .iter()
            .map(|(id, s)| (id.clone(), live_holder_state(s)))
            .collect())
    }

    /// Get the number of active sessions, with a poisoned lock rendered as `0`.
    ///
    /// Its one caller numbers a default tab title (`Terminal N`), where a `0`
    /// on a poisoned lock costs a duplicate title and nothing else. Anything
    /// that REPORTS or DECIDES on this number must use [`Self::count_checked`]
    /// and handle the `None` — same split, for the same reason, as
    /// `health_monitor::get_thread_count` vs `thread_count_reading`.
    pub fn count(&self) -> usize {
        self.count_checked().unwrap_or(0)
    }

    /// The number of active sessions, or `None` when the registry could not be
    /// read (a poisoned lock — some other thread panicked while holding it).
    ///
    /// **`None`, never `Some(0)`.** This is the number
    /// `fleet::resource_sample` publishes as `active_terminal_sessions`, and a
    /// fabricated zero there is the worst possible lie: a runner wedged under
    /// ~130 concurrent sessions (2026-08-29) is exactly the box most likely to
    /// have panicked a thread inside this mutex, and it would report itself to
    /// the fleet dashboard as *maximally idle* at the moment it was maximally
    /// loaded. NULL says "this device did not answer", which is true and
    /// rankable; `0` says "this device is free", which is neither.
    pub fn count_checked(&self) -> Option<usize> {
        match self.sessions.lock() {
            Ok(s) => Some(s.len()),
            Err(e) => {
                error!("Sessions lock poisoned: {}", e);
                None
            }
        }
    }

    /// Snapshot of `(session_id, Arc<TerminalSession>)` pairs for
    /// callers that need to iterate every active session — e.g. the
    /// cross-session grid search endpoint. Sorted by creation time
    /// for stable output ordering.
    pub fn sessions_snapshot(&self) -> Vec<(String, Arc<TerminalSession>)> {
        let sessions = match self.sessions.lock() {
            Ok(s) => s,
            Err(e) => {
                error!("Sessions lock poisoned: {}", e);
                return Vec::new();
            }
        };
        let mut pairs: Vec<(String, Arc<TerminalSession>)> = sessions
            .iter()
            .map(|(id, sess)| (id.clone(), sess.clone()))
            .collect();
        pairs.sort_by_key(|(_, sess)| sess.info().created_at);
        pairs
    }

    /// Whether [`Self::close_all`] has begun. Monotonic: once true it stays true.
    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    /// Close all terminal sessions, under a GLOBAL deadline. Called on app
    /// shutdown.
    ///
    /// Plan `2026-08-19-runner-blocked-ui-thread-cannot-be-closed`, Phase 2
    /// step 5. This used to be a bare `for` loop with no cap of any kind, while
    /// each `session.close()` costs a blocking `taskkill /F /T` plus two 2 s
    /// thread joins plus a recursive `remove_dir_all` — i.e. ≈ N × 4 s of
    /// unbounded, `O(terminals)` work that ran inline on the native UI thread.
    ///
    /// Past `deadline` the remaining sessions get a kill-only teardown: the
    /// child process tree still dies (that is the part whose omission would
    /// leak processes), while the thread joins and the shim-dir sweep are
    /// skipped. The imminent `process::exit` reclaims the rest.
    ///
    /// `mode` ([`CloseMode`]): `Handoff` closes each session through
    /// `TerminalSession::close_for_handoff`, and a HOLDER pane reached past the
    /// deadline is still detached rather than given the kill-only fallback —
    /// killing it on a slow detach would defeat the restart.
    ///
    /// Returns a [`CloseAllOutcome`]: `complete` says whether the teardown was
    /// COMPLETE — `true` when every terminal got its full close or detach (none
    /// fell to the kill-only fallback), or there was none to close; `false`
    /// when any was degraded, or the sessions lock was poisoned and nothing was
    /// closed. `run_teardown` stamps the shutdown marker `teardown_complete`
    /// only on `true` (plan
    /// `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`,
    /// Phase 3). `handoff` carries the handoff counts (all zero for `Kill`).
    #[must_use = "the result says whether the teardown finished; the shutdown marker records it"]
    pub fn close_all(&self, deadline: std::time::Instant, mode: CloseMode) -> CloseAllOutcome {
        // Before anything is drained or killed, so no `pty-exit` caused by
        // this teardown can reach the lifecycle store as a close.
        self.shutting_down.store(true, Ordering::SeqCst);
        let mut summary = HandoffSummary::default();
        let sessions: Vec<Arc<TerminalSession>> = {
            match self.sessions.lock() {
                Ok(mut s) => s.drain().map(|(_, v)| v).collect(),
                Err(e) => {
                    error!("Sessions lock poisoned during close_all: {}", e);
                    if mode == CloseMode::Handoff {
                        info!(
                            "{} (sessions lock poisoned — nothing closed)",
                            summary.line()
                        );
                    }
                    return CloseAllOutcome {
                        complete: false,
                        handoff: summary,
                    };
                }
            }
        };
        if let Ok(mut map) = self.remote_identities.lock() {
            map.clear();
        }
        if let Ok(mut map) = self.remote_panes.lock() {
            map.clear();
        }

        if sessions.is_empty() {
            if mode == CloseMode::Handoff {
                info!("{}", summary.line());
            }
            return CloseAllOutcome {
                complete: true,
                handoff: summary,
            };
        }

        info!(
            "Closing {} terminal session(s) ({:?})",
            sessions.len(),
            mode
        );
        if mode == CloseMode::Handoff {
            let holders = sessions.iter().filter(|s| s.is_holder_backed()).count();
            info!(
                "handoff: starting — {} holder pane(s) to detach, {} in-process pane(s) to kill",
                holders,
                sessions.len() - holders
            );
        }
        // Past the global deadline a holder pane is still DETACHED (killing it
        // would defeat the restart), but those late releases are themselves
        // capped: past `late_cap` the remaining holder panes are abandoned to
        // their holders unreleased and counted unconfirmed, so the whole close
        // stays inside the teardown's force-exit budget.
        let late_cap = deadline + HANDOFF_LATE_RELEASE_BUDGET;
        let mut abandoned: Vec<Arc<TerminalSession>> = Vec::new();
        let mut degraded = 0usize;
        for session in &sessions {
            let now = std::time::Instant::now();
            let past_deadline = now >= deadline;
            match mode {
                CloseMode::Kill if past_deadline => {
                    session.close_kill_only();
                    degraded += 1;
                }
                CloseMode::Kill => session.close_with_deadline(Some(deadline)),
                CloseMode::Handoff if past_deadline && !session.is_holder_backed() => {
                    session.close_kill_only();
                    summary.count(&super::session::HandoffOutcome::KilledInProcess);
                    degraded += 1;
                }
                CloseMode::Handoff if now >= late_cap => {
                    summary.count(&session.abandon_for_handoff());
                    abandoned.push(session.clone());
                }
                CloseMode::Handoff => {
                    summary.count(&session.close_for_handoff(Some(deadline)));
                }
            }
        }
        let abandoned_count = abandoned.len();
        if !abandoned.is_empty() {
            warn!(
                "handoff: the late-release budget ({:?}) ran out — {} holder pane(s) left to \
                 their holders unreleased (unconfirmed)",
                HANDOFF_LATE_RELEASE_BUDGET,
                abandoned.len()
            );
            // Never dropped: dropping a session closes it, and that close kills.
            // The process is about to exit, which ends the connections.
            std::mem::forget(abandoned);
        }
        if degraded > 0 {
            warn!(
                "close_all hit its global deadline — {} of {} terminal session(s) got a \
                 kill-only teardown",
                degraded,
                sessions.len()
            );
        }
        if mode == CloseMode::Handoff {
            info!("{}", summary.line());
        }
        info!("All terminal sessions closed");
        // An abandoned (unreleased) holder pane is a teardown that did not
        // finish either, exactly like a kill-only fallback.
        CloseAllOutcome {
            complete: degraded == 0 && abandoned_count == 0,
            handoff: summary,
        }
    }

    /// Get a reference to the output interceptor (for adding hooks).
    pub fn interceptor(&self) -> &Arc<OutputInterceptor> {
        &self.interceptor
    }
}

/// Whether a spawn command line implies an AI-CLI session running with tool
/// permissions bypassed — i.e. one that can never legitimately stall on a
/// tool-approval prompt.
///
/// True iff the argv, joined with spaces, carries one of any CLI profile's
/// auto-approve `detect` spellings
/// ([`qontinui_runner_lib::cli_profile::command_implies_auto_approve`]) — for
/// Claude Code the runner-spawned gate-continuation form
/// (`--dangerously-skip-permissions`, `agent_runtime.rs`) and the
/// operator-resume form (`--permission-mode bypassPermissions`, as one joined
/// arg or two adjacent ones). Joining is what catches a flag embedded inside a
/// shell wrapper string (`CLAUDE_CONFIG_DIR=… claude --permission-mode …`).
///
/// `pub(crate)` so the typed-input resume sniff
/// ([`super::typed_resume_sniff`], #548 Phase 2) reuses the SAME matcher —
/// one definition of "bypass-implying command" for spawn-argv and typed paths.
pub(crate) fn command_implies_bypass_permissions(argv: &[String]) -> bool {
    qontinui_runner_lib::cli_profile::command_implies_auto_approve(argv)
}

/// What the lifecycle record's `tenant_id` is stamped with for a spawn: the
/// CALLER'S chosen tenant, and nothing when the caller chose none. Never a
/// resolved or default tenant — `policy_tenant::live_read_then_recorded`
/// promotes this stamp to the session's tenant at close time, so a default
/// written here would file a session's compliance under the default tenant on
/// a multi-bound device.
fn spawn_tenant_stamp(spawn_tenant: Option<uuid::Uuid>) -> Option<String> {
    spawn_tenant.map(|t| t.to_string())
}

/// The identity update the spawn writes onto its lifecycle record. A pure
/// function of the spawn inputs, so the writer's tenant rule is testable
/// without spawning a terminal: the record's `tenant_id` comes from
/// [`spawn_tenant_stamp`] and from nothing else.
fn spawn_identity_update(
    bypass_permissions: bool,
    spawn_tenant: Option<uuid::Uuid>,
) -> crate::session::session_lifecycle_store::SessionIdentityUpdate {
    crate::session::session_lifecycle_store::SessionIdentityUpdate {
        bypass_permissions: Some(bypass_permissions),
        tenant_id: spawn_tenant_stamp(spawn_tenant),
        ..Default::default()
    }
}

/// A session's holder state while its process lives; an exited pane has
/// nothing left for a restart to lose, so it carries none (and drops out of
/// `/restart-readiness` `notUpgradeSafePanes` and the tab badge).
fn live_holder_state(
    s: &super::session::TerminalSession,
) -> Option<super::daemon_pane_io::HolderState> {
    holder_state_unless_exited(s.holder_state(), s.exit_snapshot().map(|(f, _)| f))
}

/// A pane's holder state, or `None` once its child is PROVEN gone (the
/// waiter recorded an exit code). A failed wait (`code: None`, which for a
/// holder pane can be a lost link) or a close in progress proves nothing,
/// so the pane keeps its state.
fn holder_state_unless_exited(
    state: Option<&super::daemon_pane_io::HolderState>,
    exit: Option<super::session::PaneExitFacts>,
) -> Option<super::daemon_pane_io::HolderState> {
    match exit {
        Some(super::session::PaneExitFacts { code: Some(_), .. }) => None,
        _ => state.cloned(),
    }
}

/// The listing rows (oldest first), read from a held registry.
fn hook_rows(
    sessions: &HashMap<TerminalId, Arc<TerminalSession>>,
) -> Vec<(
    TerminalInfo,
    crate::session::claude_hook::PermissionRequestHook,
)> {
    let mut rows: Vec<_> = sessions
        .values()
        .map(|s| (s.info(), s.permission_request_hook()))
        .collect();
    rows.sort_by_key(|(info, _)| info.created_at);
    rows
}

#[cfg(test)]
mod tests {
    /// No tenant chosen records no tenant: the stamp is never a default.
    #[test]
    fn a_spawn_with_no_chosen_tenant_stamps_none() {
        assert_eq!(super::spawn_tenant_stamp(None), None);
        let t = uuid::Uuid::from_bytes([7; 16]);
        assert_eq!(super::spawn_tenant_stamp(Some(t)), Some(t.to_string()));
    }

    /// Review round 6 A2: `spawn_identity_update` carries no tenant when the
    /// caller chose none, exactly the chosen one otherwise, and no other
    /// field. This pins the helper's rule. That the spawn writer passes the
    /// helper's value (and builds no update inline) is held by review, not by
    /// this test.
    #[test]
    fn the_spawn_identity_update_carries_only_the_chosen_tenant() {
        use crate::session::session_lifecycle_store::SessionIdentityUpdate;
        assert_eq!(
            super::spawn_identity_update(true, None),
            SessionIdentityUpdate {
                bypass_permissions: Some(true),
                ..Default::default()
            }
        );
        let t = uuid::Uuid::from_bytes([9; 16]);
        assert_eq!(
            super::spawn_identity_update(false, Some(t)),
            SessionIdentityUpdate {
                bypass_permissions: Some(false),
                tenant_id: Some(t.to_string()),
                ..Default::default()
            }
        );
    }

    /// The `terminal-created` wire shape the frontend reads: `surface` sits
    /// beside the flattened `TerminalInfo` fields, never nested under an `info`
    /// key. Losing the flatten or renaming `surface` would stay green elsewhere
    /// and silently end auto-select for every tab.
    #[test]
    fn terminal_created_event_flattens_the_info_beside_surface() {
        let info = crate::terminal::types::TerminalInfo {
            id: "t-1".to_string(),
            title: "Terminal 1".to_string(),
            pid: Some(42),
            cols: 80,
            rows: 24,
            working_dir: "/w".to_string(),
            is_alive: true,
            exit_code: None,
            created_at: 1,
            total_bytes_produced: 7,
            page_id: "default".to_string(),
        };
        let v = serde_json::to_value(super::TerminalCreatedEvent {
            info: &info,
            surface: false,
        })
        .unwrap();
        assert_eq!(v["surface"], serde_json::json!(false));
        assert_eq!(v["id"], serde_json::json!("t-1"));
        assert_eq!(v["isAlive"], serde_json::json!(true));
        assert!(v.get("info").is_none(), "{v}");
    }

    use super::{
        add_dir_siblings, apply_sibling_trust_arm, apply_trust_arm,
        command_implies_bypass_permissions, establish_spawn_trust, TerminalManager, TrustArm,
    };

    // ── D3 (plan 2026-10-27-click-resume-forks-a-live-conversation-and-
    //    pane-titles-hide-its-identity, Phase 4): the OSC title is activity ──

    /// The body of the `manager.rs` function whose signature starts with
    /// `signature`, sliced out of this file up to its closing brace.
    fn fn_body(signature: &str) -> String {
        // Read at run time, not embedded at compile time: the codegen
        // premise guard refuses a compile-time include macro in a file that
        // names the schemars attribute.
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/terminal/manager.rs"
        ))
        .expect("manager.rs is readable");
        let start = src
            .find(signature)
            .unwrap_or_else(|| panic!("`{signature}` is in manager.rs"));
        let rest = src.get(start..).expect("`find` returns a char boundary");
        let end = rest
            .find("\n    }")
            .unwrap_or_else(|| panic!("`{signature}` has a closing brace"));
        rest.get(..end)
            .expect("`find` returns a char boundary")
            .to_string()
    }

    /// OSC title churn lands on the session's `activity_title` and in the
    /// `terminal-title-changed` payload — as `activityTitle`, never as
    /// `title`, so no listener can mistake activity for identity.
    ///
    /// That the churn never reaches the lifecycle RECORD is pinned on the
    /// source by `osc_title_relay_never_writes_the_lifecycle_record`: neither
    /// half of the relay takes a store, so no store assertion here could fail.
    #[test]
    fn osc_title_churn_lands_on_the_activity_title_and_the_event_only() {
        use crate::terminal::session::tests::make_test_session;
        use std::sync::{Arc, Mutex};

        let session = make_test_session(Arc::new(Mutex::new(Vec::new())));
        for osc in [
            "✳ Claude Code",
            "Fix Phase 5b round 11",
            "Review the diff",
            r"D:\qontinui-root",
        ] {
            let payload = TerminalManager::record_activity_title(&session, "term-1", osc.into());
            assert_eq!(payload["id"], "term-1");
            assert_eq!(payload["activityTitle"], osc);
            assert!(
                payload.get("title").is_none(),
                "the event carries no `title`: a listener must not mistake activity for identity"
            );
            assert_eq!(session.activity_title().as_deref(), Some(osc));
        }
    }

    /// The relay must not reach for the lifecycle store at all. Before D3,
    /// `set_title` mirrored every OSC title into the record via
    /// `update_title_by_terminal` (plan 2026-07-03 Phase 3 item 4), which is
    /// how a subagent description replaced the lead session's name on
    /// 2026-10-27. Pinned on the source because `set_title` needs a live
    /// `AppHandle`, which no unit test can build — and on BOTH halves of the
    /// relay, so moving the old write into `record_activity_title` fails too.
    /// The old body reached the store as
    /// `app_handle.try_state::<Arc<SessionLifecycleStore>>()` and then
    /// `store.update_title_by_terminal(id, &title)`; every one of those
    /// spellings is forbidden.
    #[test]
    fn osc_title_relay_never_writes_the_lifecycle_record() {
        let relay = fn_body("pub fn set_title(&self, id: &str");
        assert!(relay.contains("record_activity_title"), "{relay}");
        let pure = fn_body("fn record_activity_title(");
        assert!(pure.contains("set_activity_title"), "{pure}");
        for (name, body) in [("set_title", relay), ("record_activity_title", pure)] {
            for forbidden in [
                "update_title_by_terminal",
                "SessionLifecycleStore",
                "session_lifecycle_store",
                "try_state",
                ".state::<",
            ] {
                assert!(
                    !body.contains(forbidden),
                    "{name} must not write the record title (found `{forbidden}`)"
                );
            }
        }
    }

    #[test]
    fn a_pane_loses_its_holder_state_only_on_a_proven_exit() {
        use crate::terminal::daemon_pane_io::{HolderState, NotUpgradeSafe};
        use crate::terminal::session::PaneExitFacts;
        let st = HolderState::in_process(NotUpgradeSafe::HolderDisabled);
        assert_eq!(
            super::holder_state_unless_exited(Some(&st), None),
            Some(st.clone())
        );
        let exited = PaneExitFacts {
            code: Some(0),
            close_requested: false,
        };
        assert_eq!(
            super::holder_state_unless_exited(Some(&st), Some(exited)),
            None
        );
        // A failed wait is not an exit: the child may still run.
        let wait_failed = PaneExitFacts {
            code: None,
            close_requested: false,
        };
        assert_eq!(
            super::holder_state_unless_exited(Some(&st), Some(wait_failed)),
            Some(st)
        );
    }

    #[test]
    fn the_combined_listing_serves_every_row_with_its_holder_state() {
        use crate::terminal::daemon_pane_io::{HolderState, NotUpgradeSafe};
        let tm = TerminalManager::new();
        let s = std::sync::Arc::new(crate::terminal::session::tests::make_test_session(
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        ));
        s.set_holder_state(HolderState::in_process(NotUpgradeSafe::HolderDisabled));
        tm.insert_for_test("term-a", s.clone());
        let (rows, states) = tm
            .list_with_permission_request_hooks_and_holder_states()
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            states.get("term-a"),
            Some(&Some(HolderState::in_process(
                NotUpgradeSafe::HolderDisabled
            )))
        );
        assert_eq!(states, tm.holder_states().unwrap());
        assert_eq!(rows.len(), tm.list_with_permission_request_hooks().len());
    }

    /// Review (adoption) M1: the late-delivery wiring end to end on a REAL
    /// manager. `bind_coord_session` must fire the observer with the
    /// terminal's PINNED harness id (not its terminal id), and
    /// `coord_session_id_for_pinned` must resolve that pinned id — never the
    /// terminal id — to the bound row.
    #[test]
    fn bind_coord_session_fires_the_observer_with_the_pinned_id() {
        use std::sync::{Arc, Mutex};
        let tm = Arc::new(TerminalManager::new());
        let session = Arc::new(crate::terminal::session::tests::make_test_session(
            Arc::new(Mutex::new(Vec::new())),
        ));
        tm.insert_for_test("term-1", session.clone());
        let seen: Arc<Mutex<Vec<(String, String, uuid::Uuid)>>> = Default::default();
        let resolved_in_observer: Arc<Mutex<Vec<Option<uuid::Uuid>>>> = Default::default();
        {
            let seen = seen.clone();
            let resolved_in_observer = resolved_in_observer.clone();
            let weak = Arc::downgrade(&tm);
            tm.attach_coord_bind_observer(move |pinned, terminal, coord| {
                seen.lock()
                    .unwrap()
                    .push((pinned.to_string(), terminal.to_string(), coord));
                // The production observer resolves through the manager's
                // `sessions` lock: this would self-deadlock if the bind ran
                // the observer under that lock, and it must already see the
                // bind in flight.
                let tm = weak.upgrade().expect("manager alive");
                resolved_in_observer
                    .lock()
                    .unwrap()
                    .push(tm.coord_session_id_for_pinned(pinned));
            });
        }
        assert_eq!(
            tm.coord_session_id_for_pinned("test-pinned-session"),
            None,
            "no row before the bind"
        );

        let coord = uuid::Uuid::new_v4();
        tm.bind_coord_session(&session, coord);

        assert_eq!(
            *seen.lock().unwrap(),
            vec![(
                "test-pinned-session".to_string(),
                session.id().to_string(),
                coord
            )],
            "the observer sees every bind, keyed by the pinned harness id"
        );
        assert_eq!(
            *resolved_in_observer.lock().unwrap(),
            vec![Some(coord)],
            "inside the observer the bind is already visible to the lookup"
        );
        assert_eq!(
            tm.coord_session_id_for_pinned("test-pinned-session"),
            Some(coord)
        );
        assert_eq!(
            tm.coord_session_id_for_pinned(session.id()),
            None,
            "the terminal id is not a harness id and never resolves"
        );
    }

    /// The production rule behind `coord_session_id_for_pinned`: a live
    /// terminal pinned to the id, and only one that has a coord row.
    #[test]
    fn coord_session_id_for_pinned_resolves_only_a_pinned_terminal_with_a_row() {
        use super::resolve_pinned_coord;
        let (c1, c2) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let live = || {
            vec![
                ("pinned-1", Some((c1, 1))),
                ("pinned-2", Some((c2, 2))),
                ("pinned-3", None),
                // A second terminal pinned to the same id (a re-spawn) — the
                // one with a row wins over the one without.
                ("pinned-3", Some((c2, 3))),
                ("pinned-4", None),
            ]
            .into_iter()
        };
        assert_eq!(resolve_pinned_coord(live(), "pinned-1"), Some(c1));
        assert_eq!(resolve_pinned_coord(live(), "pinned-2"), Some(c2));
        assert_eq!(resolve_pinned_coord(live(), "pinned-3"), Some(c2));
        assert_eq!(
            resolve_pinned_coord(live(), "pinned-4"),
            None,
            "a pinned terminal with no coord row yet resolves nothing"
        );
        assert_eq!(
            resolve_pinned_coord(live(), "typed-resume"),
            None,
            "an id no terminal is pinned to never resolves by terminal"
        );
    }

    /// Review 3, A5: a terminal whose coord slot lock is poisoned makes a row
    /// no readable terminal holds UNKNOWN (`None`), never "gone", so the
    /// registrar's sweep keeps its entry.
    #[test]
    fn a_poisoned_coord_slot_reads_as_unknown_not_gone() {
        use std::sync::{Arc, Mutex};
        let pane = || {
            Arc::new(crate::terminal::session::tests::make_test_session(
                Arc::new(Mutex::new(Vec::new())),
            ))
        };
        let (a, b) = (pane(), pane());
        let tm = TerminalManager::new();
        tm.insert_for_test("term-a", a.clone());
        tm.insert_for_test("term-b", b.clone());
        let (row_a, other) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        tm.bind_coord_session(&a, row_a);
        assert!(matches!(tm.coord_row_bound_at(row_a), Some(Some(_))));
        assert_eq!(tm.coord_row_bound_at(other), Some(None), "read: gone");

        b.poison_coord_slot_for_test();
        assert_eq!(tm.coord_row_bound_at(other), None, "unreadable: unknown");
        assert!(
            matches!(tm.coord_row_bound_at(row_a), Some(Some(_))),
            "a readable holder still answers live"
        );
    }

    /// Plan `2026-11-07-a-runner-finish-is-addressed-to-a-stale-coord-row-after-a-pane-respawn`
    /// Phase 1: two live panes pinned to one harness id (a respawn or
    /// migration whose old pane is still up) resolve to the row bound LAST,
    /// whatever order the manager's map yields them in.
    #[test]
    fn two_panes_pinned_to_one_id_resolve_to_the_newest_bound() {
        use super::resolve_pinned_coord;
        let (old, new) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let forward = [("p", Some((old, 10))), ("p", Some((new, 11)))];
        let backward = [("p", Some((new, 11))), ("p", Some((old, 10)))];
        assert_eq!(resolve_pinned_coord(forward.into_iter(), "p"), Some(new));
        assert_eq!(resolve_pinned_coord(backward.into_iter(), "p"), Some(new));

        // And through the production door: two live panes pinned to the same
        // id in the manager's map; `bind_coord_session` stamps the order.
        use std::sync::{Arc, Mutex};
        let pane = || {
            Arc::new(crate::terminal::session::tests::make_test_session(
                Arc::new(Mutex::new(Vec::new())),
            ))
        };
        let (a, b) = (pane(), pane());
        let pinned = a.pinned_session_id().to_string();
        assert_eq!(b.pinned_session_id(), pinned, "precondition: one pinned id");
        let tm = TerminalManager::new();
        tm.insert_for_test("term-a", a.clone());
        tm.insert_for_test("term-b", b.clone());
        tm.bind_coord_session(&a, old);
        tm.bind_coord_session(&b, new);
        assert_eq!(tm.coord_session_id_for_pinned(&pinned), Some(new));
        // Re-binding the other pane makes IT the newest.
        tm.bind_coord_session(&a, old);
        assert_eq!(tm.coord_session_id_for_pinned(&pinned), Some(old));
    }

    /// A5 Phase 3: `remote_identities` reports the pane's LATEST reattach,
    /// not the attach-time snapshot (which never has one).
    #[test]
    fn remote_identities_carry_the_panes_latest_reattach() {
        use crate::terminal::remote_pane_io::tests::RecordingSink;
        use crate::terminal::remote_pane_io::{
            AttachedRing, ReattachArm, RemoteFrameSink, RemotePaneIo,
        };
        use crate::terminal::types::RemoteTabIdentity;
        use std::sync::Arc;

        let tm = TerminalManager::new();
        tm.set_remote_identity(
            "tab",
            RemoteTabIdentity {
                device_id: "device-1".into(),
                device_label: "spaceship".into(),
                session_id: "session-1".into(),
                remote_terminal_id: "remote-term".into(),
                grant_jti: "jti-1".into(),
                history_available: false,
                tenant: None,
                last_reattach: None,
            },
        );
        let sink: Arc<dyn RemoteFrameSink> = Arc::new(RecordingSink::default());
        let pane = Arc::new(RemotePaneIo::new(
            "jti-1",
            "remote-term",
            "grant.jwt",
            sink,
            80,
            24,
            AttachedRing::default(),
        ));
        tm.set_remote_pane("tab", pane.clone());
        assert_eq!(tm.remote_identities()["tab"].last_reattach, None);

        let _ = pane.reattach_frame("reattach:jti-1");
        let ring = AttachedRing {
            buffer: Vec::new(),
            start_offset: 0,
            total_bytes_produced: 1_000_000,
            history_start: Some(0),
        };
        pane.record_reattach("reattach:jti-1", &ring, 64 * 1024);
        let got = tm.remote_identities()["tab"]
            .last_reattach
            .clone()
            .expect("the pane's record");
        assert_eq!(got.arm, ReattachArm::ReattachFromHave);
        let v = serde_json::to_value(tm.remote_identities()).unwrap();
        assert_eq!(v["tab"]["lastReattach"]["arm"], "reattach_from_have");
    }

    /// Every close path clears BOTH remote maps. `close` and `close_all`
    /// always did; `close_after_graceful_exit` cleared only the identity, so
    /// a remote tab torn down by `graceful_exit` leaked its pane.
    ///
    /// Both removals run before the session lookup, so this pins the
    /// bookkeeping without opening a PTY: the close still reports
    /// "not found", and the maps are empty either way.
    #[test]
    fn every_close_path_clears_both_remote_maps() {
        use crate::terminal::remote_pane_io::tests::RecordingSink;
        use crate::terminal::remote_pane_io::{AttachedRing, RemoteFrameSink, RemotePaneIo};
        use crate::terminal::types::RemoteTabIdentity;
        use std::sync::Arc;

        fn seed(tm: &TerminalManager, id: &str) {
            tm.set_remote_identity(
                id,
                RemoteTabIdentity {
                    device_id: "device-1".into(),
                    device_label: "spaceship".into(),
                    session_id: "session-1".into(),
                    remote_terminal_id: "490212f5-aaaa-bbbb-cccc-dddddddddddd".into(),
                    grant_jti: "jti-1".into(),
                    history_available: false,
                    tenant: None,
                    last_reattach: None,
                },
            );
            let sink: Arc<dyn RemoteFrameSink> = Arc::new(RecordingSink::default());
            tm.set_remote_pane(
                id,
                Arc::new(RemotePaneIo::new(
                    "jti-1",
                    "490212f5-aaaa-bbbb-cccc-dddddddddddd",
                    "grant.jwt",
                    sink,
                    80,
                    24,
                    AttachedRing::default(),
                )),
            );
            assert!(tm.remote_identity(id).is_some());
            assert!(tm.remote_pane(id).is_some());
        }

        // The path this test exists for.
        let tm = TerminalManager::new();
        seed(&tm, "graceful-tab");
        assert!(tm.close_after_graceful_exit("graceful-tab").is_err());
        assert!(
            tm.remote_identity("graceful-tab").is_none(),
            "graceful exit must drop the identity"
        );
        assert!(
            tm.remote_pane("graceful-tab").is_none(),
            "graceful exit must drop the pane too — this is the leak"
        );

        // The two paths that already did, pinned so they cannot regress into
        // the same asymmetry.
        let tm = TerminalManager::new();
        seed(&tm, "closed-tab");
        assert!(tm.close("closed-tab").is_err());
        assert!(tm.remote_identity("closed-tab").is_none());
        assert!(tm.remote_pane("closed-tab").is_none());

        let tm = TerminalManager::new();
        seed(&tm, "close-all-tab");
        let _ = tm.close_all(std::time::Instant::now(), super::CloseMode::Kill);
        assert!(tm.remote_identity("close-all-tab").is_none());
        assert!(tm.remote_pane("close-all-tab").is_none());
    }

    /// `close_all` latches shutdown on every call, even an empty teardown, and
    /// the latch is monotonic.
    #[test]
    fn close_all_latches_on_any_call_and_never_unlatches() {
        let tm = TerminalManager::new();
        assert!(!tm.is_shutting_down());
        let _ = tm.close_all(std::time::Instant::now(), super::CloseMode::Kill);
        assert!(tm.is_shutting_down(), "even an empty teardown latches");
        let _ = tm.close_all(std::time::Instant::now(), super::CloseMode::Kill);
        assert!(tm.is_shutting_down(), "monotonic: nothing un-latches it");
    }

    /// The latch is set BEFORE the sessions map is read: even a `close_all`
    /// that bails on a poisoned lock, draining and killing nothing, has
    /// latched. A latch moved below the drain would miss this case.
    #[test]
    fn close_all_latches_before_reading_the_sessions_map() {
        let tm = std::sync::Arc::new(TerminalManager::new());
        let poisoner = std::sync::Arc::clone(&tm);
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.sessions.lock().unwrap();
            panic!("poison the sessions lock");
        })
        .join();
        assert!(tm.sessions.is_poisoned());
        assert!(
            !tm.close_all(std::time::Instant::now(), super::CloseMode::Kill)
                .complete,
            "poisoned teardown reports unfinished"
        );
        assert!(tm.is_shutting_down(), "latched before the poisoned read");
    }

    /// `close_all` reports whether the teardown FINISHED, which `run_teardown`
    /// records as the shutdown marker's `teardown_complete` (plan
    /// `2026-10-28-force-exited-runner-strands-open-sessions-out-of-the-restore-set`,
    /// Phase 3): no terminal → complete; every terminal closed before the
    /// deadline → complete; one reached after it (kill-only) → NOT complete.
    #[test]
    fn close_all_reports_degraded_teardown() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};
        let session = || {
            Arc::new(crate::terminal::session::tests::make_test_session(
                Arc::new(Mutex::new(Vec::new())),
            ))
        };

        let empty = TerminalManager::new();
        assert!(
            empty
                .close_all(Instant::now(), super::CloseMode::Kill)
                .complete,
            "nothing to close is a complete teardown"
        );

        let in_budget = TerminalManager::new();
        in_budget.insert_for_test("term-a", session());
        in_budget.insert_for_test("term-b", session());
        assert!(
            in_budget
                .close_all(
                    Instant::now() + Duration::from_secs(600),
                    super::CloseMode::Kill
                )
                .complete,
            "every terminal closed inside the budget"
        );
        assert_eq!(in_budget.count_checked(), Some(0));

        let exhausted = TerminalManager::new();
        exhausted.insert_for_test("term-a", session());
        exhausted.insert_for_test("term-b", session());
        assert!(
            !exhausted
                .close_all(Instant::now(), super::CloseMode::Kill)
                .complete,
            "a kill-only fallback is a degraded teardown"
        );
        assert_eq!(exhausted.count_checked(), Some(0));
    }

    /// R0a through the manager: a registered pane holding one live `claude`
    /// with zero children, at an empty prompt that would accept `/exit`.
    /// `graceful_exit` with no authority answers `NoCloseAuthority`. Nothing
    /// is typed, nothing is killed, and the pane stays registered.
    #[tokio::test(start_paused = true)]
    async fn graceful_exit_without_an_authority_leaves_a_live_claude_pane_registered() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;
        use std::sync::Arc;

        let tm = Arc::new(TerminalManager::new());
        let pane = crate::terminal::session::tests::live_claude_pane();
        tm.insert_for_test("live-claude", pane.session.clone());

        let outcome = tm
            .graceful_exit(
                "live-claude",
                std::time::Duration::from_secs(60),
                None,
                crate::terminal::graceful_exit::ChildExemptions::none(),
            )
            .await
            .expect("the pane is registered");

        assert_eq!(
            outcome,
            GracefulExitOutcome::NoCloseAuthority {
                claude_pids: pane.claude_pids.clone()
            }
        );
        assert!(pane.typed().is_empty(), "typed into a live claude");
        assert_eq!(pane.kills(), 0);
        assert!(
            tm.get("live-claude").is_some(),
            "a refused close must leave the pane registered"
        );
    }

    /// The child-gate policy survives `TerminalManager::graceful_exit` →
    /// `graceful_exit_then` → the probe (plan
    /// `2026-11-08-wind-down-exempts-proven-strays-from-graceful-exit-child-refusal`).
    /// A pane whose `claude` has ONE direct child, presented an authority: with
    /// that child admitted it gets past the child gate (and, since the scripted
    /// `claude` never leaves, `/exit` is typed and the exit is stuck, nothing
    /// killed); with no exemptions it is refused for the child, nothing typed.
    #[tokio::test(start_paused = true)]
    async fn graceful_exit_forwards_child_exemptions_to_the_child_gate() {
        use crate::terminal::close_authority::CloseAuthority;
        use crate::terminal::graceful_exit::{ChildExemptions, GracefulExitOutcome};
        use std::sync::Arc;

        const CHILD: u32 = 5151;

        let tm = Arc::new(TerminalManager::new());
        let admitted = crate::terminal::session::tests::live_claude_pane_with_child(CHILD);
        tm.insert_for_test("admitted", admitted.session.clone());
        let outcome = tm
            .graceful_exit(
                "admitted",
                std::time::Duration::from_secs(60),
                Some(CloseAuthority::for_test()),
                ChildExemptions::admit_for_test(CHILD),
            )
            .await
            .expect("the pane is registered");
        assert!(
            matches!(outcome, GracefulExitOutcome::ExitStuck { .. }),
            "an admitted only child must pass the child gate: {outcome:?}"
        );
        assert_eq!(admitted.typed(), b"/exit\r");
        assert_eq!(admitted.kills(), 0);
        assert!(tm.get("admitted").is_some());

        let counted = crate::terminal::session::tests::live_claude_pane_with_child(CHILD);
        tm.insert_for_test("counted", counted.session.clone());
        let outcome = tm
            .graceful_exit(
                "counted",
                std::time::Duration::from_secs(60),
                Some(CloseAuthority::for_test()),
                ChildExemptions::none(),
            )
            .await
            .expect("the pane is registered");
        match &outcome {
            GracefulExitOutcome::Refused { reason, .. } => assert_eq!(
                reason, "the claude process has 1 child process(es) attached",
                "no exemption: the child counts and nothing is named"
            ),
            other => panic!("expected the child refusal, got {other:?}"),
        }
        assert!(counted.typed().is_empty(), "typed into a live claude");
        assert_eq!(counted.kills(), 0);
        assert!(tm.get("counted").is_some());
    }

    /// R0c-2 through the manager: a registered pane whose shell runs an
    /// npm-installed `claude` — a `node` process its Claude Code registry
    /// record names. Its image alone read as a bare shell, so `graceful_exit`
    /// answered `NoLiveClaude`, and every caller that closes on that answer
    /// kill-closed a live session. Now it is the live `claude` it is: with no
    /// authority, `NoCloseAuthority` naming the `node` pid. Nothing typed,
    /// nothing killed, the pane still registered.
    #[tokio::test(start_paused = true)]
    async fn graceful_exit_reads_a_registry_named_node_pane_as_a_live_claude() {
        use crate::terminal::graceful_exit::GracefulExitOutcome;
        use std::sync::Arc;

        let tm = Arc::new(TerminalManager::new());
        let pane = crate::terminal::session::tests::npm_claude_pane();
        tm.insert_for_test("npm-claude", pane.session.clone());

        let outcome = tm
            .graceful_exit(
                "npm-claude",
                std::time::Duration::from_secs(60),
                None,
                crate::terminal::graceful_exit::ChildExemptions::none(),
            )
            .await
            .expect("the pane is registered");

        assert_eq!(
            outcome,
            GracefulExitOutcome::NoCloseAuthority {
                claude_pids: vec![crate::terminal::session::tests::NPM_CLAUDE_PID]
            },
            "a registry-named `node` pane must not read NoLiveClaude"
        );
        assert!(pane.typed().is_empty(), "typed into a live claude");
        assert_eq!(pane.kills(), 0);
        assert!(tm.get("npm-claude").is_some());
    }

    fn account_with(projects: serde_json::Value) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path()
                .join(crate::claude_session::workspace_trust::CONFIG_FILE),
            serde_json::json!({ "projects": projects }).to_string(),
        )
        .unwrap();
        dir
    }

    /// The pinned arm: an already-trusted target passes at any dial, an
    /// untrusted non-worktree target is refused at the strictest one, and the
    /// refusal is the gate's prefix-classifiable text. Runs the real gate with
    /// the dial override under the env lock; no PTY is opened.
    #[test]
    fn pinned_arm_derives_for_that_account_and_refuses_when_it_cannot() {
        let _env_lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&["QONTINUI_TRUST_GATE_TIER"]);
        std::env::set_var("QONTINUI_TRUST_GATE_TIER", "ask-first");

        let target = tempfile::tempdir().unwrap();
        let cwd = target.path().to_string_lossy().into_owned();
        let key = crate::claude_session::workspace_trust::project_key(target.path()).unwrap();

        let trusted = account_with(serde_json::json!({ key: { "hasTrustDialogAccepted": true } }));
        let trusted_dir = trusted.path().to_string_lossy().into_owned();
        assert_eq!(
            apply_trust_arm(
                &cwd,
                &TrustArm::Pinned(Some(trusted_dir.clone())),
                Some(&trusted_dir)
            ),
            Ok(())
        );

        let untrusted = account_with(serde_json::json!({}));
        let untrusted_dir = untrusted.path().to_string_lossy().into_owned();
        let err = apply_trust_arm(
            &cwd,
            &TrustArm::Pinned(Some(untrusted_dir.clone())),
            Some(&untrusted_dir),
        )
        .expect_err("ask-first must refuse an underivable mint");
        assert!(
            crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "{err}"
        );
        // And nothing was written into the untrusted account's file.
        let raw = std::fs::read_to_string(
            untrusted
                .path()
                .join(crate::claude_session::workspace_trust::CONFIG_FILE),
        )
        .unwrap();
        assert!(!raw.contains("hasTrustDialogAccepted"), "{raw}");
    }

    /// The arm's account and the PTY's actual pin are the same field at every
    /// call site; if they ever diverge the seam refuses instead of deriving
    /// trust for an account the child will not read.
    #[test]
    fn pinned_arm_refuses_a_pin_that_disagrees_with_the_stated_account() {
        let target = tempfile::tempdir().unwrap();
        let cwd = target.path().to_string_lossy().into_owned();
        let err = apply_trust_arm(
            &cwd,
            &TrustArm::Pinned(Some("C:/claude/.claude-a".into())),
            Some("C:/claude/.claude-b"),
        )
        .expect_err("a disagreeing pin is refused");
        assert!(
            err.contains(".claude-a") && err.contains(".claude-b"),
            "{err}"
        );
        assert!(
            !crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "runner drift is not a trust verdict: {err}"
        );
    }

    // ---- `--add-dir` sibling trust (plan
    // `2026-11-27-runner-spawned-continuations-park-on-claude-code-worktree-trust-prompt`
    // Phase 1). Each test enters through `establish_spawn_trust`, the one call
    // `TerminalManager::create` makes, with a real primary + `git worktree add`
    // layout under the isolated ambient workspace root's agent-worktree root.

    /// A multi-worktree launch's layout: the cwd worktree and one sibling
    /// worktree, each a linked worktree of its own primary checkout, both under
    /// `<ws>/agent-worktrees/<agent>/`, plus an account dir.
    struct MultiWorktree {
        // The dial and worktree-root vars this fixture sets are ambient keys,
        // so `_amb` restores them under its own env lock when it drops.
        _amb: crate::test_env::IsolatedAmbient,
        cwd: String,
        sibling: std::path::PathBuf,
        sibling_primary: std::path::PathBuf,
        cwd_primary: std::path::PathBuf,
        account: String,
        config_file: std::path::PathBuf,
    }

    fn multi_worktree(
        tier: &str,
        projects: impl FnOnce(&MultiWorktree) -> serde_json::Value,
    ) -> MultiWorktree {
        use crate::claude_session::trust_gate::test_fixtures::git;
        let amb = crate::test_env::isolated_ambient();
        // `isolated_ambient` holds the env lock for the fixture's life and
        // restores every ambient key when it drops. That includes the dial
        // override and the two worktree-root overrides `agent_worktree_root`
        // honours (`AMBIENT_ENV_KEYS`), so they are set here with no capture of
        // their own.
        std::env::remove_var("QONTINUI_WORKTREE_ROOT");
        std::env::remove_var("COORD_WORKTREE_ROOT");
        std::env::set_var("QONTINUI_TRUST_GATE_TIER", tier);
        let ws = crate::workspace_paths::runner_workspace_root()
            .into_root()
            .expect("the isolated ambient workspace root");
        let agent_dir = ws
            .join("agent-worktrees")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&agent_dir).unwrap();
        let make = |name: &str| {
            let primary = ws.join(name);
            std::fs::create_dir_all(&primary).unwrap();
            git(&primary, &["init", "-q"]);
            git(
                &primary,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "i",
                ],
            );
            let wt = agent_dir.join(name);
            git(&primary, &["worktree", "add", "-q", wt.to_str().unwrap()]);
            (
                std::fs::canonicalize(&primary).unwrap(),
                std::fs::canonicalize(&wt).unwrap(),
            )
        };
        let (cwd_primary, cwd_wt) = make("runner");
        let (sibling_primary, sibling) = make("web");
        let account_dir = amb.dir().join("acct");
        std::fs::create_dir_all(&account_dir).unwrap();
        let config_file = account_dir.join(crate::claude_session::workspace_trust::CONFIG_FILE);
        let fx = MultiWorktree {
            _amb: amb,
            cwd: cwd_wt.to_string_lossy().into_owned(),
            sibling,
            sibling_primary,
            cwd_primary,
            account: account_dir.to_string_lossy().into_owned(),
            config_file,
        };
        let doc = serde_json::json!({ "projects": projects(&fx) });
        std::fs::write(&fx.config_file, doc.to_string()).unwrap();
        fx
    }

    fn key(p: &std::path::Path) -> String {
        crate::claude_session::workspace_trust::project_key(p).unwrap()
    }

    fn launch(fx: &MultiWorktree) -> Result<(), String> {
        let command = argv(&[
            "claude",
            "--dangerously-skip-permissions",
            &format!("--add-dir={}", fx.sibling.display()),
            "--",
            "run /implement-plan",
        ]);
        establish_spawn_trust(
            &fx.cwd,
            Some(&command),
            &TrustArm::Pinned(Some(fx.account.clone())),
            Some(&fx.account),
            |_, _| Some("test-scope"),
            |_, _| Some("test-scope"),
        )
    }

    /// The defect itself: an account that lacks the sibling's PRIMARY-checkout
    /// key gets that key written before exec, stamped runner-minted. The cwd
    /// arm alone mints only the cwd's primary, so removing the sibling arm
    /// leaves the web primary untrusted and fails this test.
    #[test]
    fn a_sibling_primary_key_the_account_lacks_is_written_before_exec() {
        use crate::claude_session::spawn_preconditions::{trust_verdict_in, TrustVerdict};
        use crate::claude_session::workspace_trust::is_runner_minted;
        let fx = multi_worktree("proceed", |_| serde_json::json!({}));
        let sibling_primary_key = key(&fx.sibling_primary);
        assert_ne!(
            trust_verdict_in(&fx.config_file, &sibling_primary_key),
            TrustVerdict::Trusted
        );

        assert_eq!(launch(&fx), Ok(()));

        assert_eq!(
            trust_verdict_in(&fx.config_file, &sibling_primary_key),
            TrustVerdict::Trusted,
            "the key the CLI consults for the --add-dir sibling must be trusted before exec"
        );
        assert!(is_runner_minted(&fx.config_file, &sibling_primary_key));
        // Only the consulted key: the sibling worktree's own key is not minted.
        let raw = std::fs::read_to_string(&fx.config_file).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert!(
            doc["projects"].get(key(&fx.sibling)).is_none(),
            "the sibling worktree key is not what the CLI consults: {raw}"
        );
    }

    /// A sibling whose `.git` names ANOTHER repo's worktree admin dir is
    /// refused even at the most permissive dial, the refusal is the gate's
    /// classifiable `spawn_blocked …` text, and the victim repo is never
    /// trusted.
    #[test]
    fn a_sibling_with_a_forged_gitdir_is_refused_and_blocks_the_spawn() {
        let fx = multi_worktree("proceed", |_| serde_json::json!({}));
        let (_victim_tmp, victim, _victim_wt) =
            crate::claude_session::trust_gate::test_fixtures::linked_worktree_fixture(&[]);
        let admin = std::fs::read_dir(victim.join(".git/worktrees"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(
            fx.sibling.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();

        let err = launch(&fx).expect_err("a forged sibling link must block the spawn");
        assert!(
            crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "{err}"
        );
        assert!(err.contains("add-dir sibling"), "{err}");
        let raw = std::fs::read_to_string(&fx.config_file).unwrap();
        assert!(
            !raw.contains(&key(&victim)),
            "the victim repo was trusted: {raw}"
        );
        assert!(!raw.contains(&key(&fx.sibling_primary)), "{raw}");
    }

    /// A sibling whose primary is already trusted produces no write — at the
    /// STRICTEST dial, where an untrusted sibling would be refused, so the
    /// `Ok` also proves the trusted reading was taken from the primary key.
    #[test]
    fn an_already_trusted_sibling_produces_no_write() {
        let fx = multi_worktree("ask-first", |fx| {
            serde_json::json!({
                key(std::path::Path::new(&fx.cwd)): { "hasTrustDialogAccepted": true },
                key(&fx.cwd_primary): { "hasTrustDialogAccepted": true },
                key(&fx.sibling_primary): { "hasTrustDialogAccepted": true },
            })
        });
        let before = std::fs::read(&fx.config_file).unwrap();
        assert_eq!(launch(&fx), Ok(()));
        assert_eq!(
            std::fs::read(&fx.config_file).unwrap(),
            before,
            "an already-trusted launch must not rewrite the account file"
        );
    }

    /// The withholding dial on a PTY: an untrusted sibling is a refusal, not a
    /// hang, and nothing is minted for it.
    #[test]
    fn an_untrusted_sibling_under_a_withholding_dial_blocks_the_spawn() {
        let fx = multi_worktree("draft-required", |fx| {
            serde_json::json!({
                key(std::path::Path::new(&fx.cwd)): { "hasTrustDialogAccepted": true },
                key(&fx.cwd_primary): { "hasTrustDialogAccepted": true },
            })
        });
        let before = std::fs::read(&fx.config_file).unwrap();
        let err = launch(&fx).expect_err("an underivable sibling on a PTY is refused");
        assert!(
            crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "{err}"
        );
        assert_eq!(std::fs::read(&fx.config_file).unwrap(), before);
    }

    /// [`launch`] with the sibling, the arm and the PTY pin chosen by the test.
    fn launch_with(
        fx: &MultiWorktree,
        sibling: &std::path::Path,
        arm: TrustArm,
        child_pin: Option<&str>,
    ) -> Result<(), String> {
        let command = argv(&[
            "claude",
            &format!("--add-dir={}", sibling.display()),
            "--",
            "run /implement-plan",
        ]);
        establish_spawn_trust(
            &fx.cwd,
            Some(&command),
            &arm,
            child_pin,
            |_, _| Some("test-scope"),
            |_, _| Some("test-scope"),
        )
    }

    /// The cwd and its primary already trusted, so only the sibling arm can
    /// write or refuse.
    fn cwd_trusted(fx: &MultiWorktree) -> serde_json::Value {
        serde_json::json!({
            key(std::path::Path::new(&fx.cwd)): { "hasTrustDialogAccepted": true },
            key(&fx.cwd_primary): { "hasTrustDialogAccepted": true },
        })
    }

    /// Siblings are fenced by `sibling_scope`, never by the cwd's `scope`: with
    /// the cwd in scope and the sibling fence closed, the sibling's key is not
    /// written (the cwd is already trusted, so nothing else could write).
    #[test]
    fn a_sibling_outside_the_sibling_fence_is_not_derived_even_when_the_cwd_fence_admits_it() {
        use crate::claude_session::spawn_preconditions::{trust_verdict_in, TrustVerdict};
        let fx = multi_worktree("proceed", cwd_trusted);
        let command = argv(&[
            "claude",
            &format!("--add-dir={}", fx.sibling.display()),
            "--",
            "run /implement-plan",
        ]);
        assert_eq!(
            establish_spawn_trust(
                &fx.cwd,
                Some(&command),
                &TrustArm::Pinned(Some(fx.account.clone())),
                Some(&fx.account),
                |_, _| Some("test-scope"),
                |_, _| None,
            ),
            Ok(())
        );
        assert_ne!(
            trust_verdict_in(&fx.config_file, &key(&fx.sibling_primary)),
            TrustVerdict::Trusted,
            "a sibling the sibling fence refuses must not be derived"
        );
    }

    /// The worktree roots count on one arm only, so a fence asked for another
    /// arm than the one that runs would admit or skip the wrong directories.
    #[test]
    fn both_fences_are_asked_for_the_arm_that_runs() {
        let sibling = abs_wt("b");
        let command = argv(&["claude", &format!("--add-dir={sibling}")]);
        for arm in [
            TrustArm::Pinned(Some("/account".to_string())),
            TrustArm::AccountChosenLater,
        ] {
            let asked = std::cell::RefCell::new(Vec::new());
            let fence = |dir: &str, arm: &TrustArm| {
                asked.borrow_mut().push((dir.to_string(), arm.clone()));
                None
            };
            let done = establish_spawn_trust("/a", Some(&command), &arm, None, fence, fence);
            assert_eq!(done, Ok(()));
            assert_eq!(
                asked.take(),
                [("/a".to_string(), arm.clone()), (sibling.clone(), arm)]
            );
        }
    }

    /// A4: a pinned arm that states no account (`None`, the ambient default)
    /// while the PTY env pins `CLAUDE_CONFIG_DIR` derives in the PIN — the
    /// config the child reads — not in the ambient default.
    #[test]
    fn a_pinned_arm_with_no_stated_account_derives_in_the_ptys_pin() {
        use crate::claude_session::spawn_preconditions::{trust_verdict_in, TrustVerdict};
        let fx = multi_worktree("proceed", cwd_trusted);
        assert_eq!(
            launch_with(&fx, &fx.sibling, TrustArm::Pinned(None), Some(&fx.account)),
            Ok(())
        );
        assert_eq!(
            trust_verdict_in(&fx.config_file, &key(&fx.sibling_primary)),
            TrustVerdict::Trusted,
            "the sibling's key must land in the account the child reads"
        );
    }

    /// The cwd half of A4: with the cwd UNtrusted everywhere, a pinned arm that
    /// states no account while the PTY pins `CLAUDE_CONFIG_DIR` writes the
    /// cwd's primary-checkout key into the PIN's config file — and leaves the
    /// ambient default (`$HOME/.claude.json`) untouched. Deriving in the
    /// ambient default instead would trust a file the child never reads.
    #[test]
    fn a_pinned_arm_with_no_stated_account_derives_the_cwd_key_in_the_ptys_pin() {
        use crate::claude_session::spawn_preconditions::{trust_verdict_in, TrustVerdict};
        let fx = multi_worktree("proceed", |_| serde_json::json!({}));
        let ambient_file = fx
            ._amb
            .dir()
            .join(crate::claude_session::workspace_trust::CONFIG_FILE);
        assert_ne!(ambient_file, fx.config_file);
        std::fs::write(
            &ambient_file,
            serde_json::json!({ "projects": {} }).to_string(),
        )
        .unwrap();
        let ambient_before = std::fs::read(&ambient_file).unwrap();
        let cwd_primary_key = key(&fx.cwd_primary);
        assert_ne!(
            trust_verdict_in(&fx.config_file, &cwd_primary_key),
            TrustVerdict::Trusted
        );

        assert_eq!(
            establish_spawn_trust(
                &fx.cwd,
                None,
                &TrustArm::Pinned(None),
                Some(&fx.account),
                |_, _| Some("test-scope"),
                |_, _| Some("test-scope"),
            ),
            Ok(())
        );

        assert_eq!(
            trust_verdict_in(&fx.config_file, &cwd_primary_key),
            TrustVerdict::Trusted,
            "the cwd's primary key must land in the account the child reads"
        );
        assert_eq!(
            std::fs::read(&ambient_file).unwrap(),
            ambient_before,
            "the ambient default account must not be written when the PTY is pinned"
        );
    }

    /// A2: a sibling that IS a primary checkout, named directly, goes through
    /// the same mint guards as one reached through a linked worktree. It is
    /// not an allocated worktree, so conjunct 1 fails and — even at the most
    /// permissive dial — nothing is minted and the PTY spawn is refused.
    #[test]
    fn a_primary_checkout_named_directly_as_a_sibling_is_not_minted_on_weaker_terms() {
        let fx = multi_worktree("proceed", cwd_trusted);
        let before = std::fs::read(&fx.config_file).unwrap();
        let err = launch_with(
            &fx,
            &fx.sibling_primary,
            TrustArm::Pinned(Some(fx.account.clone())),
            Some(&fx.account),
        )
        .expect_err("an unallocated primary checkout as a sibling is refused");
        assert!(
            crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "{err}"
        );
        assert!(
            err.contains("add-dir-sibling-primary-checkout-mint-not-permitted"),
            "{err}"
        );
        assert_eq!(std::fs::read(&fx.config_file).unwrap(), before);
    }

    /// A primary checkout named directly whose own key is already trusted
    /// passes at the strictest dial with no write: its OWN key is the one read.
    #[test]
    fn a_trusted_primary_checkout_named_directly_as_a_sibling_produces_no_write() {
        let fx = multi_worktree("ask-first", |fx| {
            let mut p = cwd_trusted(fx);
            p[key(&fx.sibling_primary)] = serde_json::json!({ "hasTrustDialogAccepted": true });
            p
        });
        let before = std::fs::read(&fx.config_file).unwrap();
        assert_eq!(
            launch_with(
                &fx,
                &fx.sibling_primary,
                TrustArm::Pinned(Some(fx.account.clone())),
                Some(&fx.account),
            ),
            Ok(())
        );
        assert_eq!(std::fs::read(&fx.config_file).unwrap(), before);
    }

    /// `TrustOutcome::Skipped`: the account has no config file yet (the CLI
    /// creates it at first launch, and the trust module will not half-create
    /// it), so a permitted mint does not land. Through the seam the cwd's own
    /// grant is refused first (main's `grant-did-not-land-on-interactive-pty`);
    /// the sibling rule is then checked on the sibling arm directly.
    #[test]
    fn a_sibling_mint_the_trust_module_skips_blocks_the_spawn() {
        let fx = multi_worktree("proceed", |_| serde_json::json!({}));
        std::fs::remove_file(&fx.config_file).unwrap();
        // Through the seam, the cwd's own grant fails to land first and
        // refuses the spawn under the cwd rule — so the sibling arm is
        // exercised directly below.
        let err = launch_with(
            &fx,
            &fx.sibling,
            TrustArm::Pinned(Some(fx.account.clone())),
            Some(&fx.account),
        )
        .expect_err("a skipped write did not land");
        assert!(
            crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "{err}"
        );
        assert!(
            err.contains(
                crate::claude_session::trust_gate::RULE_GRANT_DID_NOT_LAND_ON_INTERACTIVE_PTY
            ),
            "{err}"
        );
        let err = apply_sibling_trust_arm(
            &fx.sibling.to_string_lossy(),
            &TrustArm::Pinned(Some(fx.account.clone())),
            Some(&fx.account),
        )
        .expect_err("a skipped sibling write did not land");
        assert!(
            crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "{err}"
        );
        assert!(
            err.contains("add-dir-sibling-trust-write-did-not-land") && err.contains("skipped"),
            "{err}"
        );
    }

    /// `TrustOutcome::Failed`: the account dir and file are read-only, so the
    /// atomic rewrite fails and the PTY spawn is refused. Unix-only (mode
    /// bits), and skipped where the process can write through them (root).
    #[cfg(unix)]
    #[test]
    fn a_sibling_mint_whose_write_fails_blocks_the_spawn() {
        use std::os::unix::fs::PermissionsExt;
        let fx = multi_worktree("proceed", cwd_trusted);
        let dir = std::path::Path::new(&fx.account).to_path_buf();
        let set = |mode: u32| {
            std::fs::set_permissions(
                &fx.config_file,
                std::fs::Permissions::from_mode(mode & 0o666),
            )
            .unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        set(0o555);
        if std::fs::write(dir.join("probe"), b"x").is_ok() {
            set(0o755);
            eprintln!("skipped: this process writes through read-only mode bits");
            return;
        }
        let result = launch_with(
            &fx,
            &fx.sibling,
            TrustArm::Pinned(Some(fx.account.clone())),
            Some(&fx.account),
        );
        set(0o755);
        let err = result.expect_err("a failed write did not land");
        assert!(
            crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "{err}"
        );
        assert!(
            err.contains("add-dir-sibling-trust-write-did-not-land") && err.contains("FAILED"),
            "{err}"
        );
    }

    /// The sibling arm refuses a PTY pin that disagrees with the stated
    /// account itself — runner drift, not a trust verdict — rather than
    /// deriving trust for an account the child will not read.
    #[test]
    fn the_sibling_arm_refuses_a_pin_that_disagrees_with_the_stated_account() {
        let target = tempfile::tempdir().unwrap();
        let err = apply_sibling_trust_arm(
            &target.path().to_string_lossy(),
            &TrustArm::Pinned(Some("C:/claude/.claude-a".into())),
            Some("C:/claude/.claude-b"),
        )
        .expect_err("a disagreeing pin is refused");
        assert!(
            err.contains(".claude-a") && err.contains(".claude-b"),
            "{err}"
        );
        assert!(
            !crate::claude_session::trust_gate::is_spawn_blocked_refusal(&err),
            "runner drift is not a trust verdict: {err}"
        );
    }

    #[test]
    fn add_dir_siblings_reads_both_spellings_and_stops_at_the_terminator() {
        let (wa, wb, wc) = (abs_wt("a"), abs_wt("b"), abs_wt("c"));
        let wa_attached = format!("--add-dir={wa}");
        let in_prompt = format!("--add-dir={}", abs_wt("prompt"));
        assert_eq!(
            add_dir_siblings(&argv(&[
                "claude",
                &wa_attached,
                "--model",
                "sonnet",
                "--add-dir",
                &wb,
                &wc,
                "--settings",
                "s.json",
                &wa_attached,
                "--add-dir=relative/skip",
                "--",
                &in_prompt,
            ])),
            vec![wa, wb, wc]
        );
        assert!(add_dir_siblings(&argv(&["claude", "--", "do it"])).is_empty());
        assert!(add_dir_siblings(&argv(&["claude", "--add-dir"])).is_empty());
        assert!(add_dir_siblings(&argv(&["claude", "--add-dir", "--", "/wt/x"])).is_empty());
        // A relative bare token after a spaced `--add-dir` (a positional
        // prompt such as "run it") is not taken as a sibling. A prompt that
        // happens to be absolute (`/implement-plan …` on unix) IS taken; the
        // sibling fence is what keeps it harmless, since a path that does not
        // exist is never in scope.
        assert_eq!(
            add_dir_siblings(&argv(&["claude", "--add-dir", &abs_wt("a"), "run it"])),
            vec![abs_wt("a")]
        );
    }

    // The every-account arm is deliberately NOT exercised here: it writes into
    // every account config on the box (the real roster), which no unit test
    // may touch. Its never-fatal property is `ensure_workspace_trusted`'s own
    // contract, tested beside it.

    /// An absolute path on the host platform: `add_dir_siblings` keeps only
    /// absolute targets, and `/wt/x` is not absolute on Windows (no drive).
    fn abs_wt(name: &str) -> String {
        if cfg!(windows) {
            format!(r"C:\wt\{name}")
        } else {
            format!("/wt/{name}")
        }
    }

    /// The fence for `--add-dir` siblings: strict children of the workspace root
    /// are in scope; the root itself, `..` escapes and outside dirs are not.
    #[test]
    fn add_dir_fence_admits_strict_children_only() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_path = tmp.path().join("workspace");
        let wt = ws_path.join("agent-worktrees").join("a1").join("coord");
        let outside = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let la_root = tmp.path().join("runner").join("looping-agents");
        let ws = ws_path.to_string_lossy().to_string();
        let scope = |d: &std::path::Path| {
            super::add_dir_scope_for(&d.to_string_lossy(), Some(&ws), Vec::new, &la_root)
        };

        assert_eq!(scope(&wt), Some("workspace-root"));
        // The root itself and its parent never get minted trust.
        assert_eq!(scope(&ws_path), None);
        assert_eq!(scope(tmp.path()), None);
        // Outside, and a `..` walk out of the root.
        assert_eq!(scope(&outside), None);
        assert_eq!(scope(&ws_path.join("..").join("elsewhere")), None);
        // A path that does not exist cannot be canonicalized: fail closed.
        assert_eq!(scope(&ws_path.join("not-there")), None);
    }

    fn argv(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn dangerously_skip_permissions_implies_bypass() {
        // Runner-spawned gate continuation (agent_runtime.rs:1309).
        assert!(command_implies_bypass_permissions(&argv(&[
            "claude",
            "--dangerously-skip-permissions",
            "--add-dir=/some/worktree",
            "run /implement-plan",
        ])));
    }

    #[test]
    fn permission_mode_bypass_two_args_implies_bypass() {
        // Operator resume — two adjacent args.
        assert!(command_implies_bypass_permissions(&argv(&[
            "claude",
            "--permission-mode",
            "bypassPermissions",
            "--resume",
            "abc123",
        ])));
    }

    #[test]
    fn permission_mode_bypass_joined_arg_implies_bypass() {
        // Operator resume threaded through a shell-string command (the form
        // the frontend injects: `CLAUDE_CONFIG_DIR=… claude --permission-mode
        // bypassPermissions …`) lands as one arg.
        assert!(command_implies_bypass_permissions(&argv(&[
            "CLAUDE_CONFIG_DIR=/cfg claude --permission-mode bypassPermissions --resume abc",
        ])));
        // …and the `=`-joined variant.
        assert!(command_implies_bypass_permissions(&argv(&[
            "claude",
            "--permission-mode=bypassPermissions",
        ])));
    }

    #[test]
    fn plain_shell_or_default_claude_is_not_bypass() {
        // Interactive shell — no flag.
        assert!(!command_implies_bypass_permissions(&argv(&["bash", "-l"])));
        // A Claude resume WITHOUT bypass (e.g. default/ask mode) must not be
        // treated as bypass — approval prompts there are real.
        assert!(!command_implies_bypass_permissions(&argv(&[
            "claude",
            "--permission-mode",
            "default",
            "--resume",
            "abc",
        ])));
        // The substring "bypassPermissions" alone (without the flag) does not
        // count — guards against a worktree path or prompt mentioning it.
        assert!(!command_implies_bypass_permissions(&argv(&[
            "claude",
            "echo bypassPermissions is a mode",
        ])));
    }
}

#[cfg(test)]
mod workspace_trust_scope_tests {
    use super::{is_within, trust_scope_for};

    /// The workspace root itself, and anything beneath it, is in scope — this
    /// is the population the pre-trust exists for (the managed repos beside the
    /// runner's own checkout; an allocated worktree may lie elsewhere, see
    /// `agent_worktree_scope_tests`).
    #[test]
    fn the_root_and_its_descendants_are_in_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_string_lossy().to_string();
        let nested = tmp.path().join("repo").join("src");
        std::fs::create_dir_all(&nested).unwrap();

        assert!(is_within(&root, &root));
        assert!(is_within(&nested.to_string_lossy(), &root));
    }

    /// A directory outside the workspace keeps the dialog. Granting trust there
    /// would arm that directory's hooks and MCP servers in every account, for a
    /// decision nobody made.
    #[test]
    fn a_sibling_outside_the_root_is_not_in_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        let outside = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        assert!(!is_within(
            &outside.to_string_lossy(),
            &root.to_string_lossy()
        ));
    }

    /// A prefix that is not a path boundary must not count: `.../workspace-evil`
    /// is not inside `.../workspace`.
    #[test]
    fn a_name_prefix_is_not_containment() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        let evil = tmp.path().join("workspace-evil");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&evil).unwrap();

        assert!(!is_within(&evil.to_string_lossy(), &root.to_string_lossy()));
    }

    /// `..` cannot walk out of the root, because both sides are canonicalized.
    #[test]
    fn dotdot_cannot_escape_the_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("workspace");
        let outside = tmp.path().join("elsewhere");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let escape = root.join("..").join("elsewhere");
        assert!(!is_within(
            &escape.to_string_lossy(),
            &root.to_string_lossy()
        ));
    }
}

/// Coord finding `72053d0a-d337-428d-8069-34f305ece8bb`: a worktree root is
/// named beneath the workspace root, but on one box it was a symlink out of it,
/// and the fence then read every allocated tree as outside.
#[cfg(all(test, unix))]
mod agent_worktree_scope_tests {
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    use super::{add_dir_scope_for, trust_scope_for};

    struct Moved {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        workspace: String,
        roots: Vec<(String, PathBuf)>,
        looping: PathBuf,
    }

    /// `base/checkouts` is the workspace. Its `qontinui-worktrees` leads to
    /// `base/old/qontinui-worktrees`, and its `agent-worktrees` to
    /// `base/old/agent-worktrees`, where each allocation is itself a link onto
    /// `base/data`.
    fn a_box_whose_checkouts_moved() -> Moved {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let workspace = base.join("checkouts");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut roots = Vec::new();
        for name in ["qontinui-worktrees", "agent-worktrees"] {
            std::fs::create_dir_all(base.join("old").join(name)).unwrap();
            symlink(base.join("old").join(name), workspace.join(name)).unwrap();
            roots.push((name.to_string(), workspace.join(name)));
        }
        Moved {
            workspace: workspace.to_string_lossy().into_owned(),
            looping: base.join("runner/looping-agents"),
            _tmp: tmp,
            base,
            roots,
        }
    }

    /// A linked worktree of `<workspace>/schemas` at `<allocation>/<repo>`,
    /// linked from both ends as `git worktree add` links it.
    fn linked_worktree(workspace: &Path, dir: PathBuf) -> PathBuf {
        let allocation = dir.parent().unwrap().file_name().unwrap();
        let admin = workspace.join("schemas/.git/worktrees").join(allocation);
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let line = |path: &Path| format!("{}\n", path.display());
        std::fs::write(dir.join(".git"), format!("gitdir: {}", line(&admin))).unwrap();
        std::fs::write(admin.join("gitdir"), line(&dir.join(".git"))).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        dir
    }

    impl Moved {
        fn worktree(&self, dir: PathBuf) -> PathBuf {
            linked_worktree(Path::new(&self.workspace), dir)
        }

        /// What the fence says of `dir` as a spawn's own directory, and as an
        /// `--add-dir` sibling.
        fn scope(&self, dir: &Path) -> [Option<&'static str>; 2] {
            let (dir, ws) = (dir.to_string_lossy(), Some(self.workspace.as_str()));
            let roots = || self.roots.clone();
            [
                trust_scope_for(&dir, ws, roots, &self.looping),
                add_dir_scope_for(&dir, ws, roots, &self.looping),
            ]
        }
    }

    #[test]
    fn a_worktree_whose_root_leads_out_of_the_workspace_is_in_scope() {
        let b = a_box_whose_checkouts_moved();
        let tree = b.worktree(b.base.join("old/qontinui-worktrees/a1/schemas"));
        for spelled in [
            tree.clone(),
            tree.join("src"),
            Path::new(&b.workspace).join("qontinui-worktrees/a1/schemas"),
        ] {
            assert_eq!(
                b.scope(&spelled),
                [Some("agent-worktree"); 2],
                "{spelled:?}"
            );
        }
    }

    #[test]
    fn a_worktree_on_the_data_volume_is_in_scope_through_its_allocation_link() {
        let b = a_box_whose_checkouts_moved();
        let tree = b.worktree(b.base.join("data/agent-worktrees/a2/schemas"));
        assert_eq!(b.scope(&tree), [None; 2], "no root leads to it yet");
        symlink(
            b.base.join("data/agent-worktrees/a2"),
            b.base.join("old/agent-worktrees/a2"),
        )
        .unwrap();
        for spelled in [
            tree,
            Path::new(&b.workspace).join("agent-worktrees/a2/schemas"),
        ] {
            assert_eq!(
                b.scope(&spelled),
                [Some("agent-worktree"); 2],
                "{spelled:?}"
            );
        }
    }

    /// The fence widens to allocated worktrees and to nothing beside them.
    #[test]
    fn nothing_but_a_worktree_under_a_root_comes_into_scope() {
        let b = a_box_whose_checkouts_moved();
        let elsewhere = b.worktree(b.base.join("somewhere/schemas"));
        let clone = b.base.join("old/agent-worktrees/a3/clone");
        std::fs::create_dir_all(clone.join(".git")).unwrap();
        let plain = b.base.join("old/agent-worktrees/a3/notes");
        std::fs::create_dir_all(&plain).unwrap();
        for dir in [
            elsewhere,
            clone,
            plain,
            b.base.join("old/agent-worktrees/a3"),
            b.base.join("old/agent-worktrees"),
            b.base.join("old"),
            b.base.join("old/agent-worktrees/not-there"),
        ] {
            assert_eq!(b.scope(&dir), [None; 2], "{dir:?}");
        }
    }

    /// A `.git` file makes no worktree: git's link has to hold from both ends,
    /// and the file has to be the directory's own.
    #[test]
    fn a_directory_with_only_a_git_line_stays_out() {
        let b = a_box_whose_checkouts_moved();
        let tree = b.worktree(b.base.join("old/agent-worktrees/a6/schemas"));
        assert_eq!(b.scope(&tree), [Some("agent-worktree"); 2]);
        let beside = |name: &str| {
            let dir = b.base.join("old/agent-worktrees/a6").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let invented = beside("invented");
        std::fs::write(invented.join(".git"), "gitdir: /nowhere/.git/worktrees/x\n").unwrap();
        let copied = beside("copied");
        std::fs::copy(tree.join(".git"), copied.join(".git")).unwrap();
        let borrowed = beside("borrowed");
        symlink(tree.join(".git"), borrowed.join(".git")).unwrap();
        let submodule = tree.join("sub");
        std::fs::create_dir_all(&submodule).unwrap();
        let module = Path::new(&b.workspace).join("schemas/.git/worktrees/a6/modules/sub");
        std::fs::create_dir_all(&module).unwrap();
        std::fs::write(
            submodule.join(".git"),
            format!("gitdir: {}\n", module.display()),
        )
        .unwrap();
        for dir in [invented, copied, borrowed, submodule] {
            assert_eq!(b.scope(&dir), [None; 2], "{dir:?}");
        }
    }

    /// The plain directories in a root that is itself a worktree have that
    /// root's key, so neither they nor the root come into scope. A tree
    /// beneath it does.
    #[test]
    fn a_root_that_is_itself_a_worktree_stays_out() {
        let mut b = a_box_whose_checkouts_moved();
        let root = b.worktree(b.base.join("named/trees"));
        b.roots.push(("named".to_string(), root.clone()));
        let tree = b.worktree(root.join("a7/schemas"));
        assert_eq!(b.scope(&tree), [Some("agent-worktree"); 2]);
        for dir in [root.clone(), root.join("src"), root.join("a7")] {
            assert_eq!(b.scope(&dir), [None; 2], "{dir:?}");
        }
    }

    /// The trust key is made of the resolved directory, so the fence judges
    /// that one too: what a tree only leads to stays out, and so does a
    /// directory that is not there.
    #[test]
    fn a_way_out_of_a_worktree_is_judged_where_it_leads() {
        let b = a_box_whose_checkouts_moved();
        let tree = b.worktree(b.base.join("old/agent-worktrees/a4/schemas"));
        assert_eq!(b.scope(&tree), [Some("agent-worktree"); 2]);
        let outside = b.base.join("home/somebody");
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, tree.join("link")).unwrap();
        for dir in [
            tree.join("link"),
            tree.join("../../../../home/somebody"),
            tree.join("not-there"),
        ] {
            assert_eq!(b.scope(&dir), [None; 2], "{dir:?}");
        }
    }

    /// The fences production calls read the worktree roots themselves, the one
    /// a variable names included. They read the workspace root too, from where
    /// this test binary lies or, if that is in no checkout, from the current
    /// directory, and the fixture sets neither: with the temp dir beneath that
    /// root, its rule answers first.
    #[test]
    fn the_production_fences_admit_an_allocated_worktree() {
        let amb = crate::test_env::isolated_ambient();
        std::env::remove_var("COORD_WORKTREE_ROOT");
        std::env::set_var("QONTINUI_WORKTREE_ROOT", amb.dir().join("named"));
        for allocation in [
            amb.root().join("agent-worktrees/a5"),
            amb.dir().join("named/a8"),
        ] {
            let tree = linked_worktree(&amb.root(), allocation.join("schemas"));
            let beside = allocation.join("notes");
            std::fs::create_dir_all(&beside).unwrap();
            let (tree, beside) = (tree.to_string_lossy(), beside.to_string_lossy());
            let inside = crate::mcp::shared::current_project_path()
                .is_some_and(|workspace| super::is_within(&tree, &workspace));
            let (of_tree, of_beside) = if inside {
                (Some("workspace-root"), Some("workspace-root"))
            } else {
                (Some("agent-worktree"), None)
            };
            let pinned = super::TrustArm::Pinned(None);
            assert_eq!(super::workspace_trust_scope(&tree, &pinned), of_tree);
            assert_eq!(super::add_dir_trust_scope(&tree, &pinned), of_tree);
            assert_eq!(super::workspace_trust_scope(&beside, &pinned), of_beside);
            // The mint for every known account asks no dial, so it stays where
            // it was.
            let later = super::TrustArm::AccountChosenLater;
            assert_eq!(super::workspace_trust_scope(&tree, &later), of_beside);
            assert_eq!(super::add_dir_trust_scope(&tree, &later), of_beside);
        }
    }
}

/// Coord finding `9089767f`: the runner's own looping-agent home dirs live
/// under the runner data dir, OUTSIDE the workspace root, and the scope fence
/// used to skip the trust gate for them silently.
#[cfg(test)]
mod looping_agent_home_scope_tests {
    use super::trust_scope_for;

    #[test]
    fn a_looping_agent_home_outside_the_workspace_is_in_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let la_root = tmp.path().join("runner").join("looping-agents");
        let home = la_root.join("merge-shepherd");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let ws = workspace.to_string_lossy().to_string();

        assert_eq!(
            trust_scope_for(&home.to_string_lossy(), Some(&ws), Vec::new, &la_root),
            Some("looping-agent-home")
        );
        // Even with no workspace root resolved at all.
        assert_eq!(
            trust_scope_for(&home.to_string_lossy(), None, Vec::new, &la_root),
            Some("looping-agent-home")
        );
        // The workspace itself keeps its own rule.
        assert_eq!(
            trust_scope_for(&ws, Some(&ws), Vec::new, &la_root),
            Some("workspace-root")
        );
    }

    #[test]
    fn a_runner_dir_sibling_of_the_looping_agent_root_stays_out_of_scope() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let runner = tmp.path().join("runner");
        let la_root = runner.join("looping-agents");
        let relay = runner.join("relay-chat").join("t1");
        let evil = runner.join("looping-agents-evil");
        for d in [&workspace, &la_root, &relay, &evil] {
            std::fs::create_dir_all(d).unwrap();
        }
        let ws = workspace.to_string_lossy().to_string();

        assert_eq!(
            trust_scope_for(&relay.to_string_lossy(), Some(&ws), Vec::new, &la_root),
            None
        );
        assert_eq!(
            trust_scope_for(&evil.to_string_lossy(), Some(&ws), Vec::new, &la_root),
            None
        );
        assert_eq!(
            trust_scope_for(&runner.to_string_lossy(), Some(&ws), Vec::new, &la_root),
            None
        );
        // The looping-agents root itself is not an agent home.
        assert_eq!(
            trust_scope_for(&la_root.to_string_lossy(), Some(&ws), Vec::new, &la_root),
            None
        );
    }
}

/// Plan `2026-10-21-graceful-runner-restart-detaches-holder-panes-instead-of-killing-them`,
/// Phase 2: the close mode, its one-shot slot, and `close_all(Handoff)`.
#[cfg(test)]
mod handoff_tests {
    use std::sync::{Arc, Mutex};

    use super::{CloseMode, HandoffSummary, PendingCloseMode, TerminalManager};
    use crate::terminal::session::tests::{make_test_session, FakeHolderIo};
    use crate::terminal::session::TerminalSession;

    fn pane(tm: &TerminalManager, io: Arc<FakeHolderIo>, id: &str) {
        let mut s: TerminalSession = make_test_session(Arc::new(Mutex::new(Vec::new())));
        s.set_id_for_test(id);
        s.set_io_for_test(io);
        tm.insert_for_test(id, Arc::new(s));
    }

    #[test]
    fn the_close_mode_is_handoff_only_when_the_body_asks_for_holders() {
        let body = |v: serde_json::Value| CloseMode::from_request_body(Some(&v));
        assert_eq!(
            body(serde_json::json!({"handoff": "holders"})),
            CloseMode::Handoff
        );
        assert_eq!(
            body(serde_json::json!({"handoff": "everything"})),
            CloseMode::Kill
        );
        assert_eq!(body(serde_json::json!({"handoff": true})), CloseMode::Kill);
        assert_eq!(body(serde_json::json!({"label": "main"})), CloseMode::Kill);
        assert_eq!(CloseMode::from_request_body(None), CloseMode::Kill);
    }

    /// D1: a REFUSED close (the guard dropped without `commit`) leaves no mode
    /// behind, so a later X click is a plain Kill; a committed one is taken
    /// exactly once.
    #[test]
    fn a_refused_close_leaves_no_mode_behind_and_a_taken_one_is_gone() {
        let slot = PendingCloseMode::default();
        assert_eq!(
            slot.take(),
            CloseMode::Kill,
            "nothing staged is a Kill (the X)"
        );

        {
            let _armed = slot.arm(CloseMode::Handoff);
            // window.close() failed → the handler returns with the guard
            // dropped and never committed.
        }
        assert_eq!(
            slot.take(),
            CloseMode::Kill,
            "a refused close must not leak its mode"
        );

        slot.arm(CloseMode::Handoff).commit();
        assert_eq!(
            slot.take(),
            CloseMode::Handoff,
            "the CloseRequested worker takes it"
        );
        assert_eq!(
            slot.take(),
            CloseMode::Kill,
            "one-shot: a later X never inherits it"
        );
    }

    /// D1/D4: `close_all(Handoff)` detaches the holder panes and kills the
    /// in-process one, and reports the counts; `close_all(Kill)` kills all.
    #[test]
    fn close_all_handoff_detaches_holders_and_kills_in_process_panes() {
        let tm = TerminalManager::new();
        let (a, b, local) = (
            Arc::new(FakeHolderIo::holder()),
            Arc::new(FakeHolderIo::holder()),
            Arc::new(FakeHolderIo::in_process()),
        );
        pane(&tm, a.clone(), "ho-a");
        pane(&tm, b.clone(), "ho-b");
        pane(&tm, local.clone(), "ho-local");
        let far = std::time::Instant::now() + std::time::Duration::from_secs(60);

        let summary = tm.close_all(far, CloseMode::Handoff).handoff;

        assert_eq!(
            summary,
            HandoffSummary {
                detached: 2,
                killed_in_process: 1,
                unconfirmed: 0,
                killed_unprotected: 0
            }
        );
        assert_eq!(
            summary.line(),
            "handoff: 2 detached, 1 killed (in-process), 0 unconfirmed"
        );
        assert_eq!(
            (a.kill_count(), b.kill_count()),
            (0, 0),
            "holder panes are not killed"
        );
        assert_eq!((a.release_count(), b.release_count()), (1, 1));
        assert_eq!(local.kill_count(), 1);
        assert_eq!(tm.count(), 0, "every session left the manager");

        let tm = TerminalManager::new();
        let holder = Arc::new(FakeHolderIo::holder());
        pane(&tm, holder.clone(), "kill-a");
        assert_eq!(
            tm.close_all(far, CloseMode::Kill).handoff,
            HandoffSummary::default()
        );
        assert_eq!(
            holder.kill_count(),
            1,
            "a plain shutdown still kills holder panes"
        );
    }

    /// Past the deadline, `Kill` falls back to kill-only for every pane, but
    /// `Handoff` still DETACHES a holder pane: killing it on a slow detach
    /// would defeat the restart. An in-process pane still gets kill-only.
    #[test]
    fn close_all_handoff_past_its_deadline_still_detaches_holder_panes() {
        let tm = TerminalManager::new();
        let (holder, local) = (
            Arc::new(FakeHolderIo::holder()),
            Arc::new(FakeHolderIo::in_process()),
        );
        pane(&tm, holder.clone(), "late-holder");
        pane(&tm, local.clone(), "late-local");
        let spent = std::time::Instant::now();

        let summary = tm.close_all(spent, CloseMode::Handoff).handoff;

        assert_eq!(summary.detached, 1);
        assert_eq!(summary.killed_in_process, 1);
        assert_eq!(holder.kill_count(), 0);
        assert_eq!(holder.release_count(), 1);
        assert_eq!(local.kill_count(), 1);
        assert_eq!(local.release_count(), 0, "kill-only: no release");
    }

    /// Review round 1, item 5: the late releases are capped. A holder pane
    /// reached after `deadline + HANDOFF_LATE_RELEASE_BUDGET` is neither
    /// released nor killed — abandoned to its holder, counted unconfirmed.
    #[test]
    fn close_all_handoff_abandons_holder_panes_past_the_late_release_budget() {
        let tm = TerminalManager::new();
        let holder = Arc::new(FakeHolderIo::holder());
        pane(&tm, holder.clone(), "very-late-holder");
        let long_gone = std::time::Instant::now()
            .checked_sub(super::HANDOFF_LATE_RELEASE_BUDGET + std::time::Duration::from_secs(1))
            .expect("the monotonic clock is past a few seconds");

        let summary = tm.close_all(long_gone, CloseMode::Handoff).handoff;

        assert_eq!(summary.unconfirmed, 1, "{summary:?}");
        assert_eq!(summary.detached, 0);
        assert_eq!((holder.kill_count(), holder.release_count()), (0, 0));
    }

    /// The REAL bound on the late tail: a release that starts just before the
    /// cap still runs for its floored budget (`KILL_FLOOR`), inside which the
    /// detach frame's own budget (`DETACH_FRAME_BUDGET`) is spent; the joins
    /// are clamped to zero past the deadline. All of it must fit inside the
    /// force-exit margin.
    #[test]
    fn handoff_late_release_budget_fits_inside_the_force_exit_margin() {
        let floor = crate::terminal::session::KILL_FLOOR;
        let detach = crate::terminal::daemon_pane_io::DETACH_FRAME_BUDGET;
        assert!(
            detach <= floor,
            "the detach frame is spent inside the release floor"
        );
        assert!(
            super::HANDOFF_LATE_RELEASE_BUDGET + floor < crate::shutdown_budget::FORCE_EXIT_MARGIN
        );
    }

    #[test]
    fn the_summary_line_names_unprotected_holders_only_when_there_are_any() {
        let s = HandoffSummary {
            detached: 1,
            killed_in_process: 0,
            unconfirmed: 2,
            killed_unprotected: 1,
        };
        assert_eq!(
            s.line(),
            "handoff: 1 detached, 0 killed (in-process), 2 unconfirmed, 1 killed (unprotected_cgroup)"
        );
    }
}

/// Phase 2's integration test, against the REAL `qontinui-pty-holder` and a
/// REAL `LocalPty`: two holder panes and one in-process pane, `close_all`
/// with `Handoff`, then the boot sweep's census over the same pane directory
/// and a fresh-consumer reattach of each live pane. Linux only (POSIX shell
/// children, `kill(pid, 0)` liveness), like `daemon_pane_io`'s `holder_e2e`.
///
/// What is real: the holder processes and their children, the detach the
/// handoff sends, the in-process PTY and its kill, `boot_sweep_with_pending`
/// (the census `holder_boot_sweep` runs), `plan_adoptions`, and
/// `DaemonPaneIo::attach_existing` (the attach `adopt_holder_pane` makes).
/// What is NOT: the `TerminalSession` around each pane is the unit fixture
/// (`make_test_session`, no Tauri `AppHandle`, so no reader/waiter thread),
/// and the re-adoption stops at the attach — `adopt_holder_pane`'s
/// `insert_with_io` needs a Tauri `AppHandle` to build a session.
#[cfg(all(test, target_os = "linux"))]
mod handoff_e2e {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use qontinui_pty_holder::pane::PaneId;
    use qontinui_pty_holder::sweep::SweepOutcome;

    use super::{CloseMode, TerminalManager};
    use crate::terminal::daemon_pane_io::DaemonPaneIo;
    use crate::terminal::pane_io::{LocalPty, PaneIo, ScrubbedCommand};
    use crate::terminal::session::tests::make_test_session;

    /// The holder cargo built into this target dir. Missing is a FAILURE that
    /// says how to build it, never a skip.
    fn holder() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let profile = exe.parent().and_then(Path::parent).unwrap();
        let p = profile.join("qontinui-pty-holder");
        assert!(
            p.is_file(),
            "{} is missing — build it first: `cargo build -p qontinui-pty-holder`",
            p.display()
        );
        p
    }

    fn sh(script: &str) -> ScrubbedCommand {
        let mut cmd = portable_pty::CommandBuilder::new("/bin/sh");
        cmd.args(["-c", script]);
        cmd.cwd("/tmp");
        ScrubbedCommand::seal(cmd)
    }

    fn alive(pid: u32) -> bool {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    fn until(bound: Duration, what: &str, f: impl Fn() -> bool) {
        let end = std::time::Instant::now() + bound;
        while !f() {
            assert!(
                std::time::Instant::now() < end,
                "{what} not within {bound:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn child_start(dir: &Path, id: &PaneId) -> (Option<u32>, Option<String>) {
        let rec =
            qontinui_pty_holder::lock::read_record(&qontinui_pty_holder::pane::lock_path(dir, id))
                .expect("the live holder's lock record");
        (rec.child_pid, rec.child_start)
    }

    #[test]
    fn pty_holder_handoff_close_all_leaves_holder_panes_adoptable_and_kills_local() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = PathBuf::from("/tmp").join(format!("ptyh-{}-{nanos:x}", std::process::id()));
        let ids = [
            PaneId::new("hand-a").unwrap(),
            PaneId::new("hand-b").unwrap(),
        ];
        let script = "while :; do sleep 1; done";

        let tm = TerminalManager::new();
        let mut before = Vec::new();
        for id in &ids {
            let pane = DaemonPaneIo::spawn(&holder(), &dir, id, &sh(script), 80, 24)
                .expect("holder spawn + attach");
            let child = pane.child_pid();
            assert!(alive(child));
            let start = child_start(&dir, id);
            assert_eq!(start.0, Some(child));
            assert!(
                start.1.is_some(),
                "the record carries the child's start token"
            );
            before.push((id.to_string(), child, start.1));
            let mut s = make_test_session(Arc::new(Mutex::new(Vec::new())));
            s.set_id_for_test(id.as_str());
            s.set_io_for_test(Arc::new(pane));
            // The production observation of the live holder's cgroup.
            s.set_protection_probe_for_test(crate::terminal::holder_census::holder_protection);
            tm.insert_for_test(id.as_str(), Arc::new(s));
        }
        let local = Arc::new(
            LocalPty::open("hand-local", 80, 24)
                .and_then(|o| o.spawn(sh(script)))
                .expect("local pty"),
        );
        let local_pid = local.pid().expect("local child pid");
        let mut s = make_test_session(Arc::new(Mutex::new(Vec::new())));
        s.set_id_for_test("hand-local");
        s.set_io_for_test(local.clone());
        tm.insert_for_test("hand-local", Arc::new(s));

        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let summary = tm.close_all(deadline, CloseMode::Handoff).handoff;
        // Detached either way; whether this box's holders sit in their own
        // scope (survivable) or the test's unit cgroup (killed by a unit stop)
        // is the box's spawn route, and both mean the detach landed.
        assert_eq!(
            summary.detached + summary.killed_unprotected,
            2,
            "{summary:?}"
        );
        assert_eq!(summary.killed_in_process, 1, "{summary:?}");
        assert_eq!(summary.unconfirmed, 0, "{summary:?}");

        // The in-process pane's child was killed (reaped here: the fixture has
        // no waiter thread to do it); the holder children run on.
        let (tx, rx) = std::sync::mpsc::channel();
        let waiting = local.clone();
        std::thread::spawn(move || {
            let _ = tx.send(waiting.wait());
        });
        // The code is the kill's; only that the wait settled matters here.
        let _killed_exit = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the killed LocalPty child exits");
        assert!(!alive(local_pid), "the LocalPty child is gone");
        for (_, child, _) in &before {
            assert!(alive(*child), "a handed-off child must keep running");
        }

        // The boot sweep's census, as the next runner runs it.
        let mut adoptions = Vec::new();
        let swept = qontinui_pty_holder::sweep::boot_sweep_with_pending(
            &dir,
            Duration::from_secs(5),
            &[],
            |entries, _dead| {
                for e in entries {
                    assert!(
                        matches!(e.outcome, SweepOutcome::Live { .. }),
                        "{}: {:?}",
                        e.pane_id,
                        e.outcome
                    );
                }
                adoptions =
                    crate::terminal::holder_boot_sweep::plan_adoptions(entries, &[], |_| None);
            },
        )
        .expect("sweep");
        drop(swept);
        let mut adopted: Vec<String> = adoptions.iter().map(|a| a.pane_id.clone()).collect();
        adopted.sort();
        assert_eq!(adopted, vec!["hand-a".to_string(), "hand-b".to_string()]);
        assert!(
            !adopted.iter().any(|a| a == "hand-local"),
            "the LocalPty pane has no holder to adopt"
        );

        // Reattach each as a fresh consumer, under the same terminal id: same
        // child pid, same start token.
        for (id, child, token) in &before {
            let pid = PaneId::new(id).unwrap();
            let pane = DaemonPaneIo::attach_existing(&dir, &pid, None, None)
                .expect("the adopting runner's attach");
            assert_eq!(pane.child_pid(), *child, "{id}: same child");
            assert_eq!(child_start(&dir, &pid).1, *token, "{id}: same child_start");
            // Clean up: end the child through its holder.
            pane.kill(Duration::from_secs(5)).unwrap();
            pane.release(Duration::from_secs(2)).unwrap();
            until(Duration::from_secs(10), "the adopted child to end", || {
                !alive(*child)
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
