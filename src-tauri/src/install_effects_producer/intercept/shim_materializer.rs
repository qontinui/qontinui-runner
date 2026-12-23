//! Shim-bin **materializer** — writes the per-terminal PATH-shim scripts into a
//! temp bin dir at terminal spawn, and computes the env-seam mutations the
//! terminal session applies just before the PTY child spawns.
//!
//! Per the Windows shadowing policy (plan §6): the npm-family tools (`npm`,
//! `npx`, `pnpm`, `yarn`) ship as `.cmd` on Windows, so the materializer writes
//! BOTH a `<name>.cmd` (shadows the real `.cmd` under PowerShell/cmd `PATHEXT`
//! order) AND an extensionless `<name>` script (Git Bash resolves the
//! extensionless file first). The `.exe`-shipped tools (`cargo`, `pip`, `pip3`)
//! cannot be shadowed by a `.cmd` (`.EXE` precedes `.CMD` in PATHEXT), so for
//! those three the materializer ALSO copies the compiled `qontinui-shim` stub
//! binary into the shim dir as `<name>.exe` (Phase 4 — [`copy_exe_stub`]), which
//! DOES win under PowerShell/cmd; if the stub is absent (dev builds) it falls
//! back to scripts-only with a debug log (fail-open), and under Git Bash the
//! extensionless shim still intercepts them. On Unix a single
//! extensionless shell script per tool suffices. The script payloads are
//! `include_str!`'d (precedent: `terminal/session.rs` shell-integration scripts)
//! and have their `@@…@@` placeholders substituted from the [`super::classify`]
//! verb tables — keeping the scripts and the Rust classifier on one source of
//! truth (seven tools: `npm`, `pnpm`, `yarn`, `npx`, `cargo`, `pip`, `pip3`).
//!
//! Master flag: nothing here runs unless `QONTINUI_INSTALL_INTERCEPT_ENABLED`
//! is set (the seam checks [`intercept_enabled`] first). When off, no shim dir
//! is created and the terminal env is byte-identical to today.

use std::path::{Path, PathBuf};

use qontinui_runner_lib::native_executable::{self, ExecutableFormat, NotExecutable};

use crate::capability_manifest::{CapabilityObservation, Rung};

use super::classify::{self, ShimTool};
use super::gate::InterceptMode;

/// Bash shim template (extensionless `npm` on Windows-Git-Bash + Unix).
const SHIM_BASH: &str = include_str!("../../../resources/intercept/shim.bash");
/// `.cmd` shim template (Windows cmd/PowerShell shadow).
#[cfg(any(target_os = "windows", test))]
const SHIM_CMD: &str = include_str!("../../../resources/intercept/shim.cmd");

/// Always-on session-restore IDENTITY shim template (bash / Git-Bash / Unix).
/// Wraps `claude`/`gemini` to append `--session-id $QONTINUI_PINNED_SESSION_ID`.
const IDENTITY_SHIM_BASH: &str = include_str!("../../../resources/intercept/identity_shim.bash");
/// Always-on identity shim template (`.cmd` Windows cmd/PowerShell shadow).
#[cfg(any(target_os = "windows", test))]
const IDENTITY_SHIM_CMD: &str = include_str!("../../../resources/intercept/identity_shim.cmd");

/// The always-on identity tool family (plan §3b). These shims are ALWAYS
/// materialized for every terminal regardless of the install-intercept master
/// flag, so the out-of-box session-restore guarantee never rides a default-dark
/// flag. `claude` is provider #1, `gemini` #2.
pub const IDENTITY_TOOLS: &[&str] = &["claude", "gemini"];

/// The one predicate every PATH walker (the bash/`.cmd` templates, the native
/// stub, the PTY PATH composer, the process census) uses to skip ANY qontinui
/// shim dir, not only its own. Defined in the lib crate beside the prefixes so
/// the native stub binary shares it.
pub use qontinui_runner_lib::intercept_core::shim_dir::is_qontinui_shim_dir;

/// Filename prefix for the CONTENT-ADDRESSED identity shim dir
/// (`qontinui-identity-<build-tag>`, see [`identity_build_tag`]). Distinct from
/// [`SHIM_DIR_PREFIX`] so the always-on identity family has its own lifecycle
/// (it is materialized even when install interception is off).
///
/// Historically this was `qontinui-identity-<terminal_id>` — one dir, 4 script
/// writes, 2 `qontinui-shim.exe` copies and a `qontinui-pr.exe` hardlink PER
/// TERMINAL SPAWN, with no cache of any kind. The bytes are not
/// terminal-specific ([`render_identity`] substitutes only `@@TOOL@@` and
/// `@@SHIM_DIR@@`; the terminal id rides env vars), so the dir is now shared
/// across every terminal of one runner build. The prefix is unchanged so
/// [`sweep_stale`] still reaps the legacy per-terminal dirs.
pub use qontinui_runner_lib::intercept_core::shim_dir::IDENTITY_DIR_PREFIX;

/// Completion marker written LAST inside a materialized identity dir. Its
/// presence means "this dir is complete and matches its build tag"; its absence
/// means a materialize was interrupted and must be redone. Also carries the
/// dir's liveness timestamp (see [`refresh_identity_liveness`]), and marks the
/// dir as a qontinui shim dir whatever its name ([`is_qontinui_shim_dir`]).
use qontinui_runner_lib::intercept_core::shim_dir::IDENTITY_MARKER;

/// How stale the identity dir's liveness marker may get before an in-use dir
/// re-touches it. Far below [`STALE_SHIM_MAX_AGE`], so a dir in continuous use
/// is never swept, while a burst of spawns costs ZERO writes.
const IDENTITY_TOUCH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Minimum spacing between orphan sweeps driven off the always-on identity
/// path. The sweep is a `read_dir` of the system temp dir — cheap, but not
/// something a 40-terminal restore should do 40 times.
const SWEEP_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// When the always-on identity path last swept orphans.
static LAST_SWEEP: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Serializes the (rare) materialization of the shared identity dir so a burst
/// of concurrent spawns writes it once rather than N times over each other.
static IDENTITY_MATERIALIZE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Env var carrying the per-PTY terminal id the identity shim echoes back when
/// it confirms a session (plan §3b). Always injected at spawn.
pub const TERMINAL_ID_ENV: &str = "QONTINUI_TERMINAL_ID";
/// Env var carrying the runner-pre-generated session UUID the identity shim
/// pins via `--session-id` (plan §3b "Determinism mechanism"). Always injected.
pub const PINNED_SESSION_ID_ENV: &str = "QONTINUI_PINNED_SESSION_ID";

/// The shim tools materialized per terminal. Phase 2 ships all seven
/// (`npm`, `pnpm`, `yarn`, `npx`, `cargo`, `pip`, `pip3`) — the single source of
/// truth is [`classify::SHIM_TOOLS`].
pub const SHIM_TOOLS: &[ShimTool] = classify::SHIM_TOOLS;

/// The master enable flag. Default OFF — interception ships dark. When unset,
/// the seam injects nothing and the shim dir is never created.
pub const ENABLE_FLAG: &str = "QONTINUI_INSTALL_INTERCEPT_ENABLED";
/// Env var carrying the bound runner API port the shim loops back to.
pub const PORT_ENV: &str = "QONTINUI_INSTALL_INTERCEPT_PORT";
/// Env var carrying the interception mode (`observe` in Phase 1/2, `gate` in
/// Phase 3).
pub const MODE_ENV: &str = "QONTINUI_INSTALL_INTERCEPT_MODE";

/// Filename prefix for a per-terminal shim dir (`qontinui-shim-<terminal_id>`).
pub use qontinui_runner_lib::intercept_core::shim_dir::SHIM_DIR_PREFIX;

/// Age beyond which an orphaned per-terminal shim dir is swept at materialize
/// time (plan §4 Phase 4 cleanup): 24h. A live terminal re-materializes per
/// spawn, so a dir older than this is from a session that never cleaned up.
pub const STALE_SHIM_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Cap on how many stale dirs a single sweep removes — keeps the best-effort GC
/// O(cap) so a pathological temp dir never stalls a terminal spawn.
const STALE_SWEEP_CAP: usize = 256;

/// Is interception enabled? Reads the master flag from the runner's OWN env
/// (the seam decision fn). Truthy = `1`/`true`/`yes` (case-insensitive).
pub fn intercept_enabled() -> bool {
    enabled_from(std::env::var(ENABLE_FLAG).ok().as_deref())
}

/// Pure form of [`intercept_enabled`] for tests.
pub fn enabled_from(val: Option<&str>) -> bool {
    matches!(
        val.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on")
    )
}

/// Resolve the interception MODE the terminals get from the runner's OWN env
/// (`QONTINUI_INSTALL_INTERCEPT_MODE`, plan §3 step 3). The runner process env
/// decides what every spawned terminal receives: default `observe` (Phase 1/2
/// posture — never blocks); `gate` enables Phase-3 gating. ANY other value
/// (typo, empty, absent) normalizes to `observe` — fail-open: a garbled mode
/// must never start blocking installs. The parse is [`InterceptMode::parse`].
pub fn resolve_mode() -> InterceptMode {
    mode_from(std::env::var(MODE_ENV).ok().as_deref())
}

/// Pure form of [`resolve_mode`] for tests. `None`/garbled ⇒ `Observe`.
pub fn mode_from(val: Option<&str>) -> InterceptMode {
    InterceptMode::parse(val.unwrap_or(""))
}

/// The mutations the terminal env-seam must apply to the PTY child command when
/// interception is on. Returned by [`prepare_for_terminal`] so the seam stays a
/// thin "apply these" step (and is unit-testable without a real PTY).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeamEnv {
    /// Absolute path of the per-terminal shim bin dir to PREPEND to `PATH`.
    pub shim_dir: PathBuf,
    /// The bound runner API port (`QONTINUI_INSTALL_INTERCEPT_PORT`).
    pub port: u16,
    /// The interception mode token the seam injects as
    /// `QONTINUI_INSTALL_INTERCEPT_MODE` — `observe` (Phase 1/2, never blocks)
    /// or `gate` (Phase 3). Resolved from the runner's OWN env via
    /// [`resolve_mode`] (plan §3 step 3); a garbled runner-env value fails open
    /// to `observe`.
    pub mode: String,
}

/// Render a shim script payload for `tool` by substituting the `@@…@@`
/// placeholders. `body` is one of the `include_str!`'d templates. Pure.
///
/// Substitution keys (single source = [`classify`]):
/// - `@@TOOL@@`          — the shadowed program name (`npm`, `npx`, `pip3`, …).
/// - `@@PM_WIRE_NAME@@`  — the wire `package_manager` string the pre-call sends
///   (`npx`→`npm`, `pip3`→`pip`), since the producer only `parse_token`s the
///   coord enum tokens.
/// - `@@SHIM_DIR@@`      — this shim's own bin dir (skipped in the real-tool scan).
/// - `@@INSTALL_VERBS@@` — the verb-table for the verb-table PMs; for the
///   special-cased tools (npx/pip) the template branches on `@@TOOL@@` instead.
/// - `@@LOCKSYNC_VERBS@@`— verbs that are lockfile-sync by name (`npm ci`,
///   `cargo update`) — never gated even with args (A6).
fn render(body: &str, tool: ShimTool, shim_dir: &Path) -> String {
    let verbs = classify::install_verbs(tool.wire_pm()).join(" ");
    let locksync = classify::lockfile_sync_verbs(tool.wire_pm()).join(" ");
    // `@@NEVER_GATE@@` is the tool-level Phase-3 carve-out (npx, plan §3 step 6):
    // a never-gate tool is never blocked even on an escalate. It rides into the
    // shim's LOCAL gate decision so the script checks its own tool property, not
    // only the server verdict.
    let never_gate = if tool.never_gate() { "1" } else { "0" };
    body.replace("@@TOOL@@", tool.program())
        .replace("@@PM_WIRE_NAME@@", tool.wire_pm().as_str())
        .replace("@@SHIM_DIR@@", &shim_dir.to_string_lossy())
        .replace("@@INSTALL_VERBS@@", &verbs)
        .replace("@@LOCKSYNC_VERBS@@", &locksync)
        .replace("@@NEVER_GATE@@", never_gate)
}

/// Test-only: render a shim template for `tool`/`shim_dir` (exposes the private
/// [`render`] to the bash-smoke test in the parent module, which materializes a
/// single runnable npm shim).
#[cfg(test)]
pub fn render_for_test(body: &str, tool: ShimTool, shim_dir: &Path) -> String {
    render(body, tool, shim_dir)
}

/// Materialize the Phase-1 shims for `terminal_id` into a fresh per-terminal bin
/// dir and return the [`SeamEnv`] the env-seam applies. `port` is the BOUND
/// runner API port (plan §6 — NOT the bootstrap default). `base_dir` is where
/// the per-terminal dir is created (the system temp dir in prod; a tempdir in
/// tests).
///
/// On any IO failure the whole thing returns `None` (fail-open: a shim we
/// couldn't write must not break the terminal — the seam just injects nothing).
pub fn materialize(
    base_dir: &Path,
    terminal_id: &str,
    port: u16,
    mode: InterceptMode,
) -> Option<SeamEnv> {
    // Best-effort: sweep stale per-terminal shim dirs left by sessions that
    // closed without cleanup (crash / kill) before we add ours. Capped + cheap.
    sweep_stale(base_dir, STALE_SHIM_MAX_AGE);

    let shim_dir = base_dir.join(format!("{SHIM_DIR_PREFIX}{terminal_id}"));
    if let Err(e) = std::fs::create_dir_all(&shim_dir) {
        tracing::warn!(error = %e, dir = %shim_dir.display(), "install-intercept: shim dir create failed — interception off for this terminal");
        return None;
    }

    for &tool in SHIM_TOOLS {
        if let Err(e) = write_shims_for(&shim_dir, tool) {
            tracing::warn!(error = %e, tool = tool.program(), "install-intercept: shim write failed — interception off for this terminal");
            return None;
        }
    }

    Some(SeamEnv {
        shim_dir,
        port,
        // The mode the seam injects as QONTINUI_INSTALL_INTERCEPT_MODE — the
        // runner-env-resolved `observe`/`gate` (plan §3 step 3). The shim's gate
        // branch reads THIS value to decide whether to honor an escalate.
        mode: mode.as_str().to_string(),
    })
}

/// Materialize the ALWAYS-ON session-restore identity shims into the
/// CONTENT-ADDRESSED shim dir for this runner build and return its absolute path
/// to PREPEND to the child `PATH` (plan §3b). Unlike [`materialize`], this is
/// NOT gated by the install-intercept master flag — the out-of-box
/// session-restore guarantee applies to every user with zero setup.
///
/// The identity shims (`claude`, `gemini`) append
/// `--session-id $QONTINUI_PINNED_SESSION_ID` to the real provider argv (the
/// runner pre-generates that id per terminal and injects it as env). On any IO
/// failure returns `None` (fail-open: a shim we couldn't write must never break
/// the terminal — the seam just doesn't prepend the identity dir).
///
/// SHARED, not per-terminal (Phase 6, B2). The rendered bytes contain no
/// terminal-specific data — [`render_identity`] substitutes only `@@TOOL@@` and
/// `@@SHIM_DIR@@`, and the terminal id rides `QONTINUI_TERMINAL_ID` /
/// `QONTINUI_PINNED_SESSION_ID` in the child env — so one dir per runner build
/// serves every terminal. After the first materialize a spawn costs a single
/// `stat`. The three things that made per-terminal dirs load-bearing are
/// handled explicitly: teardown no longer deletes it ([`cleanup`]), the orphan
/// reaper now actually runs ([`maybe_sweep_stale`]), and staleness across a
/// runner update is an explicit check ([`identity_build_tag`]).
/// The BASENAME of this runner build's identity-shim directory — the ONE
/// definition of the `prefix + build tag` rule.
///
/// Every producer of that name goes through here or through [`identity_dir`]:
/// [`materialize_identity`], [`identity_dir_if_materialized`],
/// [`touch_identity_liveness`] and [`sweep_stale`]'s own-dir exclusion. The
/// claim used to be made in [`identity_dir`]'s doc while `touch_identity_liveness`
/// and `sweep_stale` each hand-rolled the same `format!` two hundred lines
/// apart — a stated invariant that was already false in its own file, which is
/// the exact second-copy hazard the config report exists to expose.
///
/// It is not cosmetic. If the prefix rule moved and the liveness toucher kept
/// the old spelling, it would silently stop refreshing the marker of the dir
/// every live pane has PATH-prepended, and [`sweep_stale`] would reap it out
/// from under them after [`STALE_SHIM_MAX_AGE`]; if the exclusion in
/// `sweep_stale` kept the old spelling, the sweep would reap this build's own
/// dir immediately.
fn identity_dir_name() -> String {
    format!("{IDENTITY_DIR_PREFIX}{}", identity_build_tag())
}

/// The identity-shim directory for THIS runner build — resolved, never
/// materialized. The name comes from [`identity_dir_name`], so nothing can
/// carry a second copy of the `prefix + build tag` rule.
pub fn identity_dir(base_dir: &Path) -> PathBuf {
    base_dir.join(identity_dir_name())
}

/// The identity-shim directory **iff it is already materialized for this
/// build** — a pure `stat` of the completion marker, with none of
/// [`materialize_identity`]'s effects: it writes no scripts, copies no exes,
/// does not refresh the liveness mtime, and never triggers the orphan sweep.
///
/// Exists for `config_report`'s G3 generation. G3 answers "what does a PTY
/// child spawned RIGHT NOW inherit?", and the single most consequential answer
/// is `PATH` — it decides which binary a child resolves, which is why an
/// operator asking "why does `cargo` in a runner pane hit the interception
/// shim?" must not be told the runner's own `PATH` is what a child gets. But
/// the seam that installs it MATERIALIZES, and a diagnostic that materializes
/// the thing it describes changes the answer by asking the question. So the
/// report asks this instead, and reports the prepend only when the spawn seam
/// would actually perform it — a `None` here is exactly the fail-open case
/// where the real seam prepends nothing either.
pub fn identity_dir_if_materialized(base_dir: &Path) -> Option<PathBuf> {
    let dir = identity_dir(base_dir);
    dir.join(IDENTITY_MARKER).is_file().then_some(dir)
}

pub fn materialize_identity(base_dir: &Path) -> Option<PathBuf> {
    let dir = identity_dir(base_dir);
    let marker = dir.join(IDENTITY_MARKER);

    // FAST PATH — a complete dir for THIS build already exists. No scripts, no
    // exe copies, no hardlink: a stat of the marker, plus one stat (and, when
    // the file is present, a 4-byte header read) of the delivered session CLI.
    // This is what every spawn after the first one costs.
    //
    // The orphan sweep runs AFTER this, never before it: liveness is refreshed
    // here, so sweeping first would let the very dir this call is about to
    // PATH-prepend be reaped in the same call — the "no new terminal for >24h,
    // then the operator opens one" case, where every live pane's PATH suddenly
    // names a directory being `remove_dir_all`'d. See [`maybe_sweep_stale`].
    if let Ok(md) = std::fs::metadata(&marker) {
        // The marker vouches for the scripts, not for `qontinui-pr`: its first
        // delivery may have failed on I/O, it may have appeared beside the
        // runner exe since, or the published copy may have been damaged since.
        // See [`reconcile_session_cli_if_due`].
        reconcile_session_cli_if_due(&dir);
        refresh_identity_liveness(&marker, &md);
        maybe_sweep_stale(base_dir);
        return Some(dir);
    }

    let _guard = IDENTITY_MATERIALIZE_LOCK.lock();
    // Re-check under the lock: a peer spawn may have just materialized it.
    if std::fs::metadata(&marker).is_ok() {
        return Some(dir);
    }

    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(
            error = %e,
            dir = %dir.display(),
            "session-restore: identity shim dir create failed — identity capture off for this terminal"
        );
        return None;
    }
    for &tool in IDENTITY_TOOLS {
        if let Err(e) = write_identity_shims_for(&dir, tool) {
            tracing::warn!(
                error = %e,
                tool,
                "session-restore: identity shim write failed — identity capture off for this terminal"
            );
            return None;
        }
    }
    // Also deliver the `qontinui-pr` session CLI (plan
    // qontinui-pr-credential-provisioning, Phase 2b) onto the same always-on
    // PATH dir. Best-effort, fail-open: an absent/uncopyable binary never
    // breaks the terminal — the identity dir still materializes.
    //
    // Its outcome deliberately does NOT gate the marker. A CLI that could not
    // be delivered now is retried by the fast path
    // ([`reconcile_session_cli_if_due`]). Leaving the dir unsealed instead
    // would make every later spawn pay this whole rewrite in a dir live panes
    // are executing from, and `identity_dir_if_materialized` would report "not
    // on PATH" for a dir the spawn seam does prepend.
    materialize_session_cli(&dir);

    // The marker goes LAST and is what makes the fast path safe: a crash
    // part-way through the writes above leaves no marker, so the next spawn
    // rewrites the dir rather than PATH-prepending a half-written one.
    if let Err(e) = std::fs::write(&marker, identity_build_tag().as_bytes()) {
        tracing::warn!(
            error = %e,
            dir = %dir.display(),
            "session-restore: identity marker write failed — the dir will be re-materialized next spawn"
        );
    }
    tracing::debug!(
        dir = %dir.display(),
        "session-restore: materialized the shared identity shim dir for this runner build"
    );
    // Q5(b): the orphan reaper used to be invoked ONLY from `materialize`, the
    // flag-gated install-intercept path — dark by default — so identity dirs
    // leaked forever. It now hangs off THIS always-on path (rate-limited), which
    // is the only one every terminal actually takes. Deliberately LAST: the dir
    // we just wrote must exist and be current before anything sweeps.
    maybe_sweep_stale(base_dir);
    Some(dir)
}

/// Re-touch THIS runner build's shared identity dir so the orphan sweeper can
/// see that it is in use, driven by the runner's liveness poll rather than by a
/// terminal spawn.
///
/// [`materialize_identity`] is the only other liveness source, and it only runs
/// when a NEW terminal spawns. On a long-lived automation box — 20 panes open,
/// no new pane opened for over [`STALE_SHIM_MAX_AGE`] — that made "in use" mean
/// "someone spawned recently", which is not the same thing at all: the dir every
/// live pane has PATH-prepended would age out and be reaped, and any `claude`
/// launched afterwards would resolve the real binary instead of the shim and
/// lose its `--session-id` pin, silently making that session unrestorable.
/// Called from the 45s poll whenever ANY terminal is alive, so "in use" is a
/// real signal. Costs one `stat` per tick and (at most) one marker write per
/// [`IDENTITY_TOUCH_INTERVAL`].
pub fn touch_identity_liveness(base_dir: &Path) {
    let marker = identity_dir(base_dir).join(IDENTITY_MARKER);
    if let Ok(md) = std::fs::metadata(&marker) {
        refresh_identity_liveness(&marker, &md);
    }
}

/// Content/version tag for the identity shim dir — the Q5(c) staleness check
/// that had NO equivalent before.
///
/// Nothing used to keep a materialized shim current across a runner update
/// except the accident that every single spawn re-rendered the scripts and
/// re-copied `qontinui-shim.exe` from `current_exe().parent()`. Caching removes
/// that accidental refresh, so staleness has to become explicit: the tag hashes
/// everything whose change would make a materialized dir wrong —
///
/// - the runner executable's path, size and mtime (a runner update changes at
///   least one, and it is the source of both copied binaries);
/// - the `qontinui-shim` stub's own size and mtime, and the `qontinui-pr`
///   session CLI's, since those are copied in verbatim;
/// - the shim TEMPLATE bodies and the tool list, so editing
///   `identity_shim.bash` invalidates every materialized dir.
///
/// A changed tag yields a different directory NAME, so the new dir is
/// materialized fresh and the old one is reaped by [`sweep_stale`] once nothing
/// has touched it for [`STALE_SHIM_MAX_AGE`] — no in-place overwrite of files a
/// live terminal may be executing. This is the hazard
/// [`materialize_persistent_identity`] still demonstrates: written once on an
/// operator click, no refresh path, stale `claude.exe` after every update.
fn identity_build_tag() -> &'static str {
    use std::hash::{Hash, Hasher};
    static TAG: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TAG.get_or_init(|| {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // Template + tool-set identity.
        IDENTITY_SHIM_BASH.hash(&mut h);
        #[cfg(target_os = "windows")]
        IDENTITY_SHIM_CMD.hash(&mut h);
        IDENTITY_TOOLS.hash(&mut h);
        SESSION_CLI_BIN.hash(&mut h);
        // Runner build identity + every binary copied into the dir.
        if let Ok(exe) = std::env::current_exe() {
            exe.to_string_lossy().hash(&mut h);
            hash_file_identity(&mut h, &exe);
            if let Some(parent) = exe.parent() {
                hash_file_identity(&mut h, &parent.join(SESSION_CLI_BIN));
            }
        }
        #[cfg(target_os = "windows")]
        if let Some(stub) = locate_stub_exe() {
            hash_file_identity(&mut h, &stub);
        }
        format!("{:016x}", h.finish())
    })
}

/// Fold a file's size + mtime into `h`. An unreadable/absent file contributes a
/// stable "absent" marker rather than being skipped, so the tag still changes
/// when a binary appears or disappears.
fn hash_file_identity(h: &mut impl std::hash::Hasher, path: &Path) {
    use std::hash::Hash;
    match std::fs::metadata(path) {
        Ok(md) => {
            md.len().hash(h);
            let nanos = md
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            nanos.hash(h);
        }
        Err(_) => u128::MAX.hash(h),
    }
}

/// Keep a shared identity dir out of the orphan sweeper's sights while it is in
/// use, WITHOUT refcounting terminals (Q5(a)): rewriting the marker bumps its
/// mtime, and [`sweep_stale`] ages a dir by the newest mtime it contains. Only
/// done once [`IDENTITY_TOUCH_INTERVAL`] has passed, so a burst of spawns
/// performs no writes at all.
fn refresh_identity_liveness(marker: &Path, md: &std::fs::Metadata) {
    let stale = md
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|age| age >= IDENTITY_TOUCH_INTERVAL)
        .unwrap_or(true);
    if stale {
        let _ = std::fs::write(marker, identity_build_tag().as_bytes());
    }
}

/// Rate-limited [`sweep_stale`] for the always-on identity path.
fn maybe_sweep_stale(base_dir: &Path) {
    let due = match LAST_SWEEP.lock() {
        Ok(mut last) => {
            let due = last.is_none_or(|t| t.elapsed() >= SWEEP_MIN_INTERVAL);
            if due {
                *last = Some(std::time::Instant::now());
            }
            due
        }
        Err(_) => false,
    };
    if due {
        sweep_stale(base_dir, STALE_SHIM_MAX_AGE);
    }
}

/// The session-CLI binary filename [`materialize_session_cli`] delivers.
/// Named `qontinui-pr` (NOT `qontinui`): this dir is PATH-prepended in every
/// runner terminal, so a `qontinui` bin would shadow the Python qontinui
/// library's `qontinui` console script.
pub const SESSION_CLI_BIN: &str = if cfg!(windows) {
    "qontinui-pr.exe"
} else {
    "qontinui-pr"
};

/// One-shot latch: warn that the session CLI has no deliverable source (absent,
/// or refused as not a runnable executable) ONCE per process, not once per
/// terminal spawn. It bounds the log volume only. The file at the source path
/// can change under a running runner (the 0-byte incident was exactly that),
/// so every attempt still re-checks it.
static SESSION_CLI_UNDELIVERED_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Minimum spacing, per identity dir, between two FAST-PATH attempts to put a
/// runnable `qontinui-pr` into a sealed dir that lacks one. The slow path always
/// attempts. This bounds what a persistent failure costs a burst of spawns: a
/// full volume, an obstruction at the CLI's path, or a source that is simply
/// not there each cost at most one source check and one link-or-copy per
/// interval per dir.
const SESSION_CLI_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// When each identity dir last had a fast-path delivery attempt. Keyed by dir,
/// so one dir's attempt never defers another's (and tests, each with its own
/// tempdir, cannot starve each other). A runner has one identity dir per build,
/// so this stays tiny; past [`SESSION_CLI_RETRY_CAP`] entries the ones at least
/// [`SESSION_CLI_RETRY_INTERVAL`] old are dropped.
static SESSION_CLI_RETRIES: std::sync::Mutex<Vec<(PathBuf, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

/// Size past which [`SESSION_CLI_RETRIES`] drops expired entries.
const SESSION_CLI_RETRY_CAP: usize = 64;

/// Sequence for staging-file names: unique within the process, and the pid in
/// the name makes them unique across runner processes sharing a dir.
static SESSION_CLI_STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Outcome of one attempt to put the `qontinui-pr` session CLI into an identity
/// dir. Returned, not only logged, so each arm is pinned by a test.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionCliDelivery {
    /// A validated native executable is in the dir: placed now, or already
    /// there.
    Delivered,
    /// No binary beside the runner exe. `qontinui-pr` is then absent from this
    /// dir: the command is not found, or PATH falls through to a real one.
    SourceMissing,
    /// Something is beside the runner exe but it is not a runnable native
    /// executable, so it is NOT published. Publishing the 0-byte build
    /// placeholder is what made `qontinui-pr create` exit 0 having opened no PR.
    SourceRefused(NotExecutable),
    /// The source was sound but the copy staged from it was not (cut short:
    /// a full volume, a racing writer), so the staged copy was discarded
    /// without replacing anything.
    DestRefused(NotExecutable),
    /// An I/O error: the hard link and the copy both failed, or the staged
    /// copy could not be renamed into place. What was already published is
    /// left as it was, unless it was definitely not runnable.
    Failed(String),
}

/// Deliver the built `qontinui-pr` session CLI — it sits next to the runner exe
/// at runtime: bundled installs carry it as a Tauri `externalBin` sidecar
/// (`tauri.conf.json` + `scripts/bundle-profile-sidecar.mjs`, same mechanism as
/// `qontinui_profile`), and dev/supervisor builds have it in the cargo target
/// dir — into the identity dir so `qontinui-pr create` is on every session's
/// PATH. Best-effort, fail-open: no failure ever breaks the terminal, and none
/// panics.
///
/// What it will NOT do is publish something that is not a runnable native
/// executable. A 0-byte `qontinui-pr.exe` on PATH is worse than none: Git Bash
/// runs a non-PE file as a shell script, so `qontinui-pr create` exits 0,
/// prints nothing and opens no PR, and every caller reading the exit code
/// believes a PR exists (plan
/// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`).
/// An absent CLI is the honest state — the command is not found. An absent or
/// refused binary warns once per process (not per terminal), naming why.
///
/// Every outcome is also RECORDED as the capability manifest's `session_cli`
/// row ([`session_cli_delivery_observation`]), so a running instance reports
/// what delivery actually did rather than only what a log line said.
fn materialize_session_cli(dir: &Path) -> SessionCliDelivery {
    remove_stale_session_cli_stages(dir, std::process::id(), unix_now_secs());
    let exe_dir = current_exe_dir();
    let src = exe_dir.as_deref().map(|d| d.join(SESSION_CLI_BIN));
    let outcome = deliver_session_cli(src.as_deref(), dir);
    crate::capability_manifest::record_observation(
        "session_cli",
        session_cli_delivery_observation(exe_dir.as_deref(), dir, &outcome, DEBUG_BUILD),
    );
    let src_shown = src.as_deref().map_or_else(
        || "<runner exe dir unresolvable>".to_string(),
        |p| p.display().to_string(),
    );
    match &outcome {
        SessionCliDelivery::Delivered => {}
        SessionCliDelivery::SourceMissing | SessionCliDelivery::SourceRefused(_) => {
            if SESSION_CLI_UNDELIVERED_WARNED
                .compare_exchange(
                    false,
                    true,
                    std::sync::atomic::Ordering::AcqRel,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
            {
                match &outcome {
                    SessionCliDelivery::SourceRefused(why) => tracing::warn!(
                        source = %src_shown,
                        reason = %why,
                        "session cli: refusing to put {SESSION_CLI_BIN} on PATH — it is not a \
                         runnable executable, and an empty or non-native one exits 0 having \
                         opened no PR (Git Bash runs it as an empty script). Left off PATH so \
                         `qontinui-pr` fails loudly instead; rebuild it with \
                         `cargo build --bin qontinui-pr` or reinstall the runner"
                    ),
                    _ => tracing::warn!(
                        source = %src_shown,
                        "session cli: {SESSION_CLI_BIN} not found next to the runner exe — \
                         `qontinui-pr create` unavailable in every terminal of this \
                         runner (dev build without the bin, or a bundle missing the \
                         externalBin sidecar)"
                    ),
                }
            }
        }
        SessionCliDelivery::DestRefused(why) => tracing::warn!(
            dir = %dir.display(),
            reason = %why,
            "session cli: the {SESSION_CLI_BIN} copy staged into the identity dir was not a \
             runnable executable and was discarded — a later spawn retries"
        ),
        SessionCliDelivery::Failed(detail) => tracing::warn!(
            dir = %dir.display(),
            detail = %detail,
            "session cli: failed to materialize {SESSION_CLI_BIN} into the identity dir — a \
             later spawn retries"
        ),
    }
    outcome
}

/// The delivery itself, with the source passed in so tests need no binary next
/// to the test executable. See [`materialize_session_cli`] for the contract.
///
/// It never deletes a runnable CLI and never exposes a partial one:
/// - a published copy that is already a runnable image is kept as it is
///   (`Delivered`, nothing written) — the dir's name already pins the source's
///   size and mtime ([`identity_build_tag`]);
/// - a published copy that is DEFINITELY not runnable ([`is_definite_refusal`])
///   comes off PATH first, whatever happens next: absent beats a CLI that exits
///   0 having done nothing. An UNREADABLE one (an I/O error, e.g. a sharing
///   violation) is not a verdict, so it is left for the rename to replace;
/// - the new copy is staged under a hidden name, checked, and only then
///   renamed over the published name, so a concurrent terminal sees the old
///   file or the complete new one, never a partial copy.
fn deliver_session_cli(src: Option<&Path>, dir: &Path) -> SessionCliDelivery {
    let format = ExecutableFormat::host();
    let dest = dir.join(SESSION_CLI_BIN);
    let published = native_executable::check(&dest, format);
    if published.is_ok() {
        return SessionCliDelivery::Delivered;
    }
    if matches!(&published, Err(why) if is_definite_refusal(why)) {
        // A directory at the path is a definite refusal too, but remove_file
        // cannot remove it; the rename below then fails and says so.
        let _ = std::fs::remove_file(&dest);
    }
    let Some(src) = src else {
        return SessionCliDelivery::SourceMissing;
    };
    match native_executable::check(src, format) {
        Ok(_) => {}
        Err(NotExecutable::Missing) => return SessionCliDelivery::SourceMissing,
        Err(why) => return SessionCliDelivery::SourceRefused(why),
    }
    let stage = dir.join(session_cli_stage_name(
        std::process::id(),
        unix_now_secs(),
        SESSION_CLI_STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_file(&stage);
    // Hardlink first (zero extra disk when temp shares the exe's volume); fall
    // back to a plain copy (temp on another volume, FS without links).
    if std::fs::hard_link(src, &stage).is_err() {
        if let Err(e) = std::fs::copy(src, &stage) {
            let _ = std::fs::remove_file(&stage);
            return SessionCliDelivery::Failed(format!(
                "copy {} -> {}: {e}",
                src.display(),
                stage.display()
            ));
        }
    }
    // Validate what actually landed, not only what was asked for: a copy cut
    // short (a full volume, a racing writer) must not become the published CLI.
    if let Err(why) = native_executable::check(&stage, format) {
        let _ = std::fs::remove_file(&stage);
        return SessionCliDelivery::DestRefused(why);
    }
    if let Err(e) = std::fs::rename(&stage, &dest) {
        let _ = std::fs::remove_file(&stage);
        return SessionCliDelivery::Failed(format!(
            "rename {} -> {}: {e}",
            stage.display(),
            dest.display()
        ));
    }
    SessionCliDelivery::Delivered
}

/// Seconds since the Unix epoch now; 0 if the clock reads before it.
fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The hidden name a delivery stages its copy under before renaming it into
/// place: `.{SESSION_CLI_BIN}.{pid}.{created_secs}.{seq}.tmp`. The ONE spelling
/// — the stale sweep ([`session_cli_stage_parts`]) parses exactly what this
/// writes. Pure.
///
/// The creation time is IN THE NAME because the file's own mtime cannot say
/// it: a stage is a hard link to the source (same inode, so the source's
/// mtime) or a copy (which keeps the source's last-write time), so a stage
/// made a second ago from a days-old binary reads as days old. Never
/// `set_modified` a stage instead — through a hard link that rewrites the
/// source's own mtime, an input to [`identity_build_tag`].
fn session_cli_stage_name(pid: u32, created_secs: u64, seq: u64) -> String {
    format!(".{SESSION_CLI_BIN}.{pid}.{created_secs}.{seq}.tmp")
}

/// `(pid, created_secs)` from a staging-file name [`session_cli_stage_name`]
/// wrote, or `None` when `name` is not one. Pure.
fn session_cli_stage_parts(name: &str) -> Option<(u32, u64)> {
    let rest = name
        .strip_prefix(&format!(".{SESSION_CLI_BIN}."))?
        .strip_suffix(".tmp")?;
    let mut fields = rest.split('.');
    let pid = fields.next()?.parse().ok()?;
    let created = fields.next()?.parse().ok()?;
    fields.next()?.parse::<u64>().ok()?;
    if fields.next().is_some() {
        return None;
    }
    Some((pid, created))
}

/// How old another process's staging copy must be before it counts as
/// abandoned. A live delivery links or copies and then renames within seconds,
/// so an older stage is a crashed delivery's. A younger one may belong to a
/// second live runner of the same build sharing the dir, and is left for it.
const SESSION_CLI_STAGE_ABANDONED_AFTER: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// Remove the staging copies a delivery in ANOTHER process abandoned in `dir` —
/// a runner that crashed between the link-or-copy and the rename leaves a
/// hidden `.qontinui-pr[.exe].<pid>.<created>.<n>.tmp` (up to ~24 MB) that
/// nothing else reaps until the whole dir is swept. Only a stage whose NAMED
/// creation time is at least [`SESSION_CLI_STAGE_ABANDONED_AFTER`] before
/// `now_secs` is removed (never its mtime: see [`session_cli_stage_name`]), so
/// a delivery another live runner of the same build (same exe, so same dir) is
/// running right now is never cut short. A stage named in the future (a clock
/// step) reads as fresh and stays. `own_pid`'s stages are left alone: they
/// belong to a delivery this process may be running.
///
/// Called by [`materialize_session_cli`], so on the slow path and on every
/// fast-path re-delivery, and always under [`IDENTITY_MATERIALIZE_LOCK`] —
/// which serialises this process's own deliveries. Errors are ignored: a file
/// another process holds open, or one whose age cannot be read, simply stays
/// for the next attempt.
fn remove_stale_session_cli_stages(dir: &Path, own_pid: u32, now_secs: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, created)) = name.to_str().and_then(session_cli_stage_parts) else {
            continue;
        };
        if pid == own_pid {
            continue;
        }
        if now_secs.saturating_sub(created) >= SESSION_CLI_STAGE_ABANDONED_AFTER.as_secs() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether a verdict is DEFINITE: the file is not a runnable image and reading
/// it again will not change that. `Missing` (nothing there) and `Unreadable`
/// (an I/O error, which may clear: a sharing violation, an AV scan) are not.
/// Only a definite refusal justifies deleting a published copy. Pure.
fn is_definite_refusal(why: &NotExecutable) -> bool {
    matches!(
        why,
        NotExecutable::NotAFile
            | NotExecutable::Empty
            | NotExecutable::WrongFormat { .. }
            | NotExecutable::NoExecutePermission
    )
}

/// Whether the published CLI's verdict calls for a delivery attempt: it is
/// absent, or definitely not runnable. A runnable copy does not, and neither
/// does an unreadable one — deleting a working CLI on an I/O error would be the
/// worse failure. Pure.
fn session_cli_needs_delivery(published: &Result<u64, NotExecutable>) -> bool {
    match published {
        Ok(_) => false,
        Err(NotExecutable::Missing) => true,
        Err(why) => is_definite_refusal(why),
    }
}

/// Keep a runnable `qontinui-pr` in a SEALED identity dir for the life of the
/// build, not only at the moment the dir was written. Called from
/// [`materialize_identity`]'s fast path on every spawn.
///
/// The marker does not wait for the CLI, so this is where three cases get
/// handled: a CLI whose first delivery failed on I/O is retried; one that
/// appears beside the runner exe after the dir was sealed (a
/// `cargo build --bin qontinui-pr` while the runner runs) is delivered; and a
/// published copy damaged after delivery (an in-place truncation through a
/// hard link shared with the source, AV or tamper damage) is repaired.
///
/// Cost: one stat, plus a 4-byte header read when the file is present. A dir
/// that needs delivery also pays at most one attempt per
/// [`SESSION_CLI_RETRY_INTERVAL`].
fn reconcile_session_cli_if_due(dir: &Path) -> Option<SessionCliDelivery> {
    reconcile_session_cli_at(dir, std::time::Instant::now(), materialize_session_cli)
}

/// [`reconcile_session_cli_if_due`] with the clock and the delivery injected,
/// so tests drive it with their own source and time.
fn reconcile_session_cli_at(
    dir: &Path,
    now: std::time::Instant,
    deliver: impl FnOnce(&Path) -> SessionCliDelivery,
) -> Option<SessionCliDelivery> {
    let dest = dir.join(SESSION_CLI_BIN);
    let needs =
        || session_cli_needs_delivery(&native_executable::check(&dest, ExecutableFormat::host()));
    if !needs() || !session_cli_retry_due(dir, now) {
        return None;
    }
    let _guard = IDENTITY_MATERIALIZE_LOCK.lock();
    // Re-check under the lock: a peer spawn may have just delivered it.
    if !needs() {
        return None;
    }
    Some(deliver(dir))
}

/// Whether `dir` may have a fast-path delivery attempt at `now`, recording the
/// attempt when it may. See [`SESSION_CLI_RETRY_INTERVAL`].
fn session_cli_retry_due(dir: &Path, now: std::time::Instant) -> bool {
    let mut attempts = SESSION_CLI_RETRIES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let expired =
        |at: &std::time::Instant| now.saturating_duration_since(*at) >= SESSION_CLI_RETRY_INTERVAL;
    if let Some(entry) = attempts.iter_mut().find(|(d, _)| d == dir) {
        if !expired(&entry.1) {
            return false;
        }
        entry.1 = now;
        return true;
    }
    if attempts.len() >= SESSION_CLI_RETRY_CAP {
        attempts.retain(|(_, at)| !expired(at));
    }
    attempts.push((dir.to_path_buf(), now));
    true
}

// ---------------------------------------------------------------------------
// The capability manifest's `session_cli` row (plan
// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`,
// Phase 1d). Delivery used to fail SILENTLY — a 0-byte placeholder published
// as the CLI — so which placement answered, and what was refused, is a value.
// ---------------------------------------------------------------------------

/// Whether THIS process is a debug build. Dev and supervisor builds are debug;
/// the installers ship release builds. Read by [`session_cli_placement`], and
/// injected there so tests can drive both arms.
const DEBUG_BUILD: bool = cfg!(debug_assertions);

/// The directory the running exe sits in — where the `qontinui-pr` source is.
fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// True when `dir` is a cargo PROFILE dir (`<target>/debug`, `<target>/release`,
/// `<target>/<triple>/<profile>`): cargo always creates both `deps/` and
/// `.fingerprint/` there, and an installer's app dir has neither. Requiring
/// BOTH keeps an app dir that merely ships a `deps` folder from reading as a
/// dev build.
fn is_cargo_profile_dir(dir: &Path) -> bool {
    dir.join("deps").is_dir() && dir.join(".fingerprint").is_dir()
}

/// Which rung a runnable CLI beside an exe in `exe_dir` answers on, plus a
/// sentence saying why.
///
/// - The exe dir or an ANCESTOR is a cargo profile dir →
///   [`Rung::ExeRelativeCheckout`]: a dev build, and the CLI is a cargo
///   artifact of the checkout the exe was built in. The ancestor walk is what
///   covers a supervisor-started temp runner, whose exe is copied into
///   `<profile>/runners/<pool>/` — a dir with no `deps/` of its own that is
///   still a checkout's target dir — and a release build under
///   `target/release`.
/// - Otherwise, a DEBUG build (`debug_build`, i.e. [`DEBUG_BUILD`] outside
///   tests) → [`Rung::ExeRelativeCheckout`] as well. The markers exist only
///   where cargo wrote the default target dir, so a supervisor-deployed or
///   last-known-good copy on a box whose cargo target dir lives elsewhere has
///   none — yet it is a dev build, and telling it that its "installed bundle is
///   missing its externalBin sidecar" would send the reader to the wrong fix.
///   Installers ship release builds, so a debug build is never an installed one.
/// - Otherwise → [`Rung::BundleResource`]: an installed build, and the CLI is
///   the installer's `bundle.externalBin` sidecar placed beside the exe.
///
/// Read-only: two `is_dir` stats per ancestor.
fn session_cli_placement(exe_dir: &Path, debug_build: bool) -> (Rung, String) {
    if let Some(profile) = exe_dir.ancestors().find(|d| is_cargo_profile_dir(d)) {
        return (
            Rung::ExeRelativeCheckout,
            format!(
                "the runner exe runs from a cargo target dir (profile dir {}) — a dev \
                 build, so the CLI is that checkout's cargo artifact",
                profile.display()
            ),
        );
    }
    if debug_build {
        return (
            Rung::ExeRelativeCheckout,
            "the runner exe is a debug build running outside any cargo target dir (a \
             supervisor-deployed or last-known-good copy) — installers ship release \
             builds, so this is a dev build and the CLI beside it a dev-built artifact"
                .to_string(),
        );
    }
    (
        Rung::BundleResource,
        "the runner exe is a release build running from no cargo target dir — an \
         installed build, so the CLI is the installer's `bundle.externalBin` sidecar"
            .to_string(),
    )
}

/// The `session_cli` observation for the CLI source `src` beside an exe in
/// `exe_dir`, given the executable check's `verdict` on it. The one mapping the
/// probe ([`session_cli_observation_in`]) and the delivery recording
/// ([`session_cli_delivery_observation`]) share, so the two cannot disagree
/// about what a verdict means.
///
/// - runnable → the placement's rung, `resolved_path` = the source;
/// - absent → [`Rung::Unresolved`], nothing `rejected` (an absent CLI is the
///   honest state: command-not-found);
/// - present but refused → [`Rung::Unresolved`], `rejected` naming the path and
///   the [`NotExecutable`] reason (the 0-byte placeholder class).
fn session_cli_source_observation(
    exe_dir: &Path,
    src: &Path,
    verdict: Result<u64, NotExecutable>,
    debug_build: bool,
) -> CapabilityObservation {
    let (rung, placement) = session_cli_placement(exe_dir, debug_build);
    match verdict {
        Ok(len) => CapabilityObservation::new(rung)
            .with_resolved_path(src.display().to_string())
            .with_detail(format!(
                "runnable: {len} bytes, {}; {placement}",
                ExecutableFormat::host()
            )),
        Err(NotExecutable::Missing) => {
            let remedy = if rung == Rung::ExeRelativeCheckout {
                "build it with `cargo build --bin qontinui-pr` so it sits beside the runner exe"
            } else {
                "the installed bundle is missing its `bundle.externalBin` sidecar — reinstall"
            };
            CapabilityObservation::new(Rung::Unresolved)
                .with_detail(placement)
                .with_note(format!(
                    "no {SESSION_CLI_BIN} beside the runner exe (looked at {}): delivery has \
                     nothing to put on a terminal's PATH, so `qontinui-pr` fails loudly as \
                     command-not-found — the honest state, not a silent success. To \
                     deliver it, {remedy}.",
                    src.display()
                ))
        }
        Err(why) => CapabilityObservation::new(Rung::Unresolved)
            .with_rejected(format!("{}: {why}", src.display()))
            .with_detail(placement)
            .with_note(format!(
                "REFUSED: a file is beside the runner exe but it is not a runnable native \
                 executable, so it is never published onto a terminal's PATH — under Git \
                 Bash an empty or non-native `qontinui-pr` runs as a shell script and exits \
                 0 having opened no PR. Nothing is delivered until a real \
                 {SESSION_CLI_BIN} replaces it."
            )),
    }
}

/// The sentence every "not on PATH yet" reading ends with — the fast path's
/// re-delivery cadence ([`reconcile_session_cli_if_due`]).
fn session_cli_retry_sentence() -> String {
    format!(
        "a later terminal spawn retries (at most once every {}s per identity dir)",
        SESSION_CLI_RETRY_INTERVAL.as_secs()
    )
}

/// The `session_cli` row when this build's identity dir EXISTS: decided by the
/// PUBLISHED copy in it — the file a terminal's `qontinui-pr` resolves to —
/// with the source's state carried alongside.
///
/// Source and published copy can disagree BY DESIGN ([`deliver_session_cli`]
/// keeps a runnable published copy as it is, and the fast path re-delivers at
/// most once per [`SESSION_CLI_RETRY_INTERVAL`]):
/// - runnable copy, source gone or refused → the placement's rung: terminals
///   still run a working CLI, and the refused source is named in `rejected`;
/// - no copy, runnable source → [`Rung::Unresolved`]: PATH lacks it until a
///   later spawn re-delivers;
/// - no copy, no deliverable source → the source's own verdict;
/// - a copy that is definitely not runnable → [`Rung::Unresolved`], naming it;
/// - a copy that cannot be READ (an I/O error) → [`Rung::Unknown`]: whether a
///   terminal can run it is not known to this probe, and delivery never deletes
///   such a copy either.
///
/// Read-only: two stats and at most two 4-byte header reads.
fn session_cli_published_observation(
    exe_dir: &Path,
    src: &Path,
    source: Result<u64, NotExecutable>,
    published: &Path,
    debug_build: bool,
) -> CapabilityObservation {
    let (rung, placement) = session_cli_placement(exe_dir, debug_build);
    let retry = session_cli_retry_sentence();
    let source_state = match &source {
        Ok(len) => format!("source {} runnable ({len} bytes)", src.display()),
        Err(NotExecutable::Missing) => format!("no source at {}", src.display()),
        Err(why) => format!("source {} refused: {why}", src.display()),
    };
    let refused_source = match &source {
        Ok(_) | Err(NotExecutable::Missing) => None,
        Err(why) => Some(format!("{}: {why}", src.display())),
    };
    let detail = |head: String| format!("{head}; {source_state}; {placement}");
    match native_executable::check(published, ExecutableFormat::host()) {
        Ok(len) => {
            let mut obs = CapabilityObservation::new(rung)
                .with_resolved_path(published.display().to_string())
                .with_detail(detail(format!(
                    "published on PATH: runnable, {len} bytes, {}",
                    ExecutableFormat::host()
                )));
            if source.is_err() {
                obs = obs.with_note(format!(
                    "the source beside the runner exe is no longer deliverable ({source_state}), \
                     but the runnable copy already on PATH is KEPT, so this build's terminals \
                     still run a working `qontinui-pr`"
                ));
            }
            if let Some(refused) = refused_source {
                obs = obs.with_rejected(refused);
            }
            obs
        }
        Err(NotExecutable::Missing) if source.is_ok() => {
            CapabilityObservation::new(Rung::Unresolved)
                .with_detail(detail(format!(
                    "no copy published at {}",
                    published.display()
                )))
                .with_note(format!(
                    "no `qontinui-pr` on this build's terminal PATH right now, although the \
                     source is runnable (its delivery has not landed, or failed): {retry}, \
                     re-delivering it"
                ))
        }
        Err(NotExecutable::Missing) => {
            let obs = session_cli_source_observation(exe_dir, src, source, debug_build);
            obs.with_detail(detail(format!(
                "no copy published at {}",
                published.display()
            )))
        }
        Err(NotExecutable::Unreadable(e)) => CapabilityObservation::new(Rung::Unknown)
            .with_detail(detail(format!(
                "published copy {} unreadable: {e}",
                published.display()
            )))
            .with_note(
                "not observed: the copy on PATH exists but could not be read here — an I/O \
                 error, not a verdict, so whether a terminal can run it is unknown to \
                 `shim_materializer::session_cli_observation` (delivery never deletes an \
                 unreadable copy either)"
                    .to_string(),
            ),
        Err(why) => {
            let mut rejected = format!("{}: {why}", published.display());
            if let Some(refused) = refused_source {
                rejected.push_str(&format!(" | {refused}"));
            }
            let next = if source.is_ok() {
                format!("{retry}, removing it and re-delivering from the runnable source")
            } else {
                "a later spawn removes it, and with no deliverable source `qontinui-pr` then \
                 fails loudly as command-not-found"
                    .to_string()
            };
            CapabilityObservation::new(Rung::Unresolved)
                .with_rejected(rejected)
                .with_detail(detail("published copy not runnable".to_string()))
                .with_note(format!(
                    "the copy on PATH is not a runnable executable — under Git Bash it would \
                     exit 0 having opened no PR; {next}"
                ))
        }
    }
}

/// The `session_cli` row, READ-ONLY, from injected inputs so tests never read
/// the real temp dir or the real exe dir:
/// - `published_dir` — this build's identity dir iff it is materialized. When
///   it is, the row describes the copy a terminal actually runs
///   ([`session_cli_published_observation`]).
/// - Otherwise no terminal has anything on PATH from this build yet, and the
///   row is the SOURCE beside the exe: what the next spawn would deliver.
///
/// Nothing is written either way: stats and at most 4-byte header reads, the
/// very [`native_executable::check`] delivery applies.
fn session_cli_row(
    published_dir: Option<&Path>,
    exe_dir: Option<&Path>,
    debug_build: bool,
) -> CapabilityObservation {
    let Some(exe_dir) = exe_dir else {
        return exe_dir_unresolvable_observation();
    };
    let src = exe_dir.join(SESSION_CLI_BIN);
    let source = native_executable::check(&src, ExecutableFormat::host());
    match published_dir {
        Some(dir) => session_cli_published_observation(
            exe_dir,
            &src,
            source,
            &dir.join(SESSION_CLI_BIN),
            debug_build,
        ),
        None => {
            let obs = session_cli_source_observation(exe_dir, &src, source, debug_build);
            let detail = obs.detail.clone().unwrap_or_default();
            obs.with_detail(format!(
                "{detail}; no identity dir is materialized for this build yet, so this is \
                 what the next terminal spawn would deliver"
            ))
        }
    }
}

/// The capability manifest's `session_cli` row for THIS process — what
/// [`crate::capability_manifest::ManifestInputs::observed_here`] reports, and
/// what `/health`'s `prCredential` hint consults before recommending
/// `qontinui-pr create`. Never materializes the identity dir it describes.
///
/// The identity dir is looked up with [`identity_dir_if_materialized`] over
/// `std::env::temp_dir()` — the SAME base the terminal spawn seam
/// (`terminal::session`, `materialize_identity(&std::env::temp_dir())`) uses,
/// so the row names the file a terminal of this build actually runs.
///
/// One limit, on the COLD `--capability-manifest` door only: the dir's name is
/// [`identity_build_tag`], which each process computes once, from the source's
/// size and mtime at that moment. A cold process started after the source
/// changed computes a different tag than the running runner did, finds no dir,
/// and reports the source instead of the published copy. The running
/// instance's `GET /capability-manifest` and `/health` share its tag, so they
/// read the right dir.
pub fn session_cli_observation() -> CapabilityObservation {
    session_cli_row(
        identity_dir_if_materialized(&std::env::temp_dir()).as_deref(),
        current_exe_dir().as_deref(),
        DEBUG_BUILD,
    )
}

/// `current_exe()` has no parent: there is no source to deliver from, which is
/// a finding about the machine (delivery fails the same way), not about the
/// observer.
fn exe_dir_unresolvable_observation() -> CapabilityObservation {
    CapabilityObservation::new(Rung::Unresolved).with_note(format!(
        "the runner exe's directory could not be resolved (`std::env::current_exe()` \
         failed or has no parent), so there is no {SESSION_CLI_BIN} source to deliver"
    ))
}

/// What one delivery ACTUALLY did, as the `session_cli` row — recorded by
/// [`materialize_session_cli`] for every outcome, on the slow path and on each
/// fast-path re-delivery ([`reconcile_session_cli_if_due`]). The two source
/// verdicts map exactly as the probe maps them; the rest describe the
/// PUBLISHED copy, which only a recording can see.
///
/// - `Delivered` → the placement's rung, `resolved_path` = the published copy
///   on PATH (what answers `qontinui-pr` in a terminal). `Delivered` also
///   covers a runnable copy kept as it was, which says nothing about the
///   source today — the live probe reports that.
/// - `DestRefused` → `unresolved`, `rejected` naming the copy STAGED from the
///   source, which was discarded without replacing anything.
/// - `Failed` → `unresolved`: an I/O error, not a verdict, retried by a later
///   spawn at most once per [`SESSION_CLI_RETRY_INTERVAL`] per identity dir.
fn session_cli_delivery_observation(
    exe_dir: Option<&Path>,
    dir: &Path,
    outcome: &SessionCliDelivery,
    debug_build: bool,
) -> CapabilityObservation {
    let Some(exe_dir) = exe_dir else {
        return exe_dir_unresolvable_observation();
    };
    let src = exe_dir.join(SESSION_CLI_BIN);
    let dest = dir.join(SESSION_CLI_BIN);
    let (rung, placement) = session_cli_placement(exe_dir, debug_build);
    let retry = session_cli_retry_sentence();
    match outcome {
        // Re-reading the published copy gives the row a real length. Should it
        // have gone bad since, the row says so about THAT file.
        SessionCliDelivery::Delivered => {
            match native_executable::check(&dest, ExecutableFormat::host()) {
                Ok(len) => CapabilityObservation::new(rung)
                    .with_resolved_path(dest.display().to_string())
                    .with_detail(format!(
                        "published on PATH: runnable, {len} bytes, {}; {placement}",
                        ExecutableFormat::host()
                    )),
                Err(why) => CapabilityObservation::new(Rung::Unresolved)
                    .with_rejected(format!("{}: {why}", dest.display()))
                    .with_detail(placement)
                    .with_note(format!(
                        "the published copy was not a runnable executable when re-read \
                         after delivery; {retry}"
                    )),
            }
        }
        SessionCliDelivery::SourceMissing => {
            session_cli_source_observation(exe_dir, &src, Err(NotExecutable::Missing), debug_build)
        }
        SessionCliDelivery::SourceRefused(why) => {
            session_cli_source_observation(exe_dir, &src, Err(why.clone()), debug_build)
        }
        SessionCliDelivery::DestRefused(why) => CapabilityObservation::new(Rung::Unresolved)
            .with_rejected(format!(
                "copy of {} staged into {}: {why}",
                src.display(),
                dir.display()
            ))
            .with_detail(placement)
            .with_note(format!(
                "the source was sound, but the copy staged from it into the identity dir \
                 was not a runnable executable (cut short: a full volume, a racing \
                 writer) and was discarded without replacing anything; {retry}"
            )),
        SessionCliDelivery::Failed(detail) => CapabilityObservation::new(Rung::Unresolved)
            .with_detail(placement)
            .with_note(format!(
                "delivery failed ({detail}) — an I/O error, not a verdict: whatever was \
                 already published is left as it was, and {retry}"
            )),
    }
}

/// Render an identity shim template by substituting its `@@…@@` placeholders.
/// Pure. Keys: `@@TOOL@@` (provider program), `@@SHIM_DIR@@` (own dir, skipped
/// in the real-tool scan).
fn render_identity(body: &str, tool: &str, shim_dir: &Path) -> String {
    body.replace("@@TOOL@@", tool)
        .replace("@@SHIM_DIR@@", &shim_dir.to_string_lossy())
}

/// Test-only accessor for [`render_identity`].
#[cfg(test)]
pub fn render_identity_for_test(tool: &str, shim_dir: &Path) -> String {
    render_identity(IDENTITY_SHIM_BASH, tool, shim_dir)
}

/// [`render_identity_for_test`] over a template `body` other than the
/// compiled-in one — a mutated copy, for a mutation check that must not need a
/// rebuild (see `shim_test_support`).
#[cfg(test)]
pub fn render_identity_body_for_test(body: &str, tool: &str, shim_dir: &Path) -> String {
    render_identity(body, tool, shim_dir)
}

/// Write the platform-appropriate identity shim file(s) for `tool`
/// (`claude`/`gemini`) into `dir`. Mirrors [`write_shims_for`]: always an
/// extensionless script (Git Bash + Unix); on Windows ALSO a `.cmd` AND a copy
/// of the compiled `qontinui-shim` stub as `<tool>.exe` ([`copy_exe_stub`]).
///
/// The native `.exe` is the PRIMARY PowerShell/cmd surface (`.EXE` precedes
/// `.CMD` in `PATHEXT`, so when both exist the exe wins). The earlier
/// `.cmd`-only policy here was wrong twice over: (a) its premise —
/// "claude/gemini ship as `.cmd`/scripts, not `.exe`" — does not hold (claude
/// ships as a native `claude.exe` on some installs, which a `.cmd` cannot
/// shadow at all), and (b) batch shims are fundamentally unsafe for argument
/// passing: they are launched via cmd.exe, which cannot accept multi-line or
/// cmd-metachar arguments, so the `.cmd` shim broke EVERY runner pane `claude`
/// launch on 2026-07-03 (the shell-integration function passes a multi-line
/// `--append-system-prompt`; live failure: "The syntax of the command is
/// incorrect."). The `.cmd` is kept ONLY as a fail-open fallback: if the stub
/// copy fails (builds without the sidecar, dev setups) behavior degrades to
/// exactly today's `.cmd` path, logged at debug.
fn write_identity_shims_for(dir: &Path, tool: &str) -> std::io::Result<()> {
    let bash = render_identity(IDENTITY_SHIM_BASH, tool, dir);
    let extensionless = dir.join(tool);
    std::fs::write(&extensionless, bash.as_bytes())?;
    set_executable(&extensionless)?;

    #[cfg(target_os = "windows")]
    {
        let cmd_body = render_identity(IDENTITY_SHIM_CMD, tool, dir);
        std::fs::write(dir.join(format!("{tool}.cmd")), cmd_body.as_bytes())?;
        // The native exe stub (best-effort, fail-open): the stub detects the
        // identity tool from argv[0], so the one binary serves claude + gemini.
        copy_exe_stub(dir, tool);
    }

    Ok(())
}

/// Write the platform-appropriate shim file(s) for `tool` into `shim_dir`.
fn write_shims_for(shim_dir: &Path, tool: ShimTool) -> std::io::Result<()> {
    let name = tool.program();

    // Extensionless script (Git Bash + Unix). Always written. This is the
    // primary surface for ALL seven tools — agent terminals predominantly use
    // Git Bash, which resolves the extensionless file first for every tool
    // family (no PATHEXT), so it wins for cargo/pip just as for npm.
    let bash = render(SHIM_BASH, tool, shim_dir);
    let extensionless = shim_dir.join(name);
    std::fs::write(&extensionless, bash.as_bytes())?;
    set_executable(&extensionless)?;

    // Windows: also write `<name>.cmd` to shadow the real tool under PATHEXT for
    // cmd/PowerShell.
    //   * npm / npx / pnpm / yarn ship as `<name>.cmd` → a `.cmd` shim WINS
    //     (PATHEXT `.CMD` order, no `.exe` to outrank it).
    //   * cargo / pip / pip3 ship as `<name>.exe` → a `.cmd` CANNOT shadow a
    //     `.exe` (`.EXE` precedes `.CMD` in PATHEXT). For those three we ALSO
    //     materialize a compiled `<name>.exe` stub (Phase 4 — see
    //     [`copy_exe_stub`]) which DOES win under PowerShell/cmd. If the stub
    //     binary is unavailable (dev builds where `qontinui-shim` wasn't built),
    //     we fall back to scripts-only with a debug log — fail-open. The `.cmd`
    //     is still written for every tool (harmless + fail-open) so a cmd user
    //     who fronts the shim dir on a `.cmd`-only PATH still gets coverage.
    #[cfg(target_os = "windows")]
    {
        let cmd_body = render(SHIM_CMD, tool, shim_dir);
        std::fs::write(shim_dir.join(format!("{name}.cmd")), cmd_body.as_bytes())?;
        // cargo/pip/pip3 need the compiled `.exe` to win over the real `.exe`.
        if exe_shadow_needed(tool) {
            copy_exe_stub(shim_dir, name);
        }
    }

    Ok(())
}

/// Whether `tool` ships on Windows as a `<name>.exe` and therefore needs the
/// compiled `<name>.exe` stub to shadow it (a `.cmd` cannot — plan §6). True for
/// `cargo`/`pip`/`pip3`; false for the npm-family `.cmd`-shipped tools.
#[cfg(target_os = "windows")]
pub fn exe_shadow_needed(tool: ShimTool) -> bool {
    matches!(tool, ShimTool::Cargo | ShimTool::Pip | ShimTool::Pip3)
}

/// Copy the compiled `qontinui-shim` stub (it sits next to the runner exe at
/// runtime — resolved via `current_exe().parent()`) into `shim_dir` as
/// `<name>.exe`. Best-effort: any failure (or an absent stub in a dev build) is
/// logged at debug and the materializer falls back to the scripts only —
/// fail-open, never breaks the terminal. The stub detects which tool it is from
/// `argv[0]`, so a single binary serves every materialized name (the
/// `.exe`-shipped install tools AND the always-on identity family
/// `claude`/`gemini`, where the native exe avoids cmd.exe's multi-line-argument
/// limitation).
#[cfg(target_os = "windows")]
fn copy_exe_stub(shim_dir: &Path, name: &str) {
    let stub = match locate_stub_exe() {
        Some(p) => p,
        None => {
            tracing::debug!(
                tool = name,
                "install-intercept: qontinui-shim.exe stub not found next to the runner exe \
                 — PowerShell/cmd shadow for this .exe-shipped tool is unavailable (scripts only)"
            );
            return;
        }
    };
    let dest = shim_dir.join(format!("{name}.exe"));
    if let Err(e) = std::fs::copy(&stub, &dest) {
        tracing::debug!(
            tool = name,
            error = %e,
            "install-intercept: failed to copy qontinui-shim.exe stub — scripts-only fallback"
        );
    }
}

/// Locate the `qontinui-shim` stub binary next to the runner exe. Returns the
/// first candidate that is a runnable native executable, or `None` (dev build /
/// not packaged). A present-but-unrunnable candidate (an empty or truncated
/// file) is skipped like an absent one, so the callers fall back to the
/// scripts instead of copying it in as `claude.exe` / `cargo.exe`.
#[cfg(target_os = "windows")]
fn locate_stub_exe() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    for cand in ["qontinui-shim.exe", "qontinui_shim.exe"] {
        let p = dir.join(cand);
        match native_executable::check(&p, ExecutableFormat::host()) {
            Ok(_) => return Some(p),
            Err(NotExecutable::Missing) => {}
            Err(why) => tracing::debug!(
                stub = %p.display(),
                reason = %why,
                "install-intercept: qontinui-shim stub candidate is not a runnable executable — skipped"
            ),
        }
    }
    None
}

// ===========================================================================
// PERSISTENT identity shim (plan
// 2026-07-17-universal-coord-device-identity-for-any-session §6)
// ===========================================================================
//
// Everything above materializes PER-PTY into `temp_dir()/qontinui-identity-<id>`
// and is prepended to the CHILD env only — so a BARE terminal (one the runner
// did not spawn) never sees a shim at all, and the shim's self-provisioning
// fallback (`bin/qontinui_shim.rs`) is dead code for exactly the sessions it
// targets. This section closes that: a STABLE dir (`profile_cli::identity_shim_dir`)
// holding one `claude.exe`, added to the USER PATH from the Settings panel.
//
// ⚠ That Settings toggle IS the delivery gate (trust-boundary option C). It is
// an operator opt-in, independent of the runner-side mint flag
// (`QONTINUI_SESSION_COORD_IDENTITY_ENABLED`) + marker: neither alone grants a
// bare session identity. Do not collapse them, and do not make either implicit.
//
// ⚠ SELF-SPAWN TRAP. A persistent on-PATH `claude.exe` makes the trap the shim's
// module docs already name materially more likely: if `own_shim_dirs` misses this
// dir, the stub resolves ITSELF as the "real" claude. `own_shim_dirs` excludes it
// explicitly via `profile_cli::identity_shim_dir()` — the SAME function used here
// — which is why that path lives in the lib crate rather than being spelled twice.

/// The identity tool the PERSISTENT dir shadows. Deliberately `claude` only,
/// not [`IDENTITY_TOOLS`]: the fallback this dir exists to deliver is
/// `--mcp-config`, which is a claude-CLI flag (`identity_mcp_config_args`
/// returns nothing for gemini), and the per-PTY concerns that justify shadowing
/// gemini (a pinned `--session-id`) do not exist in a bare terminal. Shadowing a
/// tool we would only ever pass through is pure risk with no benefit.
#[cfg(target_os = "windows")]
pub const PERSISTENT_IDENTITY_TOOL: &str = "claude";

/// Materialize the persistent identity dir: create
/// [`crate::profile_cli::identity_shim_dir`] and copy the `qontinui-shim` stub
/// into it as `claude.exe`, reusing [`copy_exe_stub`] / [`locate_stub_exe`].
///
/// Unlike every other materializer here this is **fail-CLOSED** and returns a
/// `Result`: it runs from an explicit operator click, not from a terminal spawn,
/// so a failure must be reported to the Settings UI rather than silently
/// degrading. Adding the dir to PATH without the stub in it would be a silent
/// no-op that reads as "enabled".
#[cfg(target_os = "windows")]
pub fn materialize_persistent_identity() -> Result<PathBuf, String> {
    let dir = qontinui_runner_lib::profile_cli::identity_shim_dir()
        .ok_or_else(|| "home directory unresolvable".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    copy_exe_stub(&dir, PERSISTENT_IDENTITY_TOOL);
    let stub = dir.join(format!("{PERSISTENT_IDENTITY_TOOL}.exe"));
    // A runnable image, not merely a file: an empty `claude.exe` on the USER
    // PATH would be the persistent twin of the 0-byte `qontinui-pr` defect. A
    // definitely unrunnable one already there (this dir may be on the USER
    // PATH from an earlier install) is removed before refusing.
    if let Err(why) = native_executable::check(&stub, ExecutableFormat::host()) {
        if is_definite_refusal(&why) {
            let _ = std::fs::remove_file(&stub);
        }
        return Err(format!(
            "the qontinui-shim stub could not be copied to {} — it is not next to the runner \
             executable (a dev build without `cargo build --bin qontinui-shim`?). Refusing to \
             put an empty dir on your PATH.",
            stub.display()
        ));
    }
    Ok(dir)
}

#[cfg(not(target_os = "windows"))]
pub fn materialize_persistent_identity() -> Result<PathBuf, String> {
    Err("the persistent identity shim is Windows-only for now".to_string())
}

/// Delete the persistent identity dir. Idempotent (an absent dir is `Ok`) — the
/// second half of the reversibility that makes the Settings toggle the right
/// gate. Called AFTER the PATH entry is removed, so no window exists in which
/// PATH names a dir whose stub is already gone.
pub fn remove_persistent_identity() -> Result<(), String> {
    let Some(dir) = qontinui_runner_lib::profile_cli::identity_shim_dir() else {
        return Ok(()); // no home dir ⇒ nothing was ever materialized
    };
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove {}: {e}", dir.display())),
    }
}

/// Is the persistent identity shim fully installed — the stub materialized AND
/// its dir on the USER PATH? Both are required: either alone does nothing.
pub fn persistent_identity_installed() -> Result<bool, String> {
    let Some(dir) = qontinui_runner_lib::profile_cli::identity_shim_dir() else {
        return Ok(false);
    };
    // A runnable image, the same test `materialize_persistent_identity`
    // applies: an empty `claude.exe` is not "installed".
    #[cfg(target_os = "windows")]
    let stub_present = native_executable::check(
        &dir.join(format!("{PERSISTENT_IDENTITY_TOOL}.exe")),
        ExecutableFormat::host(),
    )
    .is_ok();
    #[cfg(not(target_os = "windows"))]
    let stub_present = false;
    if !stub_present {
        return Ok(false);
    }
    qontinui_runner_lib::profile_cli::dir_on_user_path(&dir)
}

/// Mark a materialized shim executable (Unix). No-op on Windows (resolution is
/// by extension, not the executable bit).
#[cfg(unix)]
fn set_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Remove a single terminal's shim dir (plan §4 Phase 4 cleanup). Called from
/// the terminal session teardown (`TerminalSession::close`) so the per-terminal
/// `qontinui-shim-<id>` dir does not leak after the PTY child is reaped.
/// Best-effort: a removal failure is logged at debug and ignored — cleanup must
/// never interfere with teardown, and the stale-sweep ([`sweep_stale`]) reaps
/// any leftover on the next materialize.
/// Reaps ONLY the per-terminal install-intercept dir (`qontinui-shim-<id>`).
///
/// Q5(a): it used to reap `qontinui-identity-<id>` as well, which is precisely
/// what made the identity dir un-shareable — one terminal exiting would
/// `remove_dir_all` a directory every other live terminal still has on its
/// PATH. The identity dir is now content-addressed and shared per runner build
/// ([`materialize_identity`]), so it has no per-terminal owner to clean up
/// after; its lifetime is handled by [`sweep_stale`], which reaps it once
/// nothing has touched it for [`STALE_SHIM_MAX_AGE`]. Refcounting terminals
/// would have been the alternative, and it does not survive a runner crash —
/// mtime liveness does.
pub fn cleanup(base_dir: &Path, terminal_id: &str) {
    let dir = base_dir.join(format!("{SHIM_DIR_PREFIX}{terminal_id}"));
    if !dir.exists() {
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        tracing::debug!(
            error = %e,
            dir = %dir.display(),
            "install shim dir cleanup failed (will be swept later)"
        );
    }
}

/// Sweep orphaned per-terminal shim dirs older than `max_age` from `base_dir`
/// (plan §4 Phase 4). Best-effort + capped ([`STALE_SWEEP_CAP`]): a session that
/// crashed/was-killed without calling [`cleanup`] leaves a `qontinui-shim-*`
/// dir behind; this reaps it lazily at the next materialize. Any IO error
/// (unreadable dir, racing peer) is silently skipped — never fatal.
pub fn sweep_stale(base_dir: &Path, max_age: std::time::Duration) {
    let entries = match std::fs::read_dir(base_dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    // THIS process's own shared identity dir — never a sweep candidate, at any
    // age. Belt-and-braces beside the ordering fix in [`materialize_identity`]:
    // mtime liveness is a heuristic (a partial `remove_dir_all` on Windows can
    // leave the dir present but missing files, with no marker, and the dir is
    // shared by every live pane), whereas "this is the directory I am currently
    // handing out on PATH" is a fact this process knows for certain.
    let own_identity_dir = identity_dir_name();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        if removed >= STALE_SWEEP_CAP {
            break;
        }
        let path = entry.path();
        // Only our own per-terminal dirs (install-intercept OR always-on
        // identity).
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_ours = name.starts_with(SHIM_DIR_PREFIX) || name.starts_with(IDENTITY_DIR_PREFIX);
        if !is_ours || name == own_identity_dir || !path.is_dir() {
            continue;
        }
        // Age by the NEWEST mtime the dir carries — its own, or any file
        // directly inside it. The directory's own mtime is not enough: on
        // Windows it only moves when an entry is created/removed, so rewriting
        // the shared identity dir's liveness marker (which is how a dir with no
        // per-terminal owner says "still in use") would be invisible and an
        // actively-used dir would be deleted out from under live terminals.
        // Unreadable ⇒ conservatively skip (never delete what we cannot date).
        let aged_out = newest_mtime(&path, entry.metadata().ok().as_ref())
            .and_then(|mtime| mtime.elapsed().ok())
            .map(|age| age >= max_age)
            .unwrap_or(false);
        if aged_out && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::debug!(
            removed,
            base = %base_dir.display(),
            "install-intercept: swept stale shim dirs"
        );
    }
}

/// Newest modification time of `dir` itself or any entry directly inside it.
/// `dir_meta` is the caller's already-fetched metadata for `dir` (avoids a
/// second stat). `None` when nothing could be dated.
fn newest_mtime(dir: &Path, dir_meta: Option<&std::fs::Metadata>) -> Option<std::time::SystemTime> {
    let mut newest = dir_meta.and_then(|m| m.modified().ok());
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if let Ok(mtime) = e.metadata().and_then(|m| m.modified()) {
                newest = Some(match newest {
                    Some(cur) if cur >= mtime => cur,
                    _ => mtime,
                });
            }
        }
    }
    newest
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test-only RAII guard over [`LAST_SWEEP`] — the sweep rate limiter's
    /// timestamp, a process-global that a test forcing the limiter open
    /// otherwise resets for every sibling in the binary and leaves reset when
    /// it ends. The `intercept::BoundPortRestore` shape: capture the
    /// previous value, restore it on drop (including the panic path).
    ///
    /// Restore-on-drop ONLY. It deliberately holds neither `env_lock()`
    /// (`LAST_SWEEP` is not env; the lock would couple this test to every
    /// env-touching site for nothing) nor [`IDENTITY_MATERIALIZE_LOCK`] (that
    /// one is non-reentrant and `materialize_identity` takes it — the test
    /// calls that under this guard, so holding it here would deadlock). Plan
    /// `2026-09-17-runner-tests-share-in-process-mutable-state`, Phase 3.
    struct RestoreLastSweep(Option<std::time::Instant>);

    impl RestoreLastSweep {
        fn capture() -> Self {
            let prev = match LAST_SWEEP.lock() {
                Ok(last) => *last,
                Err(poisoned) => *poisoned.into_inner(),
            };
            Self(prev)
        }

        /// Reset the limiter so the next `maybe_sweep_stale` really sweeps.
        fn force_open() {
            match LAST_SWEEP.lock() {
                Ok(mut last) => *last = None,
                Err(poisoned) => *poisoned.into_inner() = None,
            }
        }
    }

    impl Drop for RestoreLastSweep {
        fn drop(&mut self) {
            match LAST_SWEEP.lock() {
                Ok(mut last) => *last = self.0,
                Err(poisoned) => *poisoned.into_inner() = self.0,
            }
        }
    }

    /// Review 28 A3: the two templates check a read in the same code pages:
    /// the single-byte list and ranges, and 65001 (review 28 A1), and hold
    /// the WRITE code page to the same list (review 29 A2). Extracted from
    /// each template's own lines, so an edit to one alone fails here.
    #[test]
    fn cmd_shim_code_page_allow_lists_agree() {
        fn list(body: &str, var: &str) -> (Vec<u32>, Vec<(u32, u32)>, usize) {
            let (mut singles, mut ranges, mut utf8) = (Vec::new(), Vec::new(), 0);
            let each = format!(") do if \"%{var}%\"==\"%%P\" set ");
            let ge = format!("if %{var}% GEQ ");
            let u8_line = format!("if \"%{var}%\"==\"65001\" ");
            for line in body.lines() {
                if let Some(rest) = line.strip_prefix("for %%P in (") {
                    if let Some(end) = rest.find(&each) {
                        singles.extend(
                            rest.get(..end)
                                .unwrap_or_default()
                                .split_whitespace()
                                .map(|n| n.parse::<u32>().unwrap()),
                        );
                    }
                }
                if let Some(rest) = line.strip_prefix(&ge) {
                    let w: Vec<&str> = rest.split_whitespace().collect();
                    assert_eq!(w.get(3), Some(&"LEQ"), "{line}");
                    ranges.push((w[0].parse().unwrap(), w[4].parse().unwrap()));
                }
                if line.starts_with(&u8_line) {
                    utf8 += 1;
                }
            }
            singles.sort_unstable();
            ranges.sort_unstable();
            (singles, ranges, utf8)
        }
        let shim = list(SHIM_CMD, "CLS_RN");
        let identity = list(IDENTITY_SHIM_CMD, "CP_AN");
        // The write code page is held to the same list (review 29 A2).
        assert_eq!(list(SHIM_CMD, "CLS_WN"), shim, "shim.cmd's write list");
        assert_eq!(
            list(IDENTITY_SHIM_CMD, "CP_WN"),
            shim,
            "identity's write list"
        );
        assert_eq!(
            shim.1,
            [(850, 866), (1250, 1258), (28591, 28606)],
            "{shim:?}"
        );
        assert_eq!(shim.2, 1, "the 65001 read: {shim:?}");
        assert_eq!(shim, identity);
        for cp in [437, 708, 720, 20866, 21866] {
            assert!(shim.0.contains(&cp), "{cp}: {shim:?}");
        }
    }

    /// Review 29 A1: cmd's IF `==` compares linguistically, so U+FEFF, U+FE0F,
    /// U+00AD and some 2500 other characters are equal to `""` there, U+204D
    /// to a quote, U+205F to a space. No line that runs compares a substring
    /// of argument text with `""`, and no character of it (`!C!`) is
    /// compared with `==` at all: emptiness is `if defined`, a character's
    /// class an ordinal substitution (`!C:x=!`).
    ///
    /// Review 30 A3, widened by reviews 31 to 34: every IF that compares
    /// (`==`, EQU, NEQ, LSS, LEQ, GTR, GEQ) is found and parsed, and an
    /// operand that may hold argument text must be on one of the lists
    /// below: each EXACT line is followed by the substitution that makes it
    /// exact and the test of what it left, and each LINGUISTIC one only
    /// over-gates when it matches falsely (the install path, no pin, or a
    /// dropped policy sha). It fails closed for the forms it models (review
    /// 34, 35): an IF or FOR it cannot parse fails, argument text is the
    /// default, and text a child cmd would parse fails, see [`analyse_cmd`].
    /// It is a static model of cmd, not cmd: what it does not model is listed
    /// in the commit message.
    #[test]
    fn cmd_shims_never_compare_argument_text_linguistically_with_empty() {
        for (name, body) in [
            ("shim.cmd", SHIM_CMD),
            ("identity_shim.cmd", IDENTITY_SHIM_CMD),
        ] {
            for line in body.lines() {
                let live = line.trim_start();
                if live.to_ascii_lowercase().starts_with("rem") {
                    continue;
                }
                let squeezed: String = live.chars().filter(|c| *c != ' ').collect();
                assert!(
                    !(squeezed.contains(":~") && squeezed.contains("!\"==\"\"")),
                    "{name}: a substring compared with \"\": {line}"
                );
                assert!(
                    !squeezed.contains("!C!==") && !squeezed.contains("!C!\"=="),
                    "{name}: a character of the arguments compared with ==: {line}"
                );
            }
            let failures = comparison_guard_failures(body);
            assert!(failures.is_empty(), "{name}:\n{}", failures.join("\n"));
        }
        let all: Vec<&str> = SHIM_CMD
            .lines()
            .chain(IDENTITY_SHIM_CMD.lines())
            .map(str::trim)
            .collect();
        for want in EXACT.iter().map(|(l, _, _)| l).chain(LINGUISTIC) {
            assert!(
                all.contains(want),
                "an allow-list line no template holds: {want}"
            );
        }
        // Review 32 A4: at EVERY occurrence, the exact line is followed by
        // the substitution on the operand and literal it compared, and that
        // by the test that nothing was left.
        for (want, sub, test) in EXACT {
            for at in (0..all.len()).filter(|&i| all[i] == *want) {
                assert_eq!(
                    all.get(at + 1).copied(),
                    Some(*sub),
                    "an exact line not followed by its substitution: {want}"
                );
                assert!(
                    all.get(at + 2).is_some_and(|l| l.starts_with(test)),
                    "an exact line's substitution not followed by its test: {want} / {:?}",
                    all.get(at + 2)
                );
            }
        }
        assert!(
            LINGUISTIC.iter().all(|l| l.contains("if /I ")),
            "a linguistic line that is not IF /I"
        );
    }

    /// One character of a logical line: the character, whether it is inside
    /// double quotes, and whether a caret escaped it (the caret is dropped).
    type Lexed = Vec<(char, bool, bool)>;

    /// The blanks cmd splits an IF on, outside quotes and unescaped: blank,
    /// tab, `,`, `;`, VT and FF (review 34). `=` splits only before the first
    /// operand.
    const CMD_DELIMS: &[char] = &[' ', '\t', ',', ';', '\u{b}', '\u{c}'];

    /// The characters that end a word when looking for a command keyword.
    /// `/` is one: cmd reads `set/p`, `for/f` and `if/I` as the keyword and
    /// its switch (review 35 A5).
    const KEYWORD_BREAKS: &[char] = &['=', '&', '|', '(', ')', '<', '>', '@', '/'];

    /// The variables the templates read but never set, none of which holds
    /// argument text. Every other variable is argument text unless every
    /// assignment the templates make to it is clean ([`analyse_cmd`]).
    /// - `PATH`, `TEMP`, `TMP`: the process environment (the PATH walk, the
    ///   capture directory), never the arguments.
    /// - `RANDOM`, `TIME`: cmd's dynamic values (or variables of those names
    ///   in the environment), in the names of the capture and pre-call dirs.
    /// - `QONTINUI_PINNED_SESSION_ID`, `QONTINUI_CLAUDE_HOOK_SETTINGS`,
    ///   `QONTINUI_MCP_CONFIG`: set by the runner at spawn (the pin, a uuid;
    ///   the hook and MCP config paths), read once into `PINNED` and the
    ///   dispatch prefix.
    /// - `QONTINUI_INSTALL_INTERCEPT_MODE`, `QONTINUI_INSTALL_OVERRIDE`: set
    ///   by the runner or the user's own environment, read once into
    ///   `MODE` / `OVERRIDE`.
    const CLEAN_ENV: &[&str] = &[
        "RANDOM",
        "TIME",
        "QONTINUI_PINNED_SESSION_ID",
        "QONTINUI_CLAUDE_HOOK_SETTINGS",
        "QONTINUI_MCP_CONFIG",
        "PATH",
        "TEMP",
        "TMP",
        "QONTINUI_INSTALL_INTERCEPT_MODE",
        "QONTINUI_INSTALL_OVERRIDE",
    ];

    /// The commands a `FOR /F` may read the output of and still hold no
    /// argument text (as cmd reads the set, carets removed): `chcp` prints
    /// the code page, a number in a fixed sentence.
    const CLEAN_COMMANDS: &[&str] = &[r"'%SystemRoot%\System32\chcp.com 2>nul'"];

    /// The modifier letters of `%~…`/`%%~…` (`$name:` is handled apart).
    const CMD_MODIFIERS: &str = "fdpnxsatzFDPNXSATZ";

    /// A comment or label line, which runs nothing.
    fn is_rem_line(line: &str) -> bool {
        let t = line.trim_start_matches([' ', '\t', '@']);
        if t.starts_with(':') {
            return true;
        }
        let low = t.to_ascii_lowercase();
        low.starts_with("rem")
            && t.get(3..)
                .unwrap_or_default()
                .chars()
                .next()
                .is_none_or(|c| " \t,;=/(".contains(c))
    }

    /// The template as cmd reads it: physical lines joined where a caret
    /// outside quotes ends one (the next line's first character is then
    /// escaped), each lexed into [`Lexed`] with its carets removed. A
    /// comment line is `None`, and is never joined.
    fn logical_lines(body: &str) -> Vec<(usize, Option<Lexed>, String)> {
        let phys: Vec<&str> = body.lines().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < phys.len() {
            let start = i;
            if is_rem_line(phys[i]) {
                out.push((start, None, phys[i].to_string()));
                i += 1;
                continue;
            }
            let mut chars: Lexed = Vec::new();
            let mut raw = vec![phys[i]];
            let mut quoted = false;
            let mut escape = false;
            loop {
                let text: Vec<char> = phys[i].chars().collect();
                let mut cont = false;
                for (j, &c) in text.iter().enumerate() {
                    if escape {
                        chars.push((c, quoted, true));
                        escape = false;
                    } else if !quoted && c == '^' {
                        if j + 1 == text.len() {
                            cont = true;
                        } else {
                            escape = true;
                        }
                    } else {
                        chars.push((c, quoted, false));
                        if c == '"' {
                            quoted = !quoted;
                        }
                    }
                }
                if cont && i + 1 < phys.len() {
                    i += 1;
                    raw.push(phys[i]);
                    escape = true;
                    continue;
                }
                break;
            }
            out.push((start, Some(chars), raw.join("\n")));
            i += 1;
        }
        out
    }

    fn plain(chars: &[(char, bool, bool)]) -> String {
        chars.iter().map(|(c, _, _)| c).collect()
    }

    /// An unquoted, unescaped character in `CMD_DELIMS` or `extra`.
    fn splits(ch: (char, bool, bool), extra: &[char]) -> bool {
        let (c, q, e) = ch;
        !q && !e && c != '"' && (CMD_DELIMS.contains(&c) || extra.contains(&c))
    }

    /// The `(start, end)` ranges of the words of `chars`.
    fn word_ranges(chars: &[(char, bool, bool)], extra: &[char]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut cur = None;
        for (i, &ch) in chars.iter().enumerate() {
            if splits(ch, extra) {
                if let Some(b) = cur.take() {
                    out.push((b, i));
                }
            } else if cur.is_none() {
                cur = Some(i);
            }
        }
        if let Some(b) = cur {
            out.push((b, chars.len()));
        }
        out
    }

    /// The index just past every unquoted word equal to `kw`, any case and
    /// wherever it stands (an `if` after `&`, `(`, `do` or another IF's
    /// condition included): reading more words as keywords only fails more.
    fn keyword_ends(chars: &[(char, bool, bool)], kw: &str) -> Vec<usize> {
        word_ranges(chars, KEYWORD_BREAKS)
            .into_iter()
            .filter(|&(b, e)| {
                plain(&chars[b..e]).eq_ignore_ascii_case(kw) && chars[b..e].iter().all(|c| !c.1)
            })
            .map(|(_, e)| e)
            .collect()
    }

    /// Whether the word starting at `b` is text an ECHO prints, in the same
    /// command (an `echo set X=1` assigns nothing). The command starts after
    /// the nearest unquoted `&`, `|`, `(` or `)`, or `else` or `do` word
    /// (review 35 A2: `(echo) else set X=…` and `in (echo) do set X=…` are
    /// SETs), and after the conditions of the IFs that open it; `echo` must
    /// be its first word (review 36 A3: in `if %M%==echo set X=…` the
    /// `echo` is an operand, and the SET runs).
    fn echoed(chars: &[(char, bool, bool)], b: usize) -> bool {
        let live = |i: usize, set: &str| {
            chars
                .get(i)
                .is_some_and(|&(c, q, e)| !q && !e && set.contains(c))
        };
        let mut k = b;
        while k > 0 {
            // The `&` of a handle redirection (`>&2`) ends no command.
            if live(k - 1, "|()") || (live(k - 1, "&") && !(k > 1 && live(k - 2, "<>"))) {
                break;
            }
            k -= 1;
        }
        // A redirection is no word of the command: its target (`nul` in
        // `>nul`, `2` in `>&2`) and a handle written before it (`2>nul`).
        let words: Vec<(usize, usize)> = word_ranges(&chars[k..b], KEYWORD_BREAKS)
            .into_iter()
            .filter(|&(wb, we)| {
                let (wb, we) = (k + wb, k + we);
                let target = wb > 0
                    && (live(wb - 1, "<>") || (live(wb - 1, "&") && wb > 1 && live(wb - 2, "<>")));
                let handle = we - wb == 1 && chars[wb].0.is_ascii_digit() && live(we, "<>");
                !(target || handle)
            })
            .collect();
        let word = |i: usize| {
            words
                .get(i)
                .map(|&(wb, we)| plain(&chars[k + wb..k + we]).to_ascii_lowercase())
        };
        let mut at = (0..words.len())
            .rposition(|i| matches!(word(i).as_deref(), Some("else" | "do")))
            .map_or(0, |i| i + 1);
        // Past each IF's condition: `/I` (read as `I`, `/` splits) and
        // `not` in any order, then `defined`/`exist`/`errorlevel`/
        // `cmdextversion` and one operand, or two operands with an EQU..GEQ
        // between them (`==` splits, as `=` does).
        while word(at).as_deref() == Some("if") {
            at += 1;
            while matches!(word(at).as_deref(), Some("i" | "not")) {
                at += 1;
            }
            if matches!(
                word(at).as_deref(),
                Some("defined" | "exist" | "errorlevel" | "cmdextversion")
            ) {
                at += 2;
            } else {
                at += 1;
                if matches!(
                    word(at).as_deref(),
                    Some("equ" | "neq" | "lss" | "leq" | "gtr" | "geq")
                ) {
                    at += 1;
                }
                at += 1;
            }
        }
        word(at).as_deref() == Some("echo")
    }

    /// What follows an IF keyword.
    #[derive(Debug, PartialEq)]
    enum IfCondition {
        /// A comparison: the operator and its two operands as written.
        Compare(&'static str, String, String),
        /// `defined`, `exist`, `errorlevel` or `cmdextversion`.
        Other,
    }

    /// The condition of the IF whose keyword ends at `at`, or `None` when it
    /// cannot be parsed (which fails the guard). `/I` and `not` may come in
    /// any order; `=` splits before the first operand only; an `==` glued to
    /// either operand or standing apart, or EQU..GEQ standing apart, is the
    /// operator.
    fn parse_if(chars: &[(char, bool, bool)], at: usize) -> Option<IfCondition> {
        const OPS: [&str; 6] = ["EQU", "NEQ", "LSS", "LEQ", "GTR", "GEQ"];
        let n = chars.len();
        let skip = |mut i: usize, eq: bool| {
            let extra: &[char] = if eq { &['='] } else { &[] };
            while i < n && splits(chars[i], extra) {
                i += 1;
            }
            i
        };
        let word = |i: usize, eq: bool| {
            let extra: &[char] = if eq { &['='] } else { &[] };
            let mut j = i;
            while j < n && !splits(chars[j], extra) {
                j += 1;
            }
            j
        };
        let mut i = at;
        loop {
            i = skip(i, true);
            if i >= n {
                return None;
            }
            let w = plain(&chars[i..word(i, true)]).to_ascii_lowercase();
            if w == "/i" || w == "not" {
                i = word(i, true);
                continue;
            }
            if ["defined", "exist", "errorlevel", "cmdextversion"].contains(&w.as_str()) {
                return Some(IfCondition::Other);
            }
            break;
        }
        let next_word = |from: usize| {
            let b = skip(from, false);
            (b < n).then(|| (b, word(b, false)))
        };
        let j = word(i, false);
        let first = &chars[i..j];
        let eq_at = (0..first.len().saturating_sub(1)).find(|&k| {
            first[k].0 == '=' && first[k + 1].0 == '=' && !first[k].1 && !first[k + 1].1
        });
        if let Some(k) = eq_at {
            let mut right = plain(&first[k + 2..]);
            if right.is_empty() {
                let (b, e) = next_word(j)?;
                right = plain(&chars[b..e]);
            }
            return Some(IfCondition::Compare("==", plain(&first[..k]), right));
        }
        let (ob, oe) = next_word(j)?;
        let op = &chars[ob..oe];
        if op.len() >= 2 && op[..2].iter().all(|&(c, q, _)| c == '=' && !q) {
            let mut right = plain(&op[2..]);
            if right.is_empty() {
                let (b, e) = next_word(oe)?;
                right = plain(&chars[b..e]);
            }
            return Some(IfCondition::Compare("==", plain(first), right));
        }
        let op = plain(op).to_ascii_uppercase();
        let op = OPS.into_iter().find(|o| *o == op)?;
        let (b, e) = next_word(oe)?;
        Some(IfCondition::Compare(op, plain(first), plain(&chars[b..e])))
    }

    /// At `text[i]`, just past a `%%`: the FOR letters cmd may read there
    /// (`%%L`, `%%~L`, `%%~dpL`, `%%~$PATH:L`). Each modifier letter is a
    /// candidate too, since a FOR variable of that name would be read.
    fn for_var_candidates(text: &[char], i: usize) -> Vec<char> {
        match text.get(i) {
            None => return Vec::new(),
            Some('~') => {}
            Some(&c) => return vec![c],
        }
        let mut j = i + 1;
        let mut out = Vec::new();
        while let Some(&c) = text.get(j) {
            if c == '$' {
                match text[j..].iter().position(|&x| x == ':') {
                    Some(k) => j += k + 1,
                    None => break,
                }
            } else if CMD_MODIFIERS.contains(c) {
                out.push(c);
                j += 1;
            } else {
                break;
            }
        }
        if let Some(&c) = text.get(j) {
            out.push(c);
        }
        out
    }

    /// What a template proves clean: variable names (upper case), FOR
    /// letters, and every FOR letter a template defines.
    struct Clean {
        vars: std::collections::BTreeSet<String>,
        fors: std::collections::BTreeSet<char>,
        defined: std::collections::BTreeSet<char>,
    }

    /// The expansions in `text` (carets removed) that may carry argument
    /// text: a positional argument (`%1`..`%9`, `%~…1`, `%*`; `%0` is the
    /// script), a FOR variable or a variable (`%v%`, `%v:…%`, `!v!`,
    /// `!v:…!`) that is not proven clean, and any name built from another
    /// expansion (`!%%V!`). Runs of `%` are read in pairs (`%%%1` is a `%`
    /// then `%1`), and the text is read again with each `%%` halved, as a
    /// CALL expands it.
    fn tainted(text: &str, clean: &Clean) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        let mut out = tainted_once(&chars, clean);
        if text.contains("%%") {
            let halved: Vec<char> = text.replace("%%", "%").chars().collect();
            out.extend(tainted_once(&halved, clean));
        }
        out
    }

    fn tainted_once(t: &[char], clean: &Clean) -> Vec<String> {
        let mut out = Vec::new();
        let n = t.len();
        let mut i = 0;
        while i < n {
            if t[i] != '%' {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < n && t[j] == '%' {
                j += 1;
            }
            let run = j - i;
            if run >= 2 {
                let cands = for_var_candidates(t, j);
                for (x, v) in cands.iter().enumerate() {
                    let last = x + 1 == cands.len();
                    if !clean.fors.contains(v) && (last || clean.defined.contains(v)) {
                        out.push(format!("%%{v}"));
                    }
                }
            }
            i = j;
            if run % 2 == 0 {
                continue;
            }
            // The odd `%` opens an expansion at t[j].
            match t.get(j) {
                Some('*') => {
                    out.push("%*".to_string());
                    i = j + 1;
                }
                Some('~') => {
                    let mut m = j + 1;
                    while m < n && (t[m].is_ascii_alphabetic() || t[m] == '$' || t[m] == ':') {
                        m += 1;
                    }
                    // Not followed by a digit, it is no argument: cmd
                    // refuses the line.
                    if let Some(d) = t.get(m).filter(|d| d.is_ascii_digit()) {
                        if *d != '0' {
                            out.push(format!("%~{d}"));
                        }
                        i = m + 1;
                    } else {
                        i = j + 1;
                    }
                }
                Some(d) if d.is_ascii_digit() => {
                    if *d != '0' {
                        out.push(format!("%{d}"));
                    }
                    i = j + 1;
                }
                Some(_) => {
                    if let Some(close) = t[j..].iter().position(|&c| c == '%') {
                        let inner: String = t[j..j + close].iter().collect();
                        let name = inner.split(':').next().unwrap_or_default();
                        if !clean.vars.contains(&name.to_ascii_uppercase()) {
                            out.push(format!("%{name}%"));
                        }
                        i = j + close + 1;
                    }
                }
                None => {}
            }
        }
        // Delayed expansion, `!` paired left to right.
        let mut i = 0;
        while let Some(a) = t[i..].iter().position(|&c| c == '!').map(|a| a + i) {
            let Some(b) = t[a + 1..].iter().position(|&c| c == '!').map(|b| b + a + 1) else {
                break;
            };
            let inner: String = t[a + 1..b].iter().collect();
            let name = inner.split(':').next().unwrap_or_default();
            if name.contains('%') || !clean.vars.contains(&name.to_ascii_uppercase()) {
                out.push(format!("!{name}!"));
            }
            i = b + 1;
        }
        out
    }

    /// Where a FOR's values come from.
    #[derive(Debug, PartialEq)]
    enum ForSource {
        /// Its set, read as text (expansions in it decide).
        Text,
        /// A file (`FOR /F` over a file, `usebackq` or not), a wildcard, or
        /// a header the guard cannot parse: argument text.
        Opaque,
        /// The output of the command named.
        Command,
    }

    /// A FOR header: every letter it defines (`tokens=` defines the letters
    /// after its own), where its values come from, and its set.
    struct ForHeader {
        letters: Vec<char>,
        source: ForSource,
        set: String,
    }

    /// The FOR whose keyword ends at `at`. Any blanks may stand between its
    /// words; its set must open and close on the (joined) line. `None` when
    /// it cannot be parsed: then every letter after a `%%` in the rest of
    /// the line is taken as defined from argument text.
    fn parse_for(chars: &[(char, bool, bool)], at: usize) -> Option<ForHeader> {
        let n = chars.len();
        let skip = |mut i: usize| {
            while i < n && splits(chars[i], &['=']) {
                i += 1;
            }
            i
        };
        let word = |i: usize| {
            let mut j = i;
            while j < n && !splits(chars[j], &['=']) {
                j += 1;
            }
            j
        };
        let (mut f, mut l) = (false, false);
        let mut opts = String::new();
        let mut i = skip(at);
        let mut j = word(i);
        loop {
            let w = plain(&chars[i..j]).to_ascii_lowercase();
            if !["/f", "/r", "/d", "/l"].contains(&w.as_str()) {
                break;
            }
            f |= w == "/f";
            l |= w == "/l";
            i = skip(j);
            j = word(i);
            if w == "/f" || w == "/r" {
                let next = plain(&chars[i..j]);
                if !next.is_empty() && !next.starts_with('%') && !next.starts_with('/') {
                    if w == "/f" {
                        opts = next;
                    }
                    i = skip(j);
                    j = word(i);
                }
            }
        }
        let var_word: Vec<char> = plain(&chars[i..j]).chars().collect();
        if var_word.len() != 3 || var_word[..2] != ['%', '%'] {
            return None;
        }
        let var = var_word[2];
        i = skip(j);
        j = word(i);
        let w = plain(&chars[i..j]).to_ascii_lowercase();
        if w == "in" {
            i = skip(j);
        } else if w.starts_with("in(") {
            i += 2;
        } else {
            return None;
        }
        if i >= n || chars[i].0 != '(' || chars[i].1 {
            return None;
        }
        let close = (i + 1..n).find(|&k| chars[k].0 == ')' && !chars[k].1 && !chars[k].2)?;
        let set_chars = &chars[i + 1..close];
        let set = plain(set_chars).trim_matches(CMD_DELIMS).to_string();
        let mut letters = vec![var];
        let source = if f {
            let low = opts.to_ascii_lowercase();
            if let Some(at) = low.find("tokens=") {
                let spec: String = low
                    .get(at + 7..)
                    .unwrap_or_default()
                    .chars()
                    .take_while(|c| *c != ' ' && *c != '"')
                    .collect();
                let count = token_count(&spec).unwrap_or(52);
                for t in 1..count.max(1) {
                    letters.extend(char::from_u32(var as u32 + t as u32));
                }
            }
            let usebackq = low.contains("usebackq");
            match (usebackq, set.chars().next()) {
                (true, Some('\'')) | (false, Some('"')) => ForSource::Text,
                (false, Some('\'')) | (true, Some('`')) => ForSource::Command,
                _ => ForSource::Opaque,
            }
        } else if !l
            && set_chars
                .iter()
                .any(|&(c, q, _)| !q && (c == '*' || c == '?'))
        {
            ForSource::Opaque
        } else {
            ForSource::Text
        };
        Some(ForHeader {
            letters,
            source,
            set,
        })
    }

    /// How many variables a `tokens=` spec defines (`1,2` and `1*` two,
    /// `1-3` three), or `None` when it cannot be read.
    fn token_count(spec: &str) -> Option<usize> {
        let mut count = 0;
        for part in spec.split(',') {
            let part = part.trim();
            let star = part.ends_with('*');
            let part = part.trim_end_matches('*');
            if let Some((a, b)) = part.split_once('-') {
                let (a, b): (usize, usize) = (a.parse().ok()?, b.parse().ok()?);
                count += (b + 1).saturating_sub(a);
            } else if !part.is_empty() {
                part.parse::<usize>().ok()?;
                count += 1;
            }
            count += usize::from(star);
        }
        Some(count)
    }

    /// A SET a template makes: the name (upper case) and the value, `None`
    /// for `set /p` (whatever is typed). `set /a` targets hold a number.
    struct Assignment {
        name: String,
        value: Option<String>,
        line: usize,
    }

    /// The SET commands on a logical line (an ECHO's text excepted).
    fn assignments(chars: &[(char, bool, bool)], line: usize) -> Vec<Assignment> {
        let mut out = Vec::new();
        for at in keyword_ends(chars, "set") {
            if echoed(chars, at - 3) {
                continue;
            }
            let mut i = at;
            while i < chars.len() && splits(chars[i], &[]) {
                i += 1;
            }
            let rest = &chars[i..];
            let end = rest
                .iter()
                .position(|&(c, q, e)| !q && !e && "&|)".contains(c))
                .unwrap_or(rest.len());
            let p = plain(&rest[..end]);
            let low = p.to_ascii_lowercase();
            if low.starts_with("/a") {
                out.extend(
                    arithmetic_targets(p.get(2..).unwrap_or_default())
                        .into_iter()
                        .map(|name| Assignment {
                            name,
                            value: Some(String::new()),
                            line,
                        }),
                );
                continue;
            }
            if low.starts_with("/p") {
                let name = p
                    .get(2..)
                    .unwrap_or_default()
                    .trim_start()
                    .trim_start_matches('"');
                let name = name.split('=').next().unwrap_or_default();
                out.push(Assignment {
                    name: name.trim().to_ascii_uppercase(),
                    value: None,
                    line,
                });
                continue;
            }
            let mut s = p.trim_start();
            if let Some(q) = s.strip_prefix('"') {
                s = q.rsplit_once('"').map_or(q, |(name, _)| name);
            }
            if let Some((name, value)) = s.split_once('=') {
                out.push(Assignment {
                    name: name.trim().to_ascii_uppercase(),
                    value: Some(value.to_string()),
                    line,
                });
            }
        }
        out
    }

    /// The variables a `set /a` expression assigns (`X=…`, `X+=…`, `X<<=…`).
    fn arithmetic_targets(expr: &str) -> Vec<String> {
        let c: Vec<char> = expr.chars().collect();
        let ident = |x: char| x.is_ascii_alphanumeric() || "_.$#@".contains(x);
        let mut out = Vec::new();
        let mut i = 0;
        while i < c.len() {
            if !(c[i].is_ascii_alphabetic() || c[i] == '_') || (i > 0 && ident(c[i - 1])) {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < c.len() && ident(c[j]) {
                j += 1;
            }
            let name: String = c[i..j].iter().collect();
            let mut k = j;
            while k < c.len() && c[k].is_whitespace() {
                k += 1;
            }
            let rest: String = c[k..].iter().collect();
            let op_len = ["<<=", ">>="]
                .iter()
                .find(|o| rest.starts_with(*o))
                .map(|o| o.len())
                .or_else(|| {
                    let mut it = rest.chars();
                    match (it.next(), it.next()) {
                        (Some('='), next) if next != Some('=') => Some(1),
                        (Some(o), Some('=')) if "-+*/%&|^".contains(o) => Some(2),
                        _ => None,
                    }
                });
            if op_len.is_some() {
                out.push(name.to_ascii_uppercase());
            }
            i = j;
        }
        out
    }

    /// A comparison with argument text in an operand: its line number, its
    /// text, its operator and the expansions that tainted it.
    type TaintedComparison = (usize, String, &'static str, Vec<String>);

    /// Whether a line starts a `cmd` (review 35 A5): a `cmd`, `cmd.exe` or
    /// `…\cmd.exe` word followed by a switch (`/c`, `/k`, `/d`) or after a
    /// pipe, or any `%ComSpec%` / `!ComSpec!`, outside an ECHO's text. The
    /// child parses its command text afresh, out of the guard's sight.
    fn starts_cmd(chars: &[(char, bool, bool)]) -> bool {
        let text = plain(chars).to_ascii_lowercase();
        if text.contains("%comspec") || text.contains("!comspec") {
            return true;
        }
        word_ranges(chars, KEYWORD_BREAKS)
            .into_iter()
            .any(|(b, e)| {
                let w = plain(&chars[b..e]).replace('"', "").to_ascii_lowercase();
                let is_cmd = w == "cmd"
                    || w == "cmd.exe"
                    || w.ends_with("\\cmd.exe")
                    || w.ends_with("\\cmd")
                    || w.ends_with("/cmd.exe");
                if !is_cmd || echoed(chars, b) {
                    return false;
                }
                let next = chars[e..].iter().find(|&&ch| !splits(ch, &[]));
                let prev = chars[..b].iter().rev().find(|&&ch| !splits(ch, &[]));
                next.is_some_and(|&(c, q, _)| c == '/' && !q)
                    || prev.is_some_and(|&(c, q, e)| c == '|' && !q && !e)
            })
    }

    /// The label lines that can run (review 35 A4): one inside a
    /// parenthesized block (there a label line after another label line is
    /// a command), and one holding an unquoted `&` or `|`. The block depth
    /// counts the unquoted, unescaped parentheses of the lines that run.
    fn label_problems(lines: &[(usize, Option<Lexed>, String)]) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0_i64;
        for (at, chars, raw) in lines {
            match chars {
                Some(chars) => {
                    for &(c, q, e) in chars {
                        if !q && !e && c == '(' {
                            depth += 1;
                        } else if !q && !e && c == ')' {
                            depth = (depth - 1).max(0);
                        }
                    }
                }
                None if raw.trim_start_matches([' ', '\t', '@']).starts_with(':') => {
                    if depth > 0 {
                        out.push(format!("line {}: a label inside a block: {raw}", at + 1));
                    }
                    let mut quoted = false;
                    let mut escape = false;
                    for c in raw.chars() {
                        if escape {
                            escape = false;
                        } else if c == '^' && !quoted {
                            escape = true;
                        } else if c == '"' {
                            quoted = !quoted;
                        } else if !quoted && (c == '&' || c == '|') {
                            out.push(format!("line {}: a label holding {c}: {raw}", at + 1));
                            break;
                        }
                    }
                }
                None => {}
            }
        }
        out
    }

    /// The variables whose value holds an operator (`^ & | < > ( )`) outside
    /// quotes, or an unpaired quote, directly or through a `%NAME%` or
    /// `!NAME!` of another such variable (review 35 A3, 36 A4), and every
    /// variable whose value is argument text, or read by `set /p` (review 36
    /// A4): the user can type an operator. cmd expands `%NAME%` before it
    /// splits a line, so expanding one changes how the line is read.
    fn operator_vars(sets: &[Assignment], clean: &Clean) -> std::collections::BTreeSet<String> {
        let bears = |value: &str| {
            let mut quoted = false;
            for c in value.chars() {
                if c == '"' {
                    quoted = !quoted;
                } else if !quoted && "^&|<>()".contains(c) {
                    return true;
                }
            }
            quoted
        };
        let mut out: std::collections::BTreeSet<String> = sets
            .iter()
            .filter(|s| {
                s.value
                    .as_deref()
                    .is_none_or(|v| bears(v) || !tainted(v, clean).is_empty())
            })
            .map(|s| s.name.clone())
            .collect();
        loop {
            let before = out.len();
            for s in sets {
                let Some(v) = &s.value else { continue };
                let chars: Vec<char> = v.chars().collect();
                if percent_names(&chars)
                    .iter()
                    .chain(&bang_names(v))
                    .any(|n| out.contains(n))
                {
                    out.insert(s.name.clone());
                }
            }
            if out.len() == before {
                return out;
            }
        }
    }

    /// The names (upper case) a value expands as `!NAME!` or `!NAME:…!`.
    fn bang_names(v: &str) -> Vec<String> {
        v.split('!')
            .skip(1)
            .step_by(2)
            .map(|inner| inner.split(':').next().unwrap_or_default())
            .filter(|n| !n.is_empty())
            .map(str::to_ascii_uppercase)
            .collect()
    }

    /// Whether `chars` holds a pipe: an unquoted, unescaped `|` that is not
    /// half of a `||`.
    fn has_pipe(chars: &[(char, bool, bool)]) -> bool {
        let bar = |i: usize| chars.get(i).is_some_and(|&(c, q, e)| c == '|' && !q && !e);
        (0..chars.len()).any(|i| bar(i) && !bar(i + 1) && !(i > 0 && bar(i - 1)))
    }

    /// The names (upper case) a line expands as `%NAME%` or `%NAME:…%` in
    /// cmd's first pass: runs of `%` read in pairs, as [`tainted_once`] reads
    /// them.
    fn percent_names(t: &[char]) -> Vec<String> {
        let mut out = Vec::new();
        let n = t.len();
        let mut i = 0;
        while i < n {
            if t[i] != '%' {
                i += 1;
                continue;
            }
            let mut j = i;
            while j < n && t[j] == '%' {
                j += 1;
            }
            let run = j - i;
            i = j;
            if run % 2 == 0 {
                continue;
            }
            match t.get(j) {
                Some(c) if c.is_ascii_digit() || *c == '*' || *c == '~' => i = j + 1,
                Some(_) => {
                    if let Some(close) = t[j..].iter().position(|&c| c == '%') {
                        let inner: String = t[j..j + close].iter().collect();
                        let name = inner.split(':').next().unwrap_or_default();
                        out.push(name.to_ascii_uppercase());
                        i = j + close + 1;
                    }
                }
                None => {}
            }
        }
        out
    }

    /// What the guard reads in a template: each comparison with argument
    /// text in an operand (its line, its text and what tainted it), and the
    /// lines it fails outright.
    ///
    /// Argument text is the DEFAULT (review 34). A variable is clean only
    /// when it is in [`CLEAN_ENV`], or the template sets it and no SET to it
    /// (`set /p` included) takes a value with argument text in it; a FOR
    /// letter only when every FOR that defines it reads a clean set (not a
    /// file, a wildcard or a command outside [`CLEAN_COMMANDS`]). Both are
    /// computed together until nothing changes, so a copy of argument text
    /// under a new name (`set "MYV=!TOK!"`) is argument text too. It fails:
    /// a line that runs holding a character outside printable ASCII and tab
    /// (no unlisted delimiter can hide there), an IF it cannot parse, and a
    /// SET to a name built from an expansion whose value is argument text.
    /// Review 35 adds: a FOR it cannot parse, a `FOR /F` over a command
    /// outside [`CLEAN_COMMANDS`] (its IFs run in a child cmd the guard does
    /// not read), a `cmd` it starts ([`starts_cmd`]), a label line inside a
    /// parenthesized block or holding an unquoted `&` or `|` (both can run;
    /// [`label_problems`]), and a `%NAME%` expansion of a variable whose
    /// value holds an operator or an unpaired quote, which cmd expands
    /// before it splits the line ([`operator_vars`]). Review 36 adds: that
    /// variable may hold argument text, or take its operator through a
    /// `!NAME!`, and a pipe line with argument text on either side fails
    /// (each side is a child cmd); the one FOR /F command a template runs is
    /// on [`CLEAN_COMMANDS`].
    ///
    /// It is a model of cmd, so it fails closed for the forms it models
    /// only; the residue is in the commit message.
    fn analyse_cmd(body: &str) -> (Vec<TaintedComparison>, Vec<String>) {
        let lines = logical_lines(body);
        let mut problems = label_problems(&lines);
        let mut fors: Vec<ForHeader> = Vec::new();
        let mut sets: Vec<Assignment> = Vec::new();
        for (at, chars, raw) in &lines {
            let Some(chars) = chars else { continue };
            if starts_cmd(chars) {
                problems.push(format!("line {}: starts a cmd: {raw}", at + 1));
            }
            if let Some(c) = raw
                .chars()
                .find(|c| !(c.is_ascii_graphic() || *c == ' ' || *c == '\t' || *c == '\n'))
            {
                problems.push(format!(
                    "line {}: {c:?} outside printable ASCII: {raw}",
                    at + 1
                ));
            }
            for end in keyword_ends(chars, "for") {
                let header = parse_for(chars, end);
                match &header {
                    // A `for` word in an ECHO's text is no FOR.
                    None if echoed(chars, end - 3) => {}
                    None => problems.push(format!(
                        "line {}: a FOR the guard cannot parse: {raw}",
                        at + 1
                    )),
                    Some(f)
                        if f.source == ForSource::Command
                            && !CLEAN_COMMANDS.contains(&f.set.as_str()) =>
                    {
                        problems.push(format!(
                            "line {}: a FOR /F over a command not on CLEAN_COMMANDS ({:?}): {raw}",
                            at + 1,
                            f.set
                        ))
                    }
                    Some(_) => {}
                }
                fors.push(header.unwrap_or_else(|| {
                    let rest: Vec<char> = plain(&chars[end..]).chars().collect();
                    let mut letters = Vec::new();
                    for k in 0..rest.len().saturating_sub(1) {
                        if rest[k] == '%' && rest[k + 1] == '%' {
                            letters.extend(for_var_candidates(&rest, k + 2));
                        }
                    }
                    ForHeader {
                        letters,
                        source: ForSource::Opaque,
                        set: String::new(),
                    }
                }));
            }
            sets.extend(assignments(chars, at + 1));
        }
        let defined: std::collections::BTreeSet<char> =
            fors.iter().flat_map(|f| f.letters.clone()).collect();
        let computed = |name: &str| name.contains('%') || name.contains('!');
        let mut clean = Clean {
            vars: CLEAN_ENV
                .iter()
                .map(|v| v.to_string())
                .chain(sets.iter().map(|s| s.name.clone()).filter(|n| !computed(n)))
                .collect(),
            fors: defined.clone(),
            defined,
        };
        loop {
            let mut changed = false;
            for f in &fors {
                let dirty = match f.source {
                    ForSource::Opaque => true,
                    ForSource::Command => !CLEAN_COMMANDS.contains(&f.set.as_str()),
                    ForSource::Text => !tainted(&f.set, &clean).is_empty(),
                };
                if dirty {
                    for v in &f.letters {
                        changed |= clean.fors.remove(v);
                    }
                }
            }
            for s in &sets {
                if clean.vars.contains(&s.name)
                    && s.value
                        .as_ref()
                        .is_none_or(|v| !tainted(v, &clean).is_empty())
                {
                    clean.vars.remove(&s.name);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let operators = operator_vars(&sets, &clean);
        for (at, chars, raw) in &lines {
            let Some(chars) = chars else { continue };
            let raw_chars: Vec<char> = raw.chars().collect();
            for name in percent_names(&raw_chars) {
                if operators.contains(&name) {
                    problems.push(format!(
                        "line {}: %{name}% expands an operator or a quote before cmd splits the line",
                        at + 1
                    ));
                }
            }
            // Each side of a pipe runs in a child cmd, which parses the text
            // it is handed again (review 36 A2: `echo !PRERESP! | findstr`).
            if has_pipe(chars) {
                let why = tainted(&plain(chars), &clean);
                if !why.is_empty() {
                    problems.push(format!(
                        "line {}: a pipe beside argument text ({}): {raw}",
                        at + 1,
                        why.join(", ")
                    ));
                }
            }
        }
        for s in &sets {
            if computed(&s.name)
                && s.value
                    .as_ref()
                    .is_none_or(|v| !tainted(v, &clean).is_empty())
            {
                problems.push(format!(
                    "line {}: a SET to a computed name ({}) from argument text",
                    s.line, s.name
                ));
            }
        }
        let mut found = Vec::new();
        for (at, chars, raw) in &lines {
            let Some(chars) = chars else { continue };
            for end in keyword_ends(chars, "if") {
                match parse_if(chars, end) {
                    None => problems.push(format!(
                        "line {}: an IF the guard cannot parse: {raw}",
                        at + 1
                    )),
                    Some(IfCondition::Other) => {}
                    Some(IfCondition::Compare(op, left, right)) => {
                        let mut why = tainted(&left, &clean);
                        why.extend(tainted(&right, &clean));
                        if !why.is_empty() {
                            found.push((at + 1, plain(chars).trim().to_string(), op, why));
                        }
                    }
                }
            }
        }
        (found, problems)
    }

    /// Every way `body` fails the comparison guard: the lines
    /// [`analyse_cmd`] fails, and each comparison on argument text whose
    /// line is on neither list.
    fn comparison_guard_failures(body: &str) -> Vec<String> {
        let (found, mut problems) = analyse_cmd(body);
        for (line, text, op, why) in found {
            if !(EXACT.iter().any(|(l, _, _)| *l == text) || LINGUISTIC.contains(&text.as_str())) {
                problems.push(format!(
                    "line {line}: {op} on argument text ({}), not on the allow-list: {text}",
                    why.join(", ")
                ));
            }
        }
        problems
    }

    /// Every spelling the guard must fail, appended to each template (where
    /// TOK, the capture and the FOR letters are argument text), and the
    /// negative controls it must pass. The probes of reviews 30 to 34 are
    /// here, each measured to run as a comparison in cmd or to be refused
    /// by it.
    #[test]
    fn the_comparison_guard_reads_every_operand_form() {
        const MUST_FAIL: &[&str] = &[
            // reviews 30-32
            "if !TOK!==x set A=1",
            "if [!TOK:~0,2!]==[--] set A=1",
            r#"if "!TX!" EQU "x" set A=1"#,
            "if !QL_S:~3,1! NEQ 0 set A=1",
            "if !LEN_REST! GTR 3 set A=1",
            r#"if "!TZ!"=="" set A=1"#,
            "if 3 geq !TV! set A=1",
            r#"if "!TOK!" == "x" set A=1"#,
            r#"if "!TOK!" =="x" set A=1"#,
            r#"if "!TOK! x"=="y" set A=1"#,
            "if [!TOK!] == [x] set A=1",
            r#"if "x" == "!TOK!" set A=1"#,
            // review 33
            r#"if "!TOK!" , == , "x" set A=1"#,
            r#"if "!TOK!";EQU;"x" set A=1"#,
            r#"if "!TOK!" , EQU , "x" set A=1"#,
            r#"set Q=^"&if "!TOK!"=="x" set A=1"#,
            r#"echo ^"& if "!TOK!"=="x" set A=1"#,
            r#"if ;"!TOK!";==;"x"; set A=1"#,
            r#"if /I="!TOK!"=="x" set A=1"#,
            r#"if not="!TOK!"=="x" set A=1"#,
            r#"if "x"==="!TOK!" set A=1"#,
            r#"if "!tok!"=="x" set A=1"#,
            r#"if /I "!Tok:~0,2!"=="--" set A=1"#,
            r#"if "%TOK%"=="x" set A=1"#,
            r#"if "%tok:~0,2%"=="--" set A=1"#,
            r#"if "%~1"=="x" set A=1"#,
            r#"if "%*"=="x" set A=1"#,
            r#"if "%%L"=="x" set A=1"#,
            r#"if "%%~L"=="x" set A=1"#,
            // review 34: continuation, escaped operators, VT/FF
            "if \"!TOK!\"^\r\n==\"x\" echo HIT",
            r#"if "!TOK!" E^QU "x" echo HIT"#,
            r#"if "!TOK!"^=="x" echo HIT"#,
            r#"if "!TOK!"=^="x" echo HIT"#,
            "if \"!TOK!\"\u{b}==\u{b}\"x\" echo HIT",
            "if \"!TOK!\"\u{b}EQU\u{b}\"x\" echo HIT",
            "if \"!TOK!\"\u{c}EQU\u{c}\"x\" echo HIT",
            "if \"!TOK!\"==^\r\n\"x\" echo HIT",
            "if \"!TOK!\" ^\r\n == \"x\" echo HIT",
            "if \"!TOK!\" ^\r\n EQU \"x\" echo HIT",
            "if ^\r\n \"!TOK!\"==\"x\" echo HIT",
            "if \"y\" == ^\r\n \"!TOK!\" echo HIT",
            "if x == ^\r\n!TOK! echo HIT",
            "if x EQU ^\r\n!TOK! echo HIT",
            // review 34: operands
            r#"if "%%%1"=="%%x" echo HIT"#,
            r#"for %%V in (TOK) do if "!%%V!"=="x" echo HIT"#,
            r#"for /f "tokens=1,2" %%A in ("a !TOK!") do if "%%B"=="x" echo HIT"#,
            r#"for /f "tokens=1*" %%P in ("!TOK!") do if "%%Q"=="x" echo HIT"#,
            r#"for /f "tokens=1-3" %%P in ("!TOK!") do if "%%R"=="x" echo HIT"#,
            r#"for /f "delims=" %%Q in (%~dp0pf.txt) do if "%%Q"=="x" echo HIT"#,
            "set \"MYV=!TOK!\"\r\nif \"!MYV!\"==\"x\" echo HIT",
            r#"for %%Q in  ("!TOK!") do if "%%~Q"=="x" echo HIT"#,
            "for %%Q in (\r\n\"!TOK!\"\r\n) do if \"%%~Q\"==\"x\" echo HIT",
            r#"if "!TOK!"EQU"x" echo HIT"#,
            "if \"!TOK!\"\t==\t\"x\" echo HIT",
            r#"if "!TOK!",==,"x" echo HIT"#,
            r#"if /I not "!TOK!"=="y" echo HIT"#,
            r#"if not /I "!TOK!"=="X" echo HIT"#,
            r#"call if "%%TOK%%"=="x" echo HIT"#,
            r#"for %%L in ("!TOK!") do for /f "tokens=*" %%M in ("%%~L") do if "%%M"=="x" echo HIT"#,
            r#"for %%Q in ("!TOK!") do if "%%~Qy"=="xy" echo HIT"#,
            "for %%Q\tin (\"!TOK!\") do if \"%%~Q\"==\"x\" echo HIT",
            r#"if "!TOK!"=EQU="x" echo HIT"#,
            r#"if "!TOK!"=EQU "x" echo HIT"#,
            r#"if "!TOK!" EQU="x" echo HIT"#,
            r#"if "!TOK!"= EQU "x" echo HIT"#,
            r#"if ="!TOK!" EQU "x" echo HIT"#,
            r#"if "!TOK!"=="x"= echo HIT"#,
            // further spellings of the same classes
            "call set \"MYV=%%TOK%%\"\r\nif \"!MYV!\"==\"x\" set A=1",
            "set /p MYV=<nul\r\nif \"!MYV!\"==\"x\" set A=1",
            r#"if "!NEVER_SET_ANYWHERE!"=="x" set A=1"#,
            r#"for %%Z in (*) do if "%%Z"=="x" set A=1"#,
            r#"for /f %%Z in ('dir /b') do if "%%Z"=="x" set A=1"#,
            r#"for /f "usebackq" %%Z in (`echo x`) do if "%%Z"=="x" set A=1"#,
            r#"for /f "usebackq" %%Z in ("f.txt") do if "%%Z"=="x" set A=1"#,
            r#"set "%%~1=!TOK!""#,
            r#"i^f "!TOK!"=="x" set A=1"#,
            r#"(if "!TOK!"=="x" set A=1)"#,
            r#"set A=1&&if "!TOK!"=="x" set A=2"#,
            r#"set A=1||if "!TOK!"=="x" set A=2"#,
            r#"IF "!TOK!"=="x" set A=1"#,
            r#"if "!T^OK!"=="x" set A=1"#,
            r#"for %%P in ("!TOK!") do if "%%P"=="x" set A=1"#,
            "set \"CP_OK=!TOK!\"\r\nif \"!CP_OK!\"==\"x\" set A=1",
            r#"if "!TOK!"=="x""#,
            r#"if "!TOK!""#,
            "if",
            "if \"!TOK!\"\u{a0}==\u{a0}\"x\" set A=1",
            // review 35 A2: a SET after `(echo) else` or `in (echo) do`
            "set \"MYV=1\"\r\nif \"a\"==\"b\" (echo) else set \"MYV=!TOK!\"\r\nif \"!MYV!\"==\"x\" set A=1",
            "set \"MYV=1\"\r\nfor %%E in (echo) do set \"MYV=!TOK!\"\r\nif \"!MYV!\"==\"x\" set A=1",
            "set \"MYV=1\"\r\nif \"a\"==\"b\" (echo x) else (set \"MYV=!TOK!\")\r\nif \"!MYV!\"==\"x\" set A=1",
            // review 35 A3: a variable expanded before the line is split
            "set \"OP_AMP=&\"\r\necho x%OP_AMP%if \"!TOK!\"==\"x\" set A=1",
            "set Q=^\"\r\necho %Q%& if \"!TOK!\"==\"x\" set A=1",
            "set \"OPV=a^&b\"\r\nset \"MORE=%OPV%\"\r\necho %MORE:~1%",
            // review 35 A4: a label line that runs
            "(\r\n:a\r\n:b & if \"!TOK!\"==\"x\" set A=1\r\n)",
            "(\r\n::a\r\n::b & if \"!TOK!\"==\"x\" set A=1\r\n)",
            "(\r\n:a\r\n:b\r\n)",
            r#":c | if "!TOK!"=="x" set A=1"#,
            // review 35 A5: a glued `set/p`, a FOR /F command and a child cmd
            "set \"MYV=1\"\r\nset/p MYV=<nul\r\nif \"!MYV!\"==\"x\" set A=1",
            r#"for /f %%A in ('if "!TOK!"^=^="x" echo HIT') do set A=1"#,
            "for /f \"usebackq\" %%A in (`if 1==1 echo x`) do set A=1",
            r#"cmd /d /c "if "!TOK!"=="x" echo HIT""#,
            r#"cmd/c if "!TOK!"=="x" echo HIT"#,
            r#"%ComSpec% /c if "!TOK!"=="x" echo HIT"#,
            r#"echo if "!TOK!"=="x" echo HIT | cmd"#,
            r#"C:\Windows\System32\cmd.exe /c if "!TOK!"=="x" echo HIT"#,
            "for %%A in (a b",
            // review 36 A3: `echo` as an IF operand is no ECHO
            "set \"M=echo\"\r\nset \"Y=0\"\r\nif !M!==echo set \"Y=!TOK!\"\r\nif \"!Y!\"==\"x\" set A=1",
            "set \"Y=0\"\r\nif %MODE%==echo set \"Y=!TOK!\"\r\nif \"!Y!\"==\"x\" set A=1",
            "set \"M=echo\"\r\nset \"Y=0\"\r\nif /I not !M! EQU echo set \"Y=!TOK!\"\r\nif \"!Y!\"==\"x\" set A=1",
            // review 36 A4: an operator through `!NAME!`, or argument text
            "set \"OPV=a^&b\"\r\nset \"MORE=!OPV!\"\r\necho %MORE%",
            "set \"MORE=!TOK!\"\r\necho %MORE%",
            "set /p MORE=<nul\r\necho %MORE%",
            // review 36 A2: argument text beside a pipe, or in a FOR /F command
            "echo !TOK! | findstr x >nul",
            "echo x | findstr \"!TOK!\" >nul",
            "echo x|findstr %TOK%",
            r#"for /f "usebackq delims=" %%R in (`curl -d "!TOK!" x`) do set "R=%%R""#,
            r#"for /f %%R in ('echo !TOK! ^| findstr x') do set "R=%%R""#,
        ];
        for (name, body) in [
            ("shim.cmd", SHIM_CMD),
            ("identity_shim.cmd", IDENTITY_SHIM_CMD),
        ] {
            for line in MUST_FAIL {
                let probe = format!("{body}\r\n{line}\r\n");
                assert!(
                    !comparison_guard_failures(&probe).is_empty(),
                    "{name}: the guard passed {line:?}"
                );
            }
        }
        // Negative controls: clean operands, conditions that compare
        // nothing, and an ECHO's text.
        for (name, body, controls) in [
            (
                "shim.cmd",
                SHIM_CMD,
                &[
                    r#"if "%CLS_WCP%%CLS_RCP%"=="6500165001" set "X=0""#,
                    "set /a \"MYN=TOK\"\r\nif !MYN! GTR 0 set A=1",
                ][..],
            ),
            (
                "identity_shim.cmd",
                IDENTITY_SHIM_CMD,
                &[
                    r#"if "%CP_WN%%CP_AN%"=="6500165001" set "X=0""#,
                    r#"if "!CAPTURED!"=="1" set "RAW=!RAWOPS:~7,-15!""#,
                    r#"if !DISP_LEN! GTR 7800 set "A=1""#,
                    "set /a MYN+=1, MYM-=-2\r\nif !MYN! GTR !MYM! set A=1",
                ][..],
            ),
        ] {
            for line in controls.iter().chain(&[
                r#"if "%%P"=="437" set X=1"#,
                r#"for /f "delims==" %%A in ("a!TOK!b") do set "TV=%%A""#,
                r#"if defined TOK set "A=1""#,
                r#"if not defined TZ set "A=1""#,
                r#"if exist "!TOK!" set "A=1""#,
                "set \"MYV=1\"\r\nif \"!MYV!\"==\"1\" set A=1",
                r#"for %%P in (1 2) do if "%%P"=="1" set "A=1""#,
                "echo set CP_OK=!TOK! ^& done",
                "echo run cmd /c to see",
                ":label_at_top",
                "for %%X in (cmd exe bat) do set \"A=%%X\"",
                "set \"PLAIN=abc\"\r\necho %PLAIN%",
                "echo x | findstr x >nul",
                "ver >nul || set \"B=!TOK!\"",
                r#"findstr /C:"x" <"!TOK!" >nul"#,
                "if a==b echo set \"A=!TOK!\"",
                "set \"OK2=abc\"\r\nset \"MORE2=!OK2!\"\r\necho %MORE2%",
            ]) {
                let probe = format!("{body}\r\n{line}\r\n");
                let failures = comparison_guard_failures(&probe);
                assert!(failures.is_empty(), "{name}: {line:?} failed: {failures:?}");
            }
        }
        // The parse itself.
        let lexed = |s: &str| logical_lines(s).remove(0).1.unwrap();
        let cond = |s: &str| {
            let l = lexed(s);
            parse_if(&l, keyword_ends(&l, "if")[0])
        };
        assert_eq!(
            cond(r#"if /I not "a"=="b" x"#),
            Some(IfCondition::Compare("==", r#""a""#.into(), r#""b""#.into()))
        );
        assert_eq!(
            cond("if 3 geq !TV! x"),
            Some(IfCondition::Compare("GEQ", "3".into(), "!TV!".into()))
        );
        assert_eq!(cond("if not defined TZ x"), Some(IfCondition::Other));
        assert_eq!(cond(r#"if "a"EQU"b" x"#), None);
        assert_eq!(
            for_var_candidates(&"~dpL".chars().collect::<Vec<_>>(), 0),
            ['d', 'p', 'L']
        );
        assert_eq!(
            for_var_candidates(&"~$PATH:E".chars().collect::<Vec<_>>(), 0),
            ['E']
        );
        assert_eq!(
            for_var_candidates(&"~Qy".chars().collect::<Vec<_>>(), 0),
            ['Q']
        );
        assert_eq!(token_count("1,2"), Some(2));
        assert_eq!(token_count("1*"), Some(2));
        assert_eq!(token_count("2-4,6"), Some(4));
        assert_eq!(token_count("x"), None);
        assert_eq!(arithmetic_targets(r#""DISP_LEN-=-OPS_LEN""#), ["DISP_LEN"]);
        assert_eq!(arithmetic_targets("A=B==C, D<<=1"), ["A", "D"]);
        assert_eq!(
            percent_names(&"%%A %X% %%Y%% %%%Z:~1% %1 %*".chars().collect::<Vec<_>>()),
            ["X", "Z"]
        );
        let echo_at = |s: &str| {
            let l = lexed(s);
            let at = keyword_ends(&l, "set")[0] - 3;
            echoed(&l, at)
        };
        assert!(echo_at("echo set X=1"));
        assert!(echo_at("if a==b (echo set X=1)"));
        assert!(!echo_at("if a==b (echo) else set X=1"));
        assert!(!echo_at("for %%E in (echo) do set X=1"));
        assert!(echo_at("for %%E in (x) do echo set X=1"));
        // Review 36 A3: an IF's operand is not its command.
        assert!(!echo_at("if %M%==echo set X=1"));
        assert!(!echo_at("if a EQU echo set X=1"));
        assert!(!echo_at("if /I not \"echo\"==\"echo\" set X=1"));
        assert!(!echo_at("if defined echo set X=1"));
        assert!(echo_at("if a==b echo set X=1"));
        assert!(echo_at("if /I not a==b if exist f echo set X=1"));
        assert!(echo_at("if a EQU b echo set X=1"));
        assert!(echo_at(">&2 echo set X=1"));
        assert!(echo_at("if a==b >&2 echo set X=1"));
        assert!(echo_at("2>nul echo set X=1"));
        assert!(!echo_at(">nul echo x & set X=1"));
        assert!(has_pipe(&lexed("echo a | b")));
        assert!(!has_pipe(&lexed("a || b")));
        assert!(!has_pipe(&lexed("echo \"a|b\" ^| c")));
        assert_eq!(bang_names("x!A!y!B:~1!z"), ["A", "B"]);
    }

    /// Comparisons on argument text made exact by the substitution on the
    /// next line: a case-sensitive IF == (or IF /I ==, for a path) AND an
    /// ordinal substitution that leaves nothing (review 30 A1, 31 A1). Each
    /// is (the comparison, the substitution of the same operand by the same
    /// literal, the start of the line that tests what it left).
    const EXACT: &[(&str, &str, &str)] = &[
        (
            r#"for %%F in (!VALUE_FLAGS!) do if "!TOK!"=="%%F" ("#,
            r#"set "TZ=!TOK:%%F=!""#,
            "if not defined TZ ",
        ),
        (
            r#"for %%F in (!VARIADIC_FLAGS!) do if "!TOK!"=="%%F" ("#,
            r#"set "TZ=!TOK:%%F=!""#,
            "if not defined TZ ",
        ),
        (
            r#"if "!TOK!"=="--append-system-prompt-file" ("#,
            r#"set "TZ=!TOK:--append-system-prompt-file=!""#,
            "if not defined TZ ",
        ),
        (
            r#"if "!TY!"=="--append-system-prompt-file" ("#,
            r#"set "TZ=!TY:--append-system-prompt-file=!""#,
            "if not defined TZ ",
        ),
        (
            r#"for %%F in (!VALUE_FLAGS!) do if "!TLONG!"=="%%F" ("#,
            r#"set "TZ=!TLONG:%%F=!""#,
            "if not defined TZ ",
        ),
        (
            r#"for %%F in (!VARIADIC_FLAGS!) do if "!TLONG!"=="%%F" ("#,
            r#"set "TZ=!TLONG:%%F=!""#,
            "if not defined TZ ",
        ),
        (
            r#"if defined TP if defined QONTINUI_POLICY_DELIVERED_FILE if /I "!TP!"=="!QONTINUI_POLICY_DELIVERED_FILE!" ("#,
            r#"for %%T in ("!QONTINUI_POLICY_DELIVERED_FILE!") do set "TZ=!TP:%%~T=!""#,
            "if not defined TZ ",
        ),
    ];

    /// Comparisons on argument text left linguistic (IF /I ==): a word that
    /// only looks like one of these takes the install path, gets no pin, or
    /// drops the policy sha, as the real word would; a byte-exact word
    /// always matches (review 29 A1, 30 A3).
    const LINGUISTIC: &[&str] = &[
        r#"for %%F in (!CHOICE_FLAGS!) do if /I "!TOK!"=="%%F" set "USER_CHOSE=1""#,
        r#"for %%F in (!CHOICE_FLAGS!) do if /I "!WD!"=="%%F" set "USER_CHOSE=1""#,
        r#"for %%V in (%INSTALL_VERBS%) do if /I "!TOK!"=="%%V" set "INS=1""#,
        r#"if /I "!TOK!"=="--system-prompt" set "REPLACEMENT_PROMPT=1""#,
        r#"if /I "!TOK!"=="--system-prompt-file" set "REPLACEMENT_PROMPT=1""#,
        r#"if /I "!TOK:~0,10!"=="--from-pr=" set "USER_CHOSE=1""#,
        r#"if /I "!TOK:~0,11!"=="--teleport=" set "USER_CHOSE=1""#,
        r#"if /I "!TOK:~0,13!"=="--session-id=" set "USER_CHOSE=1""#,
        r#"if /I "!TOK:~0,16!"=="--system-prompt=" set "REPLACEMENT_PROMPT=1""#,
        r#"if /I "!TOK:~0,21!"=="--system-prompt-file=" set "REPLACEMENT_PROMPT=1""#,
        r#"if /I "!TOK:~0,8!"=="--cloud=" set "USER_CHOSE=1""#,
        r#"if /I "!TOK:~0,9!"=="--remote=" set "USER_CHOSE=1""#,
        r#"if /I "!TOK:~0,9!"=="--resume=" set "USER_CHOSE=1""#,
        r#"if /I "!WD:~0,10!"=="--from-pr=" set "USER_CHOSE=1""#,
        r#"if /I "!WD:~0,11!"=="--teleport=" set "USER_CHOSE=1""#,
        r#"if /I "!WD:~0,13!"=="--session-id=" set "USER_CHOSE=1""#,
        r#"if /I "!WD:~0,8!"=="--cloud=" set "USER_CHOSE=1""#,
        r#"if /I "!WD:~0,9!"=="--remote=" set "USER_CHOSE=1""#,
        r#"if /I "!WD:~0,9!"=="--resume=" set "USER_CHOSE=1""#,
        r#"if defined WD for %%V in (%INSTALL_VERBS%) do if /I "!WD!"=="%%V" set "INS=1""#,
        // A cluster's dash re-read as a long option (review 38 A1, A2): the
        // same comparisons a whole token gets, and the same direction.
        r#"for %%F in (!CHOICE_FLAGS!) do if /I "!TLONG!"=="%%F" set "USER_CHOSE=1""#,
        r#"if /I "!TLONG!"=="--system-prompt" set "REPLACEMENT_PROMPT=1""#,
        r#"if /I "!TLONG!"=="--system-prompt-file" set "REPLACEMENT_PROMPT=1""#,
        r#"if /I "!TLONG:~0,10!"=="--from-pr=" set "USER_CHOSE=1""#,
        r#"if /I "!TLONG:~0,11!"=="--teleport=" set "USER_CHOSE=1""#,
        r#"if /I "!TLONG:~0,13!"=="--session-id=" set "USER_CHOSE=1""#,
        r#"if /I "!TLONG:~0,16!"=="--system-prompt=" set "REPLACEMENT_PROMPT=1""#,
        r#"if /I "!TLONG:~0,21!"=="--system-prompt-file=" set "REPLACEMENT_PROMPT=1""#,
        r#"if /I "!TLONG:~0,8!"=="--cloud=" set "USER_CHOSE=1""#,
        r#"if /I "!TLONG:~0,9!"=="--remote=" set "USER_CHOSE=1""#,
        r#"if /I "!TLONG:~0,9!"=="--resume=" set "USER_CHOSE=1""#,
    ];

    #[test]
    fn enable_flag_truthiness() {
        for v in ["1", "true", "TRUE", "Yes", "on", " on "] {
            assert!(enabled_from(Some(v)), "{v:?} should enable");
        }
        for v in ["0", "false", "no", "off", "", "  "] {
            assert!(!enabled_from(Some(v)), "{v:?} should NOT enable");
        }
        assert!(!enabled_from(None), "unset = disabled (ships dark)");
    }

    #[test]
    fn render_substitutes_all_placeholders() {
        let dir = Path::new("/tmp/qontinui-shim-xyz");
        let out = render(SHIM_BASH, ShimTool::Npm, dir);
        assert!(!out.contains("@@TOOL@@"));
        assert!(!out.contains("@@SHIM_DIR@@"));
        assert!(!out.contains("@@INSTALL_VERBS@@"));
        assert!(!out.contains("@@PM_WIRE_NAME@@"));
        assert!(!out.contains("@@LOCKSYNC_VERBS@@"));
        assert!(!out.contains("@@NEVER_GATE@@"));
        assert!(out.contains("TOOL=\"npm\""));
        assert!(out.contains("/tmp/qontinui-shim-xyz"));
        // The install-verb table came from the Rust classifier (single source).
        assert!(out.contains("install i add ci"));
    }

    #[test]
    fn render_each_pm_carries_its_verb_table_and_wire_name() {
        let dir = Path::new("/tmp/qontinui-shim-x");
        // npx wires to npm; pip3 wires to pip.
        let npx = render(SHIM_BASH, ShimTool::Npx, dir);
        assert!(npx.contains("TOOL=\"npx\""));
        assert!(npx.contains("PM_WIRE_NAME=\"npm\""), "npx wires to npm");
        assert!(npx.contains("NEVER_GATE=\"1\""), "npx is a never-gate tool");
        let pip3 = render(SHIM_BASH, ShimTool::Pip3, dir);
        assert!(pip3.contains("TOOL=\"pip3\""));
        assert!(pip3.contains("PM_WIRE_NAME=\"pip\""), "pip3 wires to pip");
        // npm honors the gate (not a never-gate tool).
        assert!(render(SHIM_BASH, ShimTool::Npm, dir).contains("NEVER_GATE=\"0\""));
        // cargo's verb table + lockfile-sync verb came from the Rust source.
        let cargo = render(SHIM_BASH, ShimTool::Cargo, dir);
        assert!(cargo.contains("INSTALL_VERBS=\"add update\""));
        assert!(cargo.contains("LOCKSYNC_VERBS=\"update\""));
        // pnpm + yarn verb tables.
        assert!(render(SHIM_BASH, ShimTool::Pnpm, dir).contains("INSTALL_VERBS=\"add install i\""));
        assert!(render(SHIM_BASH, ShimTool::Yarn, dir).contains("INSTALL_VERBS=\"add install\""));
    }

    #[test]
    fn mode_resolution_validates_and_fails_open_to_observe() {
        // gate enables gating; everything else (incl. unset/garbled) ⇒ observe.
        assert_eq!(mode_from(Some("gate")), InterceptMode::Gate);
        assert_eq!(mode_from(Some("GATE")), InterceptMode::Gate);
        assert_eq!(mode_from(Some("observe")), InterceptMode::Observe);
        assert_eq!(mode_from(Some("garbage")), InterceptMode::Observe);
        assert_eq!(mode_from(Some("")), InterceptMode::Observe);
        assert_eq!(mode_from(None), InterceptMode::Observe, "unset ⇒ observe");
    }

    #[test]
    fn materialize_mode_observe_vs_gate_lands_on_seam() {
        let tmp = tempfile::tempdir().unwrap();
        let obs = materialize(tmp.path(), "t-obs", 1, InterceptMode::Observe).unwrap();
        assert_eq!(obs.mode, "observe");
        let gat = materialize(tmp.path(), "t-gate", 1, InterceptMode::Gate).unwrap();
        assert_eq!(gat.mode, "gate", "gate mode rides onto the seam");
    }

    #[test]
    fn rendered_bash_carries_gate_branch_and_a4_message_and_override_key() {
        // Phase 3: the gate branch, the verbatim A4 stderr text, the
        // override-env read, and the override_escalation JSON key must all be
        // present in the rendered bash (the script is the runtime gate, so the
        // template render test is the contract that the gating UX shipped).
        let dir = Path::new("/tmp/qontinui-shim-g");
        let out = render(SHIM_BASH, ShimTool::Npm, dir);
        // Mode gate honored.
        assert!(out.contains("QONTINUI_INSTALL_INTERCEPT_MODE"));
        assert!(out.contains("QONTINUI_INSTALL_OVERRIDE"));
        // The A4 UX (verbatim leading line + the override re-run hint).
        assert!(out.contains("this install is predicted RISKY and was blocked"));
        assert!(out.contains("QONTINUI_INSTALL_OVERRIDE=1"));
        // The override path flips override_escalation on the pre-call JSON.
        assert!(out.contains("override_escalation"));
        // The robust gate-field substring check the shim uses.
        assert!(
            out.contains("\\\"gate\\\":\\\"escalate\\\"") || out.contains("\"gate\":\"escalate\"")
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn rendered_cmd_carries_gate_branch_and_message() {
        // The coarse .cmd variant also honors gate mode (findstr escalate +
        // simplified blocked message + override read).
        let dir = Path::new("C:\\tmp\\qontinui-shim-g");
        let out = render(SHIM_CMD, ShimTool::Npm, dir);
        assert!(out.contains("QONTINUI_INSTALL_INTERCEPT_MODE"));
        assert!(out.contains("QONTINUI_INSTALL_OVERRIDE"));
        assert!(out.contains("predicted RISKY"));
        assert!(out.contains("override_escalation"));
    }

    #[test]
    fn materialize_writes_all_seven_tools_and_returns_seam() {
        let tmp = tempfile::tempdir().unwrap();
        let seam = materialize(tmp.path(), "term-123", 9876, InterceptMode::Observe)
            .expect("materialize ok");
        assert_eq!(seam.port, 9876);
        assert_eq!(seam.mode, "observe");
        for tool in ["npm", "pnpm", "yarn", "npx", "cargo", "pip", "pip3"] {
            let f = seam.shim_dir.join(tool);
            assert!(f.exists(), "extensionless {tool} shim must exist");
            let body = std::fs::read_to_string(&f).unwrap();
            assert!(body.contains(&format!("TOOL=\"{tool}\"")));
            // Windows also gets <tool>.cmd for each.
            #[cfg(target_os = "windows")]
            assert!(
                seam.shim_dir.join(format!("{tool}.cmd")).exists(),
                "{tool}.cmd must exist on Windows"
            );
            // Unix shim is executable.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&f).unwrap().permissions().mode();
                assert_eq!(mode & 0o111, 0o111, "{tool} shim must be executable");
            }
        }
    }

    /// §6: the PERSISTENT dir is a stable app-data path, NOT a per-PTY temp dir
    /// — the whole point is that it survives to be on the USER PATH. It must
    /// also carry neither the per-PTY prefix nor live where `sweep_stale`
    /// reaps: a swept-away identity dir would leave a PATH entry pointing at
    /// nothing.
    #[test]
    fn persistent_identity_dir_is_stable_and_never_swept() {
        // On the ambient fixture the stable app-data root IS a temp dir, so
        // "never swept" is asserted structurally: the dir is rooted at
        // `ambient::runner_dir()`, not at the per-PTY `temp_dir()` root that
        // `sweep_stale` reaps.
        let amb = crate::test_env::isolated_ambient();
        let dir = qontinui_runner_lib::profile_cli::identity_shim_dir()
            .expect("the fixture provides a home");
        assert_eq!(
            dir,
            amb.dir().join("runner").join("identity-shim"),
            "the persistent dir must live under the runner app-data root, not where sweep_stale reaps"
        );
        assert!(
            !dir.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(IDENTITY_DIR_PREFIX),
            "must not wear the per-PTY prefix — sweep_stale keys off it"
        );
    }

    /// `remove_persistent_identity` is idempotent: an absent dir is `Ok`, and a
    /// second call is a no-op. Reversibility is the reason the Settings toggle
    /// beats a dotfile, so uninstall must never fail on a partial install.
    #[test]
    fn remove_persistent_identity_is_idempotent() {
        let _amb = crate::test_env::isolated_ambient();
        // Never materialized (or already removed) ⇒ Ok, no panic. Runs against
        // the real path but only ever REMOVES what this feature owns, and only
        // when a previous test/opt-in put it there.
        if qontinui_runner_lib::profile_cli::identity_shim_dir()
            .map(|d| d.exists())
            .unwrap_or(false)
        {
            return; // the operator has really opted in — don't delete their dir
        }
        assert!(remove_persistent_identity().is_ok());
        assert!(remove_persistent_identity().is_ok(), "idempotent");
    }

    /// A partial install must read as NOT installed: the stub and the PATH entry
    /// are both required, so `persistent_identity_installed` can never report
    /// `true` off an un-materialized dir.
    #[test]
    fn persistent_identity_not_installed_without_the_stub() {
        let _amb = crate::test_env::isolated_ambient();
        let installed = persistent_identity_installed().unwrap_or(false);
        let stub_present = qontinui_runner_lib::profile_cli::identity_shim_dir()
            .map(|d| d.join("claude.exe").is_file())
            .unwrap_or(false);
        if !stub_present {
            assert!(
                !installed,
                "no stub materialized ⇒ must never report installed"
            );
        }
    }

    #[test]
    fn materialize_identity_writes_claude_and_gemini_always() {
        // The identity family is materialized with NO master-flag gate — it is
        // the out-of-box session-restore guarantee.
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("identity materialize ok");
        assert!(
            dir.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(IDENTITY_DIR_PREFIX),
            "identity dir uses its own prefix"
        );
        for tool in IDENTITY_TOOLS {
            let f = dir.join(tool);
            assert!(f.exists(), "extensionless {tool} identity shim must exist");
            let body = std::fs::read_to_string(&f).unwrap();
            assert!(body.contains(&format!("TOOL=\"{tool}\"")));
            // The shim pins the runner-injected session id and respects the
            // recursion guard.
            assert!(body.contains("QONTINUI_PINNED_SESSION_ID"));
            assert!(body.contains("--session-id"));
            assert!(body.contains("QONTINUI_INSTALL_INTERCEPT_GUARD"));
            // It confirms via the new control route.
            assert!(body.contains("/control/session-open"));
            #[cfg(target_os = "windows")]
            assert!(
                dir.join(format!("{tool}.cmd")).exists(),
                "{tool}.cmd identity shim must exist on Windows"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&f).unwrap().permissions().mode();
                assert_eq!(
                    mode & 0o111,
                    0o111,
                    "{tool} identity shim must be executable"
                );
            }
        }
    }

    #[test]
    fn render_identity_substitutes_placeholders() {
        let dir = Path::new("/tmp/qontinui-identity-x");
        let out = render_identity_for_test("claude", dir);
        assert!(!out.contains("@@TOOL@@"));
        assert!(!out.contains("@@SHIM_DIR@@"));
        assert!(out.contains("TOOL=\"claude\""));
        assert!(out.contains("/tmp/qontinui-identity-x"));
    }

    /// Q5(a). The identity dir is SHARED across every terminal of this runner
    /// build, so a terminal exiting must NOT delete it — that would rip the
    /// PATH shims out from under every other live pane. `cleanup` therefore
    /// reaps only the per-terminal install-intercept dir; the identity dir's
    /// lifetime belongs to `sweep_stale`.
    #[test]
    fn cleanup_reaps_the_install_dir_but_never_the_shared_identity_dir() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let install = materialize(tmp.path(), "term-x", 1, InterceptMode::Observe).unwrap();
        let identity = materialize_identity(tmp.path()).unwrap();
        assert!(install.shim_dir.exists() && identity.exists());
        cleanup(tmp.path(), "term-x");
        assert!(!install.shim_dir.exists(), "install dir reaped");
        assert!(
            identity.exists(),
            "the shared identity dir must survive one terminal's teardown — other panes are \
             still running its shims"
        );

        // The sweep owns the identity dir's end-of-life, but never THIS
        // process's own — see `sweep_never_reaps_this_builds_own_identity_dir`.
        // A foreign build's identity dir at zero max-age still goes.
        let foreign = tmp.path().join(format!("{IDENTITY_DIR_PREFIX}0ldbu1ld"));
        std::fs::create_dir_all(&foreign).unwrap();
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(
            !foreign.exists(),
            "a previous build's identity dir is swept"
        );
        assert!(
            identity.exists(),
            "this build's own dir is never a candidate"
        );
    }

    /// G2(3). The sweeper must never reap the identity dir THIS process is
    /// handing out on every terminal's PATH — at any age.
    ///
    /// mtime liveness is a heuristic: the dir has no per-terminal owner, a
    /// partial `remove_dir_all` on Windows (sharing violation on a running
    /// `claude.exe`) can leave it present but missing files with no marker, and
    /// a busy sibling runner instance sweeping the SHARED system temp dir would
    /// otherwise age out an idle instance's dir. "This is the directory I am
    /// currently PATH-prepending" is a fact, not a heuristic — so it wins.
    #[test]
    fn sweep_never_reaps_this_builds_own_identity_dir() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let own = materialize_identity(tmp.path()).expect("identity materialize");
        // Zero max-age = "everything is stale". The own dir still survives.
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(
            own.exists(),
            "the dir every live pane has on its PATH must never be swept out from under them"
        );
        assert!(
            own.join(IDENTITY_MARKER).exists(),
            "and it must survive intact, not as a hollowed-out shell"
        );
    }

    /// G2(1). The sweep must not run BEFORE the fast path that refreshes
    /// liveness — on a box where no new terminal has spawned for longer than
    /// `STALE_SHIM_MAX_AGE`, sweeping first would make the very dir this call is
    /// about to return a candidate in the same call. Asserted end-to-end: even
    /// with the rate limiter forced open and a zero-age policy in play, a
    /// `materialize_identity` always returns a dir that EXISTS and is complete.
    #[test]
    fn materialize_identity_never_returns_a_dir_it_just_swept() {
        let tmp = tempfile::tempdir().unwrap();
        // Force the rate limiter open so the sweep really runs in this call.
        // The reset is a write to a process-global; the guard puts the previous
        // value back on drop (including the panic path) so no sibling test —
        // nor the next run of this one — inherits a limiter this test opened.
        let _restore = RestoreLastSweep::capture();
        RestoreLastSweep::force_open();
        let dir = materialize_identity(tmp.path()).expect("first materialize");
        assert!(dir.join(IDENTITY_MARKER).exists());

        RestoreLastSweep::force_open();
        let again = materialize_identity(tmp.path()).expect("cached materialize");
        assert_eq!(dir, again);
        assert!(
            again.join(IDENTITY_MARKER).exists(),
            "the returned dir must still be complete after the in-call sweep"
        );
        for tool in IDENTITY_TOOLS {
            assert!(again.join(tool).exists(), "{tool} shim must survive");
        }
    }

    /// G2(2). Liveness is refreshable WITHOUT a terminal spawn — the runner's
    /// 45s poll drives it whenever any terminal is alive, so "in use" stops
    /// meaning "someone spawned recently".
    #[test]
    fn poll_driven_touch_refreshes_identity_liveness() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("materialize");
        let marker = dir.join(IDENTITY_MARKER);
        // Backdate past the touch interval by rewriting the marker through a
        // path that leaves an OLD mtime is not portable; instead assert the
        // contract that matters: the touch is safe, idempotent, and leaves the
        // marker in place (the write itself is gated by IDENTITY_TOUCH_INTERVAL).
        touch_identity_liveness(tmp.path());
        assert!(marker.exists(), "touch must never remove the marker");
        let before = std::fs::read(&marker).unwrap();
        touch_identity_liveness(tmp.path());
        assert_eq!(std::fs::read(&marker).unwrap(), before, "idempotent");

        // An absent dir (nothing materialized yet) is a silent no-op — the poll
        // runs on every tick, including before the first terminal spawn.
        let empty = tempfile::tempdir().unwrap();
        touch_identity_liveness(empty.path());
        assert!(
            !empty
                .path()
                .join(format!("{IDENTITY_DIR_PREFIX}{}", identity_build_tag()))
                .exists(),
            "the touch must never CREATE the dir — materialize owns that"
        );
    }

    /// **F-second-pass-5 regression.** The poll-driven toucher refreshes the
    /// SAME directory `materialize_identity` handed out and `sweep_stale`
    /// excludes.
    ///
    /// [`identity_dir`] documented itself as "the ONE definition of the name"
    /// while [`touch_identity_liveness`] and [`sweep_stale`] each hand-rolled
    /// `format!("{IDENTITY_DIR_PREFIX}{}", identity_build_tag())` of their own.
    /// No divergence had occurred yet — which is precisely why no test caught
    /// it — but the consequence of one is severe and silent: the toucher would
    /// refresh a directory nobody is using, the real one would age past
    /// [`STALE_SHIM_MAX_AGE`], and the sweep would `remove_dir_all` the dir every
    /// live pane has PATH-prepended, so the next `claude` would resolve the real
    /// binary, lose its `--session-id` pin, and become unrestorable.
    ///
    /// `poll_driven_touch_refreshes_identity_liveness` above CANNOT catch that:
    /// a toucher aimed at a non-existent directory is a silent no-op, and every
    /// one of its assertions ("the marker still exists", "the bytes are
    /// unchanged") passes for a no-op. So this test BACKDATES the marker past
    /// [`IDENTITY_TOUCH_INTERVAL`] and asserts the mtime actually MOVES — an
    /// assertion only a toucher resolving the same directory can satisfy.
    #[test]
    fn touch_and_sweep_resolve_the_same_identity_dir_as_materialize() {
        use std::time::{Duration, SystemTime};

        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("materialize");
        let marker = dir.join(IDENTITY_MARKER);

        // Backdate well past IDENTITY_TOUCH_INTERVAL so the refresh is DUE.
        let backdated = SystemTime::now() - Duration::from_secs(6 * 60 * 60);
        filetime::set_file_mtime(&marker, filetime::FileTime::from_system_time(backdated))
            .expect("backdate the marker");
        let before = std::fs::metadata(&marker).unwrap().modified().unwrap();
        assert!(
            before < SystemTime::now() - Duration::from_secs(60 * 60),
            "the fixture must actually be stale, or the touch has nothing to do"
        );

        touch_identity_liveness(tmp.path());

        let after = std::fs::metadata(&marker).unwrap().modified().unwrap();
        assert!(
            after > before,
            "the poll-driven toucher did not refresh the dir materialize handed out — the two \
             resolved DIFFERENT names"
        );

        // And the sweep's own-dir exclusion names that same directory: with
        // "everything is stale" it survives, while a foreign identity dir of the
        // same prefix does not.
        let foreign = tmp.path().join(format!("{IDENTITY_DIR_PREFIX}0ldbu1ld"));
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join(IDENTITY_MARKER), b"old").unwrap();
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(
            dir.exists() && marker.is_file(),
            "the sweep reaped the dir the toucher had just refreshed"
        );
        assert!(
            !foreign.exists(),
            "…and the sweep must still be doing its job, or the survival above is vacuous"
        );
    }

    /// Every terminal of one runner build reuses ONE content-addressed identity
    /// dir — the whole point of B2 (it used to be 4 script writes + 2 exe
    /// copies + a hardlink PER SPAWN).
    #[test]
    fn identity_dir_is_shared_and_reused_across_spawns() {
        let tmp = tempfile::tempdir().unwrap();
        let first = materialize_identity(tmp.path()).expect("first materialize");
        let marker = first.join(IDENTITY_MARKER);
        assert!(marker.exists(), "a complete dir is marked complete");

        // A sentinel proves the second call does not rewrite the dir.
        let sentinel = first.join("sentinel");
        std::fs::write(&sentinel, b"untouched").unwrap();
        let second = materialize_identity(tmp.path()).expect("second materialize");
        assert_eq!(first, second, "both spawns share one dir");
        assert!(sentinel.exists(), "the cached fast path performs no writes");
    }

    /// Q5(c). Nothing kept a materialized shim current across a runner update
    /// except the accident that every spawn re-rendered it. With that gone the
    /// build tag has to change when the inputs do — otherwise a stale
    /// `claude.exe` from the previous runner build stays on every PATH.
    #[test]
    fn identity_build_tag_changes_when_the_runner_binary_changes() {
        use std::hash::{Hash, Hasher};
        let tmp = tempfile::tempdir().unwrap();
        let fake_exe = tmp.path().join("runner-build.bin");

        // Reproduces `identity_build_tag`'s file-identity contribution, which
        // is the term a runner update moves.
        let tag_for = |p: &Path| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            IDENTITY_SHIM_BASH.hash(&mut h);
            hash_file_identity(&mut h, p);
            format!("{:016x}", h.finish())
        };

        std::fs::write(&fake_exe, b"build-one").unwrap();
        let before = tag_for(&fake_exe);
        // A runner update replaces the binary — different size (and mtime).
        std::fs::write(&fake_exe, b"build-two-is-a-different-length").unwrap();
        let after = tag_for(&fake_exe);
        assert_ne!(
            before, after,
            "a changed runner binary must change the identity build tag, or the cache would \
             pin every terminal to the previous build's shims forever"
        );

        // An absent binary is a STABLE, distinct input — not "skip", which would
        // make a missing and a present binary hash identically.
        let absent = tag_for(&tmp.path().join("does-not-exist"));
        assert_ne!(absent, after);
        assert_eq!(absent, tag_for(&tmp.path().join("also-missing")));
    }

    /// A dir whose marker is missing (crash part-way through materializing) is
    /// rewritten rather than PATH-prepended half-written.
    #[test]
    fn incomplete_identity_dir_is_rematerialized() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).unwrap();
        std::fs::remove_file(dir.join(IDENTITY_MARKER)).unwrap();
        std::fs::remove_file(dir.join(IDENTITY_TOOLS[0])).unwrap();
        let again = materialize_identity(tmp.path()).unwrap();
        assert_eq!(again, dir);
        assert!(
            dir.join(IDENTITY_TOOLS[0]).exists(),
            "an unmarked dir must be rewritten in full"
        );
        assert!(dir.join(IDENTITY_MARKER).exists());
    }

    /// The shared dir has no per-terminal owner, so it says "still in use" by
    /// carrying a fresh mtime inside it. `sweep_stale` must therefore age a dir
    /// by its NEWEST content, not by the directory node alone — otherwise a
    /// continuously-used identity dir is deleted out from under live terminals
    /// after 24h.
    #[test]
    fn sweep_ages_a_dir_by_its_newest_content() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(format!("{IDENTITY_DIR_PREFIX}deadbeef"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(IDENTITY_MARKER), b"live").unwrap();

        // A max-age far in the past keeps nothing; a huge one keeps everything.
        // The property under test is that the FILE's mtime participates: with a
        // huge max-age the dir survives, and the sweep does not panic reading it.
        sweep_stale(tmp.path(), Duration::from_secs(10 * 365 * 24 * 3600));
        assert!(dir.exists(), "a freshly-touched dir is never swept");
        assert!(
            newest_mtime(&dir, std::fs::metadata(&dir).ok().as_ref()).is_some(),
            "the dir must be dateable from its contents"
        );
    }

    #[test]
    fn materialize_dirs_are_per_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let a = materialize(tmp.path(), "term-A", 1, InterceptMode::Observe).unwrap();
        let b = materialize(tmp.path(), "term-B", 1, InterceptMode::Observe).unwrap();
        assert_ne!(a.shim_dir, b.shim_dir, "each terminal gets its own bin dir");
    }

    #[test]
    fn cleanup_removes_the_terminal_shim_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let seam = materialize(tmp.path(), "term-clean", 1, InterceptMode::Observe).unwrap();
        assert!(seam.shim_dir.exists(), "materialize created the shim dir");
        cleanup(tmp.path(), "term-clean");
        assert!(!seam.shim_dir.exists(), "cleanup removed the shim dir");
        // Idempotent: a second cleanup (dir already gone) is a no-op.
        cleanup(tmp.path(), "term-clean");
    }

    #[test]
    fn cleanup_unknown_terminal_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        // No dir for this id — must not panic / error.
        cleanup(tmp.path(), "never-materialized");
    }

    #[test]
    fn sweep_stale_removes_old_keeps_fresh() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();

        // A FRESH per-terminal dir (just materialized).
        let fresh = materialize(tmp.path(), "fresh", 1, InterceptMode::Observe).unwrap();

        // An OLD orphan dir: create it, then backdate its mtime via a manual
        // stale marker. We can't easily set mtime portably without filetime, so
        // assert the policy by age threshold: sweep with a ZERO max-age makes the
        // fresh dir itself "aged out", proving the predicate; and sweep with a
        // huge max-age keeps everything. (The mtime-based path is exercised by
        // the two boundary sweeps below.)
        let orphan = tmp.path().join(format!("{SHIM_DIR_PREFIX}orphan"));
        std::fs::create_dir_all(&orphan).unwrap();

        // Huge max-age: nothing is old enough → both survive.
        sweep_stale(tmp.path(), Duration::from_secs(10 * 365 * 24 * 3600));
        assert!(fresh.shim_dir.exists(), "fresh dir kept under huge max-age");
        assert!(orphan.exists(), "orphan kept under huge max-age");

        // Zero max-age: every shim dir is "aged out" → all swept.
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(
            !fresh.shim_dir.exists(),
            "zero max-age sweeps the fresh dir"
        );
        assert!(!orphan.exists(), "zero max-age sweeps the orphan");
    }

    #[test]
    fn sweep_stale_ignores_non_shim_dirs() {
        use std::time::Duration;
        let tmp = tempfile::tempdir().unwrap();
        // A foreign dir NOT matching our prefix must never be touched, even at
        // zero max-age.
        let foreign = tmp.path().join("some-other-tooldir");
        std::fs::create_dir_all(&foreign).unwrap();
        let foreign_file = tmp.path().join("a-loose-file.txt");
        std::fs::write(&foreign_file, b"keep me").unwrap();
        sweep_stale(tmp.path(), Duration::from_secs(0));
        assert!(foreign.exists(), "non-prefixed dir must be left alone");
        assert!(foreign_file.exists(), "loose files must be left alone");
    }

    #[test]
    fn sweep_stale_missing_base_dir_is_noop() {
        let missing = std::env::temp_dir().join("qontinui-nonexistent-sweep-base-zzz");
        // Must not panic when the base dir doesn't exist.
        sweep_stale(&missing, STALE_SHIM_MAX_AGE);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn materialize_identity_copies_native_exe_when_stub_present() {
        // P0 2026-07-03: the identity dir must carry a NATIVE `<tool>.exe`
        // (PATHEXT: .EXE beats .CMD) so PowerShell/cmd never launch the batch
        // shim, which cannot accept multi-line args. Arrange the stub the way
        // `locate_stub_exe` finds it: a `qontinui-shim.exe` next to
        // `current_exe()` (the test binary's own dir). Create-if-absent and
        // clean up only what we created, so a dev target dir that already has
        // the real stub still passes.
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let stub = exe_dir.join("qontinui-shim.exe");
        let created = if stub.exists() {
            false
        } else {
            // A PE header, not arbitrary bytes: `locate_stub_exe` now skips a
            // candidate that is not a runnable image.
            std::fs::write(&stub, session_cli_tests::native_image()).unwrap();
            true
        };

        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("identity materialize ok");
        for tool in IDENTITY_TOOLS {
            let exe = dir.join(format!("{tool}.exe"));
            assert!(exe.is_file(), "{tool}.exe must be materialized");
            // The .cmd fallback is STILL written alongside (fail-open ladder).
            assert!(dir.join(format!("{tool}.cmd")).is_file());
            assert!(dir.join(tool).is_file());
        }

        if created {
            let _ = std::fs::remove_file(&stub);
        }
    }

    #[test]
    fn materialize_identity_delivers_session_cli_when_binary_present() {
        // Phase 2b (qontinui-pr-credential-provisioning): the identity dir must
        // carry the `qontinui-pr` session CLI so `qontinui-pr create` is on
        // every terminal's PATH. Arrange the binary the way
        // `materialize_session_cli` finds it: next to `current_exe()` (the test
        // binary's own dir). Create-if-absent and clean up only what we
        // created, so a dev target dir that already has the real CLI still
        // passes.
        let name = SESSION_CLI_BIN;
        assert!(
            name.starts_with("qontinui-pr"),
            "the session CLI must NOT be named plain `qontinui` — it would \
             shadow the Python qontinui console script on the PATH-prepended \
             shim dir (got {name})"
        );
        let exe_dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let cli = exe_dir.join(name);
        let created = if cli.exists() {
            false
        } else {
            // A native image header, not arbitrary bytes: the materializer now
            // refuses to publish anything the OS loader would not run (an
            // arbitrary payload is exactly the 0-byte-placeholder class).
            session_cli_tests::write_executable(&cli, &session_cli_tests::native_image());
            true
        };

        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("identity materialize ok");
        if native_executable::check(&cli, ExecutableFormat::host()).is_ok() {
            assert!(
                dir.join(name).is_file(),
                "{name} must be materialized into the identity dir"
            );
        } else {
            // A pre-existing, unpublishable file we did not create: it must be
            // refused, never published.
            assert!(
                !dir.join(name).exists(),
                "an unrunnable {name} must not be published"
            );
        }

        if created {
            let _ = std::fs::remove_file(&cli);
        }
    }

    #[test]
    fn materialize_identity_survives_absent_session_cli() {
        // Fail-open: when no `qontinui-pr` binary sits next to current_exe the
        // identity dir still materializes with the claude/gemini shims. (If a
        // real CLI binary happens to be present in the test target dir, the
        // stronger delivery assertion is covered by the test above.)
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("identity materialize ok");
        for tool in IDENTITY_TOOLS {
            assert!(dir.join(tool).is_file());
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn exe_shadow_needed_only_for_exe_shipped_tools() {
        // cargo/pip/pip3 ship as .exe → need the compiled stub.
        assert!(exe_shadow_needed(ShimTool::Cargo));
        assert!(exe_shadow_needed(ShimTool::Pip));
        assert!(exe_shadow_needed(ShimTool::Pip3));
        // npm-family ship as .cmd → a .cmd shim already wins.
        assert!(!exe_shadow_needed(ShimTool::Npm));
        assert!(!exe_shadow_needed(ShimTool::Npx));
        assert!(!exe_shadow_needed(ShimTool::Pnpm));
        assert!(!exe_shadow_needed(ShimTool::Yarn));
    }
}

/// The dir holding the REAL tool in the stacked-shim cases (the bash ones in
/// `resolve_wait_tests`, the `.cmd` ones in `cmd_resolve_tests`). It CONTAINS
/// both qontinui shim-dir prefixes and starts with neither, so a template that
/// matched them as substrings would skip the real tool.
#[cfg(test)]
const REAL_DIR_NAME: &str = "the-real-qontinui-identity-qontinui-shim-tool";

/// The bash shim templates' bounded real-tool resolve wait, exercised by
/// RUNNING the rendered templates (2026-10-01: a runner-spawned gate
/// continuation's `claude` was on no PATH entry for the ~2 s of an npm reify,
/// the identity shim scanned once, fell through to `exec claude`, and the
/// continuation was lost 73 ms after spawn).
#[cfg(all(test, unix))]
mod resolve_wait_tests {
    use super::*;
    use crate::install_effects_producer::intercept::shim_test_support::{
        bash, exe_guard, identity_cmd, install_settled_stat, write_exe,
    };
    use std::process::Command;
    use std::time::{Duration, Instant};

    const BUDGET: Duration = Duration::from_secs(40);

    /// A real `claude` that records it ran.
    fn fake_claude_body(marker: &Path) -> String {
        format!("#!/bin/sh\necho ran > '{}'\n", marker.display())
    }

    /// Skip when a real `claude` sits on the system dirs these tests put on
    /// PATH — it would satisfy the scan and mask the behaviour under test.
    fn system_claude_present() -> bool {
        ["/usr/bin/claude", "/bin/claude"]
            .iter()
            .any(|p| Path::new(p).exists())
    }

    #[test]
    fn identity_shim_waits_out_a_reinstall_window_and_runs_the_real_tool() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let marker = tmp.path().join("ran");
        install_settled_stat(&real_dir);
        let cmd = identity_cmd(&shim_dir, &real_dir, "10");

        // The tool reappears ~1.5 s into the shim's wait, as after a reify.
        let reappear = {
            let real = real_dir.join("claude");
            let body = fake_claude_body(&marker);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1500));
                write_exe(&real, &body);
            })
        };
        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
        reappear.join().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "shim failed: {stderr}");
        assert!(marker.exists(), "the real claude never ran: {stderr}");
        assert!(
            stderr.contains("claude not found on PATH") && stderr.contains("waiting up to 10s"),
            "the wait must be announced on stderr: {stderr}"
        );
    }

    /// npm's placeholder `bin/claude.exe`, as the reinstall window leaves it.
    const NPM_STUB: &str = "echo \"Error: claude native binary not installed.\" >&2\nexit 1\n";

    /// The 2026-10-21 shape: npm has re-linked `bin/claude` but postinstall has
    /// not yet replaced the placeholder stub. The shim must wait the stub out
    /// rather than exec it.
    ///
    /// The swap is made by a fake `sleep` on PATH, which only the shim's wait
    /// loop calls, so it happens strictly AFTER a scan has seen the stub and
    /// rejected it. A timer thread could fire before the shim's first scan on a
    /// loaded box, and the test would then pass without ever meeting the stub.
    #[test]
    fn identity_shim_waits_out_the_npm_placeholder_stub() {
        if system_claude_present() {
            return;
        }
        let Some(real_sleep) = ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .find(|p| Path::new(p).exists())
        else {
            eprintln!("SKIP: no /bin/sleep or /usr/bin/sleep for the fake sleep to exec");
            return;
        };
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let marker = tmp.path().join("ran");
        let real = real_dir.join("claude");
        install_settled_stat(&real_dir);
        write_exe(&real, NPM_STUB);
        // "postinstall": the real binary, staged beside the stub and renamed
        // over it on the wait loop's first `sleep`.
        let staged = tmp.path().join("claude.staged");
        write_exe(&staged, &fake_claude_body(&marker));
        write_exe(
            &real_dir.join("sleep"),
            &format!(
                "#!/bin/sh\n[ -e '{staged}' ] && mv -f '{staged}' '{real}'\nexec {real_sleep} \"$@\"\n",
                staged = staged.display(),
                real = real.display(),
            ),
        );
        let cmd = identity_cmd(&shim_dir, &real_dir, "10");

        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "shim failed: {stderr}");
        assert!(
            !staged.exists(),
            "the wait loop never ran, so the stub was never treated as a miss: {stderr}"
        );
        assert!(marker.exists(), "the real claude never ran: {stderr}");
        assert!(
            !stderr.contains("native binary not installed"),
            "the stub must not have run: {stderr}"
        );
    }

    /// A stub that outlives the wait: the give-up line names the stub instead
    /// of saying only "not found", and the fall-through runs it.
    #[test]
    fn identity_shim_names_the_npm_placeholder_stub_when_it_gives_up() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let stub = real_dir.join("claude");
        write_exe(&stub, NPM_STUB);
        let out = crate::process_helpers::output_with_timeout(
            identity_cmd(&shim_dir, &real_dir, "1"),
            BUDGET,
        )
        .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "the stub exits 1: {stderr}");
        assert!(
            stderr.contains("after waiting 1s; only the npm placeholder stub is there")
                && stderr.contains(&stub.display().to_string()),
            "the give-up line must name the stub: {stderr}"
        );
        assert!(
            stderr.contains("native binary not installed"),
            "the fall-through runs the stub, whose own message the user sees: {stderr}"
        );
    }

    #[test]
    fn identity_shim_names_the_tool_and_path_when_it_gives_up() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let begun = Instant::now();
        let out = crate::process_helpers::output_with_timeout(
            identity_cmd(&shim_dir, &real_dir, "1"),
            BUDGET,
        )
        .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "nothing to run must not look like success"
        );
        assert!(
            stderr.contains("the real claude was not found on PATH after waiting 1s"),
            "{stderr}"
        );
        assert!(
            stderr.contains(&real_dir.display().to_string()),
            "the diagnostic must name the PATH searched: {stderr}"
        );
        assert!(
            begun.elapsed() < Duration::from_secs(15),
            "the wait must be bounded by QONTINUI_SHIM_RESOLVE_WAIT_SECS"
        );
    }

    /// The argv the real tool receives when the shim is launched with `args`
    /// and the pin set, and with the settings and mcp-config env when `hook_env`.
    fn identity_argv_seen_by_real_tool(args: &[&str], hook_env: bool) -> Vec<String> {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let seen = tmp.path().join("argv");
        install_settled_stat(&real_dir);
        write_exe(
            &real_dir.join("claude"),
            &format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\n", seen.display()),
        );
        let (settings, mcp) = (tmp.path().join("s.json"), tmp.path().join("m.json"));
        std::fs::write(&settings, "{}").unwrap();
        std::fs::write(&mcp, "{}").unwrap();
        let shim = shim_dir.join("claude");
        write_exe(&shim, &render_identity_for_test("claude", &shim_dir));
        let mut cmd = Command::new(bash());
        cmd.arg(&shim)
            .args(args)
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    shim_dir.display(),
                    real_dir.display()
                ),
            )
            .env("QONTINUI_PINNED_SESSION_ID", "pin-1");
        if hook_env {
            cmd.env("QONTINUI_CLAUDE_HOOK_SETTINGS", &settings)
                .env("QONTINUI_MCP_CONFIG", &mcp);
        }
        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
        assert!(
            out.status.success(),
            "shim failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::read_to_string(&seen)
            .unwrap()
            .lines()
            .map(|l| {
                if l.ends_with("s.json") {
                    "S".to_string()
                } else if l.ends_with("m.json") {
                    "M".to_string()
                } else {
                    l.to_string()
                }
            })
            .collect()
    }

    /// Everything after a `--` is positional, so the shim's flags must land
    /// ahead of it or they would reach the CLI as prompt words. A continuation's
    /// argv has this shape, and it reaches the shim by bare name in a reinstall
    /// window.
    #[test]
    fn identity_shim_keeps_its_flags_ahead_of_the_terminator() {
        assert_eq!(
            identity_argv_seen_by_real_tool(&["--verbose", "--", "the prompt", "--settings"], true),
            [
                "--verbose",
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--session-id",
                "pin-1",
                "--",
                "the prompt",
                "--settings",
            ]
        );
        // The user-chose branch: no pin, the same placement.
        assert_eq!(
            identity_argv_seen_by_real_tool(&["--session-id", "mine", "--", "the prompt"], true),
            [
                "--session-id",
                "mine",
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--",
                "the prompt",
            ]
        );
        // A session-looking prompt after `--` is not the user choosing one.
        assert_eq!(
            identity_argv_seen_by_real_tool(&["--", "resume"], true),
            [
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--session-id",
                "pin-1",
                "--",
                "resume",
            ]
        );
        // Every array the exec line expands is empty here. Only a bash below
        // 4.4 can fail this one, which is the shape it guards.
        assert_eq!(
            identity_argv_seen_by_real_tool(&[], false),
            ["--session-id", "pin-1"]
        );
    }

    /// A non-session invocation (`--version`, `--help`, a management
    /// subcommand FIRST) reaches the real tool untouched: no `--settings`, no
    /// `--mcp-config`, no `--session-id`. A flag that is an option's VALUE, a
    /// subcommand word anywhere but first, and a flag after `--` are sessions,
    /// and are pinned. Mirrors `non_session_invocation` in the exe shim.
    #[test]
    fn identity_shim_passes_non_session_invocations_through_untouched() {
        for argv in [
            &["--version"][..],
            &["-V"],
            &["-h"],
            &["mcp", "list"],
            &["--model", "opus", "-v"],
            &["--resume", "abc", "--help"],
            &["--name", "--", "-v"],
            // A variadic option's first value is the `--` (review r15 A1),
            // and a cluster re-reads `-h` / `-v` (A3): Claude Code prints
            // help / the version for each.
            &["--add-dir", "--", "-h"],
            &["-ph"],
            &["-pv"],
            // Their pinned form is refused by 2.1.334's parser, so they pass
            // through bare (review 16 CX1).
            &["agents"],
            &["import", "codex"],
            &["plugin", "eval", "init"],
            &["plugins"],
        ] {
            assert_eq!(
                identity_argv_seen_by_real_tool(argv, true),
                argv,
                "{argv:?}"
            );
        }
        for argv in [
            &["--model", "-v"][..],
            &["--model", "-V"],
            &["-p", "mcp"],
            &["MCP", "list"],
            &["Agents"],
            // A required-value option's value is never the flag (review A4).
            &["--prefill", "-h"],
            &["--prefill-b64", "-h"],
            &["--deep-link-cwd-b64", "-v"],
            // A variadic option takes its FIRST value whatever it looks like
            // (review r15 A1): a beta, directory or file named `-h` / `-v`,
            // and `--add-dir -c` chooses no session.
            &["--betas", "-h"],
            &["--add-dir", "-v", "hi"],
            &["--file", "-h"],
            &["--add-dir", "-c"],
            // A bare `resume` is a prompt (review r14 A3): pinned.
            &["resume"],
        ] {
            let mut want: Vec<&str> = argv.to_vec();
            want.extend([
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--session-id",
                "pin-1",
            ]);
            assert_eq!(
                identity_argv_seen_by_real_tool(argv, true),
                want,
                "{argv:?}"
            );
        }
        assert_eq!(
            identity_argv_seen_by_real_tool(&["--", "--help"], true),
            [
                "--settings",
                "S",
                "--mcp-config",
                "M",
                "--session-id",
                "pin-1",
                "--",
                "--help"
            ]
        );
    }

    /// A SETTLED hit never waits and adds nothing to stderr (TRANSPARENT). The
    /// fake `stat` reports the freshly written fake `claude` as long settled;
    /// `identity_shim_settle_tests` covers the changing arms.
    #[test]
    fn identity_shim_resolved_tool_never_waits_or_writes_stderr() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let marker = tmp.path().join("ran");
        install_settled_stat(&real_dir);
        write_exe(&real_dir.join("claude"), &fake_claude_body(&marker));
        let out = crate::process_helpers::output_with_timeout(
            identity_cmd(&shim_dir, &real_dir, "10"),
            BUDGET,
        )
        .unwrap();
        assert!(out.status.success());
        assert!(marker.exists());
        assert!(
            out.stderr.is_empty(),
            "TRANSPARENT: a settled hit adds no output: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// `01` must read as one second (`08` would otherwise be an invalid octal
    /// literal in the shim's arithmetic).
    #[test]
    fn identity_shim_wait_accepts_leading_zeros() {
        if system_claude_present() {
            return;
        }
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, real_dir) = (tmp.path().join("shim"), tmp.path().join("real"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        for wait in ["01", "08"] {
            let out = crate::process_helpers::output_with_timeout(
                identity_cmd(&shim_dir, &real_dir, wait),
                BUDGET,
            )
            .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let secs = wait.trim_start_matches('0');
            assert!(
                stderr.contains(&format!("after waiting {secs}s")),
                "{wait}: {stderr}"
            );
            assert!(!stderr.contains("value too great"), "{wait}: {stderr}");
        }
    }

    /// The install shim: an unresolved real tool on the INSTALL path used to run
    /// `"" install …` (the empty name). It now takes the PATH-stripped
    /// fall-through, with the diagnostic, and propagates `not found` (127).
    #[test]
    fn install_shim_unresolved_tool_reports_and_exits_127() {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (shim_dir, empty_dir) = (tmp.path().join("shim"), tmp.path().join("empty"));
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&empty_dir).unwrap();
        let shim = shim_dir.join("npm");
        write_exe(&shim, &render_for_test(SHIM_BASH, ShimTool::Npm, &shim_dir));
        for args in [&["--version"][..], &["install", "left-pad"][..]] {
            let mut cmd = Command::new(bash());
            // PATH holds no npm at all, so nothing real can ever run here.
            cmd.arg(&shim)
                .args(args)
                .current_dir(tmp.path())
                .env_clear()
                .env(
                    "PATH",
                    format!("{}:{}", shim_dir.display(), empty_dir.display()),
                )
                .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
            let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(127), "{args:?}: {stderr}");
            assert!(
                stderr.contains("the real npm was not found on PATH after waiting 0s"),
                "{args:?}: {stderr}"
            );
            assert!(
                !stderr.contains("waiting up to"),
                "0 disables the wait: {stderr}"
            );
        }
    }

    /// `timeout` by ABSOLUTE path, for the same reason as [`bash`].
    fn timeout_bin() -> Option<&'static str> {
        ["/usr/bin/timeout", "/bin/timeout", "/usr/local/bin/timeout"]
            .into_iter()
            .find(|p| Path::new(p).exists())
    }

    /// Two materialized shims of one family stacked on PATH ahead of the real
    /// tool, each in a dir carrying a qontinui shim-dir name. Runs `<tool>
    /// --version` through EACH shim under `timeout -k 2 5` and asserts the
    /// real tool's sentinel came back with exit 0.
    ///
    /// Before plan
    /// `2026-11-04-identity-shim-foreign-shim-ping-pong-and-secondary-runner-pty-socket-overflow`
    /// Phase 1 each shim skipped only its OWN dir, so each resolved the other
    /// shim as the "real" tool and `exec`ed it: an exec ping-pong that keeps
    /// the pid and never returns (exit 124 here).
    ///
    /// Between the shims and the real tool sit two DECOY dirs, each holding a
    /// `<tool>` that prints `DECOY` and exits 3, so every arm of the template's
    /// `is_qontinui_shim_dir` is RUN, not only the name-prefix one: a dir named
    /// otherwise but sealed by the identity marker, and the family's prefix
    /// upper-cased (the bracket-class case fold) with two trailing `/` (the
    /// trim loop). `dir_b` also rides with one trailing `/`, and an empty entry
    /// sits among them. A template that misses either decoy resolves it as the
    /// real tool and fails the asserts. The real tool's dir CONTAINS both
    /// prefixes without starting with either, so a template that skips by
    /// substring rather than by prefix skips the real tool and fails too.
    fn assert_stacked_shims_reach_the_real_tool(
        family_prefix: &str,
        tool: &str,
        render_into: impl Fn(&Path) -> String,
    ) {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join(format!("{family_prefix}a"));
        let dir_b = tmp.path().join(format!("{family_prefix}b"));
        let marked = tmp.path().join("renamed-shim-dir");
        let upper = tmp
            .path()
            .join(format!("{}c", family_prefix.to_ascii_uppercase()));
        let real_dir = tmp.path().join(REAL_DIR_NAME);
        for d in [&dir_a, &dir_b, &marked, &upper, &real_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        write_exe(&dir_a.join(tool), &render_into(&dir_a));
        write_exe(&dir_b.join(tool), &render_into(&dir_b));
        std::fs::write(marked.join(IDENTITY_MARKER), b"tag").unwrap();
        for decoy in [&marked, &upper] {
            write_exe(&decoy.join(tool), "#!/bin/sh\necho DECOY\nexit 3\n");
        }
        write_exe(
            &real_dir.join(tool),
            "#!/bin/sh\necho REAL-TOOL-SENTINEL\nexit 0\n",
        );
        let path = format!(
            "{}:{}/:{}::{}//:{}:/usr/bin:/bin",
            dir_a.display(),
            dir_b.display(),
            marked.display(),
            upper.display(),
            real_dir.display()
        );
        for shim_dir in [&dir_a, &dir_b] {
            // `timeout -k 2 5` where coreutils has one; elsewhere (macOS) the
            // outer `output_with_timeout` bound alone, so a ping-pong there is
            // an `Err` from the unwrap below rather than a silent skip.
            let mut cmd = match timeout_bin() {
                Some(timeout) => {
                    let mut c = Command::new(timeout);
                    c.args(["-k", "2", "5", bash()]);
                    c
                }
                None => Command::new(bash()),
            };
            cmd.arg(shim_dir.join(tool))
                .arg("--version")
                .current_dir(tmp.path())
                .env_clear()
                .env("PATH", &path)
                .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
            let out = crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stdout.contains("DECOY"),
                "{tool} via {} dispatched to a qontinui shim dir (marker or upper-cased \
                 name): stdout: {stdout} stderr: {stderr}",
                shim_dir.display()
            );
            assert_eq!(
                out.status.code(),
                Some(0),
                "{} through {} must reach the real tool, not another qontinui shim \
                 (124 = the exec ping-pong timed out); stdout: {stdout} stderr: {stderr}",
                tool,
                shim_dir.display()
            );
            assert!(
                stdout.contains("REAL-TOOL-SENTINEL"),
                "the real {tool} never ran via {}: stdout: {stdout} stderr: {stderr}",
                shim_dir.display()
            );
        }
    }

    /// Plan `2026-11-04-identity-shim-foreign-shim-ping-pong-…` Phase 1: an
    /// identity shim never dispatches to ANOTHER qontinui identity-shim dir
    /// (the inherited `qontinui-identity-*` dir of a calling session).
    ///
    /// No `system_claude_present` skip: the fake real dir sits AHEAD of the
    /// system dirs on PATH, so a system `claude` can never satisfy the scan
    /// first.
    #[test]
    fn identity_shim_skips_foreign_qontinui_shim_dir() {
        assert_stacked_shims_reach_the_real_tool(IDENTITY_DIR_PREFIX, "claude", |dir| {
            render_identity_for_test("claude", dir)
        });
    }

    /// The same, for the install-interception family (`qontinui-shim-*`).
    /// Same PATH order, so a system `npm` cannot mask it either.
    #[test]
    fn install_shim_skips_foreign_qontinui_shim_dir() {
        assert_stacked_shims_reach_the_real_tool(SHIM_DIR_PREFIX, "npm", |dir| {
            render_for_test(SHIM_BASH, ShimTool::Npm, dir)
        });
    }
}

/// The `.cmd` shim templates' PATH walk, exercised by RUNNING them under
/// cmd.exe on a Windows host. This is the `.cmd` twin of the stacked-shim
/// cases in `resolve_wait_tests` (plan
/// `2026-11-04-identity-shim-foreign-shim-ping-pong-and-secondary-runner-pty-socket-overflow`,
/// Phase 1).
///
/// `shim.cmd` is the PRIMARY cmd/PowerShell surface for the npm family, which
/// ships as `<name>.cmd` and so gets no native stub to outrank it
/// ([`exe_shadow_needed`]). `identity_shim.cmd` is the fallback when the native
/// stub is absent. Until this module, no test ran either template, so their
/// `:is_qontinui_shim_dir` subroutine had been read but never executed.
///
/// No Linux box can run cmd.exe, so the module carries its own negative
/// control: the same harness over each template with one arm of the
/// subroutine removed must land on a decoy. Every Windows run therefore shows
/// both that the templates pass and that the harness can fail.
#[cfg(all(test, windows))]
mod cmd_resolve_tests {
    use super::*;
    use std::process::{Command, Output};
    use std::time::Duration;

    const BUDGET: Duration = Duration::from_secs(60);

    /// Every env var the two `.cmd` templates read that would change the
    /// dispatch under test: a recursion guard, a runner port (a curl
    /// round-trip), a pin, delivered settings. A Windows dev box running this
    /// suite inside a runner pane carries all of them. Keep this list in step
    /// with the `%QONTINUI_…%` names in `identity_shim.cmd` and `shim.cmd`
    /// (`QONTINUI_SHIM_RESOLVE_WAIT_SECS` is set explicitly below instead).
    const AMBIENT_SHIM_ENV: &[&str] = &[
        "QONTINUI_INSTALL_INTERCEPT_GUARD",
        "QONTINUI_INSTALL_INTERCEPT_PORT",
        "QONTINUI_INSTALL_INTERCEPT_MODE",
        "QONTINUI_INSTALL_OVERRIDE",
        "QONTINUI_PINNED_SESSION_ID",
        "QONTINUI_CLAUDE_HOOK_SETTINGS",
        "QONTINUI_MCP_CONFIG",
        "QONTINUI_POLICY_DELIVERED_SHA",
        "QONTINUI_POLICY_DELIVERED_FILE",
        "QONTINUI_TERMINAL_ID",
    ];

    /// One template under test: its family prefix, its tool, its renderer.
    type Template = (&'static str, &'static str, fn(&Path) -> String);

    /// The two `.cmd` templates under test.
    fn templates() -> [Template; 2] {
        [
            (IDENTITY_DIR_PREFIX, "claude", |dir: &Path| {
                render_identity(IDENTITY_SHIM_CMD, "claude", dir)
            }),
            (SHIM_DIR_PREFIX, "npm", |dir: &Path| {
                render(SHIM_CMD, ShimTool::Npm, dir)
            }),
        ]
    }

    /// Two rendered `.cmd` shims of one family stacked on PATH ahead of the
    /// real tool, with the same decoys as the bash case: a dir sealed by the
    /// identity marker, and the family prefix upper-cased. `dir_b` rides with
    /// a trailing `\/` (both separators, so the trim loop runs twice), and an
    /// empty entry sits among them. The decoys carry no trailing separator, so
    /// a mutant that dispatches to one `call`s a plain path. Runs `<tool>
    /// --version` through EACH shim and returns each run's output.
    ///
    /// A shim that resolves the other shim as the real tool `call`s it, and
    /// the two recurse until cmd.exe's batch stack gives out or
    /// `output_with_timeout` kills the tree; either way no sentinel.
    fn run_through_stacked_cmd_shims(
        family_prefix: &str,
        tool: &str,
        render_into: impl Fn(&Path) -> String,
    ) -> Vec<(String, Output)> {
        let tmp = tempfile::tempdir().unwrap();
        let dir_a = tmp.path().join(format!("{family_prefix}a"));
        let dir_b = tmp.path().join(format!("{family_prefix}b"));
        let marked = tmp.path().join("renamed-shim-dir");
        let upper = tmp
            .path()
            .join(format!("{}c", family_prefix.to_ascii_uppercase()));
        let real_dir = tmp.path().join(REAL_DIR_NAME);
        for d in [&dir_a, &dir_b, &marked, &upper, &real_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let script = format!("{tool}.cmd");
        std::fs::write(dir_a.join(&script), render_into(&dir_a)).unwrap();
        std::fs::write(dir_b.join(&script), render_into(&dir_b)).unwrap();
        std::fs::write(marked.join(IDENTITY_MARKER), b"tag").unwrap();
        for decoy in [&marked, &upper] {
            std::fs::write(decoy.join(&script), "@echo DECOY\r\n@exit /b 3\r\n").unwrap();
        }
        std::fs::write(
            real_dir.join(&script),
            "@echo REAL-TOOL-SENTINEL\r\n@exit /b 0\r\n",
        )
        .unwrap();
        let system32 = std::env::var("SystemRoot")
            .map(|root| format!("{root}\\System32"))
            .unwrap_or_else(|_| r"C:\Windows\System32".to_string());
        let path = format!(
            "{};{}\\/;{};;{};{};{system32}",
            dir_a.display(),
            dir_b.display(),
            marked.display(),
            upper.display(),
            real_dir.display()
        );
        let mut runs = Vec::with_capacity(2);
        for shim_dir in [&dir_a, &dir_b] {
            // std launches a `.cmd` through cmd.exe with its own argument
            // escaping, so the template runs as a pane's cmd.exe would run it.
            let mut cmd = Command::new(shim_dir.join(&script));
            // Its own hidden console (CREATE_NO_WINDOW), as `cmd_shim_tests`
            // gives every run: identity_shim.cmd switches the console code
            // page while it captures, and a parallel test's shim restoring
            // its own in a SHARED console made this run refuse with "the
            // console code page changed" (measured in the review-22 suite).
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000);
            }
            cmd.arg("--version")
                .current_dir(tmp.path())
                // Case-insensitive on Windows: this replaces the inherited `Path`.
                .env("PATH", &path)
                .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
            for var in AMBIENT_SHIM_ENV {
                cmd.env_remove(var);
            }
            let label = format!("{script} via {}", shim_dir.display());
            let out =
                crate::process_helpers::output_with_timeout(cmd, BUDGET).unwrap_or_else(|e| {
                    panic!("{label} never returned (a shim-to-shim `call` loop?): {e}")
                });
            runs.push((label, out));
        }
        runs
    }

    fn assert_each_reached_the_real_tool(runs: &[(String, Output)]) {
        for (label, out) in runs {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                !stdout.contains("DECOY"),
                "{label} dispatched to a qontinui shim dir (marker or upper-cased name): \
                 stdout: {stdout} stderr: {stderr}"
            );
            assert_eq!(
                out.status.code(),
                Some(0),
                "{label} must reach the real tool, not another qontinui shim; \
                 stdout: {stdout} stderr: {stderr}"
            );
            assert!(
                stdout.contains("REAL-TOOL-SENTINEL"),
                "{label}: the real tool never ran; stdout: {stdout} stderr: {stderr}"
            );
        }
    }

    #[test]
    fn identity_cmd_shim_skips_foreign_qontinui_shim_dir() {
        let [(prefix, tool, render_into), _] = templates();
        assert_each_reached_the_real_tool(&run_through_stacked_cmd_shims(
            prefix,
            tool,
            render_into,
        ));
    }

    #[test]
    fn install_cmd_shim_skips_foreign_qontinui_shim_dir() {
        let [_, (prefix, tool, render_into)] = templates();
        assert_each_reached_the_real_tool(&run_through_stacked_cmd_shims(
            prefix,
            tool,
            render_into,
        ));
    }

    /// The negative control. Each template, with its marker arm or its case
    /// fold removed, must send both runs to a decoy, so a green run of the two
    /// tests above is evidence that the harness can tell.
    #[test]
    fn cmd_shim_harness_catches_a_template_missing_an_arm() {
        const MUTANTS: [(&str, &str, &str); 2] = [
            (
                "marker arm removed",
                r#"if exist "!DTRIM!\.qontinui-identity-build" set "DSKIP=1""#,
                "rem marker arm removed",
            ),
            ("case fold removed", r#"if /I "!DNAME:"#, r#"if "!DNAME:"#),
        ];
        for (prefix, tool, render_into) in templates() {
            for (mutant, needle, replacement) in MUTANTS {
                let runs = run_through_stacked_cmd_shims(prefix, tool, |dir| {
                    let body = render_into(dir);
                    assert!(
                        body.contains(needle),
                        "the {tool} .cmd template no longer contains `{needle}`; update \
                         the `{mutant}` mutant to its current spelling"
                    );
                    body.replace(needle, replacement)
                });
                for (label, out) in &runs {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    assert!(
                        stdout.contains("DECOY"),
                        "{label} with the {mutant} still avoided every decoy, so the \
                         harness cannot detect that arm missing; stdout: {stdout} \
                         stderr: {stderr}"
                    );
                }
            }
        }
    }
}

/// Both bash templates PARSE, on every OS the suite runs on (Git Bash on
/// Windows). The text tests compare the templates and pass on a script bash
/// cannot read: an apostrophe inside a single-quoted printf format once made
/// every shimmed `claude`/`npm` exit 2, which only the cfg(unix) tests could
/// see.
#[cfg(test)]
mod bash_parse_tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::Duration;

    const BUDGET: Duration = Duration::from_secs(30);

    /// A bash for `bash -n`: Git Bash on Windows, `/bin/bash` elsewhere, else
    /// whatever `bash` runs. `None` only when no bash is installed at all.
    fn find_bash() -> Option<PathBuf> {
        let fixed: &[&str] = if cfg!(windows) {
            &[
                "C:/Program Files/Git/bin/bash.exe",
                "C:/Program Files/Git/usr/bin/bash.exe",
            ]
        } else {
            &["/bin/bash"]
        };
        if let Some(p) = fixed.iter().map(PathBuf::from).find(|p| p.exists()) {
            return Some(p);
        }
        let mut probe = Command::new("bash");
        probe.args(["-c", "exit 0"]);
        crate::process_helpers::output_with_timeout(probe, BUDGET)
            .ok()
            .filter(|o| o.status.success())
            .map(|_| PathBuf::from("bash"))
    }

    /// Mutation check: an apostrophe put inside any single-quoted printf
    /// format of either template (`runner's`) fails this with bash's syntax
    /// error.
    #[test]
    fn the_bash_templates_parse() {
        let Some(bash) = find_bash() else {
            // A CI runner without bash would otherwise turn this green while
            // checking nothing.
            assert!(
                std::env::var_os("CI").is_none(),
                "no bash on this CI runner: the bash templates were not parsed"
            );
            eprintln!("SKIP: no bash on this machine");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("shim.bash", SHIM_BASH),
            ("identity_shim.bash", IDENTITY_SHIM_BASH),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let mut cmd = Command::new(&bash);
            cmd.arg("-n").arg(&path);
            let out = crate::process_helpers::output_with_timeout(cmd, BUDGET)
                .unwrap_or_else(|e| panic!("bash -n {name} did not return: {e}"));
            assert!(
                out.status.success(),
                "{name} does not parse: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// The bash identity shim's policy-marker decision, run under a real bash
    /// on every platform (the end-to-end rows in `session::spawn_prompt` are
    /// cfg(unix)). The template's own argv walk and marker block are run as
    /// written, nothing else: the walk reads `--append-system-prompt-file` as
    /// Claude Code does (review 34 finding 4), never as an option's value and
    /// past a `--` only when that `--` is a value, the rows the exe
    /// (`keeps_policy_delivered_sha`) and the `.cmd` fallback
    /// (`claude_env`'s policy test) carry too. The exec lines' split is run
    /// as well, so each row also pins where the shim's own flags land: before
    /// the terminator Claude Code reads, never in an option's value slot
    /// (review 35 A1).
    #[test]
    fn the_bash_identity_shim_reads_the_policy_flag_as_claude_does() {
        let Some(bash) = find_bash() else {
            assert!(
                std::env::var_os("CI").is_none(),
                "no bash on this CI runner: the bash policy walk was not run"
            );
            eprintln!("SKIP: no bash on this machine");
            return;
        };
        let lines: Vec<&str> = IDENTITY_SHIM_BASH.lines().collect();
        let walk_open = lines
            .iter()
            .position(|l| *l == "user_chose_session=0")
            .expect("bash session walk");
        let walk_done = walk_open
            + lines[walk_open..]
                .iter()
                .position(|l| *l == "done")
                .expect("bash walk closes");
        let marker = lines
            .iter()
            .position(|l| l.starts_with("# Spawn-time policy delivery marker"))
            .expect("bash marker block");
        let block_open = marker
            + lines[marker..]
                .iter()
                .position(|l| *l == "if [ \"$TOOL\" = \"claude\" ]; then")
                .expect("bash marker block opens");
        let block_done = block_open
            + lines[block_open..]
                .iter()
                .position(|l| *l == "fi")
                .expect("bash marker block closes");
        // The exec lines' split: our flags go between ARGS_HEAD and
        // ARGS_TAIL, so the head's length is where they land (review 35 A1).
        let split_open = lines
            .iter()
            .position(|l| *l == "ARGS_HEAD=()")
            .expect("bash exec split");
        let split_done = split_open
            + lines[split_open..]
                .iter()
                .position(|l| *l == "done")
                .expect("bash exec split closes");
        let script = format!(
            "TOOL=claude\n{}\n{}\n{}\nprintf '%s %s\\n' \"${{QONTINUI_POLICY_DELIVERED_SHA:-dropped}}\" \"${{#ARGS_HEAD[@]}}\"\n",
            lines[walk_open..=walk_done].join("\n"),
            lines[block_open..=block_done].join("\n"),
            lines[split_open..=split_done].join("\n"),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy_walk.bash");
        std::fs::write(&path, script).unwrap();
        const FILE: &str = "/x/spawn-1.md";
        let inline = format!("--append-system-prompt-file={FILE}");
        let eval = "--append-system-prompt-file=./eval.md";
        const APF: &str = "--append-system-prompt-file";
        // (argv, verdict, how many of the user's arguments precede ours)
        let cases: &[(&[&str], &str, usize)] = &[
            (&[APF, FILE, "-p", "hi"], "kept", 4),
            (&[inline.as_str()], "kept", 1),
            (&["--", APF, FILE], "dropped", 0),
            (&[APF, "./eval.md", FILE], "dropped", 3),
            // The flag is `--name`'s value: Claude Code reads no file.
            (&["--name", APF, FILE], "dropped", 3),
            (&["-n", inline.as_str()], "dropped", 2),
            // The `--` is `--name`'s value: the file is read, and ours go
            // after it, not into `--name`'s slot (review 35 A1).
            (&["--name", "--", APF, FILE], "kept", 4),
            (&["-n", "--", inline.as_str()], "kept", 3),
            // A replacement prompt, read past such a `--` or ahead of one.
            (
                &["--name", "--", "--system-prompt", "x", APF, FILE],
                "dropped",
                6,
            ),
            (&[APF, FILE, "--system-prompt", "x"], "dropped", 4),
            // In a cluster's dash re-read too (review 38 A2).
            (&["-p-system-prompt", "x", APF, FILE], "dropped", 4),
            // Past the whole boolean run, a `c` included (review 39 A1).
            (
                &[APF, FILE, "-c-append-system-prompt-file=./eval.md"],
                "dropped",
                3,
            ),
            (&[APF, FILE, "-pc-system-prompt=x"], "dropped", 3),
            (&["-c-system-prompt", "x", APF, FILE], "dropped", 4),
            (&[APF, FILE, "--", "--system-prompt"], "kept", 2),
            // A cluster's value letter or a variadic's first value takes the
            // flag (review 35 A8).
            (&["-pn", APF, FILE, "hi"], "dropped", 4),
            (&["--add-dir", APF, FILE], "dropped", 3),
            (&["--betas", APF, FILE, "hi"], "dropped", 4),
            // The last occurrence decides (review 35 A7).
            (&[APF, FILE, APF, "./eval.md"], "dropped", 4),
            (&[APF, "./eval.md", APF, FILE], "kept", 4),
            (&[inline.as_str(), eval], "dropped", 2),
            (&[APF, FILE, "--name", APF, "./eval.md"], "kept", 5),
            // A cluster that re-reads `--` ends the options at itself.
            (&["-p-", APF, FILE], "dropped", 0),
            (&["--model", "--", "--", APF, FILE], "dropped", 2),
            // `-d` takes an optional value, never an option-looking one, and
            // `-n-` gives `-n` the value `-`: the flag is read after both
            // (review 36; the `.cmd` fallback drops both, the safe way).
            (&["-pd", APF, FILE], "kept", 3),
            (&["-n-", APF, FILE], "kept", 3),
        ];
        let mut wrong = Vec::new();
        for (argv, verdict, head) in cases {
            let want = format!("{verdict} {head}");
            let mut cmd = Command::new(&bash);
            cmd.arg(&path)
                .args(argv.iter())
                .env("QONTINUI_POLICY_DELIVERED_SHA", "kept")
                .env("QONTINUI_POLICY_DELIVERED_FILE", FILE);
            let out = crate::process_helpers::output_with_timeout(cmd, BUDGET)
                .unwrap_or_else(|e| panic!("bash {argv:?} did not return: {e}"));
            let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !out.status.success() || got != want {
                wrong.push(format!(
                    "{argv:?}: want {want}, got {got:?} (status {:?}, stderr {:?})",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }
}

/// The rendered `.cmd` shims, run under a real `cmd.exe` for what a drift test
/// on the template text cannot see: whether prompt text ever runs as a
/// command, whether a non-session invocation is PINNED as on main (the `.cmd`
/// fallback classifies none; the exe and bash shims do), whether
/// the dispatch reads `!` and `)` as main (83475abb6) does, and whether a gated
/// install is refused.
/// Each case types `call <tool> <args>` (or, for the caret cases, the bare
/// command) into a driver batch file, the way a prompt would, against a fake
/// real tool that records the policy marker it inherited and its raw argument
/// text, counts its runs, and exits 7. The raw text is split as the Microsoft
/// C runtime splits a command line ([`crt_argv`]), which is the argv the real
/// `claude`/`npm` (node, a CRT program) receives.
#[cfg(all(test, windows))]
mod cmd_shim_tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    const BUDGET: Duration = Duration::from_secs(60);
    const PIN: &str = "00000000-0000-0000-0000-000000000000";
    /// chcp by its full path, as the shim runs it (review 20 A2).
    const CHCP: &str = r"%SystemRoot%\System32\chcp.com";

    struct Rig {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        real: PathBuf,
        cwd: PathBuf,
        marker: PathBuf,
        runs: PathBuf,
    }

    /// What one run of the fake real tool recorded.
    struct Recorded {
        /// The whole marker file, for failure messages.
        text: String,
        /// The `QONTINUI_POLICY_DELIVERED_SHA` it inherited, as `SHA=[...]`.
        sha: String,
        /// The `QONTINUI_INSTALL_INTERCEPT_GUARD` it inherited, as `GUARD=[...]`.
        guard: String,
        /// Its raw argument text (`%*`), as the shim's dispatch passed it.
        raw: String,
        /// That text split as the C runtime splits it.
        argv: Vec<String>,
    }

    /// A scratch tree holding a fake real `<tool>.cmd` and a working dir.
    ///
    /// The fake tool switches its console to code page 65001 around its
    /// echoes and then restores the previous one, so the record holds the
    /// arguments as the tool received them. In the console's own code page
    /// (OEM, 437 on a US box) the echo best-fit them: a combining diaeresis
    /// became a `"`, which unbalanced the record's quotes and folded the pin
    /// into one prompt word that the shim never produced (review 20 C1).
    /// chcp is named by its full path, as the shim names it.
    fn rig(tool: &str) -> Rig {
        rig_with(tool, Real::Cmd)
    }

    /// The real tool a rig stands up: every kind records the same three
    /// lines (`SHA=[..]`, `GUARD=[..]`, `ARGS=<raw argument text>`) into the
    /// rig's marker, counts its runs, and exits 7. None is a real tool.
    #[derive(Clone, Copy, Debug)]
    enum Real {
        /// A test `<tool>.cmd` that echoes what it got (above).
        Cmd,
        /// A native `<tool>.exe`: the compiled [`recorder_exe`].
        Exe,
        /// The `claude.cmd` npm's cmd-shim writes (npm 7+), whose `_prog` is
        /// the recorder copied in as `node.exe`. It ends `endLocal & goto
        /// #_undefined_# 2>NUL || title %COMSPEC% & "%_prog%" ... %*`, so a
        /// batch that enters it without CALL has its own setlocal ended by
        /// that endLocal (review 22 A2), and its record is the environment
        /// the final process really got.
        NpmShim,
    }

    fn rig_with(tool: &str, kind: Real) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let (real, cwd) = (root.join(REAL_DIR_NAME), root.join("cwd"));
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        let marker = root.join("ran.txt");
        let runs = root.join("runs.txt");
        let (m, r) = (marker.display(), runs.display());
        match kind {
            Real::Cmd => std::fs::write(
                real.join(format!("{tool}.cmd")),
                format!(
                    "@echo off\r\nsetlocal\r\nset \"FCP=\"\r\nset \"FNC=0\"\r\n\
                     (break >con) 2>nul || set \"FNC=1\"\r\n\
                     if \"%FNC%\"==\"0\" for /f \"tokens=2 delims=:\" %%c in ('{chcp}') do \
                     for /f \"delims=. \" %%d in (\"%%c\") do set \"FCP=%%d\"\r\n\
                     if defined FCP {chcp} 65001 >nul\r\n\
                     >\"{m}\" echo SHA=[%QONTINUI_POLICY_DELIVERED_SHA%]\r\n\
                     >>\"{m}\" echo GUARD=[%QONTINUI_INSTALL_INTERCEPT_GUARD%]\r\n\
                     >>\"{m}\" echo ARGS=%*\r\n\
                     if defined FCP {chcp} %FCP% >nul\r\n\
                     >>\"{r}\" echo RUN\r\nexit /b 7\r\n",
                    chcp = CHCP
                ),
            )
            .unwrap(),
            Real::Exe => {
                std::fs::copy(recorder_exe(), real.join(format!("{tool}.exe"))).unwrap();
            }
            Real::NpmShim => {
                std::fs::copy(recorder_exe(), real.join("node.exe")).unwrap();
                std::fs::write(
                    real.join(format!("{tool}.cmd")),
                    NPM_CMD_SHIM.replace('\n', "\r\n"),
                )
                .unwrap();
            }
        }
        Rig {
            _tmp: tmp,
            root,
            real,
            cwd,
            marker,
            runs,
        }
    }

    /// npm's cmd-shim `claude.cmd`, as npm 7+ writes it for a package bin.
    const NPM_CMD_SHIM: &str = r#"@ECHO off
GOTO start
:find_dp0
SET dp0=%~dp0
EXIT /b
:start
SETLOCAL
CALL :find_dp0

IF EXIST "%dp0%\node.exe" (
  SET "_prog=%dp0%\node.exe"
) ELSE (
  SET "_prog=node"
  SET PATHEXT=%PATHEXT:;.JS;=;%
)

endLocal & goto #_undefined_# 2>NUL || title %COMSPEC% & "%_prog%"  "%dp0%\node_modules\@anthropic-ai\claude-code\cli.js" %*
"#;

    /// The recorder a [`Real::Exe`] or [`Real::NpmShim`] rig runs. It reads
    /// its raw command line (GetCommandLineW), skips its own name as the C
    /// runtime does (and the cli.js path npm's cmd-shim passes first), and
    /// writes `SHA=[..]`, `GUARD=[..]` and `ARGS=<the rest>` to `ran.txt` in
    /// its dir's parent (the rig's root), appends `RUN` to `runs.txt` there,
    /// and exits 7. An unset variable records as empty, as `%VAR%` does in
    /// the rig's `.cmd`.
    ///
    /// Its two top-level closing braces are indented one space on purpose. A
    /// column-0 `}` inside this literal ends the console guard's test-item
    /// skip (`process_helpers` `end_of_test_item`), which then reads every
    /// spawn below it in this test module as a production site.
    const RECORDER_RS: &str = r#"use std::io::Write;
#[link(name = "kernel32")]
extern "system" {
    fn GetCommandLineW() -> *const u16;
 }
fn main() {
    let line = unsafe {
        let p = GetCommandLineW();
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    };
    let rest = match line.strip_prefix('"') {
        Some(r) => r.find('"').map_or("", |i| &r[i + 1..]),
        None => line.find([' ', '\t']).map_or("", |i| &line[i..]),
    };
    let mut rest = rest.trim_start_matches([' ', '\t']);
    if let Some(r) = rest.strip_prefix('"') {
        if let Some(end) = r.find('"') {
            if r[..end].ends_with("cli.js") {
                rest = r[end + 1..].trim_start_matches([' ', '\t']);
            }
        }
    }
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    let exe = std::env::current_exe().unwrap();
    let root = exe.parent().unwrap().parent().unwrap();
    let mut f = std::fs::File::create(root.join("ran.txt")).unwrap();
    write!(
        f,
        "SHA=[{}]\r\nGUARD=[{}]\r\nARGS={}\r\n",
        var("QONTINUI_POLICY_DELIVERED_SHA"),
        var("QONTINUI_INSTALL_INTERCEPT_GUARD"),
        rest
    )
    .unwrap();
    let mut r = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("runs.txt"))
        .unwrap();
    r.write_all(b"RUN\r\n").unwrap();
    std::process::exit(7);
 }
"#;

    /// [`RECORDER_RS`], compiled once per test process by the rustc beside
    /// the cargo that builds this crate.
    fn recorder_exe() -> &'static Path {
        static EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        EXE.get_or_init(|| compile_recorder(RECORDER_RS.to_string()))
    }

    /// [`RECORDER_RS`] built for the GUI subsystem: started with no console
    /// (DETACHED_PROCESS) it opens no window, where the console build opens
    /// one (review 27 A6). A batch file still waits for it and reads its
    /// exit code, so it stands in for the real tool behind a shim.
    fn gui_recorder_exe() -> &'static Path {
        static EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        EXE.get_or_init(|| {
            compile_recorder(format!(
                "#![windows_subsystem = \"windows\"]\n{RECORDER_RS}"
            ))
        })
    }

    /// Compile a recorder once per SOURCE, not once per test process: the
    /// exe is cached in `%TEMP%\qontinui-shim-test-recorder-<hash>` and
    /// reused (each process used to leave a 1.5 MB tempdir behind, two since
    /// the GUI build; review 28 nit 6). It is built in a tempdir of its own,
    /// removed afterwards, and renamed into place, so a concurrent test
    /// process sees a whole exe or none.
    fn compile_recorder(source: String) -> PathBuf {
        use std::hash::{Hash, Hasher};
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut hash);
        let cache = std::env::temp_dir().join(format!(
            "qontinui-shim-test-recorder-{:016x}",
            hash.finish()
        ));
        let exe = cache.join("recorder.exe");
        if exe.is_file() {
            return exe;
        }
        let build = tempfile::tempdir().unwrap();
        let src = build.path().join("recorder.rs");
        std::fs::write(&src, source).unwrap();
        let built = build.path().join("recorder.exe");
        let beside = Path::new(env!("CARGO")).with_file_name("rustc.exe");
        let rustc = if beside.is_file() {
            beside
        } else {
            PathBuf::from("rustc")
        };
        let mut cmd = Command::new(rustc);
        cmd.arg("--edition=2021")
            .arg("-o")
            .arg(&built)
            .arg(&src)
            .current_dir(build.path());
        let out = crate::process_helpers::output_with_timeout(cmd, Duration::from_secs(300))
            .expect("rustc runs");
        assert!(
            out.status.success() && built.is_file(),
            "the recorder did not compile: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::create_dir_all(&cache).unwrap();
        // A failed rename is a concurrent process's own (identical) build
        // landing first, or a scanner holding the file a moment: retry
        // briefly, then run the build where it is (its tempdir kept;
        // review 29 A4).
        for _ in 0..10 {
            if std::fs::rename(&built, &exe).is_ok() || exe.is_file() {
                return exe;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let kept = build.keep();
        kept.join("recorder.exe")
    }

    /// Split a Windows command-line tail as the Microsoft C runtime (UCRT)
    /// builds argv: blanks separate arguments outside quotes; a `"` toggles
    /// quoting, and `""` inside quotes is one literal `"`; 2n backslashes
    /// before a `"` are n backslashes and the quote still toggles, 2n+1 are n
    /// backslashes and a literal `"`; backslashes elsewhere are literal.
    /// Checked against Python's own `sys.argv` (a UCRT program) on every
    /// command line these tests record, plus `a""b`, `"a""b"`, `"a"""b"`,
    /// `"" x`, `a\\"b c"`, `"a b\\" c`, `x"y z"w`, `"abc`, `\\\"x`.
    fn crt_argv(tail: &str) -> Vec<String> {
        let chars: Vec<char> = tail.chars().collect();
        let (mut args, mut cur) = (Vec::new(), String::new());
        let (mut in_arg, mut quoted, mut i) = (false, false, 0);
        while i < chars.len() {
            let c = chars[i];
            if c == '\\' {
                let mut n = 0;
                while i < chars.len() && chars[i] == '\\' {
                    n += 1;
                    i += 1;
                }
                in_arg = true;
                if chars.get(i) == Some(&'"') {
                    cur.push_str(&"\\".repeat(n / 2));
                    if n % 2 == 1 {
                        cur.push('"');
                        i += 1;
                    }
                } else {
                    cur.push_str(&"\\".repeat(n));
                }
                continue;
            }
            if c == '"' {
                in_arg = true;
                if quoted && chars.get(i + 1) == Some(&'"') {
                    cur.push('"');
                    i += 2;
                } else {
                    quoted = !quoted;
                    i += 1;
                }
                continue;
            }
            if (c == ' ' || c == '\t') && !quoted {
                if in_arg {
                    args.push(std::mem::take(&mut cur));
                    in_arg = false;
                }
            } else {
                cur.push(c);
                in_arg = true;
            }
            i += 1;
        }
        if in_arg {
            args.push(cur);
        }
        args
    }

    #[test]
    fn crt_argv_splits_as_the_c_runtime() {
        let cases: &[(&str, &[&str])] = &[
            (r#" a "b c" d"#, &["a", "b c", "d"]),
            (r#"a""b"#, &["ab"]),
            (r#""a""b""#, &["a\"b"]),
            (r#""" x"#, &["", "x"]),
            (r#"a\\"b c""#, &["a\\b c"]),
            (r#""a b\\" c"#, &["a b\\", "c"]),
            (r#"\\\"x"#, &["\\\"x"]),
            (
                r#"C:\"Program Files"\x   --session-id p"#,
                &["C:\"Program", "Files\\x   --session-id p"],
            ),
            (r#"a\b "c\d""#, &["a\\b", "c\\d"]),
        ];
        for &(tail, want) in cases {
            assert_eq!(crt_argv(tail), want, "{tail}");
        }
    }

    /// The fake tool's record of its last run, or `None` if it never ran.
    fn recorded(rig: &Rig) -> Option<Recorded> {
        // The fake tool records in UTF-8 (see [`rig`]); lossy only so a
        // stray byte reads as a failure message rather than a panic.
        let text = String::from_utf8_lossy(&std::fs::read(&rig.marker).ok()?).into_owned();
        let line = |key: &str| {
            text.lines()
                .find_map(|l| l.strip_prefix(key))
                .unwrap_or_default()
                .to_string()
        };
        let (sha, raw) = (format!("SHA={}", line("SHA=")), line("ARGS="));
        let guard = format!("GUARD={}", line("GUARD="));
        let argv = crt_argv(&raw);
        Some(Recorded {
            text,
            sha,
            guard,
            raw,
            argv,
        })
    }

    /// How many times the fake real tool ran since the last `run_line`.
    fn run_count(rig: &Rig) -> usize {
        std::fs::read_to_string(&rig.runs)
            .map(|t| t.lines().count())
            .unwrap_or(0)
    }

    /// Run the driver line `line` with `path` as PATH (plus system32) and no
    /// inherited QONTINUI_* variable but a pin, a policy marker and a zero
    /// resolve wait, plus `extra`, so nothing reaches a live runner (only
    /// [`run_typed_stub`] sets QONTINUI_INSTALL_INTERCEPT_PORT, to a loopback
    /// stub's ephemeral port). An inherited `TOOL` or
    /// `REAL` is removed too: the gate test sets `TOOL` on purpose. Returns
    /// stdout+stderr; the caller reads the marker for what ran.
    fn run_line_env(rig: &Rig, line: &str, path: &[String], extra: &[(&str, &str)]) -> String {
        run_line_full(rig, line, path, extra).0
    }

    /// [`run_line_env`], plus the exit code of the `cmd` that ran the driver.
    /// A driver line that names the shim WITHOUT `call` hands control to it
    /// for good, so the driver's `RC=` line never runs and this code is the
    /// shim's own exit code.
    fn run_line_full(
        rig: &Rig,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
    ) -> (String, Option<i32>) {
        let _ = std::fs::remove_file(&rig.marker);
        let _ = std::fs::remove_file(&rig.runs);
        for e in std::fs::read_dir(&rig.cwd).unwrap() {
            let _ = std::fs::remove_file(e.unwrap().path());
        }
        let driver = rig.root.join("driver.bat");
        std::fs::write(
            &driver,
            format!("@echo off\r\n{line}\r\necho RC=%ERRORLEVEL%\r\n"),
        )
        .unwrap();
        let mut cmd = Command::new("cmd");
        cmd.args(["/d", "/c"]).arg(&driver);
        run_shim_command(rig, cmd, line, path, extra, CREATE_NO_WINDOW)
    }

    /// Its own hidden console: the shim switches the console code page while
    /// it captures, and parallel tests sharing one console would switch it
    /// under each other.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// No console at all, so `chcp` cannot switch the code page (the shims'
    /// strict, quote-blind operator check).
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    /// Run `line` as if TYPED at a cmd prompt: handed to `cmd /d /s /c` as
    /// the process's UTF-16 command line, so a non-ASCII character reaches
    /// the shim as itself (a driver .bat is decoded in the console code
    /// page, which best-fits it first) and a `%` needs no doubling. Same
    /// environment as [`run_line_full`]; the status is the shim's own.
    fn run_typed(
        rig: &Rig,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
    ) -> (String, Option<i32>) {
        run_typed_flags(rig, line, path, extra, CREATE_NO_WINDOW)
    }

    /// [`run_typed`] with the process creation flags given.
    fn run_typed_flags(
        rig: &Rig,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
        flags: u32,
    ) -> (String, Option<i32>) {
        use std::os::windows::process::CommandExt;
        let _ = std::fs::remove_file(&rig.marker);
        let _ = std::fs::remove_file(&rig.runs);
        for e in std::fs::read_dir(&rig.cwd).unwrap() {
            let _ = std::fs::remove_file(e.unwrap().path());
        }
        let mut cmd = Command::new("cmd");
        cmd.raw_arg(format!("/d /s /c \"{line}\""));
        run_shim_command(rig, cmd, line, path, extra, flags)
    }

    fn run_shim_command(
        rig: &Rig,
        cmd: Command,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
        flags: u32,
    ) -> (String, Option<i32>) {
        run_shim_command_with(rig, cmd, line, path, extra, flags, None)
    }

    /// [`run_typed`] against a [`PreCallStub`]: the one entry that hands the
    /// shim a QONTINUI_INSTALL_INTERCEPT_PORT (review 37 A3). Safe because
    /// the port can come only from a stub, which this process bound on
    /// 127.0.0.1:0 and which refuses 9876, and it is set on the child
    /// Command's own environment, never on this test process's.
    fn run_typed_stub(
        rig: &Rig,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
        stub: &PreCallStub,
    ) -> (String, Option<i32>) {
        use std::os::windows::process::CommandExt;
        let _ = std::fs::remove_file(&rig.marker);
        let _ = std::fs::remove_file(&rig.runs);
        let mut cmd = Command::new("cmd");
        cmd.raw_arg(format!("/d /s /c \"{line}\""));
        run_shim_command_with(rig, cmd, line, path, extra, CREATE_NO_WINDOW, Some(stub))
    }

    fn run_shim_command_with(
        rig: &Rig,
        mut cmd: Command,
        line: &str,
        path: &[String],
        extra: &[(&str, &str)],
        flags: u32,
        stub: Option<&PreCallStub>,
    ) -> (String, Option<i32>) {
        use std::os::windows::process::CommandExt;
        let sysroot = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        cmd.current_dir(&rig.cwd)
            .stdin(Stdio::null())
            .creation_flags(flags);
        for (k, _) in std::env::vars() {
            let upper = k.to_ascii_uppercase();
            if upper.starts_with("QONTINUI_") || upper == "TOOL" || upper == "REAL" {
                cmd.env_remove(k);
            }
        }
        cmd.env("PATH", format!("{};{sysroot}\\system32", path.join(";")))
            .env("QONTINUI_PINNED_SESSION_ID", PIN)
            .env("QONTINUI_POLICY_DELIVERED_SHA", "inheritedsha")
            .env("QONTINUI_SHIM_RESOLVE_WAIT_SECS", "0");
        for (k, v) in extra {
            assert_ne!(
                *k, "QONTINUI_INSTALL_INTERCEPT_PORT",
                "never reach a runner"
            );
            // An empty value REMOVES the variable (cmd's default for
            // `NoDefaultCurrentDirectoryInExePath`, which this harness may set).
            if v.is_empty() {
                cmd.env_remove(k);
            } else {
                cmd.env(k, v);
            }
        }
        if let Some(stub) = stub {
            assert_ne!(stub.port, 9876, "never reach a runner");
            cmd.env("QONTINUI_INSTALL_INTERCEPT_PORT", stub.port.to_string());
        }
        let out = crate::process_helpers::output_with_timeout(cmd, BUDGET)
            .unwrap_or_else(|e| panic!("{line}: the shim did not return: {e}"));
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (text, out.status.code())
    }

    fn run_line(rig: &Rig, line: &str, path: &[String]) -> String {
        run_line_env(rig, line, path, &[])
    }

    fn shim_dir(rig: &Rig, name: &str, body: &str, tool: &str) -> PathBuf {
        let dir = rig.root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{tool}.cmd")), body).unwrap();
        dir
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    /// No line of the output STARTS with the injected command's output (a
    /// quote-flipped `echo INJECTED"\x` prints `INJECTED"\x"`, not a bare
    /// `INJECTED`), and nothing was written into the cwd (the `type
    /// nul>INJECTED` payloads create a file there if they run).
    fn assert_nothing_ran(rig: &Rig, argline: &str, out: &str) {
        assert!(
            !out.lines().any(|l| l.trim_start().starts_with("INJECTED")),
            "{argline}: prompt text ran as a command: {out}"
        );
        let created: Vec<_> = std::fs::read_dir(&rig.cwd).unwrap().collect();
        assert!(
            created.is_empty(),
            "{argline}: the shim wrote into the cwd: {created:?}"
        );
    }

    /// What the real tool must have received.
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Expect {
        /// A session: `--session-id <pin>` as two argv entries of their own.
        Pinned,
        /// The user chose a session (`--resume abc`): the :passthrough
        /// dispatch, no `--session-id` in the raw text at all.
        UserChose,
        /// The shim appended `--session-id <pin>` (it is in the raw text),
        /// but an unbalanced quote in the user's own argument makes the C
        /// runtime fold it into the LAST argv entry, so Claude Code reads it
        /// as prompt text and the session is NOT pinned. Measured, not
        /// desired: the shim cannot rebalance the caller's quotes, and the
        /// argument was already malformed for the real tool. Every such row
        /// has a backslash before a quote (`C:\"...`), which the CRT reads
        /// as a literal quote where cmd reads a quote.
        Swallowed,
        /// A bare `--` (not an option's value): the .cmd dispatch appends
        /// after `%*`, so anything it added would be prompt text after the
        /// user's own `--` (review 24 A5). The pin goes BEFORE the arguments
        /// instead, as `--session-id=<pin>` (review 25 A8; the exe and bash
        /// shims insert their flags before the `--` that ends the options,
        /// review 35 A1).
        AfterTerminator,
    }

    /// `--session-id <pin>` among the tokens Claude Code reads as options:
    /// adjacent, and before any `--` that ends the options (a pin after the
    /// user's `--` is prompt text).
    fn has_pin(argv: &[String]) -> bool {
        qontinui_runner_lib::claude_env::claude_argv_scanned_tokens(argv)
            .windows(2)
            .any(|w| w[0] == "--session-id" && w[1] == PIN)
    }

    /// The `.cmd` fallback classifies NO invocation as non-session: every
    /// `--version` / `--help` / management-subcommand run is pinned, as on
    /// main (83475abb6). A cmd-side classifier unpinned the prompts `fix,-h`,
    /// `x=--version`, `--name a=-h`, `install, then run the tests` (cmd splits
    /// on `,;=`), and its second dispatch route ran an operator group after a
    /// scan-ending token (review A1/A2). Mutations each case catches: adding
    /// any flag or subcommand match back unpins the `--version` / `fix,-h` /
    /// `mcp list` rows; going back to `set "TOK=%~1"` runs the text after the
    /// `&` of `C:\"a&echo INJECTED"\x` (prints `INJECTED"\x"`) and of
    /// `C:\"a&type nul>INJECTED&rem "\x` (creates the file), both measured.
    ///
    /// The dispatch runs with delayed expansion OFF (review 22 A1), so a `!`
    /// reaches the tool as typed (`"fix it!"` as `fix it!`), and the scan
    /// reads the same text. Main dispatched with it on: a `!` ate text from
    /// what the tool received, and with hook settings set it ate the
    /// appended `--settings` too. An unquoted `)` is refused by the operator
    /// check (exit 255, nothing run).
    #[test]
    fn identity_cmd_pins_non_session_invocations_and_never_runs_prompt_text() {
        use Expect::*;
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let cases: &[(&str, Expect)] = &[
            // No non-session classifier here: the info flags are pinned, as
            // on main (the exe and bash shims pass them through).
            ("--version", Pinned),
            ("-v", Pinned),
            ("-V", Pinned),
            ("--help", Pinned),
            ("-h", Pinned),
            ("\"\" --version", Pinned),
            ("--model opus -v", Pinned),
            ("--name -- -v", Pinned),
            ("--add-dir a -v", Pinned),
            // A session choice wins, as on main: the :passthrough dispatch.
            ("--resume abc --help", UserChose),
            ("-- --help", AfterTerminator),
            ("-p hi", Pinned),
            // A management subcommand is pinned too, as on main.
            ("mcp list", Pinned),
            ("project purge", Pinned),
            ("agents", Pinned),
            // cmd splits on `,;=`, so a cmd classifier read these prompts as
            // `install` / `stop` / `-h` / `--version` and unpinned them.
            ("install, then run the tests", Pinned),
            ("stop; summarize the logs", Pinned),
            ("fix,-h", Pinned),
            ("x=--version", Pinned),
            ("--name a=-h", Pinned),
            ("-p;-h", Pinned),
            // A required-value option's value (review A4).
            ("--prefill -h", Pinned),
            ("--prefill -c", Pinned),
            ("--prefill-b64 -h", Pinned),
            ("--deep-link-cwd-b64 -c", Pinned),
            // Quotes. The scan walks the raw line and toggles on EVERY quote,
            // while CRT reads a doubled quote inside a quoted run as a literal
            // quote: `"""--continue"` is the CRT prompt `"--continue` and
            // `"""--model" -c` a prompt then -c. Known residual of that walk
            // (its doc names CMD_SPLIT_RESIDUAL_CASES): the first and third
            // rows read a choice CRT does not see (the pane runs unpinned),
            // and the fourth misses CRT's real -c (pinned beside it).
            ("\"\"\"--continue\"", UserChose),
            ("resume\"\"\"\"", Pinned),
            ("hi \"\"\"-c\"", UserChose),
            ("\"\"\"--model\" -c", Pinned),
            ("--model \"\"\"-c\"", Pinned),
            ("\"--resume\" abc", UserChose),
            ("\"--continue\"", UserChose),
            ("\"\" -c", UserChose),
            // A bare `resume` is a prompt (review r14 A3): Claude Code 2.1.334
            // has no `resume` command, so every spelling of it is pinned.
            ("resume", Pinned),
            ("\"\"resume", Pinned),
            ("r\"\"esume", Pinned),
            ("resume\"\"", Pinned),
            // The .cmd fallback pins every run, these included.
            ("import codex", Pinned),
            ("plugin eval init", Pinned),
            ("fix the mcp server", Pinned),
            ("-p mcp", Pinned),
            ("--model mcp", Pinned),
            // Exact case, as Claude Code's own lookup.
            ("MCP list", Pinned),
            ("Update the README", Pinned),
            ("--VERSION", Pinned),
            // An option's VALUE is never the flag.
            ("--model -v", Pinned),
            ("--model -V", Pinned),
            ("--name -h hi", Pinned),
            ("\"fix the -h flag\"", Pinned),
            ("\"write a > out.txt\"", Pinned),
            ("\"fix a&echo INJECTED\" more", Pinned),
            ("\"fix a&type nul>INJECTED\" more", Pinned),
            ("\"mcp & echo INJECTED\"", Pinned),
            ("C:\\\"Program Files\"\\x", Swallowed),
            ("C:\\\"a&echo INJECTED\"\\x", Swallowed),
            ("C:\\\"a&type nul>INJECTED&rem \"\\x", Swallowed),
            ("\"a<b\"", Pinned),
            // A `!` reaches the tool as typed (main stripped it).
            ("\"fix it!\"", Pinned),
            ("\"fix it!\" --help", Pinned),
            // A quoted `)` is text.
            ("\"fix the bug (see issue 12)\"", Pinned),
            ("\"--version a)\"", Pinned),
        ];
        for &(argline, expect) in cases {
            let out = run_line(&rig, &format!("call claude {argline}"), &path);
            let rec = recorded(&rig)
                .unwrap_or_else(|| panic!("{argline}: the real claude never ran: {out}"));
            assert_nothing_ran(&rig, argline, &out);
            assert_eq!(run_count(&rig), 1, "{argline}: ran more than once: {out}");
            assert!(out.contains("RC=7"), "{argline}: exit code lost: {out}");
            let ran = &rec.text;
            match expect {
                Pinned => assert!(has_pin(&rec.argv), "{argline}: not pinned: {:?}", rec.argv),
                UserChose => {
                    assert!(!rec.raw.contains("--session-id"), "{argline}: {ran}");
                }
                AfterTerminator => {
                    let pin_eq = format!("--session-id={PIN}");
                    assert_eq!(
                        rec.argv.first().map(String::as_str),
                        Some(pin_eq.as_str()),
                        "{argline}: the pin is not the first word: {ran}"
                    );
                    assert_eq!(
                        rec.argv
                            .iter()
                            .filter(|a| a.contains("--session-id"))
                            .count(),
                        1,
                        "{argline}: {ran}"
                    );
                }
                Swallowed => {
                    assert!(
                        rec.raw.contains(&format!("--session-id {PIN}")),
                        "{argline}: the shim did not append the pin: {ran}"
                    );
                    assert!(
                        !rec.argv.iter().any(|a| a == "--session-id"),
                        "{argline}: now pinned as its own argv entry; update the row: {:?}",
                        rec.argv
                    );
                }
            }
            if argline.contains('!') {
                assert!(
                    rec.argv.iter().any(|a| a == "fix it!"),
                    "{argline}: the `!` did not reach the tool as typed: {:?}",
                    rec.argv
                );
            }
        }
        // The exact argv of the quoted parenthesis row and the split prompts.
        for (argline, want) in [
            (
                "\"fix the bug (see issue 12)\"",
                &["fix the bug (see issue 12)", "--session-id", PIN][..],
            ),
            (
                "install, then run the tests",
                &[
                    "install,",
                    "then",
                    "run",
                    "the",
                    "tests",
                    "--session-id",
                    PIN,
                ],
            ),
        ] {
            let out = run_line(&rig, &format!("call claude {argline}"), &path);
            let rec = recorded(&rig)
                .unwrap_or_else(|| panic!("{argline}: the real claude never ran: {out}"));
            assert_eq!(rec.argv, want, "{argline}: {out}");
        }
        // An unquoted `)` would close the dispatch's block early (main
        // aborted there too, at the `--session-id` written after it): the
        // operator check refuses it first, exit 255, nothing run.
        for argline in [
            "fix the bug (see issue 12)",
            "\"fix it!\" (see 12)",
            "--version a)",
            "-h fix the bug (see issue 12)",
            "mcp add srv -- python -c print(1)",
        ] {
            // Through `call` the refusal returns to the driver, which prints
            // its exit code (the old guard's syntax error ended the driver).
            let out = run_line(&rig, &format!("call claude {argline}"), &path);
            assert!(out.contains("RC=255"), "{argline}: {out}");
            assert_eq!(run_count(&rig), 0, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
        // On the :passthrough block (a session the user chose, or a nested
        // run) main let the early `)` close the dispatch's `if` arm: the real
        // tool ran with the text before it, and the `else` arm's
        // `call %TOOL% %*` then re-entered the shim by name until cmd's
        // nesting limit (~333 runs, exit 255; review 16 A2). The operator
        // check refuses the `)` first, ahead of the recursion guard.
        for (argline, env) in [
            ("--resume abc x)", &[][..]),
            ("-c thanks :)", &[][..]),
            (
                "--resume abc x)",
                &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..],
            ),
        ] {
            let (out, _) = run_line_full(&rig, &format!("call claude {argline}"), &path, env);
            assert!(out.contains("RC=255"), "{argline} {env:?}: {out}");
            assert_eq!(run_count(&rig), 0, "{argline} {env:?}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
        // Caret-escaped and unquoted: the driver's own parse consumes the
        // caret (no CALL to double it), so %* carries a bare operator, the
        // shape a CreateProcess of the .cmd gives. The operator check
        // refuses them (exit 255), as 83475abb6's `[%1]` walk aborted; main ran
        // these through `call ... %*` (a5323cf6f). They must never run or
        // redirect, with or without the recursion guard set.
        for argline in [
            "hi a^&echo INJECTED",
            "a^&echo INJECTED",
            "a^&type nul^>INJECTED",
            "a^|echo INJECTED",
            "\"a\"^&echo INJECTED",
            "--version a^&echo INJECTED",
        ] {
            for env in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                let (out, code) = run_line_full(&rig, &format!("claude {argline}"), &path, env);
                assert_eq!(code, Some(255), "{argline} {env:?}: {out}");
                assert_eq!(run_count(&rig), 0, "{argline} {env:?}: {out}");
                assert_nothing_ran(&rig, argline, &out);
                assert!(
                    !rig.cwd.join("out.txt").exists(),
                    "{argline}: redirected: {out}"
                );
            }
        }
        // An unquoted redirect: CALL, which takes the capture and runs the
        // tool, drops it with the word after it for both, and redirects
        // nothing (main created out.txt). The tool gets the rest.
        for argline in ["a^>out.txt", "hi a^<out.txt"] {
            for env in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                let (out, code) = run_line_full(&rig, &format!("claude {argline}"), &path, env);
                assert_eq!(code, Some(7), "{argline} {env:?}: {out}");
                assert_eq!(run_count(&rig), 1, "{argline} {env:?}: {out}");
                assert_nothing_ran(&rig, argline, &out);
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
                let mut want: Vec<&str> = argline.split(' ').collect();
                want.pop();
                want.push("a");
                if env.is_empty() {
                    want.extend(["--session-id", PIN]);
                }
                assert_eq!(rec.argv, want, "{argline} {env:?}: {}", rec.text);
            }
        }
        // An operator inside quotes is text, and runs as text.
        for argline in ["\"a & b\" c", "\"x | y\"", "\"fix (see 12)\""] {
            let out = run_line(&rig, &format!("claude {argline}"), &path);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert!(has_pin(&rec.argv), "{argline}: {:?}", rec.argv);
            assert_nothing_ran(&rig, argline, &out);
        }
        // An ODD number of quotes is refused (exit 255, nothing run; review
        // 23 A4), pinned, chosen and nested alike. Main ran it: the open
        // quote took the rest of the dispatch line as text, so the shim's
        // appended pin (and --settings, --mcp-config) folded into the last
        // argument, which Claude Code read as prompt text.
        for argline in [
            "--resume abc \"x",
            "-c \"x",
            "--version \"x",
            "what is a 5\" pipe",
            "say \"hi & type nul>INJECTED",
        ] {
            for env in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                let out = run_line_env(&rig, &format!("call claude {argline}"), &path, env);
                assert!(out.contains("RC=255"), "{argline} {env:?}: {out}");
                assert!(
                    out.contains("leave a double quote open"),
                    "{argline} {env:?}: {out}"
                );
                assert_eq!(run_count(&rig), 0, "{argline} {env:?}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
        }
        // A caret-escaped quote. Review 18 A1: the `[%1]` guard's own IF ran
        // `md` for this argument (main passed it to the tool). CALL, which
        // takes the capture and runs the tool, consumes the caret for both,
        // so the quote after it is a quote to the check and to the tool
        // alike: the text runs as one argument, once, and nothing else runs
        // (the scan reads the trailing `-c` as the user's choice).
        for (argline, want) in [
            ("a^^\"b c\"", &["ab c", "--session-id", PIN][..]),
            (
                "^^\"x] NEQ [y] md INJECTED ^\"",
                &["x] NEQ [y] md INJECTED ", "--session-id", PIN],
            ),
            (
                "^^\"x] NEQ [y] md INJECTED ^\" -c",
                &["x] NEQ [y] md INJECTED ", "-c"],
            ),
        ] {
            for env in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                for p in [&path[..], &path[..1]] {
                    let what = format!("{argline} {env:?} {}", p.len());
                    let (out, code) = run_line_full(&rig, &format!("claude {argline}"), p, env);
                    assert_nothing_ran(&rig, argline, &out);
                    // With no real tool on PATH the run exits 127 and runs
                    // nothing (nested, before anything parses the arguments).
                    if p.len() == 1 {
                        assert_eq!(code, Some(127), "{what}: {out}");
                        assert_eq!(run_count(&rig), 0, "{what}: {out}");
                        continue;
                    }
                    assert_eq!(code, Some(7), "{what}: {out}");
                    assert_eq!(run_count(&rig), 1, "{what}: {out}");
                    let rec = recorded(&rig).unwrap_or_else(|| panic!("{what}: never ran: {out}"));
                    let want: Vec<&str> = if env.is_empty() {
                        want.to_vec()
                    } else {
                        want.iter()
                            .copied()
                            .filter(|w| *w != "--session-id" && *w != PIN)
                            .collect()
                    };
                    assert_eq!(rec.argv, want, "{what}: {}", rec.text);
                }
            }
        }
    }

    /// Carets, `!` and `/?` typed at a prompt: the driver names the shim
    /// without `call`, so %* carries what a CreateProcess of the .cmd gives.
    /// - an unquoted operator after the driver's parse (`a^&echo X`) is
    ///   refused before the dispatch can run it (the raw-argv scan alone let
    ///   `call ... %*` run it, a5323cf6f);
    /// - an unquoted caret is refused too (`-c^^`, `^^ hi`): 83475abb6 and
    ///   main pinned `-c^` beside the choice, and a lone caret let an
    ///   operator after it run (review 16 A1's residual, now closed);
    /// - the injection inputs of review rounds 10 and 11 (a caret-ended quote
    ///   pair, `/? ^& ...`, the `"%~1"==""` look-ahead's `-c !"=="" ...!`, a
    ///   partly-quoted `C:\"a&...`) create nothing and print nothing;
    /// - review 22 A1: the scan and the dispatch both read `!` with delayed
    ///   expansion OFF, so `! --resume abc !` is a choice to both (no pin)
    ///   and reaches the tool as typed. Main stripped the pairs in both (the
    ///   tool got nothing but the pin); review round 12 measured a release
    ///   that stripped them in one place and not the other. An unescaped `)`
    ///   is refused (exit 255, nothing run), info flags included;
    /// - review A1: an operator GROUP after a scan-ending `!` / `^^` / `!x!`
    ///   behind an info flag aborts too (a second, non-session dispatch route
    ///   ran it); with an escaped `)` before the group main's pinned block
    ///   ran it, and the operator check now refuses the `)` (review 16);
    /// - the raw-argv scan reads past a `!`-only token, so a later choice is
    ///   seen and the run is not pinned (83475abb6's `[%1]` walk stopped
    ///   there and pinned beside it). The operator check reads the capture
    ///   with delayed expansion off, so a `!` pair cannot hide an operator
    ///   (main ran the paren-free form, review 16 A1);
    /// - an unquoted caret-escaped quote puts cmd's parse out of step with
    ///   how it split the arguments (`hi ^^"=="" type nul>X&rem "` created X
    ///   on 83475abb6 and main); its caret is refused.
    #[test]
    fn identity_cmd_reads_caret_and_bang_arguments_without_running_them() {
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        // (argline, pinned): the real tool runs once and nothing else runs.
        let mut pin_changed = Vec::new();
        for (argline, pinned) in [
            // The raw-argv scan reads past a lone `!` (the `[%1]` walk of
            // 83475abb6 stopped there and pinned beside the choice): the
            // choice is read, and the run is not pinned.
            ("! --resume abc", false),
            // Round 11 A1: the quoted `%~1` look-ahead ran this text.
            (r#"-c !"=="" type nul>INJECTED&rem "!"#, false),
            (r#"-c !"=="" echo INJECTED&rem "!"#, false),
            (r#"!"=="" type nul>INJECTED&rem "! hi"#, true),
            // `set "TOK=%~1"` ran the text after the `&` (main created it).
            (r#"C:\"a&type nul>INJECTED&rem "\x"#, false),
            // Review 22 A1: a `!` is text, so the choice between the pairs is
            // read and reaches the tool (main stripped both, and pinned).
            ("! --resume abc !", false),
            ("fix it !! --continue !!", false),
            ("--name=! --resume --name=! abc", false),
        ] {
            let out = run_line(&rig, &format!("claude {argline}"), &path);
            let rec = recorded(&rig)
                .unwrap_or_else(|| panic!("{argline}: the real claude never ran: {out}"));
            assert_nothing_ran(&rig, argline, &out);
            assert_eq!(run_count(&rig), 1, "{argline}: ran more than once: {out}");
            if has_pin(&rec.argv) != pinned {
                pin_changed.push(format!("{argline}: pinned={} ({})", !pinned, rec.text));
            }
        }
        assert!(
            pin_changed.is_empty(),
            "pin changed; update the rows:\n{}",
            pin_changed.join("\n")
        );
        // The exact text: a chosen session's run gets its arguments as typed,
        // `!` included (main gave `! --resume abc !` nothing but the pin).
        for argline in [
            "! --resume abc !",
            "fix it !! --continue !!",
            "--name=! --resume --name=! abc",
            r#"-c !"=="" echo INJECTED&rem "!"#,
        ] {
            let out = run_line(&rig, &format!("claude {argline}"), &path);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert_eq!(rec.raw.trim_end(), argline, "{}", rec.text);
        }
        // Round 12 A3: an operator after a scan-ending `!` and a later
        // unquoted `)`. Main aborts each (exit 255, nothing run), behind an
        // info flag (`--version`, `--help`) as well, and with no real tool on
        // PATH (the by-name arm) as well.
        // Review A1: an operator GROUP after a scan-ending `!`, `^^` or `!x!`
        // behind an info flag. The removed non-session dispatch RAN the first
        // one (`claude --version ! a^&(echo PWNED` echoed PWNED); main's
        // pinned block aborts every one, measured against main's template
        // and this one with and without a real tool on PATH.
        // Review 16 A1: the paren-free forms. Main ran them (it parses no
        // argument before the dispatch), and so did the first operator guard
        // of this change, whose `[%1]` read `[]` for a `!`, `!!` or `!x!`
        // token and ended its walk there. The operator check reads the
        // capture with delayed expansion off and refuses them.
        // A caret CALL leaves is refused too: review 16 A1's residual, where
        // a lone caret let the operator after it run.
        let bare = [s(&a)];
        for argline in [
            "fix it !! ^& type nul^>INJECTED",
            "! a^&type nul^>INJECTED",
            "!x! a^&type nul^>INJECTED",
            "--version ! a^&type nul^>INJECTED",
            "-c ! ^& type nul^>INJECTED",
            // An ESCAPED `)` before the group: main closed the pinned
            // block's `if` arm early and ran the group as a command of its
            // own; the operator check refuses the bare `)`.
            "fix ! a^) ^& (echo INJECTED",
            "fix it !! ^& echo INJECTED (twice)",
            "! a^|ver^>INJECTED )",
            "--version ! a^|ver^>INJECTED )",
            "! a^|ver^>INJECTED ) -c",
            "--help ! a^&ver^>INJECTED )",
            "--version ! a) else (echo INJECTED",
            "--version ! a^&(echo INJECTED",
            "-h ^^ a^&(type nul^>INJECTED",
            "--help !x! a^&(echo INJECTED)",
            "--version ! a ^&^& (type nul^>INJECTED)",
            "^^^^ mcp list",
            "^^ a^&type nul^>INJECTED",
            "fix,^^,a^&echo INJECTED",
        ] {
            for p in [&path[..], &bare[..]] {
                let (out, code) = run_line_full(&rig, &format!("claude {argline}"), p, &[]);
                assert_eq!(code, Some(255), "{argline}: {out}");
                assert_eq!(run_count(&rig), 0, "{argline}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
        }
        // A caret CALL consumes, for the capture and the tool alike: the run
        // reads as the tool gets it (`-c^` is `-c`, as on main), once, and
        // nothing else runs. A caret that survives CALL (`^^^^` typed) is
        // refused above.
        for (argline, want) in [
            ("-c^^", &["-c"][..]),
            ("--resume^^ abc", &["--resume", "abc"]),
            ("^^ hi", &["hi", "--session-id", PIN]),
            ("^^ --resume abc", &["--resume", "abc"]),
            ("^^ mcp list", &["mcp", "list", "--session-id", PIN]),
            (
                "--version ! a^^",
                &["--version", "!", "a", "--session-id", PIN],
            ),
            (
                r#"x"=="x" echo y&type nul>INJECTED&rem "^^"#,
                &["x==x echo y&type nul>INJECTED&rem ", "--session-id", PIN],
            ),
        ] {
            let (out, code) = run_line_full(&rig, &format!("claude {argline}"), &path, &[]);
            assert_eq!(code, Some(7), "{argline}: {out}");
            assert_eq!(run_count(&rig), 1, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert_eq!(rec.argv, want, "{argline}: {}", rec.text);
        }
        // `/? ^& ...` aborts before anything runs. `/?` alone reaches the
        // tool, pinned: this batch tool is entered through CALL, whose
        // values are doubled, so CALL never sees the `/?` as its own (main
        // printed CALL's help and exited 0).
        let out = run_line(&rig, "claude /? ^& type nul^>INJECTED ^& rem", &path);
        assert_nothing_ran(&rig, "/? ^& ...", &out);
        assert_eq!(run_count(&rig), 0, "/? ^& ...: {out}");
        let (out, code) = run_line_full(&rig, "claude /?", &path, &[]);
        assert_eq!(code, Some(7), "claude /?: {out}");
        assert_nothing_ran(&rig, "/?", &out);
        assert_eq!(run_count(&rig), 1, "claude /?: {out}");
        let rec = recorded(&rig).unwrap_or_else(|| panic!("claude /?: never ran: {out}"));
        assert_eq!(rec.argv, ["/?", "--session-id", PIN], "{}", rec.text);
        // An unquoted caret-escaped quote puts cmd's parse out of step with
        // how it split the arguments (round 11 A2): main and 83475abb6 ran
        // the text after it. Its caret is refused (exit 255).
        for argline in [
            r#"hi ^^"=="" type nul>INJECTED&rem ""#,
            r#"^^"=="" type nul>INJECTED&rem " hi"#,
        ] {
            let (out, code) = run_line_full(&rig, &format!("claude {argline}"), &path, &[]);
            assert_eq!(code, Some(255), "{argline}: {out}");
            assert_eq!(run_count(&rig), 0, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
        }
    }

    /// Review 19: input that the argument capture used to read differently
    /// from the dispatch, typed at a prompt (UTF-16, no driver .bat).
    /// A1: the capture is FOR-substituted, so `%~$NAME:a` cut a quote or the
    /// operator itself out of it, and the payload ran on every code page.
    /// A2: the capture was written in the console code page, whose best-fit
    /// turned a fullwidth or typographic quote, or a combining diaeresis,
    /// into a `"` the check toggled on (cp437, cp850, cp1252). Both are
    /// refused (exit 255, nothing run), behind the recursion guard and a
    /// chosen session too. A3: the same best-fit refused ordinary non-ASCII
    /// prompts and read a fullwidth hyphen as `-c`; they run, pinned.
    #[test]
    fn identity_cmd_refuses_input_its_capture_reads_differently() {
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        for argline in [
            r#""x %~$":a ^& type nul^>INJECTED"#,
            "x%~$^&type nul^>INJECTED^&rem :a",
            "x%~$^&type nul^>INJECTED^&rem :b",
            "--resume abc x%~$^&type nul^>INJECTED^&rem :a",
            "\u{ff02} ^& type nul^>INJECTED",
            "\u{201c} ^& type nul^>INJECTED",
            "\u{201d} ^& type nul^>INJECTED",
            "u\u{308}ber ^& type nul^>INJECTED",
            "\u{ff02}x^&type nul^>INJECTED",
            "-c \u{ff02} ^& type nul^>INJECTED",
        ] {
            for guard in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, guard);
                assert_eq!(code, Some(255), "{argline} {guard:?}: {out}");
                assert_eq!(run_count(&rig), 0, "{argline} {guard:?}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
        }
        for argline in [
            "hello \u{ff09}",
            "hello \u{ff06} world",
            "u\u{308}ber \"a & b\"",
            "\u{ff0d}c hello",
        ] {
            let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, &[]);
            assert_eq!(run_count(&rig), 1, "{argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{argline}: never ran: {out}"));
            assert!(
                rec.argv
                    .windows(2)
                    .any(|w| w[0] == "--session-id" && w[1] == PIN),
                "{argline}: not pinned: {}",
                rec.text
            );
            assert_ne!(code, Some(255), "{argline}: {out}");
        }
    }

    /// The argument text is expanded ONCE on every dispatch, as the capture
    /// the operator check walks was (review 21 A1). Through
    /// `call "%REAL%" %* ...` CALL expanded it a second time, so `%"%` pairs
    /// that quoted an operator for the check were gone by then: typed
    /// `claude %"%^"%"%&md INJECTED` passed the check and ran
    /// `md INJECTED --session-id <pin>`. Every tool, .exe included, is run
    /// through CALL with every value doubled (`call "%%REAL%%" %%* ...`),
    /// which CALL's own pass inserts once, as the capture's CALL inserted
    /// them. Every `%` shape below with balanced quotes reaches each kind of
    /// tool as typed (the record is the argument text plus the shim's own
    /// tail) and nothing else runs, on the pinned and the guarded passthrough
    /// dispatch. A `%` in an ordinary prompt survives too, where CALL ate it
    /// (`"50% done"` reached the tool as `"50 done"`), and so do `%a` and `%b`,
    /// which the two FOR-variable captures this replaced refused (review 19
    /// A1). A row leaving a quote open is refused (exit 255, nothing run,
    /// review 23 A4): what the shim appends would join its last argument.
    /// Rows are typed at a prompt, so a `%NAME%` the typing cmd knows is
    /// expanded before the shim sees it; the rows use names no environment
    /// defines.
    #[test]
    fn identity_cmd_dispatch_never_reexpands_percent() {
        for kind in [Real::Cmd, Real::Exe, Real::NpmShim] {
            dispatch_never_reexpands_percent(kind);
        }
    }

    fn dispatch_never_reexpands_percent(kind: Real) {
        let rig = rig_with("claude", kind);
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let rows = [
            r#""%"%"&md INJECTED""#,
            r#"%"&md INJECTED&"%"#,
            r#"%* hi"#,
            r#"%~dp0 %0 %1"#,
            r#"%%x"#,
            r#""50% done""#,
            r#"50% done"#,
            r#"100%"#,
            r#""%QX_UNSET_21%""#,
            r#"a%QX_UNSET_21%b"#,
            r#"50%a done"#,
            r#"x %b"#,
            r#""%a" "%b""#,
        ];
        let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
        for argline in rows {
            let line = format!("claude {argline}");
            // Pinned: the argument text, then `   --session-id <pin>`.
            let (out, code) = run_typed(&rig, &line, &path, &[]);
            assert_eq!(code, Some(7), "{kind:?} {argline}: {out}");
            assert_eq!(run_count(&rig), 1, "{kind:?} {argline}: {out}");
            assert_nothing_ran(&rig, argline, &out);
            let rec =
                recorded(&rig).unwrap_or_else(|| panic!("{kind:?} {argline}: never ran: {out}"));
            assert_eq!(
                rec.raw.trim_end(),
                format!("{argline}   --session-id {PIN}"),
                "{kind:?} {argline}: {}",
                rec.text
            );
            assert!(has_pin(&rec.argv), "{kind:?} {argline}: {}", rec.text);
            // The recursion guard's passthrough: the same text, no pin.
            let (out, code) = run_typed(&rig, &line, &path, &guard);
            assert_eq!(code, Some(7), "{kind:?} {argline} (guard): {out}");
            assert_eq!(run_count(&rig), 1, "{kind:?} {argline} (guard): {out}");
            assert_nothing_ran(&rig, argline, &out);
            let rec = recorded(&rig)
                .unwrap_or_else(|| panic!("{kind:?} {argline} (guard): never ran: {out}"));
            assert_eq!(
                rec.raw.trim_end(),
                argline,
                "{kind:?} {argline} (guard): {}",
                rec.text
            );
        }
        // An odd number of quotes: the `&` the check sees quoted would be
        // quoted for the tool too, but the pin would join the last argument.
        // Refused before the recursion guard, so nested runs too.
        for argline in [
            r#"%"%^"%"%&md INJECTED"#,
            r#"%"%^"%"%&md INJECTED --resume abc"#,
            r#"%"% & md INJECTED"#,
            r#"%"%"%"%&md INJECTED"#,
            r#"%%"%%^"%%"%%&md INJECTED"#,
            r#"%~"%^"%"%&md INJECTED"#,
            r#"%~$PATH:"%^"%"%&md INJECTED"#,
            r#"%QX_UNSET_21%"^"%"%&md INJECTED"#,
        ] {
            for env in [&[][..], &guard[..]] {
                let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, env);
                assert_eq!(code, Some(255), "{kind:?} {argline} {env:?}: {out}");
                assert_eq!(run_count(&rig), 0, "{kind:?} {argline} {env:?}: {out}");
                assert_nothing_ran(&rig, argline, &out);
                assert!(
                    out.contains("leave a double quote open"),
                    "{kind:?} {argline} {env:?}: the refusal names its reason: {out}"
                );
            }
        }
        // Ordinary `%` prompts keep their argv exactly.
        for (argline, want) in [
            (r#""50% done""#, &["50% done"][..]),
            ("100%", &["100%"]),
            ("50% done", &["50%", "done"]),
            ("50%a done", &["50%a", "done"]),
        ] {
            let (out, _) = run_typed(&rig, &format!("claude {argline}"), &path, &[]);
            let rec =
                recorded(&rig).unwrap_or_else(|| panic!("{kind:?} {argline}: never ran: {out}"));
            let mut full: Vec<&str> = want.to_vec();
            full.extend(["--session-id", PIN]);
            assert_eq!(rec.argv, full, "{kind:?} {argline}: {}", rec.text);
        }
    }

    /// Review 22 A1: the dispatch ran with delayed expansion ON, which
    /// deletes a `!...!` pair AFTER cmd has parsed the line. A pair holding an
    /// odd number of quotes then unquoted an operator the check had seen
    /// quoted, and a batch tool re-parsed it and ran it:
    /// `claude !"! &md INJECTED` and
    /// `claude "Nice work!" thanks! "&md INJECTED&rem "` created INJECTED
    /// through npm's cmd-shim and the rig's `.cmd`. The dispatch runs with
    /// delayed expansion off: every quote-balanced row reaches every kind of
    /// tool once, as typed, and nothing else runs, pinned and nested alike.
    /// A row leaving a quote open (`!"! &md INJECTED`) is refused (exit 255,
    /// nothing run, review 23 A4): the pin the shim appends joined its last
    /// argument, as one prompt word.
    #[test]
    fn identity_cmd_bang_pairs_never_unquote_an_operator() {
        for kind in [Real::Cmd, Real::Exe, Real::NpmShim] {
            let rig = rig_with("claude", kind);
            let dir = rig.root.join("qontinui-identity-a");
            let a = shim_dir(
                &rig,
                "qontinui-identity-a",
                &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            for argline in [
                r#""Nice work!" thanks! "&md INJECTED&rem ""#,
                r#""R&D update!" great! "&& md INJECTED""#,
                r#"!x! "!y! &md INJECTED" !z!"#,
            ] {
                for (guard, tail) in [
                    (&[][..], format!("   --session-id {PIN}")),
                    (
                        &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..],
                        String::new(),
                    ),
                ] {
                    let line = format!("claude {argline}");
                    let (out, code) = run_typed(&rig, &line, &path, guard);
                    assert_nothing_ran(&rig, argline, &out);
                    assert_eq!(code, Some(7), "{kind:?} {argline} {guard:?}: {out}");
                    assert_eq!(run_count(&rig), 1, "{kind:?} {argline} {guard:?}: {out}");
                    let rec = recorded(&rig)
                        .unwrap_or_else(|| panic!("{kind:?} {argline}: never ran: {out}"));
                    assert_eq!(
                        rec.raw.trim_end(),
                        format!("{argline}{tail}"),
                        "{kind:?} {argline} {guard:?}: {}",
                        rec.text
                    );
                }
            }
            for argline in [
                r#"!"! &md INJECTED"#,
                r#"!"! |md INJECTED"#,
                r#"!"! >INJECTED"#,
                r#"!x"! &md INJECTED !y!"#,
            ] {
                for guard in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                    let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, guard);
                    assert_nothing_ran(&rig, argline, &out);
                    assert_eq!(code, Some(255), "{kind:?} {argline} {guard:?}: {out}");
                    assert_eq!(run_count(&rig), 0, "{kind:?} {argline} {guard:?}: {out}");
                    assert!(
                        out.contains("leave a double quote open"),
                        "{kind:?} {argline} {guard:?}: {out}"
                    );
                }
            }
            // The quote-balanced row is pinned, and keeps its `!`.
            let argline = r#""Nice work!" thanks! "&md INJECTED&rem ""#;
            let (out, _) = run_typed(&rig, &format!("claude {argline}"), &path, &[]);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{kind:?}: never ran: {out}"));
            assert_eq!(
                rec.argv,
                [
                    "Nice work!",
                    "thanks!",
                    "&md INJECTED&rem ",
                    "--session-id",
                    PIN
                ],
                "{kind:?}: {}",
                rec.text
            );
        }
    }

    /// Review 23 A3: a calling batch's FOR variable. A FOR variable is
    /// substituted wherever a FOR body of the running batch is parsed, and
    /// the shim runs inside the caller's loop: the old captures were FOR
    /// bodies, so with a CSV row of `"` and `%c &md INJECTED`, `claude -p
    /// !P!` was captured as `-p " &md INJECTED` (the `&` quoted, so passed)
    /// while the plain .exe dispatch line ran md. The capture and every
    /// dispatch are now CALLs in no FOR body, and read `%c` alike: the `&` is
    /// unquoted to both, so the run is refused (exit 255) and nothing runs. An
    /// operator-free row reaches the tool with its `%c` as typed, pinned.
    #[test]
    fn identity_cmd_reads_a_callers_for_variable_as_the_dispatch_does() {
        for kind in [Real::Cmd, Real::Exe, Real::NpmShim] {
            let rig = rig_with("claude", kind);
            let dir = rig.root.join("qontinui-identity-a");
            let a = shim_dir(
                &rig,
                "qontinui-identity-a",
                &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            let csv = rig.root.join("data.csv");
            let driver = format!(
                "setlocal EnableDelayedExpansion\r\n\
                 for /f \"usebackq tokens=1,2 delims=,\" %%c in (\"{}\") do (\r\n\
                 set \"P=%%d\"\r\n\
                 claude -p !P!\r\n\
                 )",
                csv.display()
            );
            for guard in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                std::fs::write(&csv, "\",%c &md INJECTED\r\n").unwrap();
                let (out, code) = run_line_full(&rig, &driver, &path, guard);
                assert_nothing_ran(&rig, "csv %c &md", &out);
                assert_eq!(code, Some(255), "{kind:?} {guard:?}: {out}");
                assert_eq!(run_count(&rig), 0, "{kind:?} {guard:?}: {out}");

                std::fs::write(&csv, "\",%c done\r\n").unwrap();
                let (out, code) = run_line_full(&rig, &driver, &path, guard);
                assert_nothing_ran(&rig, "csv %c done", &out);
                assert_eq!(code, Some(7), "{kind:?} {guard:?}: {out}");
                assert_eq!(run_count(&rig), 1, "{kind:?} {guard:?}: {out}");
                let rec = recorded(&rig)
                    .unwrap_or_else(|| panic!("{kind:?} {guard:?}: never ran: {out}"));
                let mut want = vec!["-p", "%c", "done"];
                if guard.is_empty() {
                    want.extend(["--session-id", PIN]);
                }
                assert_eq!(rec.argv, want, "{kind:?} {guard:?}: {}", rec.text);
            }
        }
    }

    /// Review 24 A5-A8 and review 25 A7/A8 on the identity fallback. A bare
    /// `--` ends Claude Code's options, and this shim appends after ALL the
    /// arguments, so `--settings`, `--mcp-config` and the pin reached Claude
    /// Code as prompt text; the exe stub and the bash twin insert theirs
    /// before the first `--`. A run with a bare `--` (not an option's value)
    /// gets them BEFORE its arguments, each as one `--flag=value` word
    /// (commander gives such an option that value alone), and pinned unless
    /// it chose a session; nested, it passes through bare. With no console
    /// the code page cannot be held at UTF-8 and a quoted operator is
    /// refused with its own reason ("Quote it." was wrong there); a run whose
    /// dispatch line would pass 7800 characters, the tool's and the config
    /// paths included, is refused with its reason; a caller's `ERRORLEVEL`
    /// variable does not shadow the tool's exit code.
    #[test]
    fn identity_cmd_puts_its_flags_before_a_bare_double_dash() {
        for kind in [Real::Cmd, Real::Exe, Real::NpmShim] {
            let rig = rig_with("claude", kind);
            let dir = rig.root.join("qontinui-identity-a");
            let a = shim_dir(
                &rig,
                "qontinui-identity-a",
                &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            let settings = rig.root.join("hooks").join("settings.json");
            std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
            std::fs::write(&settings, "{}").unwrap();
            let st = s(&settings);
            let mcp = rig.root.join("R&D x").join("mcp.json");
            std::fs::create_dir_all(mcp.parent().unwrap()).unwrap();
            std::fs::write(&mcp, "{}").unwrap();
            let mc = s(&mcp);
            let env = [
                ("QONTINUI_CLAUDE_HOOK_SETTINGS", st.as_str()),
                ("QONTINUI_MCP_CONFIG", mc.as_str()),
            ];
            let set_eq = format!("--settings={st}");
            let mcp_eq = format!("--mcp-config={mc}");
            let pin_eq = format!("--session-id={PIN}");
            let pre = [set_eq.as_str(), mcp_eq.as_str(), pin_eq.as_str()];
            for (argline, pinned, tail) in [
                ("-- hi", true, &["--", "hi"][..]),
                (
                    "-p hi -- --resume x",
                    true,
                    &["-p", "hi", "--", "--resume", "x"],
                ),
                (
                    "--resume abc -- hi",
                    false,
                    &["--resume", "abc", "--", "hi"],
                ),
                ("\"--\" hi", true, &["--", "hi"]),
                // A cluster of boolean letters re-reading `--` ends the
                // options too (review 35 A1), and with a `c` in it it is the
                // user's choice: no pin (review 36 A7).
                ("-p- hi", true, &["-p-", "hi"]),
                ("-c- hi", false, &["-c-", "hi"]),
            ] {
                let what = format!("{kind:?} {argline}");
                let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, &env);
                assert_nothing_ran(&rig, &what, &out);
                assert_eq!(code, Some(7), "{what}: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{what}: never ran: {out}"));
                let mut want: Vec<&str> = pre[..if pinned { 3 } else { 2 }].to_vec();
                want.extend(tail);
                assert_eq!(rec.argv, want, "{what}: {}", rec.text);
                // Nested: the arguments alone.
                let mut guarded = env.to_vec();
                guarded.push(("QONTINUI_INSTALL_INTERCEPT_GUARD", "1"));
                let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, &guarded);
                assert_eq!(code, Some(7), "{what} nested: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{what}: never ran: {out}"));
                assert_eq!(rec.argv, tail, "{what} nested: {}", rec.text);
            }
            // `--` as an option's value is no terminator: still pinned.
            let (out, code) = run_typed(&rig, "claude --name -- hi", &path, &env);
            assert_eq!(code, Some(7), "{kind:?} --name --: {out}");
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{kind:?} --name --: {out}"));
            assert_eq!(
                rec.argv,
                [
                    "--name",
                    "--",
                    "hi",
                    "--settings",
                    st.as_str(),
                    "--mcp-config",
                    mc.as_str(),
                    "--session-id",
                    PIN
                ],
                "{kind:?}: {}",
                rec.text
            );
            // A value letter takes the dash (`-n-` is `--name -`), so
            // nothing ends: appended, after any --settings of the user's own
            // (review 36).
            let (out, code) = run_typed(&rig, "claude -n- hi", &path, &env);
            assert_eq!(code, Some(7), "{kind:?} -n-: {out}");
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{kind:?} -n-: {out}"));
            assert_eq!(
                rec.argv,
                [
                    "-n-",
                    "hi",
                    "--settings",
                    st.as_str(),
                    "--mcp-config",
                    mc.as_str(),
                    "--session-id",
                    PIN
                ],
                "{kind:?}: {}",
                rec.text
            );
            // A7: past 7800 characters, refused with the reason.
            for (n, refused) in [(7500, false), (7810, true)] {
                let line = format!("claude -p {}", "A".repeat(n));
                let (out, code) = run_typed(&rig, &line, &path, &[]);
                if refused {
                    assert_eq!(code, Some(255), "{kind:?} {n}: {out}");
                    assert_eq!(run_count(&rig), 0, "{kind:?} {n}: {out}");
                    assert!(
                        out.contains("longer than 7800 characters"),
                        "{kind:?}: {out}"
                    );
                } else {
                    assert_eq!(code, Some(7), "{kind:?} {n}: {out}");
                    assert_eq!(run_count(&rig), 1, "{kind:?} {n}: {out}");
                }
            }
            // A8: a caller's ERRORLEVEL variable, pinned and passed through.
            for argline in ["-p hi", "--resume abc"] {
                let (out, code) = run_typed(
                    &rig,
                    &format!("claude {argline}"),
                    &path,
                    &[("ERRORLEVEL", "0")],
                );
                assert_eq!(code, Some(7), "{kind:?} {argline} ERRORLEVEL=0: {out}");
                assert_eq!(run_count(&rig), 1, "{kind:?} {argline}: {out}");
            }
            // A6: no console, so no UTF-8 capture: a quoted operator is
            // refused with its own reason; an ordinary run is pinned.
            let (out, code) = run_typed_flags(&rig, "claude \"a&b\"", &path, &[], DETACHED_PROCESS);
            assert_eq!(code, Some(255), "{kind:?} detached: {out}");
            assert_eq!(run_count(&rig), 0, "{kind:?} detached: {out}");
            assert!(
                out.contains("could not be held at UTF-8"),
                "{kind:?}: {out}"
            );
            assert!(!out.contains("Quote it."), "{kind:?}: {out}");
            let (out, code) = run_typed_flags(&rig, "claude -p hi", &path, &[], DETACHED_PROCESS);
            assert_eq!(code, Some(7), "{kind:?} detached -p hi: {out}");
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{kind:?} detached: {out}"));
            assert_eq!(
                rec.argv,
                ["-p", "hi", "--session-id", PIN],
                "{kind:?}: {}",
                rec.text
            );
            // Review 30 A2: with no console the capture is best-fitted, so
            // a dash or quote lookalike may make a word read as a value
            // flag, a bare `--` or a quote: any word that is a choice flag
            // still means the user chose (no pin).
            for args in [
                "\u{2212}-effort -c",
                "\u{2010}-name -c",
                "\u{ff0d}\u{ff0d}\u{ff4e}\u{ff41}\u{ff4d}\u{ff45} -c",
                "\u{ff02} -c \u{ff02}",
                "\u{ff0d}\u{ff0d} -c",
                "\u{ff0d}\u{ff0d}resume=abc",
            ] {
                let (out, code) = run_typed_flags(
                    &rig,
                    &format!("claude {args}"),
                    &path,
                    &[],
                    DETACHED_PROCESS,
                );
                assert_eq!(code, Some(7), "{kind:?} detached {args:?}: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{kind:?} {args:?}: {out}"));
                assert!(
                    !has_pin(&rec.argv),
                    "{kind:?} detached {args:?}: {}",
                    rec.text
                );
            }
        }
        // Review 36 A6: a tool other than claude splits at the first literal
        // `--`, an option's value included, as the exe and bash shims do;
        // the cmd dispatch cannot split %* there, so it passes such a run
        // through unpinned. With no literal `--`, a cluster ending in a dash
        // is claude's grammar, not this tool's: pinned, appended.
        let rig = rig_with("gemini", Real::Exe);
        let dir = rig.root.join("qontinui-identity-g");
        let g = shim_dir(
            &rig,
            "qontinui-identity-g",
            &render_identity(IDENTITY_SHIM_CMD, "gemini", &dir),
            "gemini",
        );
        let path = [s(&g), s(&rig.real)];
        for (argline, want) in [
            ("--name -- hi", &["--name", "--", "hi"][..]),
            ("-p- hi", &["-p-", "hi", "--session-id", PIN]),
        ] {
            let (out, code) = run_typed(&rig, &format!("gemini {argline}"), &path, &[]);
            assert_nothing_ran(&rig, argline, &out);
            assert_eq!(code, Some(7), "gemini {argline}: {out}");
            let rec = recorded(&rig).unwrap_or_else(|| panic!("gemini {argline}: {out}"));
            assert_eq!(rec.argv, want, "gemini {argline}: {}", rec.text);
        }
    }

    /// Review 23 A5: the hook-settings and coord-mcp paths are quoted on the
    /// dispatch. `set "SETTINGS_ARGS=--settings "<path>""` left the path
    /// OUTSIDE quotes, so a dir named `R&D x` ran `D x` and one named `John
    /// (Work)` closed the block that set it. Each such dir now reaches the
    /// tool as one argument after its flag, pinned and on the user's own
    /// session choice (`--resume abc`, no pin), and nothing else runs.
    #[test]
    fn identity_cmd_quotes_the_hook_and_mcp_paths() {
        for kind in [Real::Cmd, Real::Exe, Real::NpmShim] {
            let rig = rig_with("claude", kind);
            let dir = rig.root.join("qontinui-identity-a");
            let a = shim_dir(
                &rig,
                "qontinui-identity-a",
                &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            for (settings_dir, mcp_dir) in [
                ("R&D x", "John (Work)"),
                ("John (Work)", "R&D x"),
                ("a b", "a b"),
            ] {
                let settings = rig.root.join(settings_dir).join("settings.json");
                let mcp = rig.root.join(mcp_dir).join("mcp.json");
                for f in [&settings, &mcp] {
                    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                    std::fs::write(f, "{}").unwrap();
                }
                let (st, mc) = (s(&settings), s(&mcp));
                let env = [
                    ("QONTINUI_CLAUDE_HOOK_SETTINGS", st.as_str()),
                    ("QONTINUI_MCP_CONFIG", mc.as_str()),
                ];
                for (argline, tail) in [
                    ("-p hi", &["--session-id", PIN][..]),
                    ("--resume abc hi", &[]),
                ] {
                    let what = format!("{kind:?} {settings_dir} {mcp_dir} {argline}");
                    let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, &env);
                    assert_nothing_ran(&rig, &what, &out);
                    assert!(!out.contains("is not recognized"), "{what}: {out}");
                    assert_eq!(code, Some(7), "{what}: {out}");
                    assert_eq!(run_count(&rig), 1, "{what}: {out}");
                    let rec = recorded(&rig).unwrap_or_else(|| panic!("{what}: never ran: {out}"));
                    let mut want: Vec<&str> = argline.split(' ').collect();
                    want.extend(["--settings", st.as_str(), "--mcp-config", mc.as_str()]);
                    want.extend(tail);
                    assert_eq!(rec.argv, want, "{what}: {}", rec.text);
                }
            }
        }
    }

    /// Review 22 A2: the tool must run in the environment the shim prepared:
    /// the recursion guard SET and the policy marker CLEARED (a hand-started
    /// claude got no policy file). A batch tool entered without CALL loses
    /// both when it ends the shim's setlocal, and npm's cmd-shim does
    /// (`endLocal & goto #_undefined_# ...`): the final process ran with the
    /// guard unset and the caller's marker back. Every kind of tool, pinned
    /// and chosen-session runs: guard 1, marker empty, exit 7. A nested run
    /// (guard already set) keeps the marker it inherited. The caller's own
    /// environment is untouched afterwards (the driver CALLs the shim and
    /// reads its variables back).
    #[test]
    fn identity_cmd_tool_runs_guarded_with_the_marker_cleared() {
        for kind in [Real::Cmd, Real::Exe, Real::NpmShim] {
            let rig = rig_with("claude", kind);
            let dir = rig.root.join("qontinui-identity-a");
            let a = shim_dir(
                &rig,
                "qontinui-identity-a",
                &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            for (argline, pinned) in [
                ("hi", true),
                ("\"fix the build\" now", true),
                ("--resume abc hi", false),
                ("-c", false),
            ] {
                let line = format!(
                    "call claude {argline}\r\necho RC=%ERRORLEVEL%\r\n\
                     if defined QONTINUI_INSTALL_INTERCEPT_GUARD echo GUARD-LEAKED\r\n\
                     echo SHA-AFTER=[%QONTINUI_POLICY_DELIVERED_SHA%]"
                );
                let (out, _) = run_line_full(&rig, &line, &path, &[]);
                assert!(out.contains("RC=7"), "{kind:?} {argline}: {out}");
                assert_eq!(run_count(&rig), 1, "{kind:?} {argline}: {out}");
                let rec = recorded(&rig)
                    .unwrap_or_else(|| panic!("{kind:?} {argline}: never ran: {out}"));
                assert_eq!(rec.guard, "GUARD=[1]", "{kind:?} {argline}: {}", rec.text);
                assert_eq!(rec.sha, "SHA=[]", "{kind:?} {argline}: {}", rec.text);
                assert_eq!(
                    has_pin(&rec.argv),
                    pinned,
                    "{kind:?} {argline}: {}",
                    rec.text
                );
                assert!(!out.contains("GUARD-LEAKED"), "{kind:?} {argline}: {out}");
                assert!(
                    out.contains("SHA-AFTER=[inheritedsha]"),
                    "{kind:?} {argline}: the caller's marker: {out}"
                );
            }
            let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
            let (out, code) = run_typed(&rig, "claude hi", &path, &guard);
            assert_eq!(code, Some(7), "{kind:?} nested: {out}");
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{kind:?} nested: {out}"));
            assert_eq!(rec.guard, "GUARD=[1]", "{kind:?} nested: {}", rec.text);
            assert_eq!(
                rec.sha, "SHA=[inheritedsha]",
                "{kind:?} nested: {}",
                rec.text
            );
            assert_eq!(rec.raw.trim_end(), "hi", "{kind:?} nested: {}", rec.text);
        }
    }

    /// A line feed in the arguments is REFUSED with nothing run (review 22
    /// A3, review 23 A2/A7). A calling batch's delayed expansion puts one
    /// there (`(claude !A!)` with `A=hi!LF!md INJECTED`). Inside a
    /// parenthesised block cmd splits a line at it into two commands, and the
    /// old captures were blocks: the text after it ran, and
    /// `hi!LF!)) | md INJECTED & (rem` closed the block with its `))` and
    /// piped into md, or truncated a file with `>`, before any check ran. The
    /// capture is now a CALL outside any block, as is every dispatch, and
    /// there cmd ENDS the line at a line feed, so none of the text after it
    /// runs; but the dispatch would then lose the shim's own tail with it and
    /// run the tool unpinned. The capture's CALL ends with a sentinel the run
    /// draws, which a line feed cuts off, and such a capture is refused (exit
    /// 255). Every row is refused, unquoted, quoted, the caller's own
    /// `(claude -p "!A!")`, a `-c` the user chose, pinned or nested; the
    /// victim file a `>` would truncate is unchanged, and nothing is created
    /// in the working dir.
    #[test]
    fn identity_cmd_refuses_a_line_feed_without_running_the_rest() {
        for kind in [Real::Cmd, Real::Exe, Real::NpmShim] {
            let rig = rig_with("claude", kind);
            let dir = rig.root.join("qontinui-identity-a");
            let a = shim_dir(
                &rig,
                "qontinui-identity-a",
                &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            let victim = rig.root.join("victim.txt");
            let v = s(&victim);
            // (A, how the caller passes it)
            let rows: Vec<(String, &str)> = vec![
                ("hi!LF!md INJECTED".into(), "!A!"),
                ("hi!LF!)) | md INJECTED & (rem".into(), "!A!"),
                ("hi!LF!)) & md INJECTED & (rem".into(), "!A!"),
                (format!("hi!LF!)) >\"{v}\" & (rem"), "!A!"),
                ("-c!LF!md INJECTED".into(), "!A!"),
                ("\"hi!LF!md INJECTED\"".into(), "!A!"),
                ("hi!LF!)) | md INJECTED & (rem".into(), "-p \"!A!\""),
                (format!("hi!LF!)) >\"{v}\" & (rem"), "-p \"!A!\""),
            ];
            for (value, passed) in &rows {
                for guard in [&[][..], &[("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")][..]] {
                    std::fs::write(&victim, "PRECIOUS\r\n").unwrap();
                    let line = format!(
                        "setlocal EnableDelayedExpansion\r\nset LF=^\r\n\r\n\r\n\
                         set \"A={value}\"\r\n(claude {passed})"
                    );
                    let what = format!("{kind:?} {passed} A={value} {guard:?}");
                    // Named without CALL, the shim ends the driver: its code is the run's.
                    let (out, code) = run_line_full(&rig, &line, &path, guard);
                    assert_nothing_ran(&rig, &what, &out);
                    assert_eq!(
                        std::fs::read_to_string(&victim).unwrap(),
                        "PRECIOUS\r\n",
                        "{what}: the victim was written: {out}"
                    );
                    assert_eq!(code, Some(255), "{what}: {out}");
                    assert_eq!(run_count(&rig), 0, "{what}: {out}");
                }
            }
        }
    }

    /// A capture written in one code page and read in another (review 20
    /// A1; review 25 A2; review 26 A2). The code page belongs to the
    /// console, so a second shim in it restoring its own can land between
    /// this run's UTF-8 capture and the read. The interleaving is simulated
    /// by a copy of the template that switches the console right after the
    /// capture. Switched after EVERY capture, the 10 rounds run out: a read
    /// in a code page off the single-byte list is refused with nothing run
    /// (932, 54936, 1361, 20932: in 932 the UTF-8 bytes of U+00C1 (C3 81)
    /// and the pipe after it (7C) decode as two characters, `81 7C` being
    /// ONE double-byte character, so no pipe is seen while the dispatch runs
    /// it), and one in 437 is checked strictly (an ordinary run is pinned, a
    /// quoted operator refused). Switched after the FIRST capture only, the
    /// capture is taken again and every run reads as if unraced.
    #[test]
    fn identity_cmd_retries_a_capture_read_in_another_code_page() {
        let rig = rig("claude");
        const CAPTURED: &str =
            "call :scan_argv_capture %%* %%QSHIM_SENT%% >\"%ARGV_DIR%\\argv.txt\"\r\n@echo off\r\n";
        assert_eq!(
            IDENTITY_SHIM_CMD.matches(CAPTURED).count(),
            1,
            "the capture's write"
        );
        // A switch after EVERY capture (a peer that never stops): a read in
        // a code page off the single-byte list is refused, every run; one on
        // it is checked strictly, so an ordinary run is pinned and a quoted
        // operator refused.
        for (cp, argline, refused) in [
            ("932", "\u{c1}^|md INJECTED", Some("code page changed")),
            ("932", "x\u{c1}^|md INJECTED", Some("code page changed")),
            ("932", "-p hi", Some("code page changed")),
            (
                "54936",
                "\u{4e2d}^^^|md INJECTED",
                Some("code page changed"),
            ),
            ("1361", "\u{4e2d}^^^|md INJECTED", Some("code page changed")),
            (
                "20932",
                "\u{4e2d}^^^|md INJECTED",
                Some("code page changed"),
            ),
            ("1252", "-p hi", None),
            ("437", "-p hi", None),
            ("720", "-p hi", None),
            ("720", "\"a&b\"", Some("could not be held at UTF-8")),
            ("437", "\"a&b\"", Some("could not be held at UTF-8")),
            ("437", "\u{c1}^|md INJECTED", Some("unquoted")),
            // The write undone to 437 (a peer undid the switch), the read
            // forced to 65001 (a peer's own switch): checked strictly, since
            // cmd's UTF-8 read keeps every ASCII byte (review 28 A1).
            ("437>65001", "-p hi", None),
            ("437>65001", "\"a&b\"", Some("could not be held at UTF-8")),
            // A 932 write read in 65001 is refused (review 29 A2).
            ("932>65001", "-p \"\u{30bd}\"", Some("code page changed")),
        ] {
            let name = format!("qontinui-identity-cp{}", cp.replace('>', "-"));
            let dir = rig.root.join(&name);
            let (undo, cp) = cp.split_once('>').map_or((None, cp), |(u, c)| (Some(u), c));
            let mut raced =
                IDENTITY_SHIM_CMD.replace(CAPTURED, &format!("{CAPTURED}{CHCP} {cp} >nul\r\n"));
            if let Some(u) = undo {
                assert_eq!(
                    raced.matches(ID_WCP).count(),
                    1,
                    "the write's code page read"
                );
                raced = raced.replace(ID_WCP, &format!("{CHCP} {u} >nul\r\n{ID_WCP}"));
            }
            let a = shim_dir(
                &rig,
                &name,
                &render_identity(&raced, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            let line = format!("claude {argline}");
            let (out, code) = run_typed(&rig, &line, &path, &[]);
            assert_nothing_ran(&rig, argline, &out);
            match refused {
                Some(why) => {
                    assert_eq!(code, Some(255), "{cp} {argline}: {out}");
                    assert_eq!(run_count(&rig), 0, "{cp} {argline}: {out}");
                    assert!(out.contains(why), "{cp} {argline}: the reason: {out}");
                }
                None => {
                    assert_eq!(code, Some(7), "{cp} {argline}: {out}");
                    let rec = recorded(&rig).unwrap_or_else(|| panic!("{cp}: {out}"));
                    assert!(has_pin(&rec.argv), "{cp} {argline}: {}", rec.text);
                }
            }
        }
        // A switch after the FIRST capture only (a peer that restored its
        // code page once): the capture is taken again, and every run reads
        // as unraced, quoted operators included (review 25 A2).
        let once =
            format!("{CAPTURED}if not defined QX_RACED set \"QX_RACED=1\" & {CHCP} 437 >nul\r\n");
        let name = "qontinui-identity-once";
        let dir = rig.root.join(name);
        let a = shim_dir(
            &rig,
            name,
            &render_identity(&IDENTITY_SHIM_CMD.replace(CAPTURED, &once), "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        for (argline, want) in [
            ("-p hi", &["-p", "hi", "--session-id", PIN][..]),
            ("\"a&b\"", &["a&b", "--session-id", PIN]),
        ] {
            let (out, code) = run_typed(&rig, &format!("claude {argline}"), &path, &[]);
            assert_eq!(code, Some(7), "once {argline}: {out}");
            let rec = recorded(&rig).unwrap_or_else(|| panic!("once {argline}: {out}"));
            assert_eq!(rec.argv, want, "once {argline}: {}", rec.text);
        }
        // The template itself, unraced, refuses the pipe as an operator and
        // runs an operator-free U+00C1 prompt pinned.
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let (out, code) = run_typed(&rig, "claude \u{c1}^|md INJECTED", &path, &[]);
        assert_eq!(code, Some(255), "{out}");
        assert!(out.contains("unquoted"), "{out}");
        assert_nothing_ran(&rig, "pipe", &out);
        let (out, _) = run_typed(&rig, "claude -p \u{c1}", &path, &[]);
        let rec = recorded(&rig).unwrap_or_else(|| panic!("never ran: {out}"));
        assert_eq!(
            rec.argv,
            ["-p", "\u{c1}", "--session-id", PIN],
            "{}",
            rec.text
        );
    }

    /// The line each template reads the code page its capture is written in
    /// with (the 65001 switch just before it).
    const ID_WCP: &str = "for /f \"tokens=2 delims=:\" %%c in ('%SystemRoot%\\System32\\chcp.com 2^>nul') do for /f \"delims=. \" %%d in (\"%%c\") do set \"WRITE_CP=%%d\"\r\n";
    const SH_WCP: &str = "for /f \"tokens=2 delims=:\" %%c in ('%SystemRoot%\\System32\\chcp.com 2^>nul') do for /f \"delims=. \" %%d in (\"%%c\") do set \"CLS_WCP=%%d\"\r\n";

    /// Review 27 A2: shim.cmd's own capture read in another code page. A
    /// copy switches the console after EVERY capture: a read in a code page
    /// off the single-byte list (multi-byte, or one whose trail bytes cmd
    /// misreads) is refused ("Run it again") and nothing runs; one on it
    /// (437, 1252, and 720 of review 27 A3) is checked strictly, so an
    /// ordinary run runs and a quoted operator is refused. So is a read in
    /// 65001 of a write the console undid to 437 (review 28 A1): cmd's
    /// UTF-8 read keeps every ASCII byte. One row per verdict runs against
    /// every kind of tool, guarded and not; the other rows against one
    /// kind, unguarded (review 28 A5: the whole matrix took 66 runs, this
    /// takes 28).
    #[test]
    fn shim_cmd_retries_a_capture_read_in_another_code_page() {
        const CAPTURED: &str =
            "call :classify_capture %%* >\"%CLS_DIR%\\args.txt\"\r\n@echo off\r\n";
        assert_eq!(SHIM_CMD.matches(CAPTURED).count(), 1, "the capture's write");
        assert_eq!(
            SHIM_CMD.matches(SH_WCP).count(),
            1,
            "the write's code page read"
        );
        let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
        // (the code page the read is forced to, or `<write>><read>`: the
        // switch to 65001 undone to <write> first; the arguments; the
        // refusal)
        type Row = (&'static str, &'static str, Option<&'static str>);
        let held: &[Row] = &[
            ("932", "run x", Some("Run it again")),
            ("437", "run x", None),
            ("437", "run \"a&b\"", Some("could not be held at UTF-8")),
        ];
        let once: &[Row] = &[
            ("932", "run \u{c1}^|md INJECTED", Some("Run it again")),
            ("54936", "run \u{4e2d}^^^|md INJECTED", Some("Run it again")),
            ("1361", "run \u{4e2d}^^^|md INJECTED", Some("Run it again")),
            ("20932", "run \u{4e2d}^^^|md INJECTED", Some("Run it again")),
            ("1252", "run x", None),
            ("720", "run x", None),
            ("1252", "run \"a&b\"", Some("could not be held at UTF-8")),
            ("720", "run \"a&b\"", Some("could not be held at UTF-8")),
            ("437>65001", "run x", None),
            (
                "437>65001",
                "run \"a&b\"",
                Some("could not be held at UTF-8"),
            ),
            // A 932 write read in 65001: its trail byte 0x5C came back as a
            // backslash (`<U+30BD>` is 83 5C), so the run is refused, not
            // checked (review 29 A2).
            (
                "932>65001",
                "--x=\"\u{30bd}\" install left-pad",
                Some("Run it again"),
            ),
        ];
        let mut cases: Vec<(Real, &[(&str, &str)], Row)> = Vec::new();
        for kind in INSTALL_KINDS {
            for env in [&[][..], &guard[..]] {
                cases.extend(held.iter().map(|r| (kind, env, *r)));
            }
        }
        cases.extend(once.iter().map(|r| (Real::Exe, &[][..], *r)));
        for (kind, env, (cp, argline, refused)) in cases {
            let rig = rig_with("npm", kind);
            let (undo, cp) = cp.split_once('>').map_or((None, cp), |(u, c)| (Some(u), c));
            let path = npm_shim(&rig, |b| {
                let b = b.replace(CAPTURED, &format!("{CAPTURED}{CHCP} {cp} >nul\r\n"));
                match undo {
                    Some(u) => b.replace(SH_WCP, &format!("{CHCP} {u} >nul\r\n{SH_WCP}")),
                    None => b,
                }
            });
            let what = format!("{kind:?} guard={} {undo:?}>{cp} {argline}", !env.is_empty());
            let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, env);
            assert_nothing_ran(&rig, argline, &out);
            match refused {
                Some(why) => {
                    assert_eq!(code, Some(255), "{what}: {out}");
                    assert_eq!(run_count(&rig), 0, "{what}: {out}");
                    assert!(out.contains(why), "{what}: the reason: {out}");
                }
                None => {
                    assert_eq!(code, Some(7), "{what}: {out}");
                    assert_eq!(run_count(&rig), 1, "{what}: {out}");
                }
            }
        }
    }

    /// Review 27 A1: a switch to 65001 that did not hold is retaken on a
    /// count of its own. Before, it shared the round counter (retaken only
    /// while fewer than 3 rounds had run), so after two read-side retakes a
    /// switch undone in round 3 was never retaken and the strict check
    /// refused a quoted `&`. A copy of each template switches the console
    /// after the capture in rounds 1 and 2 and undoes the switch to 65001
    /// in round 3: the quoted `&` still runs. A switch undone in EVERY
    /// round still ends (3 tries) in the strict check's refusal. Every chcp
    /// of the template goes through a logger, which counts the switches to
    /// 65001: 4 (two read-side retakes, the undone one, the one that held)
    /// and exactly 3 (review 28 A2).
    #[test]
    fn cmd_shims_retake_a_switch_that_did_not_hold_after_read_side_retakes() {
        const ID_CAPTURED: &str =
            "call :scan_argv_capture %%* %%QSHIM_SENT%% >\"%ARGV_DIR%\\argv.txt\"\r\n@echo off\r\n";
        const SH_CAPTURED: &str =
            "call :classify_capture %%* >\"%CLS_DIR%\\args.txt\"\r\n@echo off\r\n";
        for (body, anchor) in [
            (IDENTITY_SHIM_CMD, ID_CAPTURED),
            (IDENTITY_SHIM_CMD, ID_WCP),
            (SHIM_CMD, SH_CAPTURED),
            (SHIM_CMD, SH_WCP),
        ] {
            assert_eq!(body.matches(anchor).count(), 1, "{anchor}");
        }
        let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
        // The race's own chcp, spelled so the logger does not count it.
        const RACE_CHCP: &str = r"%SystemRoot%\system32\chcp.com";
        assert_ne!(RACE_CHCP, CHCP);
        // Every chcp of the template through a logger in the rig's root.
        let logged = |rig: &Rig, b: &str| -> (String, PathBuf) {
            let log = rig.root.join("chcp-log.txt");
            let logger = rig.root.join("chcplog.cmd");
            std::fs::write(
                &logger,
                format!(
                    "@echo off\r\n>>\"{}\" echo CHCP %*\r\n{CHCP} %*\r\n",
                    log.display()
                ),
            )
            .unwrap();
            (
                b.replace(CHCP, &format!("call \"{}\"", logger.display())),
                log,
            )
        };
        let switches = |log: &Path| {
            std::fs::read_to_string(log)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.trim_end() == "CHCP 65001")
                .count()
        };
        // (the round the switch is undone in: "3" once, or every round)
        for undone in ["%ROUND%==3", "%ROUND% GEQ 1"] {
            let raced = |b: &str, round: &str, captured: &str, wcp: &str| {
                b.replace(
                    captured,
                    &format!("{captured}if %{round}% LSS 3 {RACE_CHCP} 437 >nul\r\n"),
                )
                .replace(
                    wcp,
                    &format!(
                        "if {} {RACE_CHCP} 437 >nul\r\n{wcp}",
                        undone.replace("%ROUND%", &format!("%{round}%"))
                    ),
                )
            };
            let held = undone.ends_with("==3");
            let tries = if held { 4 } else { 3 };
            for kind in INSTALL_KINDS {
                for env in [&[][..], &guard[..]] {
                    let what = format!("{kind:?} guard={} undone {undone}", !env.is_empty());
                    let rig = rig_with("npm", kind);
                    let mut log = PathBuf::new();
                    let path = npm_shim(&rig, |b| {
                        let (b, l) = logged(&rig, &raced(&b, "CLS_ROUND", SH_CAPTURED, SH_WCP));
                        log = l;
                        b
                    });
                    let (out, code) = run_typed(&rig, "npm run \"a&b\"", &path, env);
                    assert_eq!(switches(&log), tries, "shim {what}: switches: {out}");
                    if held {
                        assert_eq!(code, Some(7), "shim {what}: {out}");
                        assert_eq!(run_count(&rig), 1, "shim {what}: {out}");
                    } else {
                        assert_eq!(code, Some(255), "shim {what}: {out}");
                        assert_eq!(run_count(&rig), 0, "shim {what}: {out}");
                        assert!(
                            out.contains("could not be held at UTF-8"),
                            "shim {what}: {out}"
                        );
                    }
                }
            }
            let rig = rig("claude");
            let dir = rig.root.join("qontinui-identity-a");
            let (body, log) = logged(
                &rig,
                &raced(IDENTITY_SHIM_CMD, "CP_ROUND", ID_CAPTURED, ID_WCP),
            );
            let a = shim_dir(
                &rig,
                "qontinui-identity-a",
                &render_identity(&body, "claude", &dir),
                "claude",
            );
            let path = [s(&a), s(&rig.real)];
            let (out, code) = run_typed(&rig, "claude -p \"a&b\"", &path, &[]);
            assert_eq!(
                switches(&log),
                tries,
                "identity undone {undone}: switches: {out}"
            );
            if held {
                assert_eq!(code, Some(7), "identity undone {undone}: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("never ran: {out}"));
                assert_eq!(rec.argv, ["-p", "a&b", "--session-id", PIN], "{}", rec.text);
            } else {
                assert_eq!(code, Some(255), "identity undone {undone}: {out}");
                assert_eq!(run_count(&rig), 0, "identity undone {undone}: {out}");
                assert!(
                    out.contains("could not be held at UTF-8"),
                    "identity: {out}"
                );
            }
        }
    }

    /// Review 28 nit 5: in a console in code page 65000 cmd decodes the
    /// batch as UTF-7, where a plus opens a shift sequence: `set /a X+=1`
    /// stopped counting, and with no capture dir both shims never ended
    /// (measured). Their arithmetic is now `-=-`, with no plus on any line
    /// that runs. In a 65000 console a run ends: an ordinary one runs (the
    /// switch to 65001 holds), one with no capture dir is refused with that
    /// reason, and one whose switch is undone to 65000 every time (a capture
    /// written in UTF-7, which writes `&` as `+ACY-`) is refused with the
    /// 65000 reason and runs nothing, quoted operator or not.
    #[test]
    fn cmd_shims_end_in_a_console_in_code_page_65000() {
        for line in SHIM_CMD.lines().chain(IDENTITY_SHIM_CMD.lines()) {
            let live = line.trim_start().to_ascii_lowercase();
            assert!(
                live.starts_with("rem") || !line.contains('+'),
                "a plus on a line that runs: {line}"
            );
        }
        let u7 = format!("{CHCP} 65000 >nul & ");
        for (tool, plain, quoted) in [
            ("npm", "npm run x", "npm run \"a&b\""),
            ("claude", "claude -p hi", "claude -p \"a&b\""),
        ] {
            let rig = rig_with(tool, Real::Exe);
            let gone = s(&rig.root.join("no-such-dir"));
            let no_dir = [("TEMP", gone.as_str()), ("TMP", gone.as_str())];
            let render_at = |body: &str, at: &Path| {
                if tool == "npm" {
                    render(body, ShimTool::Npm, at)
                } else {
                    render_identity(body, "claude", at)
                }
            };
            let (prefix, wcp, body) = if tool == "npm" {
                ("qontinui-shim", SH_WCP, SHIM_CMD)
            } else {
                ("qontinui-identity", ID_WCP, IDENTITY_SHIM_CMD)
            };
            let dir = |name: &str, body: &str, at: &str| {
                let a = shim_dir(
                    &rig,
                    &format!("{prefix}-{name}"),
                    &render_at(body, &rig.root.join(format!("{prefix}-{at}"))),
                    tool,
                );
                [s(&a), s(&rig.real)]
            };
            let path = dir("a", body, "a");
            let want: [&[&str]; 2] = if tool == "npm" {
                [&["run", "x"], &["run", "a&b"]]
            } else {
                [
                    &["-p", "hi", "--session-id", PIN],
                    &["-p", "a&b", "--session-id", PIN],
                ]
            };
            for (line, want) in [plain, quoted].into_iter().zip(want) {
                let (out, code) = run_typed(&rig, &format!("{u7}{line}"), &path, &[]);
                assert_eq!(code, Some(7), "65000 {line}: {out}");
                assert_eq!(run_count(&rig), 1, "65000 {line}: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("65000 {line}: {out}"));
                assert_eq!(rec.argv, want, "65000 {line}: {}", rec.text);
            }
            // Rendered for a shim dir that does not exist (its name still
            // marks it as a qontinui shim dir).
            let path = dir("b", body, "gone");
            for line in [plain, quoted] {
                let (out, code) = run_typed(&rig, &format!("{u7}{line}"), &path, &no_dir);
                assert_eq!(code, Some(255), "65000 no dir {line}: {out}");
                assert_eq!(run_count(&rig), 0, "65000 no dir {line}: {out}");
                assert!(out.contains("no capture dir"), "65000 no dir {line}: {out}");
            }
            assert_eq!(body.matches(wcp).count(), 1, "the write's code page read");
            let undone = body.replace(wcp, &format!("{CHCP} 65000 >nul\r\n{wcp}"));
            let path = dir("c", &undone, "c");
            for line in [plain, quoted] {
                let (out, code) = run_typed(&rig, line, &path, &[]);
                assert_nothing_ran(&rig, line, &out);
                assert_eq!(code, Some(255), "written in 65000 {line}: {out}");
                assert_eq!(run_count(&rig), 0, "written in 65000 {line}: {out}");
                assert!(
                    out.contains("65000 (UTF-7)"),
                    "written in 65000 {line}: {out}"
                );
            }
        }
    }

    /// Review 29 A1: every length search read `if not "!X:~P,1!"==""`, and
    /// cmd's IF `==` is linguistic: U+FEFF, U+FE0F and some 2500 others are
    /// equal to `""` there. One such character on the first probe (index 32
    /// of a 33 to 64 character capture) cut the walk short, so
    /// `claude -p aaa..<U+FEFF> ^^"x" ^& md INJECTED "` ran md through npm's
    /// claude.cmd, and the open-quote guard, a later --resume and a later
    /// install verb went unseen, while an emoji prompt with U+FE0F was
    /// refused. Every kind of tool, guarded and not.
    #[test]
    fn cmd_shims_walk_past_a_character_cmd_calls_empty() {
        let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
        // The capture text is what follows the tool's name; index 32 is the
        // first probe that lands for a length of 33 to 64.
        let at32 = |head: &str, ch: char| {
            let pad = 32 - head.chars().count();
            format!("{head}{}{ch}", "a".repeat(pad))
        };
        for kind in INSTALL_KINDS {
            for env in [&[][..], &guard[..]] {
                let what = format!("{kind:?} guard={}", !env.is_empty());
                // install shim
                let rig = rig_with("npm", kind);
                let path = npm_shim(&rig, |b| b);
                for ch in ['\u{feff}', '\u{fe0f}'] {
                    let args = format!("{} ^^\"x\" ^& md INJECTED \"", at32("run ", ch));
                    let (out, code) = run_typed(&rig, &format!("npm {args}"), &path, env);
                    assert_nothing_ran(&rig, &args, &out);
                    assert_eq!(code, Some(255), "{what} npm {ch:?}: {out}");
                    assert_eq!(run_count(&rig), 0, "{what} npm {ch:?}: {out}");
                }
                let args = format!("{} install left-pad", at32("--x=", '\u{fe0f}'));
                let (out, code) = run_typed(&rig, &format!("npm {args}"), &path, env);
                assert_eq!(code, Some(7), "{what} npm install: {out}");
                if env.is_empty() {
                    assert!(out.contains(CLASSIFIED), "{what}: the install path: {out}");
                }
                // identity shim
                let rig = rig_with("claude", kind);
                let dir = rig.root.join("qontinui-identity-a");
                let a = shim_dir(
                    &rig,
                    "qontinui-identity-a",
                    &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
                    "claude",
                );
                let path = [s(&a), s(&rig.real)];
                for ch in ['\u{feff}', '\u{fe0f}'] {
                    let args = format!("{} ^^\"x\" ^& md INJECTED \"", at32("-p ", ch));
                    let (out, code) = run_typed(&rig, &format!("claude {args}"), &path, env);
                    assert_nothing_ran(&rig, &args, &out);
                    assert_eq!(code, Some(255), "{what} claude {ch:?}: {out}");
                    assert_eq!(run_count(&rig), 0, "{what} claude {ch:?}: {out}");
                }
                // An emoji prompt (U+2764 U+FE0F, the U+FE0F on the probe)
                // runs, pinned (the guarded run is the passthrough, unpinned).
                let prompt = format!("{}\u{2764}\u{fe0f}", "a".repeat(27));
                let (out, code) = run_typed(&rig, &format!("claude -p \"{prompt}\""), &path, env);
                assert_eq!(code, Some(7), "{what} emoji: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{what} emoji: {out}"));
                let mut want = vec!["-p", prompt.as_str()];
                if env.is_empty() {
                    want.extend(["--session-id", PIN]);
                }
                assert_eq!(rec.argv, want, "{what} emoji: {}", rec.text);
                // A quote left open after the probe is refused.
                let args = format!("{} \"x", at32("-p ", '\u{feff}'));
                let (out, code) = run_typed(&rig, &format!("claude {args}"), &path, env);
                assert_eq!(code, Some(255), "{what} open quote: {out}");
                assert_eq!(run_count(&rig), 0, "{what} open quote: {out}");
                assert!(
                    out.contains("double quote open"),
                    "{what} open quote: {out}"
                );
                // A --resume after the probe is the user's choice: no pin.
                let word = at32("-p hi ", '\u{feff}');
                let word = word.strip_prefix("-p hi ").expect("at32 keeps its prefix");
                let (out, code) = run_typed(
                    &rig,
                    &format!("claude -p hi {word} --resume abc"),
                    &path,
                    env,
                );
                assert_eq!(code, Some(7), "{what} resume: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{what} resume: {out}"));
                assert_eq!(
                    rec.argv,
                    ["-p", "hi", word, "--resume", "abc"],
                    "{}",
                    rec.text
                );
                // Review 30 A1/A3: a word that only looks like a value flag
                // or a bare `--` hides no choice after it: no pin.
                for (args, want) in [
                    ("\u{feff}--name -c", &["\u{feff}--name", "-c"][..]),
                    (
                        "\u{2060}--model --resume abc",
                        &["\u{2060}--model", "--resume", "abc"][..],
                    ),
                    ("\u{feff}-- -c", &["\u{feff}--", "-c"][..]),
                ] {
                    let (out, code) = run_typed(&rig, &format!("claude {args}"), &path, env);
                    assert_eq!(code, Some(7), "{what} {args:?}: {out}");
                    let rec = recorded(&rig).unwrap_or_else(|| panic!("{what} {args:?}: {out}"));
                    assert_eq!(rec.argv, want, "{what} {args:?}: {}", rec.text);
                }
                // An exact value flag still takes its value: `--name -c`
                // names the session -c, and the run is pinned.
                let (out, code) = run_typed(&rig, "claude --name -c", &path, env);
                assert_eq!(code, Some(7), "{what} --name -c: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{what} --name -c: {out}"));
                assert_eq!(has_pin(&rec.argv), env.is_empty(), "{what}: {}", rec.text);
            }
        }
    }

    /// Review 29 A3: in the strict check (a capture not read in UTF-8) a
    /// quote or backslash may be a best-fitted one: written in 437,
    /// U+FF3C is `\`, so `npm --x="<U+FF3C>" install left-pad` read as an
    /// escaped quote, the rest as quoted, and the install ran ungated. There
    /// every blank-separated word, quotes dropped, that is an install verb
    /// takes the install path (over-gating is safe). Written in 437 (the
    /// switch undone), read in 437 and in 65001.
    #[test]
    fn shim_cmd_strict_check_takes_the_install_path_for_any_install_word() {
        const CAPTURED: &str =
            "call :classify_capture %%* >\"%CLS_DIR%\\args.txt\"\r\n@echo off\r\n";
        for read in ["437", "65001"] {
            for kind in INSTALL_KINDS {
                let rig = rig_with("npm", kind);
                let path = npm_shim(&rig, |b| {
                    b.replace(CAPTURED, &format!("{CAPTURED}{CHCP} {read} >nul\r\n"))
                        .replace(SH_WCP, &format!("{CHCP} 437 >nul\r\n{SH_WCP}"))
                });
                let line = "npm --x=\"\u{ff3c}\" install left-pad";
                let (out, code) = run_typed(&rig, line, &path, &[]);
                assert_eq!(code, Some(7), "{kind:?} 437>{read}: {out}");
                assert!(
                    out.contains(CLASSIFIED),
                    "{kind:?} 437>{read}: the install path: {out}"
                );
                let (out, code) = run_typed(&rig, "npm run x", &path, &[]);
                assert_eq!(code, Some(7), "{kind:?} 437>{read} run: {out}");
                assert!(!out.contains(CLASSIFIED), "{kind:?} 437>{read} run: {out}");
            }
        }
    }

    /// chcp is run by its full path (review 20 A2): by bare name cmd looks in
    /// the current directory first (unless `NoDefaultCurrentDirectoryInExePath`
    /// is set, which this test clears), so a `chcp.bat` or `chcp.cmd` there
    /// ran inside the shim. Every live chcp in the template is the full path,
    /// and so is every other System32 tool either template runs: ping, curl
    /// and findstr (review 22 A6), which also no longer probe with `where`.
    #[test]
    fn identity_cmd_never_runs_a_chcp_from_the_working_directory() {
        for (template, body) in [
            ("identity_shim.cmd", IDENTITY_SHIM_CMD),
            ("shim.cmd", SHIM_CMD),
        ] {
            for line in body.lines() {
                let live = line.trim_start();
                if live.to_ascii_lowercase().starts_with("rem") {
                    continue;
                }
                let lower = live.to_ascii_lowercase();
                for (tool, full) in [
                    ("chcp", r"%systemroot%\system32\chcp.com"),
                    ("ping", r"%systemroot%\system32\ping.exe"),
                    ("curl", r"%systemroot%\system32\curl.exe"),
                    ("findstr", r"%systemroot%\system32\findstr.exe"),
                ] {
                    assert_eq!(
                        lower.matches(tool).count(),
                        lower.matches(full).count(),
                        "{template}: a {tool} not named by its full path: {line}"
                    );
                }
                assert!(
                    !lower.split_whitespace().any(|w| w == "where"),
                    "{template}: a bare `where`: {line}"
                );
            }
        }
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let planted = rig.root.join("planted");
        std::fs::create_dir_all(&planted).unwrap();
        let hijack = rig.root.join("hijacked.txt");
        for ext in ["bat", "cmd"] {
            std::fs::write(
                planted.join(format!("chcp.{ext}")),
                format!("@type nul>\"{}\"\r\n", hijack.display()),
            )
            .unwrap();
        }
        let line = format!(
            "copy /y \"{}\\chcp.*\" . >nul & claude -p hi",
            planted.display()
        );
        let (out, _) = run_typed(
            &rig,
            &line,
            &path,
            &[("NoDefaultCurrentDirectoryInExePath", "")],
        );
        let mut planted_here: Vec<_> = std::fs::read_dir(&rig.cwd)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        planted_here.sort();
        assert_eq!(planted_here, ["chcp.bat", "chcp.cmd"], "{out}");
        assert!(!hijack.exists(), "a chcp from the working dir ran: {out}");
        assert_eq!(run_count(&rig), 1, "{out}");
        let rec = recorded(&rig).unwrap_or_else(|| panic!("never ran: {out}"));
        assert!(has_pin(&rec.argv), "{}", rec.text);
    }

    /// Deny the "create folders" right on `dir` to everyone, so it exists and
    /// is listable but `md` in it fails, and lift the deny again on drop.
    struct NoMd(PathBuf);

    impl NoMd {
        /// `None` when the OS does not enforce the deny for this process (some
        /// CI runners run as a principal the deny does not bind): the caller
        /// skips rather than asserting on a refusal that cannot be arranged.
        fn new(dir: &Path) -> Option<Self> {
            std::fs::create_dir_all(dir).unwrap();
            let mut cmd = Command::new("icacls");
            cmd.arg(dir).args(["/deny", "*S-1-1-0:(AD)"]);
            let out =
                crate::process_helpers::output_with_timeout(cmd, BUDGET).expect("icacls runs");
            assert!(out.status.success(), "icacls /deny {dir:?}");
            // Built before the probe so Drop lifts the deny on every path.
            let guard = Self(dir.to_path_buf());
            let probe = dir.join("probe");
            if std::fs::create_dir(&probe).is_ok() {
                let _ = std::fs::remove_dir(&probe);
                eprintln!("SKIP: the deny took no effect on {dir:?}");
                return None;
            }
            Some(guard)
        }
    }

    impl Drop for NoMd {
        fn drop(&mut self) {
            let mut cmd = Command::new("icacls");
            cmd.arg(&self.0).args(["/remove:d", "*S-1-1-0"]);
            let _ = crate::process_helpers::output_with_timeout(cmd, BUDGET);
        }
    }

    /// The capture dir goes in the first of TEMP, TMP and the shim's own dir
    /// that TAKES the md (review 20 A4): an existing TEMP that refuses it
    /// used to refuse the run without trying TMP, and the message blamed all
    /// three. Each fallback is taken, the capture dir is removed again, and
    /// only when all three refuse is the run refused, with that message.
    #[test]
    fn identity_cmd_captures_in_the_first_writable_of_temp_tmp_and_the_shim_dir() {
        let rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let (Some(denied_temp), Some(denied_tmp)) = (
            NoMd::new(&rig.root.join("temp-denied")),
            NoMd::new(&rig.root.join("tmp-denied")),
        ) else {
            return;
        };
        let tmp_ok = rig.root.join("tmp-ok");
        std::fs::create_dir_all(&tmp_ok).unwrap();
        let (t, d, ok) = (s(&denied_temp.0), s(&denied_tmp.0), s(&tmp_ok));
        for (temp, tmp) in [(&t, &ok), (&t, &d)] {
            let (out, code) = run_typed(
                &rig,
                "claude -p hi",
                &path,
                &[("TEMP", temp.as_str()), ("TMP", tmp.as_str())],
            );
            assert_ne!(code, Some(255), "TEMP={temp} TMP={tmp}: {out}");
            assert_eq!(run_count(&rig), 1, "TEMP={temp} TMP={tmp}: {out}");
            let rec = recorded(&rig).unwrap_or_else(|| panic!("never ran: {out}"));
            assert!(has_pin(&rec.argv), "TEMP={temp} TMP={tmp}: {}", rec.text);
            assert_nothing_ran(&rig, "-p hi", &out);
        }
        assert!(
            std::fs::read_dir(&tmp_ok).unwrap().next().is_none(),
            "the capture dir was left in TMP"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&a)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n != "claude.cmd")
            .collect();
        assert!(leftovers.is_empty(), "left in the shim dir: {leftovers:?}");
        // All three refuse the md: the run is refused, and says why.
        let Some(denied_shim) = NoMd::new(&a) else {
            return;
        };
        let (out, code) = run_typed(
            &rig,
            "claude -p hi",
            &path,
            &[("TEMP", t.as_str()), ("TMP", d.as_str())],
        );
        drop(denied_shim);
        assert_eq!(code, Some(255), "{out}");
        assert_eq!(run_count(&rig), 0, "{out}");
        assert!(
            out.contains("no capture dir could be made in TEMP"),
            "{out}"
        );
        assert_nothing_ran(&rig, "-p hi", &out);
    }

    fn npm_shim(rig: &Rig, body: impl FnOnce(String) -> String) -> [String; 2] {
        let dir = rig.root.join("qontinui-shim-a");
        let a = shim_dir(
            rig,
            "qontinui-shim-a",
            &body(render(SHIM_CMD, ShimTool::Npm, &dir)),
            "npm",
        );
        [s(&a), s(&rig.real)]
    }

    /// The kinds of real tool every install test runs against (review 23
    /// A6): the rig's own `.cmd`, a native `npm.exe`, and npm's cmd-shim in
    /// front of a native process. What is asserted is what the FINAL process
    /// received: the rig's `.cmd` re-parses its `%*`, so an `.exe` npm, pnpm
    /// or pip is where a walk and a dispatch that read the arguments
    /// differently show (review 23 A1: `npm --message=! install --message=!
    /// left-pad` was a `left-pad` to the walk and an install to npm.exe).
    const INSTALL_KINDS: [Real; 3] = [Real::Cmd, Real::Exe, Real::NpmShim];

    /// The install shim's "not intercepted" notice: printed on the install
    /// path when no runner answers (only the stub test sets a port), so its presence is
    /// the classify walk's verdict.
    const CLASSIFIED: &str = "install interception unavailable";

    /// The install shim runs the real tool exactly once with its exit code,
    /// and the classify walk reads the arguments as the tool receives them:
    /// the walk is handed them by the same CALL as the dispatch (`call
    /// :classify_capture %%%%*`, `call "%%REAL%%" %%%%*`), both with delayed
    /// expansion off, and splits them as the C runtime does. So a `!` reaches
    /// every kind of tool as typed (main stripped `"x!y!z"` to `xz`, and
    /// round 22 handed the .exe `build!` while the walk read `build`), an
    /// unquoted `)` is text (main aborted the batch, exit 255), a caret CALL
    /// consumes (`a^^` typed) reaches neither, and an unquoted `<` is dropped
    /// with its word by both and redirects nothing. An unquoted `&` or `|`
    /// makes CALL run nothing, so such a run is refused (exit 255, nothing
    /// run) rather than handed to a dispatch that would run nothing either.
    #[test]
    fn install_cmd_runs_once_with_the_exit_code() {
        for kind in INSTALL_KINDS {
            let rig = rig_with("npm", kind);
            let path = npm_shim(&rig, |b| b);
            for (argline, want, install) in [
                ("run \"x!y!z\"", &["run", "x!y!z"][..], false),
                ("install \"left-pad!\"", &["install", "left-pad!"], true),
                ("run *.js", &["run", "*.js"], false),
                ("run build)", &["run", "build)"], false),
                ("install a)", &["install", "a)"], true),
                ("run \"x!\" y)", &["run", "x!", "y)"], false),
                ("run a^^", &["run", "a"], false),
                ("install a^^", &["install", "a"], true),
                ("run a^<INJECTED", &["run", "a"], false),
                ("run \"a b\"   c", &["run", "a b", "c"], false),
            ] {
                let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, &[]);
                let what = format!("{kind:?} {argline}");
                let rec = recorded(&rig)
                    .unwrap_or_else(|| panic!("{what}: the real npm never ran: {out}"));
                assert_eq!(rec.argv, want, "{what}: {}", rec.text);
                assert_eq!(run_count(&rig), 1, "{what}: ran more than once: {out}");
                assert_eq!(code, Some(7), "{what}: exit code lost: {out}");
                assert_eq!(
                    out.contains(CLASSIFIED),
                    install,
                    "{what}: classified: {out}"
                );
                assert_nothing_ran(&rig, argline, &out);
            }
            // CALLed from a batch, the shim returns to it with the code.
            for (argline, want) in [
                ("run x", &["run", "x"][..]),
                ("install left-pad", &["install", "left-pad"]),
            ] {
                let out = run_line(&rig, &format!("call npm {argline}\r\necho BACK"), &path);
                let rec = recorded(&rig)
                    .unwrap_or_else(|| panic!("{kind:?} {argline}: never ran: {out}"));
                assert_eq!(rec.argv, want, "{kind:?} {argline}: {}", rec.text);
                assert!(out.contains("BACK"), "{kind:?} {argline}: {out}");
                assert!(out.contains("RC=7"), "{kind:?} {argline}: {out}");
            }
            for argline in [
                "install a^&type nul^>INJECTED",
                "run x a^&echo INJECTED",
                "install a^|type nul^>INJECTED",
            ] {
                let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, &[]);
                assert_nothing_ran(&rig, argline, &out);
                assert_eq!(code, Some(255), "{kind:?} {argline}: {out}");
                assert_eq!(run_count(&rig), 0, "{kind:?} {argline}: {out}");
                assert!(
                    out.contains("cmd ran nothing for its arguments"),
                    "{kind:?} {argline}: the refusal names its reason: {out}"
                );
            }
        }
    }

    /// A loopback stand-in for the runner's install-effects API (review 37
    /// A3), as `spawn_http_stub` is for the bash shim: bound on 127.0.0.1:0,
    /// so its port is an ephemeral one and never the runner's 9876. It
    /// records each request's path and body and answers every request with
    /// `reply`.
    struct PreCallStub {
        port: u16,
        seen: std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>,
    }

    impl PreCallStub {
        fn spawn(reply: &str) -> Self {
            use std::io::{Read, Write};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            assert_ne!(port, 9876, "the stub never stands where a runner listens");
            let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (log, reply) = (seen.clone(), reply.to_string());
            std::thread::spawn(move || {
                for conn in listener.incoming() {
                    let Ok(mut stream) = conn else { continue };
                    let (log, reply) = (log.clone(), reply.clone());
                    std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
                        let mut read_more = |buf: &mut Vec<u8>| match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => false,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                true
                            }
                        };
                        let head_end = loop {
                            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break i + 4;
                            }
                            if !read_more(&mut buf) {
                                return;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
                        let header = |name: &str| {
                            head.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case(name)
                                    .then(|| v.trim().to_string())
                            })
                        };
                        let len = header("content-length")
                            .and_then(|v| v.parse::<usize>().ok())
                            .unwrap_or(0);
                        let expect = header("expect").is_some_and(|v| v.contains("100"));
                        drop(read_more);
                        if expect {
                            let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                        }
                        while buf.len() < head_end + len {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
                        log.lock().unwrap().push((path, buf[head_end..].to_vec()));
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                            reply.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                        let _ = stream.shutdown(std::net::Shutdown::Both);
                    });
                }
            });
            Self { port, seen }
        }

        /// The requests recorded so far, as (path, body).
        fn requests(&self) -> Vec<(String, Vec<u8>)> {
            self.seen.lock().unwrap().clone()
        }
    }

    /// The install shim's pre-call, run against [`PreCallStub`] (review 37
    /// A3; until it, no test ran it). The body is curl's argv, which curl
    /// sends as UTF-8, so it parses as JSON with the cwd as `repo_path` for a
    /// cwd holding cmd operators and for a non-ASCII one (review 37 A1: the
    /// round-36 form wrote it with echo, in the console code page). A reply
    /// holding `&|>` is read from a file, not parsed as cmd text, and its
    /// `"gate":"escalate"` blocks the install in gate mode. A TEMP that takes
    /// no md falls through to TMP (review 37 A2): the shim dir refuses the md
    /// too in that row, so only TMP can have held the reply. A cwd holding
    /// `!` arrives as itself (review 38 A3: percent-expanded, delayed
    /// expansion read it again, and `x!TEMP!y` spliced TEMP in), and so does
    /// the drive root, whose trailing backslash is doubled again for the CRT
    /// (review 38 A5). No `qontinui-shim-pre-*` dir is left behind, and
    /// nothing is injected.
    #[test]
    fn install_cmd_pre_call_sends_utf8_json_and_reads_the_reply_from_a_file() {
        let ok_reply = r#"{"correlation_id":"c-ok","gate":"ok"}"#;
        let ops_reply =
            r#"{"correlation_id":"c-ops","note":"a&|>echo INJECTED&rem","gate":"escalate"}"#;
        let esc_reply = r#"{"correlation_id":"c-esc","gate":"escalate"}"#;
        let mut rig = rig_with("npm", Real::Cmd);
        let path = npm_shim(&rig, |b| b);
        let shim_dir = rig.root.join("qontinui-shim-a");
        let temp_ok = rig.root.join("temp-ok");
        std::fs::create_dir_all(&temp_ok).unwrap();
        let denied_dir = rig.root.join("temp-denied");
        let temp_denied = NoMd::new(&denied_dir);
        let (ok, denied) = (s(&temp_ok), s(&denied_dir));
        // The rig volume's root, as `C:\`.
        let drive_root = drive_root_of(&rig);
        // (cwd name, reply, TEMP, blocked); an empty name is the drive root.
        for (name, reply, temp, blocked) in [
            ("x&echo INJECTED&rem y", ok_reply, &ok, false),
            ("p (1) & q", ok_reply, &ok, false),
            ("Jos\u{e9}", ok_reply, &ok, false),
            ("x!TEMP!y", ok_reply, &ok, false),
            ("a^b!c", ok_reply, &ok, false),
            ("", ok_reply, &ok, false),
            ("ops", ops_reply, &ok, true),
            ("temp-falls-through", esc_reply, &denied, true),
        ] {
            if name.is_empty() {
                rig.cwd = drive_root.clone();
            } else {
                rig.cwd = rig.root.join(name);
                std::fs::create_dir_all(&rig.cwd).unwrap();
            }
            let shim_denied = if temp == &denied {
                // Where the OS does not enforce the deny, only this row is
                // skipped: its unwritable TEMP cannot be arranged.
                let (Some(_), Some(guard)) = (&temp_denied, NoMd::new(&shim_dir)) else {
                    continue;
                };
                Some(guard)
            } else {
                None
            };
            let stub = PreCallStub::spawn(reply);
            let (out, code) = run_typed_stub(
                &rig,
                "npm install left-pad",
                &path,
                &[
                    ("TEMP", temp.as_str()),
                    ("TMP", ok.as_str()),
                    ("QONTINUI_INSTALL_INTERCEPT_MODE", "gate"),
                ],
                &stub,
            );
            drop(shim_denied);
            if name.is_empty() {
                // The drive root holds files of its own; no line ran.
                assert!(
                    !out.lines().any(|l| l.trim_start().starts_with("INJECTED")),
                    "drive root: {out}"
                );
            } else {
                assert_nothing_ran(&rig, name, &out);
            }
            let reqs = stub.requests();
            let (pre_path, pre_body) = reqs
                .first()
                .unwrap_or_else(|| panic!("{name}: no pre-call reached the stub: {out}"));
            assert_eq!(pre_path, "/install-effects/run", "{name}: {out}");
            let body: serde_json::Value = serde_json::from_slice(pre_body).unwrap_or_else(|e| {
                panic!(
                    "{name}: the body is not UTF-8 JSON ({e}): {:?}",
                    String::from_utf8_lossy(pre_body)
                )
            });
            assert_eq!(body["repo_path"], s(&rig.cwd), "{name}: {body}");
            if name.is_empty() {
                let repo = body["repo_path"].as_str().unwrap_or_default();
                assert!(
                    repo.len() == 3 && repo.ends_with(":\\"),
                    "drive root: {body}"
                );
            }
            assert_eq!(body["package_manager"], "npm", "{name}: {body}");
            assert_eq!(body["override_escalation"], false, "{name}: {body}");
            assert!(
                !out.contains(CLASSIFIED),
                "{name}: the reply was not read: {out}"
            );
            if blocked {
                assert_eq!(code, Some(1), "{name}: the gate was not read: {out}");
                assert_eq!(run_count(&rig), 0, "{name}: a blocked install ran: {out}");
                assert!(out.contains("predicted RISKY"), "{name}: {out}");
                assert_eq!(reqs.len(), 1, "{name}: {out}");
            } else {
                assert_eq!(code, Some(7), "{name}: {out}");
                assert_eq!(run_count(&rig), 1, "{name}: {out}");
                // The post-call reports the exit code under the reply's id.
                assert_eq!(reqs.len(), 2, "{name}: {out}");
                assert_eq!(reqs[1].0, "/install-effects/observe-verify", "{name}");
                let post: serde_json::Value = serde_json::from_slice(&reqs[1].1).unwrap();
                assert_eq!(post["correlation_id"], "c-ok", "{name}: {post}");
                assert_eq!(post["install_exit_code"], 7, "{name}: {post}");
            }
            for dir in [&temp_ok, &denied_dir, &shim_dir] {
                let left: Vec<_> = std::fs::read_dir(dir)
                    .unwrap()
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with("qontinui-shim-"))
                    .collect();
                assert!(left.is_empty(), "{name}: left in {dir:?}: {left:?}");
            }
        }
    }

    /// The root of the rig's volume, as `C:\`.
    fn drive_root_of(rig: &Rig) -> PathBuf {
        let root = rig.root.components().next().expect("a prefix");
        PathBuf::from(format!("{}\\", root.as_os_str().to_string_lossy()))
    }

    /// The identity shim's session-open POST sends the cwd as JSON (review
    /// 38 A4): read with `!`, a cwd holding `!` arrives as itself (percent-
    /// expanded, delayed expansion read it again), and the drive root's
    /// trailing backslash is doubled again, so its body is `"cwd":"C:\\"`
    /// and not the unterminated `"cwd":"C:\"`.
    #[test]
    fn identity_cmd_session_open_sends_the_cwd_as_json() {
        let mut rig = rig("claude");
        let dir = rig.root.join("qontinui-identity-a");
        let a = shim_dir(
            &rig,
            "qontinui-identity-a",
            &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
            "claude",
        );
        let path = [s(&a), s(&rig.real)];
        let drive_root = drive_root_of(&rig);
        for name in ["x!TEMP!y", "a^b!c", ""] {
            if name.is_empty() {
                rig.cwd = drive_root.clone();
            } else {
                rig.cwd = rig.root.join(name);
                std::fs::create_dir_all(&rig.cwd).unwrap();
            }
            let stub = PreCallStub::spawn("{}");
            let (out, code) = run_typed_stub(
                &rig,
                "claude -p hi",
                &path,
                &[("QONTINUI_TERMINAL_ID", "t1")],
                &stub,
            );
            assert_eq!(code, Some(7), "{name}: {out}");
            assert!(
                !out.lines().any(|l| l.trim_start().starts_with("INJECTED")),
                "{name}: {out}"
            );
            let reqs = stub.requests();
            let (_, open) = reqs
                .iter()
                .find(|(p, _)| p == "/control/session-open")
                .unwrap_or_else(|| panic!("{name}: no session-open reached the stub: {out}"));
            let body: serde_json::Value = serde_json::from_slice(open).unwrap_or_else(|e| {
                panic!(
                    "{name}: the session-open body is not JSON ({e}): {:?}",
                    String::from_utf8_lossy(open)
                )
            });
            assert_eq!(body["cwd"], s(&rig.cwd), "{name}: {body}");
            assert_eq!(body["session_id"], PIN, "{name}: {body}");
        }
    }

    /// Injection inputs of review rounds 10 and 11, typed at a prompt (no
    /// `call`). Main (83475abb6) created the file of the caret-ended quote
    /// rows: `if /I "%VERB%"=="%%V"` parsed the verb's quoted text as
    /// commands. Tokens and the verb are compared through delayed expansion
    /// only (`!TOK!`), so no argument text is parsed as a command, and every
    /// kind of tool runs at most once.
    #[test]
    fn install_cmd_never_runs_argument_text() {
        for kind in INSTALL_KINDS {
            let rig = rig_with("npm", kind);
            let path = npm_shim(&rig, |b| b);
            for argline in [
                r#"x"=="x" echo y&type nul>INJECTED&rem "^^"#,
                r#"x"=="x" echo y&type nul>INJECTED&rem "^^^^"#,
                r#""-&type nul>INJECTED&rem " x"=="x" echo "^^"#,
                r#"--save x"=="x" echo y&type nul>INJECTED&rem "^^ left-pad"#,
                r#"C:\"a&type nul>INJECTED"\x install"#,
                r#"!"=="" type nul>INJECTED&rem "! install left-pad"#,
                r#"install x ^^"=="" type nul>INJECTED&rem ""#,
                "/? ^& type nul^>INJECTED ^& rem",
            ] {
                let (out, _) = run_typed(&rig, &format!("npm {argline}"), &path, &[]);
                assert_nothing_ran(&rig, argline, &out);
                assert!(run_count(&rig) <= 1, "{kind:?} {argline}: {out}");
            }
            // A caret-ended verb runs npm once with its exit code, as an
            // install. `/?` reaches npm (main's CALL printed its own help and
            // exited 0): the CALL names its values doubled, so CALL never
            // reads the `/?`.
            let (out, code) = run_typed(&rig, "npm install^^ left-pad", &path, &[]);
            let rec = recorded(&rig).unwrap_or_else(|| {
                panic!("{kind:?} install^^ left-pad: the real npm never ran: {out}")
            });
            assert_eq!(rec.argv, ["install", "left-pad"], "{kind:?}: {}", rec.text);
            assert_eq!(run_count(&rig), 1, "{kind:?} install^^ left-pad: {out}");
            assert_eq!(code, Some(7), "{kind:?} install^^ left-pad: {out}");
            assert!(
                out.contains(CLASSIFIED),
                "{kind:?} install^^ left-pad: {out}"
            );
            let (out, code) = run_typed(&rig, "npm /?", &path, &[]);
            assert_eq!(code, Some(7), "{kind:?} npm /?: {out}");
            assert_nothing_ran(&rig, "/?", &out);
            let rec = recorded(&rig).unwrap_or_else(|| panic!("{kind:?} npm /?: {out}"));
            assert_eq!(rec.argv, ["/?"], "{kind:?}: {}", rec.text);
        }
    }

    /// Review 22 A4 and its unguarded twin: the install shim's CALL expanded
    /// `%` a second time, so `npm %"%^"%"%&md INJECTED%"%` ran md (unguarded:
    /// the walk saw the `&` quoted), and a nested `npm %"%^"%"%&md INJECTED`
    /// (the guard skips the walk) ran it too. The CALLs name their values
    /// doubled now, the nested run included (captured, checked and
    /// dispatched through the same doubled CALL as any run): every row
    /// reaches every kind of npm once, as typed, and nothing else runs. A `%`
    /// in an ordinary argument survives (`npm run x -- 50%` reached npm as
    /// `run x -- 50`), and a nested unquoted `)` is text (it used to re-enter
    /// the shim ~333 times). A nested argument ending in a caret is the end
    /// of the tool's arguments: on the round-22 shim it escaped its line's
    /// end and the shim's next line (`exit /b 0`) became arguments of the
    /// tool.
    #[test]
    fn install_cmd_never_reexpands_percent() {
        for kind in INSTALL_KINDS {
            let rig = rig_with("npm", kind);
            let path = npm_shim(&rig, |b| b);
            let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
            for argline in [
                r#"%"%^"%"%&md INJECTED%"%"#,
                r#"run %"%^"%"%&md INJECTED&rem %"%"#,
                r#"%"%&md INJECTED%"%"#,
                r#"install %"%&md INJECTED%"%"#,
                "run x -- 50%",
                r#""100%""#,
                r#"version patch -m "Upgrade to %s""#,
                r#"%"%^"%"%&md INJECTED"#,
                r#"run !"! &md INJECTED"#,
                "run build)",
            ] {
                for env in [&[][..], &guard[..]] {
                    let what = format!("{kind:?} {argline} {env:?}");
                    let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, env);
                    assert_nothing_ran(&rig, argline, &out);
                    assert_eq!(code, Some(7), "{what}: {out}");
                    assert_eq!(run_count(&rig), 1, "{what}: {out}");
                    let rec = recorded(&rig).unwrap_or_else(|| panic!("{what}: never ran: {out}"));
                    assert_eq!(rec.raw.trim_end(), argline, "{what}: {}", rec.text);
                }
            }
            for (argline, want) in [
                ("run a^^", "run a"),
                (r#"x"=="x" echo "^^"#, r#"x"=="x" echo ""#),
            ] {
                let what = format!("{kind:?} {argline} (guard)");
                let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, &guard);
                assert_eq!(code, Some(7), "{what}: {out}");
                assert_eq!(run_count(&rig), 1, "{what}: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{what}: never ran: {out}"));
                assert_eq!(rec.raw.trim_end(), want, "{what}: {}", rec.text);
            }
            // A nested run entered with CALL from a batch returns to it.
            let (out, _) = run_line_full(&rig, "call npm run x\r\necho BACK", &path, &guard);
            assert!(out.contains("BACK"), "{kind:?}: {out}");
            assert!(out.contains("RC=7"), "{kind:?}: {out}");
            assert_eq!(run_count(&rig), 1, "{kind:?}: {out}");
        }
    }

    /// Review 24 A1/A2/A3/A7/A8. CALL inserts its arguments once, as text,
    /// but a .cmd or .bat tool (npm.cmd and every cmd-shim) parses its own
    /// `%*` once more: a caller's `^^^>` reached that parse as `^>`, so
    /// `npm run build^^^>victim` truncated the victim, `npm run x^^^&md
    /// INJECTED` ran md, and `npm i^^^^nstall left-pad` was `i^nstall` to
    /// the walk and `install` to npm.cmd, ungated. A caret, `&`, `|`, `<` or
    /// `>` left unquoted in the captured text is refused for every target,
    /// nested runs included (their old plain line was that same extra parse),
    /// and `x^^^^` no longer appends the shim's next line. Every row, every
    /// kind of tool, guarded and not: exit 255, nothing run, the victim
    /// unchanged. A run past 7800 characters is refused with that reason (its
    /// CALL failed with exit 1 after "running normally"), a caller's
    /// `ERRORLEVEL` variable does not shadow the tool's exit code, and with
    /// no capture dir only a native tool is run.
    #[test]
    fn install_cmd_refuses_what_a_cmd_tool_would_parse_again() {
        let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
        for kind in INSTALL_KINDS {
            let rig = rig_with("npm", kind);
            let path = npm_shim(&rig, |b| b);
            let victim = rig.root.join("victim.txt");
            for env in [&[][..], &guard[..]] {
                for argline in [
                    "run x^^^&md INJECTED".to_string(),
                    "a^^^&md INJECTED".to_string(),
                    "run x^^^|md INJECTED".to_string(),
                    format!("run build^^^>{}", victim.display()),
                    format!("run build^^^<{}", victim.display()),
                    "i^^^^nstall left-pad".to_string(),
                    "a^^^^dd left-pad".to_string(),
                    "^^^^^^ install left-pad".to_string(),
                    "x^^^^".to_string(),
                    "run x^^^^".to_string(),
                ] {
                    std::fs::write(&victim, "KEEP").unwrap();
                    let what = format!("{kind:?} {argline} {env:?}");
                    let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, env);
                    assert_nothing_ran(&rig, &argline, &out);
                    assert_eq!(code, Some(255), "{what}: {out}");
                    assert_eq!(run_count(&rig), 0, "{what}: {out}");
                    assert!(
                        out.contains("which a .cmd tool would parse again"),
                        "{what}: the refusal names its reason: {out}"
                    );
                    assert!(!out.contains("exit /b"), "{what}: a next line ran: {out}");
                    assert_eq!(
                        std::fs::read_to_string(&victim).unwrap(),
                        "KEEP",
                        "{what}: the victim was written"
                    );
                }
                // Quoted, every one of them is text to the tool.
                let (out, code) = run_typed(&rig, "npm run \"a&b|c<d>e^f\"", &path, env);
                assert_eq!(code, Some(7), "{kind:?} quoted {env:?}: {out}");
                let rec = recorded(&rig).unwrap_or_else(|| panic!("{kind:?} quoted: {out}"));
                assert_eq!(rec.argv, ["run", "a&b|c<d>e^f"], "{kind:?}: {}", rec.text);
                // Past 7800 characters: refused, with the reason.
                for (n, refused) in [(7500, false), (7810, true)] {
                    let argline = format!("run {}", "A".repeat(n));
                    let what = format!("{kind:?} {n} {env:?}");
                    let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, env);
                    if refused {
                        assert_eq!(code, Some(255), "{what}: {out}");
                        assert_eq!(run_count(&rig), 0, "{what}: {out}");
                        assert!(out.contains("longer than 7800 characters"), "{what}: {out}");
                    } else {
                        assert_eq!(code, Some(7), "{what}: {out}");
                        assert_eq!(run_count(&rig), 1, "{what}: {out}");
                    }
                }
                // A caller's ERRORLEVEL variable: the tool's own code still.
                for argline in ["run x", "install left-pad"] {
                    let what = format!("{kind:?} {argline} ERRORLEVEL=0 {env:?}");
                    let mut e = env.to_vec();
                    e.push(("ERRORLEVEL", "0"));
                    let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, &e);
                    assert_eq!(code, Some(7), "{what}: {out}");
                    assert_eq!(run_count(&rig), 1, "{what}: {out}");
                }
            }
            // TEMP and TMP missing: the capture goes in the shim's own dir.
            let gone = s(&rig.root.join("no-such-dir"));
            let no_tmp = [("TEMP", gone.as_str()), ("TMP", gone.as_str())];
            let (out, code) = run_typed(&rig, "npm run x", &path, &no_tmp);
            assert_eq!(code, Some(7), "{kind:?} no TEMP: {out}");
            assert_eq!(run_count(&rig), 1, "{kind:?} no TEMP: {out}");
            // No console (the code page cannot be switched): operators are
            // refused quoted or not; an ordinary run is not.
            let (out, code) =
                run_typed_flags(&rig, "npm run \"a&b\"", &path, &[], DETACHED_PROCESS);
            assert_eq!(code, Some(255), "{kind:?} detached quoted &: {out}");
            assert_eq!(run_count(&rig), 0, "{kind:?} detached quoted &: {out}");
            assert!(
                out.contains("could not be held at UTF-8"),
                "{kind:?}: {out}"
            );
            let (out, code) = run_typed_flags(&rig, "npm run x", &path, &[], DETACHED_PROCESS);
            assert_eq!(code, Some(7), "{kind:?} detached run x: {out}");
            assert_eq!(run_count(&rig), 1, "{kind:?} detached run x: {out}");
        }
    }

    /// Review 25 A1/A3. With no capture dir anywhere (TEMP, TMP and the
    /// shim's own dir all missing) the round-24 fallback walked main's FOR
    /// set over `%*`, which ran argument text: `npm run x) do md INJECTED`
    /// ran md for every kind of tool, guarded and not, before its .exe-only
    /// refusal. That walk is gone: every kind is refused (exit 255), the
    /// message names the bases tried, and nothing runs.
    #[test]
    fn install_cmd_with_no_capture_dir_runs_nothing() {
        let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
        for kind in INSTALL_KINDS {
            let rig = rig_with("npm", kind);
            // Rendered for a shim dir that does not exist (its own name still
            // marks it as a qontinui shim dir, so it is never the real tool).
            let gone_shim = rig.root.join("qontinui-shim-gone");
            let a = shim_dir(
                &rig,
                "qontinui-shim-b",
                &render(SHIM_CMD, ShimTool::Npm, &gone_shim),
                "npm",
            );
            let path = [s(&a), s(&rig.real)];
            let gone = s(&rig.root.join("no-such-dir"));
            for env in [&[][..], &guard[..]] {
                let mut e = env.to_vec();
                e.push(("TEMP", gone.as_str()));
                e.push(("TMP", gone.as_str()));
                for argline in ["run x) do md INJECTED", "run x", "install left-pad"] {
                    let what = format!("{kind:?} {argline} {env:?}");
                    let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, &e);
                    assert_nothing_ran(&rig, argline, &out);
                    assert_eq!(code, Some(255), "{what}: {out}");
                    assert_eq!(run_count(&rig), 0, "{what}: {out}");
                    assert!(out.contains("no capture dir"), "{what}: {out}");
                    assert!(out.contains(&gone), "{what}: the bases are named: {out}");
                }
            }
        }
    }

    /// Review 26 A1: with no console at all (a detached process,
    /// DETACHED_PROCESS) every chcp starts a console of its own, visible, and reports
    /// that console's code page, so the switch never held and every run
    /// took all its rounds: 42 windows and 2.6 to 4.7 s a call. The shims
    /// now probe for a console once, by a redirect to CON, and without one
    /// run no chcp at all. Every chcp in a copy of each template goes
    /// through a logger: with a console of its own a run logs its switch
    /// (the logger works); detached, an ordinary run and a refused quoted
    /// operator log none, and the ordinary run still runs.
    #[test]
    fn cmd_shims_run_no_chcp_without_a_console() {
        const LIVE_CHCP: &str = r"%SystemRoot%\System32\chcp.com";
        for kind in INSTALL_KINDS {
            for (tool, line, quoted) in [
                ("npm", "npm run x", "npm run \"a&b\""),
                ("claude", "claude -p hi", "claude -p \"a&b\""),
            ] {
                let rig = rig_with(tool, kind);
                // The detached half opens no window: the GUI build of the
                // recorder in place of the console one (review 27 A6).
                for exe in [format!("{tool}.exe"), "node.exe".to_string()] {
                    if rig.real.join(&exe).is_file() {
                        std::fs::copy(gui_recorder_exe(), rig.real.join(&exe)).unwrap();
                    }
                }
                let log = rig.root.join("chcp-log.txt");
                let logger = rig.root.join("chcplog.cmd");
                std::fs::write(
                    &logger,
                    format!(
                        "@echo off\r\n>>\"{}\" echo CHCP %*\r\n{LIVE_CHCP} %*\r\n",
                        log.display()
                    ),
                )
                .unwrap();
                let call = format!("call \"{}\"", logger.display());
                let path = if tool == "npm" {
                    npm_shim(&rig, |b| {
                        assert!(b.contains(LIVE_CHCP), "shim.cmd runs chcp");
                        b.replace(LIVE_CHCP, &call)
                    })
                } else {
                    let dir = rig.root.join("qontinui-identity-a");
                    let body = IDENTITY_SHIM_CMD.replace(LIVE_CHCP, &call);
                    let a = shim_dir(
                        &rig,
                        "qontinui-identity-a",
                        &render_identity(&body, "claude", &dir),
                        "claude",
                    );
                    [s(&a), s(&rig.real)]
                };
                let what = format!("{kind:?} {tool}");
                let (out, code) = run_typed(&rig, line, &path, &[]);
                assert_eq!(code, Some(7), "{what} console: {out}");
                assert!(
                    log.exists(),
                    "{what}: the logger saw no chcp in a console: {out}"
                );
                std::fs::remove_file(&log).unwrap();
                let (out, code) = run_typed_flags(&rig, line, &path, &[], DETACHED_PROCESS);
                assert_eq!(code, Some(7), "{what} detached: {out}");
                assert_eq!(run_count(&rig), 1, "{what} detached: {out}");
                let (out, code) = run_typed_flags(&rig, quoted, &path, &[], DETACHED_PROCESS);
                assert_eq!(code, Some(255), "{what} detached quoted: {out}");
                assert_eq!(run_count(&rig), 0, "{what} detached quoted: {out}");
                assert!(
                    !log.exists(),
                    "{what}: chcp ran with no console: {}",
                    std::fs::read_to_string(&log).unwrap_or_default()
                );
            }
        }
    }

    /// Review 25 A2/A4: shims running side by side in ONE console (a build
    /// tool's parallel steps, npm-run-all) switch its code page under each
    /// other, and the round-24 shims refused 1 to 10 of 12 parallel runs. A
    /// driver starts 8 children in its own console with `start /b`, so they
    /// share it (the per-test console of the other tests hides the race):
    /// every one runs the real tool (exit 7), none is refused, and the
    /// console's code page afterwards is the one before. Half the children
    /// pass a quoted `&` (`npm run "a&b"`, `claude -p "a&b"`), which a run
    /// that fell back to the strict check would refuse (review 26 A5). Both
    /// shims, every kind of tool, guarded and not.
    #[test]
    fn cmd_shims_run_side_by_side_in_one_console() {
        const N: usize = 8;
        let guard = [("QONTINUI_INSTALL_INTERCEPT_GUARD", "1")];
        for kind in INSTALL_KINDS {
            for (tool, line, quoted) in [
                ("npm", "npm run x", "npm run \"a&b\""),
                ("claude", "claude -p hi", "claude -p \"a&b\""),
            ] {
                let rig = rig_with(tool, kind);
                if matches!(kind, Real::Cmd) {
                    // The rig's .cmd tool switches the code page to record
                    // in UTF-8 and restores the one it found, which can be a
                    // shim's 65001: a peer of the shims' own race. Here the
                    // tool only exits, so the code page left is the shims'.
                    std::fs::write(
                        rig.real.join(format!("{tool}.cmd")),
                        "@echo off\r\necho RAN %*\r\nexit /b 7\r\n",
                    )
                    .unwrap();
                }
                let path = if tool == "npm" {
                    npm_shim(&rig, |b| b)
                } else {
                    let dir = rig.root.join("qontinui-identity-a");
                    let a = shim_dir(
                        &rig,
                        "qontinui-identity-a",
                        &render_identity(IDENTITY_SHIM_CMD, "claude", &dir),
                        "claude",
                    );
                    [s(&a), s(&rig.real)]
                };
                let root = rig.root.display().to_string();
                std::fs::write(
                    rig.root.join("child.cmd"),
                    format!(
                        "@echo off\r\n\
                         set /a \"K=%1 %% 2\"\r\n\
                         if \"%K%\"==\"1\" goto plain\r\n\
                         call {quoted} n%1 >\"%~dp0o%1.txt\" 2>&1\r\n\
                         goto done\r\n\
                         :plain\r\n\
                         call {line} n%1 >\"%~dp0o%1.txt\" 2>&1\r\n\
                         :done\r\n\
                         >\"%~dp0r%1.txt\" echo RC=%ERRORLEVEL%\r\n\
                         >\"%~dp0d%1.txt\" echo DONE\r\n"
                    ),
                )
                .unwrap();
                std::fs::write(
                    rig.root.join("par.cmd"),
                    format!(
                        "@echo off\r\n\
                         for /f \"tokens=2 delims=:\" %%c in ('{CHCP}') do echo CPB=%%c\r\n\
                         for /L %%i in (1,1,{N}) do start \"\" /b cmd /d /c \"\"{root}\\child.cmd\" %%i\"\r\n\
                         set W=0\r\n\
                         :wait\r\n\
                         set C=0\r\n\
                         for /L %%i in (1,1,{N}) do if exist \"{root}\\d%%i.txt\" set /a C+=1\r\n\
                         set /a W+=1\r\n\
                         if %C% LSS {N} if %W% LSS 45 (%SystemRoot%\\System32\\PING.EXE -n 2 127.0.0.1 >nul & goto wait)\r\n\
                         %SystemRoot%\\System32\\PING.EXE -n 2 127.0.0.1 >nul\r\n\
                         for /f \"tokens=2 delims=:\" %%c in ('{CHCP}') do echo CPA=%%c\r\n"
                    ),
                )
                .unwrap();
                for env in [&[][..], &guard[..]] {
                    for i in 1..=N {
                        for f in ["o", "r", "d"] {
                            let _ = std::fs::remove_file(rig.root.join(format!("{f}{i}.txt")));
                        }
                    }
                    let what = format!("{kind:?} {tool} {env:?}");
                    let (out, _) =
                        run_line_full(&rig, &format!("call \"{root}\\par.cmd\""), &path, env);
                    let cp = |key: &str| {
                        out.lines()
                            .find_map(|l| l.trim().strip_prefix(key))
                            .map(|v| v.trim().to_string())
                    };
                    assert!(cp("CPB=").is_some(), "{what}: no code page read: {out}");
                    assert_eq!(
                        cp("CPB="),
                        cp("CPA="),
                        "{what}: code page not restored: {out}"
                    );
                    for i in 1..=N {
                        let read = |f: &str| {
                            std::fs::read_to_string(rig.root.join(format!("{f}{i}.txt")))
                                .unwrap_or_else(|_| format!("<no {f}{i}>"))
                        };
                        let (o, r) = (read("o"), read("r"));
                        assert!(!o.contains("refusing"), "{what} #{i}: refused: {o}");
                        assert_eq!(r.trim(), "RC=7", "{what} #{i}: {o}");
                    }
                }
            }
        }
    }

    /// A gated install is REFUSED: exit 1 and the real tool never runs, even
    /// with `TOOL=npm` in the caller's environment. The block line used to be
    /// `endlocal ^& exit /b 1`; the caret made `& exit /b 1` arguments to
    /// endlocal, so the shim fell through to the dispatch with REAL and TOOL
    /// dropped by that endlocal, and `call %TOOL% %*` ran the blocked install
    /// through the caller's own TOOL (measured on main: 1 run, exit 7). The
    /// verdict is forced by setting MODE/GATE in the rendered copy right
    /// before the decision, so no runner and no QONTINUI_INSTALL_INTERCEPT_PORT
    /// is involved; the override row is the control that the harness sees a
    /// run. Mutation caught: restoring the caret (exit code 0, or a run).
    ///
    /// Every install row is blocked on every kind of tool, and every row the
    /// walk does not read as an install reaches the tool as no install
    /// either (its first non-flag argument is not an install verb): the
    /// walk and the tool read the same tokens (review 23 A1). Main's for set
    /// also split on `=`, `,` and `;`, so `--message=x install left-pad` was
    /// read by its `x` and ran the install ungated; review round 12's
    /// `--message=! install --message=! left-pad` is blocked on every kind.
    #[test]
    fn install_cmd_gate_block_never_runs_the_install() {
        const ANCHOR: &str = "rem ---- GATE DECISION (Phase 3)";
        let code_lines = |t: &'static str| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.starts_with("rem "))
                .collect::<Vec<_>>()
        };
        for t in [SHIM_CMD, IDENTITY_SHIM_CMD] {
            assert!(
                !code_lines(t).iter().any(|l| l.contains("endlocal ^&")),
                "a caret makes `& exit` an argument of endlocal"
            );
        }
        let lines = code_lines(SHIM_CMD);
        let decision = lines
            .iter()
            .position(|l| l.starts_with("if /I \"%MODE%\"==\"gate\""))
            .expect("shim.cmd gate decision");
        assert_eq!(
            lines[decision..].iter().find(|l| l.starts_with("endlocal")),
            Some(&"endlocal & exit /b 1"),
            "the block exits 1 with a bare `&`"
        );

        for kind in INSTALL_KINDS {
            let rig = rig_with("npm", kind);
            let path = npm_shim(&rig, |body| {
                assert_eq!(body.matches(ANCHOR).count(), 1, "gate anchor moved");
                body.replace(
                    ANCHOR,
                    &format!("set \"MODE=gate\"\r\nset \"GATE=escalate\"\r\n{ANCHOR}"),
                )
            });
            let envs: [&[(&str, &str)]; 2] = [&[], &[("TOOL", "npm")]];
            for tool_env in envs {
                for argline in ["install left-pad", "install left-pad)", "i \"a!b\" x)"] {
                    let what = format!("{kind:?} {argline} {tool_env:?}");
                    let out = run_line_env(&rig, &format!("call npm {argline}"), &path, tool_env);
                    assert!(
                        out.contains("predicted RISKY and was blocked"),
                        "{what}: the block path was not reached: {out}"
                    );
                    assert_eq!(run_count(&rig), 0, "{what}: the blocked install ran: {out}");
                    assert!(out.contains("RC=1"), "{what}: {out}");
                    assert_nothing_ran(&rig, argline, &out);
                }
            }
            // Typed at a prompt (no `call`), so the exit code is the shim's
            // own. Round 10: carets around the verb. Round 11 A3: a token
            // before the verb ended a SHIFT walk. The quoted verbs reach npm
            // as `install`: main aborted on the first two (its `%VERB%`
            // compare) and ran `i"nstall"` ungated.
            for argline in [
                "install left-pad",
                "install^^ left-pad",
                "i^^ left-pad",
                "^^ install left-pad",
                "^^ ^^ install left-pad",
                "--x=! install left-pad",
                "--message=x install left-pad",
                "--message=! install --message=! left-pad",
                "-! install --save! left-pad",
                "--foo! i --bar! left-pad",
                "\"in\"stall left-pad",
                "\"\"install left-pad",
                "i\"nstall\" left-pad",
                "\"install\" left-pad",
                "-g \"install\" left-pad)",
            ] {
                let what = format!("{kind:?} {argline}");
                let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, &[]);
                assert!(
                    out.contains("predicted RISKY and was blocked"),
                    "{what}: the block path was not reached: {out}"
                );
                assert_eq!(run_count(&rig), 0, "{what}: the blocked install ran: {out}");
                assert_eq!(code, Some(1), "{what}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
            // Not an install to the walk, and not one to the tool: its first
            // non-flag argument is the token the walk read as the verb.
            for (argline, want) in [
                ("! install left-pad", &["!", "install", "left-pad"][..]),
                ("!! install left-pad", &["!!", "install", "left-pad"]),
                ("!x! install left-pad", &["!x!", "install", "left-pad"]),
                ("a,install x", &["a,install", "x"]),
                ("--m=x;install y", &["--m=x;install", "y"]),
                ("run install", &["run", "install"]),
            ] {
                for line in [format!("npm {argline}"), format!("call npm {argline}")] {
                    let what = format!("{kind:?} {line}");
                    let out = run_line(&rig, &line, &path);
                    let rec = recorded(&rig)
                        .unwrap_or_else(|| panic!("{what}: the real npm never ran: {out}"));
                    assert_eq!(rec.argv, want, "{what}: {}", rec.text);
                    assert_eq!(run_count(&rig), 1, "{what}: {out}");
                    assert!(!out.contains("was blocked"), "{what}: {out}");
                    assert_nothing_ran(&rig, argline, &out);
                }
            }
            // A caret CALL leaves in place (`^^^^` typed, `^` to the walk) is
            // refused before the gate: a .cmd target re-parsed it away and
            // installed ungated (the known limitation until review 24).
            for argline in ["^^^^ install left-pad", "i^^^^nstall left-pad"] {
                let what = format!("{kind:?} {argline}");
                let (out, code) = run_typed(&rig, &format!("npm {argline}"), &path, &[]);
                assert_eq!(code, Some(255), "{what}: {out}");
                assert_eq!(run_count(&rig), 0, "{what}: {out}");
                assert_nothing_ran(&rig, argline, &out);
            }
            // Control: the override runs the real tool once, through the same
            // forced verdict.
            let out = run_line_env(
                &rig,
                "call npm install left-pad",
                &path,
                &[("TOOL", "npm"), ("QONTINUI_INSTALL_OVERRIDE", "1")],
            );
            assert_eq!(run_count(&rig), 1, "{kind:?} override: {out}");
            assert!(out.contains("RC=7"), "{kind:?} override: {out}");
        }
    }
}

/// The session-CLI publication guard (plan
/// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`,
/// coord dossier `qontinui-pr-shim-zero-byte-opens-no-pr`). Every test here
/// passes its own source, so none writes beside the test executable.
#[cfg(test)]
mod session_cli_tests {
    use super::*;

    /// The smallest file the host loader's magic check accepts, padded so it is
    /// visibly more than a header. Not runnable — it only has to be what the
    /// materializer's check, and a real linker's output, have in common.
    pub(super) fn native_image() -> Vec<u8> {
        let magic: &[u8] = match ExecutableFormat::host() {
            ExecutableFormat::Pe => b"MZ\x90\x00",
            ExecutableFormat::Elf => b"\x7fELF",
            ExecutableFormat::MachO => &[0xcf, 0xfa, 0xed, 0xfe],
        };
        let mut v = magic.to_vec();
        v.extend_from_slice(&[0u8; 60]);
        v
    }

    /// Write `bytes` and (unix) set the execute bits PATH lookup requires.
    pub(super) fn write_executable(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// A source dir holding `bytes` as the CLI, and an empty identity dir.
    fn fixture(bytes: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let src_dir = tmp.path().join("runner-exe-dir");
        let identity = tmp.path().join("identity");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&identity).unwrap();
        let src = src_dir.join(SESSION_CLI_BIN);
        write_executable(&src, bytes);
        (tmp, src, identity)
    }

    #[test]
    fn a_zero_length_source_is_refused_and_nothing_is_published() {
        // The defect: build.rs's placeholder, copied beside the runner exe by
        // tauri-build, then published onto PATH where it exits 0 silently.
        let (_tmp, src, identity) = fixture(b"");
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceRefused(NotExecutable::Empty)
        );
        assert!(!identity.join(SESSION_CLI_BIN).exists());
    }

    #[test]
    fn a_non_native_source_is_refused_and_nothing_is_published() {
        // Non-empty is not enough: a script placeholder exits 0 just the same.
        let (_tmp, src, identity) = fixture(b"#!/bin/sh\nexit 0\n");
        assert!(matches!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceRefused(NotExecutable::WrongFormat { len: 17, .. })
        ));
        assert!(!identity.join(SESSION_CLI_BIN).exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_native_source_without_an_execute_bit_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, src, identity) = fixture(&native_image());
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceRefused(NotExecutable::NoExecutePermission)
        );
        assert!(!identity.join(SESSION_CLI_BIN).exists());
    }

    #[test]
    fn a_native_source_is_published_byte_identical() {
        // The happy path is unchanged: link or copy, same bytes.
        let (_tmp, src, identity) = fixture(&native_image());
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::Delivered
        );
        let dest = identity.join(SESSION_CLI_BIN);
        assert_eq!(std::fs::read(&dest).unwrap(), native_image());
        assert!(native_executable::check(&dest, ExecutableFormat::host()).is_ok());
    }

    #[test]
    fn a_stale_zero_byte_copy_is_replaced_from_a_sound_source() {
        let (_tmp, src, identity) = fixture(&native_image());
        let dest = identity.join(SESSION_CLI_BIN);
        write_executable(&dest, b"");
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::Delivered
        );
        assert_eq!(std::fs::read(&dest).unwrap(), native_image());
    }

    #[test]
    fn a_stale_zero_byte_copy_is_removed_when_the_source_is_missing() {
        let (_tmp, src, identity) = fixture(&native_image());
        std::fs::remove_file(&src).unwrap();
        let dest = identity.join(SESSION_CLI_BIN);
        write_executable(&dest, b"");
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceMissing
        );
        assert!(
            !dest.exists(),
            "absent beats a CLI that exits 0 having done nothing"
        );

        // An unresolvable runner-exe dir is the same honest absence.
        write_executable(&dest, b"");
        assert_eq!(
            deliver_session_cli(None, &identity),
            SessionCliDelivery::SourceMissing
        );
        assert!(!dest.exists());
    }

    #[test]
    fn a_stale_zero_byte_copy_is_removed_when_the_source_is_refused() {
        let (_tmp, src, identity) = fixture(b"");
        let dest = identity.join(SESSION_CLI_BIN);
        write_executable(&dest, b"");
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::SourceRefused(NotExecutable::Empty)
        );
        assert!(!dest.exists());
    }

    #[test]
    fn a_runnable_published_copy_is_kept_whatever_the_source_says() {
        // Never delete a working CLI: a sound copy stays, byte for byte, when
        // the source has since vanished or been replaced by a placeholder.
        for src_bytes in [None, Some(&b""[..])] {
            let (_tmp, src, identity) = fixture(&native_image());
            let dest = identity.join(SESSION_CLI_BIN);
            write_executable(&dest, &native_image());
            match src_bytes {
                None => std::fs::remove_file(&src).unwrap(),
                Some(bytes) => write_executable(&src, bytes),
            }
            assert_eq!(
                deliver_session_cli(Some(&src), &identity),
                SessionCliDelivery::Delivered
            );
            assert_eq!(std::fs::read(&dest).unwrap(), native_image());
        }
    }

    #[test]
    fn delivery_leaves_no_staging_file_behind() {
        let (_tmp, src, identity) = fixture(&native_image());
        assert_eq!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::Delivered
        );
        let names: Vec<String> = std::fs::read_dir(&identity)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![SESSION_CLI_BIN.to_string()]);
    }

    #[test]
    fn an_obstruction_at_the_cli_path_fails_without_a_partial_copy() {
        // A directory where the CLI goes cannot be replaced by the rename.
        let (_tmp, src, identity) = fixture(&native_image());
        let dest = identity.join(SESSION_CLI_BIN);
        std::fs::create_dir(&dest).unwrap();
        assert!(matches!(
            deliver_session_cli(Some(&src), &identity),
            SessionCliDelivery::Failed(ref d) if d.starts_with("rename ")
        ));
        assert!(dest.is_dir(), "the obstruction is reported, not destroyed");
        assert_eq!(
            std::fs::read_dir(&identity).unwrap().count(),
            1,
            "no staging file is left behind"
        );
    }

    #[test]
    fn only_a_missing_or_definitely_unrunnable_cli_needs_delivery() {
        assert!(!session_cli_needs_delivery(&Ok(64)));
        assert!(
            !session_cli_needs_delivery(&Err(NotExecutable::Unreadable(
                "sharing violation".into()
            ))),
            "an I/O error is not a verdict: a working CLI must not be deleted on one"
        );
        for why in [
            NotExecutable::Missing,
            NotExecutable::NotAFile,
            NotExecutable::Empty,
            NotExecutable::WrongFormat {
                len: 17,
                expected: ExecutableFormat::host(),
            },
            NotExecutable::NoExecutePermission,
        ] {
            assert!(session_cli_needs_delivery(&Err(why.clone())), "{why:?}");
        }
        assert!(!is_definite_refusal(&NotExecutable::Missing));
        assert!(!is_definite_refusal(&NotExecutable::Unreadable("x".into())));
    }

    #[test]
    fn reconcile_leaves_a_runnable_cli_alone() {
        let (_tmp, _src, identity) = fixture(&native_image());
        write_executable(&identity.join(SESSION_CLI_BIN), &native_image());
        let t0 = std::time::Instant::now();
        assert_eq!(
            reconcile_session_cli_at(&identity, t0, |_| panic!(
                "a runnable CLI must not be re-delivered"
            )),
            None
        );
    }

    #[test]
    fn reconcile_delivers_a_cli_the_sealed_dir_lacks_then_goes_quiet() {
        // A dir sealed while its CLI could not be delivered (an I/O failure,
        // or no source yet): the fast path delivers it once a source is sound.
        let (_tmp, src, identity) = fixture(&native_image());
        let t0 = std::time::Instant::now();
        assert_eq!(
            reconcile_session_cli_at(&identity, t0, |d| deliver_session_cli(Some(&src), d)),
            Some(SessionCliDelivery::Delivered)
        );
        assert!(native_executable::check(
            &identity.join(SESSION_CLI_BIN),
            ExecutableFormat::host()
        )
        .is_ok());
        assert_eq!(
            reconcile_session_cli_at(&identity, t0 + SESSION_CLI_RETRY_INTERVAL * 2, |_| {
                panic!("delivered: nothing left to do")
            }),
            None
        );
    }

    #[test]
    fn reconcile_is_spaced_while_delivery_keeps_failing() {
        let (_tmp, src, identity) = fixture(&native_image());
        std::fs::remove_file(&src).unwrap();
        let deliver = |d: &Path| deliver_session_cli(Some(&src), d);
        let t0 = std::time::Instant::now();
        assert_eq!(
            reconcile_session_cli_at(&identity, t0, deliver),
            Some(SessionCliDelivery::SourceMissing)
        );
        assert_eq!(
            reconcile_session_cli_at(&identity, t0 + std::time::Duration::from_secs(1), deliver),
            None,
            "a second attempt inside the interval is skipped"
        );
        assert_eq!(
            reconcile_session_cli_at(&identity, t0 + SESSION_CLI_RETRY_INTERVAL, deliver),
            Some(SessionCliDelivery::SourceMissing)
        );
    }

    #[test]
    fn retry_spacing_is_per_dir() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let t0 = std::time::Instant::now();
        let t1 = t0 + std::time::Duration::from_secs(1);
        assert!(session_cli_retry_due(a.path(), t0));
        assert!(!session_cli_retry_due(a.path(), t1));
        assert!(
            session_cli_retry_due(b.path(), t1),
            "one dir's attempt must never defer another's"
        );
        assert!(session_cli_retry_due(
            a.path(),
            t0 + SESSION_CLI_RETRY_INTERVAL
        ));
    }

    /// End to end through the public entry point, and written WITHOUT any
    /// symbol this fix added, so the identical test compiles against the
    /// pre-fix code and fails there: a dir materialized once, then found
    /// holding a 0-byte `qontinui-pr`, must not keep serving it from the fast
    /// path.
    #[test]
    fn materialize_identity_repairs_a_stale_zero_byte_session_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = materialize_identity(tmp.path()).expect("first materialize");
        let cli = dir.join(SESSION_CLI_BIN);
        // Plant the defect's exact shape: a zero-length file with the execute
        // bit, the way the placeholder copy chain left it on PATH.
        std::fs::write(&cli, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let again = materialize_identity(tmp.path()).expect("fast-path materialize");
        assert_eq!(again, dir, "the fast path must serve the same dir");
        match std::fs::metadata(&cli) {
            Err(_) => {} // repaired to absent: the command is honestly not found
            Ok(md) => assert!(
                md.len() > 0,
                "the fast path kept publishing a 0-byte {SESSION_CLI_BIN} on PATH"
            ),
        }
    }

    #[test]
    fn a_failed_delivery_still_seals_the_dir_and_the_fast_path_retries() {
        let tmp = tempfile::tempdir().unwrap();
        // Make delivery fail: a DIRECTORY where the CLI goes cannot be replaced.
        let dir = identity_dir(tmp.path());
        std::fs::create_dir_all(dir.join(SESSION_CLI_BIN)).unwrap();
        let src_dir = tmp.path().join("runner-exe-dir");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join(SESSION_CLI_BIN);
        write_executable(&src, &native_image());

        // Deterministically the `Failed` arm, whatever sits beside the test
        // exe: with a SOUND source the obstruction makes the final rename fail
        // (the slow path below usually reaches `SourceMissing` instead, since
        // the test exe normally has no CLI beside it).
        let failed = deliver_session_cli(Some(&src), &dir);
        assert!(
            matches!(&failed, SessionCliDelivery::Failed(why) if why.starts_with("rename ")),
            "a directory at the CLI's path must make delivery fail, got {failed:?}"
        );
        assert!(
            dir.join(SESSION_CLI_BIN).is_dir(),
            "the obstruction is untouched"
        );

        let got = materialize_identity(tmp.path()).expect("the terminal still gets its dir");
        assert_eq!(got, dir);
        for tool in IDENTITY_TOOLS {
            assert!(dir.join(tool).is_file(), "{tool} shim still written");
        }
        assert!(
            dir.join(IDENTITY_MARKER).exists(),
            "the CLI must not gate the marker: an unsealed dir makes every spawn \
             pay the full rewrite"
        );
        assert_eq!(
            identity_dir_if_materialized(tmp.path()),
            Some(dir.clone()),
            "the config report must agree with what the spawn seam prepends"
        );

        // The obstruction clears; the fast path's reconcile delivers.
        std::fs::remove_dir(dir.join(SESSION_CLI_BIN)).unwrap();
        assert_eq!(
            reconcile_session_cli_at(&dir, std::time::Instant::now(), |d| {
                deliver_session_cli(Some(&src), d)
            }),
            Some(SessionCliDelivery::Delivered)
        );
        assert_eq!(
            std::fs::read(dir.join(SESSION_CLI_BIN)).unwrap(),
            native_image()
        );
    }

    /// The staging-file name the sweep parses is exactly the one delivery
    /// writes, and nothing else parses as one.
    #[test]
    fn session_cli_stage_names_round_trip_and_nothing_else_parses() {
        assert_eq!(
            session_cli_stage_parts(&session_cli_stage_name(4242, 1_790_000_000, 7)),
            Some((4242, 1_790_000_000))
        );
        for not_a_stage in [
            SESSION_CLI_BIN.to_string(),
            IDENTITY_MARKER.to_string(),
            "claude".to_string(),
            format!("{SESSION_CLI_BIN}.12.5.3.tmp"),
            format!(".{SESSION_CLI_BIN}.12.3.tmp"),
            format!(".{SESSION_CLI_BIN}.abc.5.3.tmp"),
            format!(".{SESSION_CLI_BIN}.12.x.3.tmp"),
            format!(".{SESSION_CLI_BIN}.12.5.3.4.tmp"),
            format!(".{SESSION_CLI_BIN}.12.5.3.tmp.bak"),
        ] {
            assert_eq!(session_cli_stage_parts(&not_a_stage), None, "{not_a_stage}");
        }
    }

    /// Backdate `path`'s mtime by `secs`.
    fn age(path: &Path, secs: u64) {
        let when = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    /// A stage another process abandoned (a crash between the link-or-copy
    /// and the rename) is removed. A FRESH stage of another process may be a
    /// live runner's delivery in flight and stays, as do this process's own
    /// stages, the published CLI and every other file.
    ///
    /// The in-flight stage is made the way delivery makes one — a hard link
    /// to (or copy of) a source whose mtime is days old — because that is
    /// what made an mtime-based age reap live deliveries: the stage inherits
    /// the source's mtime.
    #[test]
    fn stale_stages_of_other_processes_are_removed_and_ours_are_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("identity");
        std::fs::create_dir_all(&dir).unwrap();
        let dir = dir.as_path();
        let now = unix_now_secs();
        let old_secs = SESSION_CLI_STAGE_ABANDONED_AFTER.as_secs() + 60;
        let own = std::process::id();

        let old_source = tmp.path().join("old-source");
        write_executable(&old_source, &native_image());
        age(&old_source, 3 * 24 * 3600);

        let abandoned = dir.join(session_cli_stage_name(
            own.wrapping_add(1),
            now - old_secs,
            0,
        ));
        let in_flight = dir.join(session_cli_stage_name(own.wrapping_add(2), now, 0));
        let ours = dir.join(session_cli_stage_name(own, now - old_secs, 0));
        let cli = dir.join(SESSION_CLI_BIN);
        let unrelated = dir.join("claude");
        for f in [&abandoned, &ours, &cli, &unrelated] {
            write_executable(f, &native_image());
        }
        if std::fs::hard_link(&old_source, &in_flight).is_err() {
            std::fs::copy(&old_source, &in_flight).unwrap();
        }
        let in_flight_age = std::fs::metadata(&in_flight)
            .unwrap()
            .modified()
            .unwrap()
            .elapsed()
            .unwrap();
        assert!(
            in_flight_age >= SESSION_CLI_STAGE_ABANDONED_AFTER,
            "fixture: a fresh stage of an old source must read OLD by mtime"
        );

        remove_stale_session_cli_stages(dir, own, now);

        assert!(
            !abandoned.exists(),
            "a dead delivery's stage must be reaped"
        );
        assert!(
            in_flight.exists(),
            "a fresh stage may be another live runner's delivery in flight"
        );
        assert!(ours.exists(), "a stage this process may be using stays");
        assert!(cli.exists(), "the published CLI is never touched");
        assert!(unrelated.exists(), "nothing that is not a stage is touched");
    }

    /// The slow path reaps a crashed delivery's stage before delivering.
    #[test]
    fn the_slow_path_reaps_a_crashed_deliverys_stage() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = identity_dir(tmp.path());
        std::fs::create_dir_all(&dir).unwrap();
        let foreign = dir.join(session_cli_stage_name(
            std::process::id().wrapping_add(1),
            unix_now_secs() - (SESSION_CLI_STAGE_ABANDONED_AFTER.as_secs() + 60),
            9,
        ));
        std::fs::write(&foreign, native_image()).unwrap();

        materialize_identity(tmp.path()).expect("the terminal still gets its dir");

        assert!(
            !foreign.exists(),
            "the slow path must reap a stage a crashed delivery left behind"
        );
    }
}

/// The capability manifest's `session_cli` row (plan
/// `2026-09-27-qontinui-pr-zero-byte-sidecar-placeholder-published-as-session-cli`,
/// Phase 1d). Every test passes its own tempdir as the exe dir, so none reads
/// the real `qontinui-pr` beside the test executable.
#[cfg(test)]
mod session_cli_manifest_tests {
    use super::session_cli_tests::{native_image, write_executable};
    use super::*;

    /// A fake cargo PROFILE dir (what `<target>/debug` always holds) under
    /// `root`, returned.
    fn cargo_profile_dir(root: &Path) -> PathBuf {
        let profile = root.join("target").join("debug");
        std::fs::create_dir_all(profile.join("deps")).unwrap();
        std::fs::create_dir_all(profile.join(".fingerprint")).unwrap();
        profile
    }

    /// An installer-shaped app dir under `root`: no cargo markers anywhere.
    fn installed_app_dir(root: &Path) -> PathBuf {
        let app = root.join("Qontinui Runner");
        std::fs::create_dir_all(&app).unwrap();
        app
    }

    /// (a) A runnable CLI beside an exe in a cargo profile dir: the dev
    /// build's rung, with the source as the resolved path and nothing rejected.
    #[test]
    fn session_cli_beside_a_cargo_profile_dir_exe_reads_exe_relative_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        let cli = profile.join(SESSION_CLI_BIN);
        write_executable(&cli, &native_image());

        let obs = session_cli_row(None, Some(&profile), false);
        assert_eq!(obs.rung, Rung::ExeRelativeCheckout);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*cli.display().to_string())
        );
        assert_eq!(obs.rejected, None);
        let detail = obs.detail.expect("detail");
        assert!(detail.contains("runnable: 64 bytes"), "{detail}");
        assert!(detail.contains("cargo target dir"), "{detail}");
    }

    /// (a, temp runner) The supervisor copies a temp runner's exe into
    /// `<profile>/runners/<pool>/`, a dir with no `deps/` of its own. It is
    /// still a dev build, found by walking up to the profile dir.
    #[test]
    fn session_cli_beside_a_temp_runner_copy_under_a_profile_dir_reads_exe_relative_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        let pool = profile.join("runners").join("temp-9877");
        std::fs::create_dir_all(&pool).unwrap();
        write_executable(&pool.join(SESSION_CLI_BIN), &native_image());

        let obs = session_cli_row(None, Some(&pool), false);
        assert_eq!(obs.rung, Rung::ExeRelativeCheckout);
        assert!(obs
            .detail
            .as_deref()
            .is_some_and(|d| d.contains(&*profile.display().to_string())));
    }

    /// (b) The same CLI beside an exe in an installed app dir: the installer's
    /// `bundle.externalBin` sidecar, i.e. `bundle_resource`.
    #[test]
    fn session_cli_beside_an_installed_exe_reads_bundle_resource() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        let cli = app.join(SESSION_CLI_BIN);
        write_executable(&cli, &native_image());

        let obs = session_cli_row(None, Some(&app), false);
        assert_eq!(obs.rung, Rung::BundleResource);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*cli.display().to_string())
        );
        assert_eq!(obs.rejected, None);
        assert!(obs
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("externalBin")));
    }

    /// (b, markers) A `deps` folder alone does not make an app dir a cargo
    /// profile dir: both cargo markers are required.
    #[test]
    fn session_cli_needs_both_cargo_markers_to_read_as_a_dev_build() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        std::fs::create_dir_all(app.join("deps")).unwrap();
        write_executable(&app.join(SESSION_CLI_BIN), &native_image());
        assert_eq!(
            session_cli_row(None, Some(&app), false).rung,
            Rung::BundleResource
        );
    }

    /// (c) THE DEFECT: a 0-byte `qontinui-pr` beside the exe is REFUSED —
    /// `unresolved`, with `rejected` naming the path and the Empty reason.
    #[test]
    fn session_cli_zero_byte_file_is_refused_as_unresolved_naming_empty() {
        for exe_dir_of in [cargo_profile_dir, installed_app_dir] {
            let tmp = tempfile::tempdir().unwrap();
            let exe_dir = exe_dir_of(tmp.path());
            let cli = exe_dir.join(SESSION_CLI_BIN);
            write_executable(&cli, b"");

            let obs = session_cli_row(None, Some(&exe_dir), false);
            assert_eq!(obs.rung, Rung::Unresolved);
            assert_eq!(
                obs.rejected.as_deref(),
                Some(&*format!("{}: {}", cli.display(), NotExecutable::Empty)),
                "the refused file must be named WITH its reason"
            );
            assert!(obs.rejected.unwrap().contains("zero-length"));
            assert_eq!(obs.resolved_path, None, "nothing answered");
            assert!(obs.note.is_some_and(|n| n.contains("REFUSED")));
        }
    }

    /// (d) Absent: `unresolved` with NOTHING rejected — an absent CLI is the
    /// honest command-not-found state, not a refusal.
    #[test]
    fn session_cli_absent_reads_unresolved_with_nothing_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());

        let obs = session_cli_row(None, Some(&profile), false);
        assert_eq!(obs.rung, Rung::Unresolved);
        assert_eq!(obs.rejected, None);
        assert_eq!(obs.resolved_path, None);
        let note = obs.note.expect("an absent CLI says why and what to do");
        assert!(note.contains("command-not-found"), "{note}");
        assert!(note.contains("cargo build --bin qontinui-pr"), "{note}");
    }

    /// The probe is read-only: it neither creates the CLI nor touches the dir.
    #[test]
    fn session_cli_probe_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        let _ = session_cli_row(None, Some(&app), false);
        assert_eq!(std::fs::read_dir(&app).unwrap().count(), 0);
    }

    /// The delivery RECORDING maps the three source verdicts exactly as the
    /// probe does, and states the two delivery-stage failures only a recording
    /// can see.
    #[test]
    fn session_cli_delivery_recording_states_what_delivery_did() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        let identity = tmp.path().join("identity");
        std::fs::create_dir_all(&identity).unwrap();
        let src = profile.join(SESSION_CLI_BIN);
        write_executable(&src, &native_image());

        // Delivered: the placement's rung, and the published copy on PATH.
        let outcome = deliver_session_cli(Some(&src), &identity);
        assert_eq!(outcome, SessionCliDelivery::Delivered);
        let obs = session_cli_delivery_observation(Some(&profile), &identity, &outcome, false);
        assert_eq!(obs.rung, Rung::ExeRelativeCheckout);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*identity.join(SESSION_CLI_BIN).display().to_string())
        );
        assert!(obs
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("published on PATH: runnable, 64 bytes")));

        // Delivered, but the published copy went bad before it was re-read:
        // the row blames THAT file, not the sound source.
        std::fs::remove_file(identity.join(SESSION_CLI_BIN)).unwrap();
        write_executable(&identity.join(SESSION_CLI_BIN), b"");
        let stale = session_cli_delivery_observation(Some(&profile), &identity, &outcome, false);
        assert_eq!(stale.rung, Rung::Unresolved);
        assert!(stale.rejected.is_some_and(|r| r
            .contains(&*identity.join(SESSION_CLI_BIN).display().to_string())
            && r.contains("zero-length")));

        // Source verdicts: identical to the probe's mapping.
        let refused = session_cli_delivery_observation(
            Some(&profile),
            &identity,
            &SessionCliDelivery::SourceRefused(NotExecutable::Empty),
            false,
        );
        assert_eq!(refused.rung, Rung::Unresolved);
        assert!(refused.rejected.is_some_and(|r| r.contains("zero-length")));
        let missing = session_cli_delivery_observation(
            Some(&profile),
            &identity,
            &SessionCliDelivery::SourceMissing,
            false,
        );
        assert_eq!(missing.rung, Rung::Unresolved);
        assert_eq!(missing.rejected, None);

        // Delivery-stage failures: the STAGED copy is named, not the sound
        // source, and a failure says it is retried rather than final.
        let dest_refused = session_cli_delivery_observation(
            Some(&profile),
            &identity,
            &SessionCliDelivery::DestRefused(NotExecutable::Empty),
            false,
        );
        assert_eq!(dest_refused.rung, Rung::Unresolved);
        let rejected = dest_refused.rejected.expect("the staged copy is named");
        assert!(rejected.starts_with("copy of "), "{rejected}");
        assert!(
            rejected.contains(&*format!("staged into {}", identity.display())),
            "{rejected}"
        );
        assert!(rejected.contains("zero-length"), "{rejected}");
        assert!(dest_refused.note.is_some_and(|n| n.contains("discarded")));
        let failed = session_cli_delivery_observation(
            Some(&profile),
            &identity,
            &SessionCliDelivery::Failed("copy: disk full".into()),
            false,
        );
        assert_eq!(failed.rung, Rung::Unresolved);
        assert_eq!(failed.rejected, None, "an I/O error is not a refusal");
        assert!(failed.note.is_some_and(|n| n.contains("copy: disk full")
            && n.contains("retries")
            && !n.contains("unsealed")));

        // No exe dir at all: nothing to deliver from — a machine finding.
        let no_exe = session_cli_delivery_observation(
            None,
            &identity,
            &SessionCliDelivery::SourceMissing,
            false,
        );
        assert_eq!(no_exe.rung, Rung::Unresolved);
    }

    /// A SEALED identity dir under `root` holding `bytes` as the published
    /// copy of the CLI (or no copy at all), returned.
    fn published_dir(root: &Path, bytes: Option<&[u8]>) -> PathBuf {
        let dir = root.join("identity");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(IDENTITY_MARKER), b"tag").unwrap();
        if let Some(bytes) = bytes {
            write_executable(&dir.join(SESSION_CLI_BIN), bytes);
        }
        dir
    }

    /// (N1) Once an identity dir exists the row is decided by the copy a
    /// terminal RUNS: a runnable published copy is kept when the source later
    /// turns into a 0-byte placeholder, so terminals still have a working CLI
    /// and the row is resolved — with the refused source named alongside.
    #[test]
    fn session_cli_row_is_decided_by_the_published_copy_a_terminal_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        let src = app.join(SESSION_CLI_BIN);
        write_executable(&src, b"");
        let dir = published_dir(tmp.path(), Some(&native_image()));

        let obs = session_cli_row(Some(&dir), Some(&app), false);
        assert_eq!(obs.rung, Rung::BundleResource);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*dir.join(SESSION_CLI_BIN).display().to_string()),
            "the row names the file a terminal runs, not the source"
        );
        let rejected = obs.rejected.expect("the refused source is named");
        assert!(rejected.contains(&*src.display().to_string()), "{rejected}");
        assert!(rejected.contains("zero-length"), "{rejected}");
        assert!(obs.note.is_some_and(|n| n.contains("KEPT")));
    }

    /// (N1) A sealed dir with NO published copy while the source is runnable:
    /// no terminal has `qontinui-pr` right now, so the row is unresolved — and
    /// says a later spawn re-delivers it.
    #[test]
    fn session_cli_row_with_no_published_copy_is_unresolved_until_redelivery() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        write_executable(&profile.join(SESSION_CLI_BIN), &native_image());
        let dir = published_dir(tmp.path(), None);

        let obs = session_cli_row(Some(&dir), Some(&profile), false);
        assert_eq!(obs.rung, Rung::Unresolved);
        assert_eq!(obs.rejected, None, "nothing was refused");
        assert_eq!(obs.resolved_path, None, "nothing on PATH answers");
        let note = obs.note.expect("the gap is explained");
        assert!(note.contains("re-deliver"), "{note}");
        assert!(
            note.contains(&*format!("{}s", SESSION_CLI_RETRY_INTERVAL.as_secs())),
            "{note}"
        );
    }

    /// (N1) An unrunnable published copy is named, whatever the source is.
    #[test]
    fn session_cli_row_names_an_unrunnable_published_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        write_executable(&profile.join(SESSION_CLI_BIN), &native_image());
        let dir = published_dir(tmp.path(), Some(b""));

        let obs = session_cli_row(Some(&dir), Some(&profile), false);
        assert_eq!(obs.rung, Rung::Unresolved);
        let rejected = obs.rejected.expect("the copy on PATH is named");
        assert!(
            rejected.contains(&*dir.join(SESSION_CLI_BIN).display().to_string()),
            "{rejected}"
        );
        assert!(rejected.contains("zero-length"), "{rejected}");
    }

    /// (N1) No identity dir yet: nothing is on any terminal's PATH from this
    /// build, so the row is the SOURCE — what the next spawn would deliver.
    #[test]
    fn session_cli_row_without_an_identity_dir_probes_the_source() {
        let tmp = tempfile::tempdir().unwrap();
        let profile = cargo_profile_dir(tmp.path());
        let src = profile.join(SESSION_CLI_BIN);
        write_executable(&src, &native_image());

        let obs = session_cli_row(None, Some(&profile), false);
        assert_eq!(obs.rung, Rung::ExeRelativeCheckout);
        assert_eq!(
            obs.resolved_path.as_deref(),
            Some(&*src.display().to_string())
        );
        assert!(obs
            .detail
            .is_some_and(|d| d.contains("the next terminal spawn")));
    }

    /// (N2) A DEBUG build is a dev build even when it runs outside any cargo
    /// target dir (a supervisor-deployed or last-known-good copy on a box
    /// where cargo never wrote the default target dir). Installers ship
    /// release builds, so only a release build reads as an installed one.
    #[test]
    fn session_cli_in_a_debug_build_outside_a_target_dir_reads_exe_relative_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let app = installed_app_dir(tmp.path());
        let src = app.join(SESSION_CLI_BIN);
        write_executable(&src, &native_image());

        let debug = session_cli_row(None, Some(&app), true);
        assert_eq!(debug.rung, Rung::ExeRelativeCheckout);
        assert!(debug.detail.is_some_and(|d| d.contains("debug build")));
        assert_eq!(
            session_cli_row(None, Some(&app), false).rung,
            Rung::BundleResource,
            "a release build there is an installed one"
        );

        // Absent in a debug build: the dev remedy, never the installer one.
        std::fs::remove_file(&src).unwrap();
        let note = session_cli_row(None, Some(&app), true)
            .note
            .expect("an absent CLI says what to do");
        assert!(note.contains("cargo build --bin qontinui-pr"), "{note}");
        assert!(!note.contains("externalBin"), "{note}");
    }
}
