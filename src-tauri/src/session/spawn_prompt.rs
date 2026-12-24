//! The spawn-time SYSTEM-PROMPT carrier — how the runner's briefing and the
//! tenant's policy body reach a `claude` process at launch (plan
//! `2026-09-15-runner-policy-injection-off-sessionstart-hook-channel`, Phase 1
//! and its "Carrier correction").
//!
//! ## Why this exists
//!
//! Until this module the `policy/session-protocol` body (~11 KB) rode the
//! `SessionStart` hook's `additionalContext` on every start, resume and
//! compact ([`crate::mcp::policy_context`]). That hook-output batch is the
//! boundary a phantom auto-submitted `is` turn was localized to, and the policy
//! render was the single largest thing crossing it. The body now rides the
//! system prompt instead, which Claude Code applies at process start with no
//! session action — the same STRUCTURAL, unconditional delivery the
//! 2026-08-08 plan fought for, on a different wire.
//!
//! ## ONE composed file, never two flags
//!
//! Claude Code refuses `--append-system-prompt` and
//! `--append-system-prompt-file` together (`Error: Cannot use both …`, verified
//! against the Claude Code CLI in use when this landed), and every seam that delivers the hook already passes the
//! briefing inline. So a spawn composes ONE file — the
//! [`crate::terminal::runner_context`] briefing, a blank line, then the policy
//! body — and passes it via `--append-system-prompt-file` INSTEAD of the inline
//! flag ([`SystemPromptCarrier`]). A file keeps the ~11 KB off argv (the
//! `CreateProcessW` 32767-char ceiling) and off the env block (~32 KB), and
//! `runner_context()` itself is untouched, so its "never policy content"
//! contract and the `QONTINUI_RUNNER_CONTEXT` env var `/whereami` reads both
//! hold.
//!
//! Claude Code also treats a missing file as a FATAL start (`Append system
//! prompt file not found`). Every fall-back here therefore degrades to the
//! inline briefing — the pre-plan behaviour — and never to a flag naming a file
//! that might not exist.
//!
//! ## Where the body comes from: an on-disk per-tenant cache
//!
//! Spawn seams must not touch coord. The body is read from
//! `policy_body.<tenant-id>.md` in [`claude_hook::session_restore_dir`], which
//! the policy-context ROUTE writes atomically after each successful fetch
//! ([`write_policy_body_cache`]). A background poller was rejected: coord
//! inserts a `coord.session_policy_reads` row for EVERY agent-door read, so a
//! 45 s refresher would flood the compliance table with session-less rows. The
//! cache is on disk, so sessions restored right after a runner restart still get
//! the body at spawn.
//!
//! The directory is machine-global and shared by every runner instance, and a
//! prompt must never cross tenants — hence the tenant id in the file NAME
//! (the rule [`claude_hook::session_restore_dir`]'s own docs set for anything
//! whose content varies per process). No resolvable tenant ⇒ no cache is
//! written or read, and the spawn falls back to the inline briefing; there is
//! deliberately no unscoped fallback name.
//!
//! WHICH tenant's file a spawn reads is the SESSION's tenant, resolved by the
//! spawning seam and passed in — never the device default's by implication.
//! The route writes the file of the tenant whose credential actually fetched
//! the body, which is the session's own (plan
//! `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`).
//!
//! ## The delivered-SHA marker (the honesty half)
//!
//! A spawn that used the file carrier exports [`POLICY_DELIVERED_SHA_ENV`] on
//! the `claude` process: [`policy_body_sha`] of the exact body bytes it
//! composed. The bundled policy hook forwards it, and the route sends only a
//! short confirmation when it equals the hash of the body it JUST fetched;
//! anything else — no marker, a stale spawn-time copy, a cold cache — gets the
//! full body as before. File existence is never evidence: a session launched
//! before the cache existed has no marker, whatever is on disk now.
//!
//! The marker travels with [`POLICY_DELIVERED_FILE_ENV`], the composed file's
//! path, so the identity shims and shell wrappers can keep it ONLY for a
//! `claude` whose argv passes exactly that file. A nested `claude` inheriting
//! both — bare, inline, or with an `--append-system-prompt-file` of its own —
//! loses both.
//!
//! ## Spawn-file lifetime
//!
//! Composed files live in [`SPAWN_PROMPTS_DIR`], named by the hash of their
//! content, so identical spawns share one file and a busy runner writes each
//! distinct prompt once. They are pruned by AGE only (older than
//! [`SPAWN_PROMPT_MAX_AGE`]), never by a liveness guess; reusing a file
//! refreshes its mtime. A pruned file costs an interactive pane nothing worse
//! than the inline fall-back: the shell wrapper checks existence before
//! choosing the file flag.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest, Sha256};

use crate::session::{claude_hook, one_file_read_rule};

/// Claude Code's inline system-prompt flag — the carrier every seam used
/// before this module.
pub const APPEND_SYSTEM_PROMPT_FLAG: &str = "--append-system-prompt";

/// Claude Code's file system-prompt flag. Mutually exclusive with
/// [`APPEND_SYSTEM_PROMPT_FLAG`]; a missing path is a fatal start.
pub const APPEND_SYSTEM_PROMPT_FILE_FLAG: &str = "--append-system-prompt-file";

/// Env var carrying the absolute path of an interactive pane's composed
/// spawn-prompt file. The `resources/shell-integration.{bash,zsh,ps1}`
/// wrappers pass it via [`APPEND_SYSTEM_PROMPT_FILE_FLAG`] when the file
/// exists, and fall back to the inline `QONTINUI_RUNNER_CONTEXT` otherwise.
pub const RUNNER_CONTEXT_FILE_ENV: &str = "QONTINUI_RUNNER_CONTEXT_FILE";

/// Env var carrying [`policy_body_sha`] of the policy body a `claude` process
/// received in its system prompt. Set ONLY on a child that was actually given
/// the file carrier; the shell wrappers and identity shims blank it for any
/// child that was not. Forwarded by `claude_policy_hook.sh` to the
/// policy-context route, which trusts it only when it equals the hash of the
/// body it just fetched.
pub const POLICY_DELIVERED_SHA_ENV: &str = "QONTINUI_POLICY_DELIVERED_SHA";

/// Env var carrying the absolute path of the composed file whose policy body
/// [`POLICY_DELIVERED_SHA_ENV`] names. Set and blanked together with the SHA.
/// The identity shims and shell wrappers keep the pair for a `claude` only when
/// its `--append-system-prompt-file` argument (`--flag path` or `--flag=path`)
/// equals this path; any other launch drops both, so a nested `claude` with a
/// prompt file of its own is never vouched for.
pub const POLICY_DELIVERED_FILE_ENV: &str = "QONTINUI_POLICY_DELIVERED_FILE";

/// Subdirectory of [`claude_hook::session_restore_dir`] holding the composed
/// per-spawn files.
pub const SPAWN_PROMPTS_DIR: &str = "spawn-prompts";

/// A composed spawn file older than this is pruned. Age, not liveness: a pane
/// open longer than this merely falls back to the inline briefing.
pub const SPAWN_PROMPT_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Minimum spacing between prune passes, so a burst of spawns costs one
/// directory walk rather than one each.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// File-name prefix of the per-tenant policy body cache.
const POLICY_BODY_PREFIX: &str = "policy_body.";

/// When this process last pruned [`SPAWN_PROMPTS_DIR`].
static LAST_PRUNE: Mutex<Option<Instant>> = Mutex::new(None);

// ===========================================================================
// Hash (the ONE definition the spawn side and the route share)
// ===========================================================================

/// Lower-case hex SHA-256 of the policy body bytes.
///
/// The single hash definition behind [`POLICY_DELIVERED_SHA_ENV`]: the spawn
/// side hashes the bytes it composed, the route hashes
/// [`crate::mcp::policy_context::render_policy_body`] of what it fetched, and
/// the two are the same function over the same bytes by construction.
pub fn policy_body_sha(body: &str) -> String {
    hex::encode(Sha256::digest(body.as_bytes()))
}

// ===========================================================================
// Per-tenant policy body cache
// ===========================================================================

/// The cache path for `tenant` under `base_dir`
/// (`policy_body.<tenant-id>.md`). THE one definition of that name.
pub fn policy_body_cache_path(base_dir: &Path, tenant: &uuid::Uuid) -> PathBuf {
    base_dir.join(format!("{POLICY_BODY_PREFIX}{tenant}.md"))
}

/// Write `bytes` to `path` by temp-file + rename, so a concurrent reader sees
/// either the old file or the new one and never a torn one, and `fsync` the
/// data before the rename — for a file that is REPLACED in place (the
/// per-tenant cache), where a crash must not leave a renamed-but-empty file.
///
/// The temp file sits in the SAME directory (a rename across volumes is not
/// atomic) and carries the pid plus a random suffix, so two runner instances
/// sharing the machine-global dir never write through the same temp name.
/// `std::fs::rename` replaces an existing destination on Windows as well.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_with(path, bytes, true)
}

/// [`write_atomic`] with the `fsync` optional. Content-addressed, write-once
/// spawn files skip it: a torn file after a crash is simply re-written by the
/// next spawn that finds it wrong-sized, and a sync per spawn is pure cost.
fn write_atomic_with(path: &Path, bytes: &[u8], sync: bool) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent dir")
    })?;
    std::fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        if sync {
            f.sync_all()?;
        }
        Ok(())
    })();
    if let Err(e) = written.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Persist the rendered policy body for `tenant`, atomically.
///
/// Skips the write when the file already holds exactly these bytes — the
/// common case, since the route fires on every session start and the body
/// changes only when coord versions it. Returns the cache path.
pub fn write_policy_body_cache(
    base_dir: &Path,
    tenant: &uuid::Uuid,
    body: &str,
) -> std::io::Result<PathBuf> {
    let path = policy_body_cache_path(base_dir, tenant);
    if std::fs::read(&path).is_ok_and(|existing| existing == body.as_bytes()) {
        return Ok(path);
    }
    write_atomic(&path, body.as_bytes())?;
    Ok(path)
}

/// Read the cached policy body for `tenant`. `None` when absent, unreadable,
/// or empty — an empty body is not a policy.
pub fn read_policy_body_cache(base_dir: &Path, tenant: &uuid::Uuid) -> Option<String> {
    std::fs::read_to_string(policy_body_cache_path(base_dir, tenant))
        .ok()
        .filter(|s| !s.trim().is_empty())
}

// ===========================================================================
// Composer + pruning
// ===========================================================================

/// Compose one spawn file in `base_dir/`[`SPAWN_PROMPTS_DIR`]: `briefing`, a
/// blank line, then `body` — or `body` alone when there is no briefing (the
/// account-migration `--resume` respawn passes none).
///
/// The file is CONTENT-ADDRESSED — `spawn-<first 16 hex of sha256(content)>.md`
/// ([`spawn_prompt_file_name`]) — so the name can never point at different
/// bytes: a later spawn cannot rewrite the prompt an earlier pane is about to
/// read, and identical spawns (every pane of one briefing and one policy
/// version) share one file. An existing file holding exactly these bytes is
/// reused and its mtime refreshed, so the age prune never removes a file a
/// spawn just handed out; otherwise it is written by temp + rename, without
/// `fsync`.
/// Opportunistically prunes old files ([`maybe_prune`]).
pub fn compose_spawn_prompt_in(
    base_dir: &Path,
    briefing: Option<&str>,
    body: &str,
) -> std::io::Result<PathBuf> {
    let dir = base_dir.join(SPAWN_PROMPTS_DIR);
    maybe_prune(&dir);
    let mut content = String::with_capacity(briefing.map_or(0, str::len) + body.len() + 2);
    if let Some(b) = briefing.filter(|b| !b.trim().is_empty()) {
        content.push_str(b.trim_end());
        content.push_str("\n\n");
    }
    content.push_str(body);
    let path = dir.join(spawn_prompt_file_name(&content));
    if !reuse_spawn_prompt(&path, content.as_bytes()) {
        write_atomic_with(&path, content.as_bytes(), false)?;
    }
    Ok(path)
}

/// The content-addressed file name for a composed spawn prompt.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub fn spawn_prompt_file_name(content: &str) -> String {
    let digest = hex::encode(Sha256::digest(content.as_bytes()));
    format!("spawn-{}.md", &digest[..16])
}

/// Reuse an already-composed file: `true` when `path` is a regular file whose
/// bytes EQUAL `expected` and its mtime was refreshed to now. Anything else — no
/// file, a torn or tampered one (same length, different bytes included), an
/// mtime that cannot be set — is `false`, and the caller rewrites it. The name
/// is only a hash prefix of what SHOULD be inside; the bytes are what `claude`
/// reads and what the delivered-SHA marker vouches for. Refreshing the mtime is
/// what keeps the age prune from deleting a file between this spawn handing out
/// its path and `claude` reading it.
fn reuse_spawn_prompt(path: &Path, expected: &[u8]) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != expected.len() as u64 {
        return false;
    }
    if !std::fs::read(path).is_ok_and(|existing| existing == expected) {
        return false;
    }
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.set_modified(SystemTime::now()))
        .is_ok()
}

/// Prune at most once per [`PRUNE_INTERVAL`] per process.
fn maybe_prune(dir: &Path) {
    let due = match LAST_PRUNE.lock() {
        Ok(mut last) => {
            let due = last.is_none_or(|t| t.elapsed() >= PRUNE_INTERVAL);
            if due {
                *last = Some(Instant::now());
            }
            due
        }
        Err(_) => false,
    };
    if due {
        let removed = prune_spawn_prompts_in(dir, SPAWN_PROMPT_MAX_AGE, SystemTime::now());
        if removed > 0 {
            tracing::debug!(removed, dir = %dir.display(), "spawn-prompt: pruned aged composed files");
        }
    }
}

/// Delete regular files in `dir` whose mtime is older than `max_age` as of
/// `now` — a file touched within `max_age` is never removed, which is what the
/// reuse path's mtime refresh and the shell wrappers' pre-exec `touch` rely on
/// to keep a live pane's file alive. Returns how many were removed. Every error is swallowed: pruning is
/// housekeeping, and a file it cannot judge is left alone. `now` is a
/// parameter so the age arithmetic is testable without sleeping.
pub fn prune_spawn_prompts_in(dir: &Path, max_age: Duration, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let aged = now.duration_since(modified).is_ok_and(|age| age > max_age);
        if aged && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

// ===========================================================================
// The carrier
// ===========================================================================

/// How a spawn delivers its system prompt. Exactly one flag, never both —
/// Claude Code refuses the pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemPromptCarrier {
    /// Today's `--append-system-prompt <text>`: the briefing alone, no policy
    /// body, no marker. The fall-back whenever a composed file is unavailable.
    Inline(String),
    /// `--append-system-prompt-file <path>`: a composed file whose policy body
    /// hashes to `policy_sha`.
    File { path: PathBuf, policy_sha: String },
}

impl SystemPromptCarrier {
    /// The argv pair this carrier contributes.
    pub fn argv(&self) -> Vec<String> {
        match self {
            SystemPromptCarrier::Inline(text) => {
                vec![APPEND_SYSTEM_PROMPT_FLAG.to_string(), text.clone()]
            }
            SystemPromptCarrier::File { path, .. } => vec![
                APPEND_SYSTEM_PROMPT_FILE_FLAG.to_string(),
                path.to_string_lossy().into_owned(),
            ],
        }
    }

    /// The [`POLICY_DELIVERED_SHA_ENV`] value for the child — `Some` only for
    /// the file carrier, because only it delivered a policy body.
    pub fn policy_sha(&self) -> Option<&str> {
        match self {
            SystemPromptCarrier::Inline(_) => None,
            SystemPromptCarrier::File { policy_sha, .. } => Some(policy_sha),
        }
    }

    /// The marker pair for the child — `Some` only for the file carrier. The
    /// one constructor of [`PolicyDelivery`] a spawn seam uses, so the SHA and
    /// the path always name the same composed file the argv passes.
    pub fn policy_delivery(&self) -> Option<PolicyDelivery> {
        match self {
            SystemPromptCarrier::Inline(_) => None,
            SystemPromptCarrier::File { path, policy_sha } => Some(PolicyDelivery {
                sha: policy_sha.clone(),
                file: path.to_string_lossy().into_owned(),
            }),
        }
    }
}

/// Is `token` a REPLACEMENT system-prompt flag (`--system-prompt` or
/// `--system-prompt-file`, either spelling)?
pub fn is_replacement_prompt_flag(token: &str) -> bool {
    let name = token.split_once('=').map_or(token, |(name, _)| name);
    name == "--system-prompt" || name == "--system-prompt-file"
}

/// Does `argv` carry a replacement system-prompt flag ahead of its `--`
/// terminator?
///
/// THE one rule every path applies to the delivered-policy marker: whether
/// Claude Code still applies an `--append-system-prompt-file` beside a
/// replacement prompt is not behaviourally verified, so a child whose effective
/// argv carries one never receives the marker, and the policy hook serves the
/// full body. The direct-exec seams ([`delivery_unless_replacement`]), the
/// identity shims and the shell wrappers all implement it.
pub fn argv_carries_replacement_prompt(argv: &[String]) -> bool {
    argv.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| is_replacement_prompt_flag(a))
}

/// `delivery`, unless the spawn's final rendered `argv` carries a replacement
/// prompt (an operator launch template can add one) — see
/// [`argv_carries_replacement_prompt`].
pub fn delivery_unless_replacement(
    delivery: Option<PolicyDelivery>,
    argv: &[String],
) -> Option<PolicyDelivery> {
    delivery.filter(|_| !argv_carries_replacement_prompt(argv))
}

/// The delivered-policy marker for one `claude` child: [`POLICY_DELIVERED_SHA_ENV`]
/// and [`POLICY_DELIVERED_FILE_ENV`], always set (or blanked) together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDelivery {
    /// [`policy_body_sha`] of the body the composed file carries.
    pub sha: String,
    /// The composed file's path, exactly as the argv passes it.
    pub file: String,
}

/// The two marker env pairs for a direct-exec child: the delivery's values, or
/// BOTH blank when there is none — blank, never omitted, so a marker inherited
/// from the runner's own environment cannot vouch for a delivery this child
/// never received.
pub fn policy_delivery_env(delivery: Option<&PolicyDelivery>) -> [(String, String); 2] {
    [
        (
            POLICY_DELIVERED_SHA_ENV.to_string(),
            delivery.map(|d| d.sha.clone()).unwrap_or_default(),
        ),
        (
            POLICY_DELIVERED_FILE_ENV.to_string(),
            delivery.map(|d| d.file.clone()).unwrap_or_default(),
        ),
    ]
}

/// Resolve the carrier for a spawn from the live state: `policy_tenant`'s
/// cached body (via [`crate::mcp::policy_tenant::spawn_policy_body`], which
/// applies the injection flag) and the real [`claude_hook::session_restore_dir`].
///
/// `policy_tenant` is the tenant the SPAWNING SEAM resolved for this session
/// (plan `2026-11-13-runner-policy-injection-uses-the-device-default-tenant-not-the-sessions`
/// Design §6) — never the device default by implication: a direct-exec seam
/// passes [`crate::mcp::policy_tenant::new_session_policy_tenant`]'s answer, a
/// shell pane [`crate::mcp::policy_tenant::resolve_shell_pane_policy_tenant`]'s.
/// `None` composes no body, so the spawn keeps the inline briefing and the
/// SessionStart route delivers the full body or the UNKNOWN notice.
///
/// Local file I/O only — never a coord call. `None` means "no system-prompt
/// flag at all" (no briefing AND no body).
pub fn resolve_system_prompt_carrier(
    briefing: Option<String>,
    policy_tenant: Option<uuid::Uuid>,
) -> Option<SystemPromptCarrier> {
    let body = crate::mcp::policy_tenant::spawn_policy_body(policy_tenant);
    resolve_system_prompt_carrier_in(
        &claude_hook::session_restore_dir(),
        briefing,
        body.as_deref(),
    )
}

/// [`resolve_system_prompt_carrier`] over an explicit base dir and body — the
/// unit-test surface.
///
/// - body present ⇒ compose; a written file ⇒ [`SystemPromptCarrier::File`],
///   a write failure ⇒ the inline briefing (logged at `warn`);
/// - no body ⇒ the inline briefing;
/// - no briefing and no usable file ⇒ `None`.
pub fn resolve_system_prompt_carrier_in(
    base_dir: &Path,
    briefing: Option<String>,
    body: Option<&str>,
) -> Option<SystemPromptCarrier> {
    let briefing = briefing.filter(|b| !b.trim().is_empty());
    if let Some(body) = body.filter(|b| !b.trim().is_empty()) {
        match compose_spawn_prompt_in(base_dir, briefing.as_deref(), body) {
            Ok(path) => {
                return Some(SystemPromptCarrier::File {
                    path,
                    policy_sha: policy_body_sha(body),
                })
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    dir = %base_dir.join(SPAWN_PROMPTS_DIR).display(),
                    "spawn-prompt: composed file write failed — falling back to the inline \
                     briefing (the policy body arrives via the SessionStart hook instead)"
                );
            }
        }
    }
    briefing.map(SystemPromptCarrier::Inline)
}

/// The env a SHELL pane's child needs for `briefing`: `(name, Some(value))` to
/// set, `(name, None)` to remove.
///
/// The shell wrapper launches `claude` later, so the pane gets the composed
/// file's PATH (as [`RUNNER_CONTEXT_FILE_ENV`], the wrapper's input, and as
/// [`POLICY_DELIVERED_FILE_ENV`], the shims' match target) plus the SHA; with
/// no file all three are REMOVED, so a value inherited from the runner's own
/// environment can never vouch for a delivery that did not happen.
/// `QONTINUI_RUNNER_CONTEXT` is set by the caller as before — it is the
/// wrapper's fall-back and `/whereami`'s source.
///
/// `policy_tenant` is the pane session's tenant as
/// [`crate::mcp::policy_tenant::resolve_shell_pane_policy_tenant`] resolved it
/// from the nonce the identity seam just provisioned — see
/// [`resolve_system_prompt_carrier`].
pub fn shell_pane_prompt_env(
    briefing: &str,
    policy_tenant: Option<uuid::Uuid>,
) -> [(&'static str, Option<String>); 3] {
    shell_pane_prompt_env_from(resolve_system_prompt_carrier(
        Some(briefing.to_string()),
        policy_tenant,
    ))
}

/// [`shell_pane_prompt_env`] over an already-resolved carrier (pure).
fn shell_pane_prompt_env_from(
    carrier: Option<SystemPromptCarrier>,
) -> [(&'static str, Option<String>); 3] {
    match carrier
        .as_ref()
        .and_then(SystemPromptCarrier::policy_delivery)
    {
        Some(PolicyDelivery { sha, file }) => [
            (RUNNER_CONTEXT_FILE_ENV, Some(file.clone())),
            (POLICY_DELIVERED_SHA_ENV, Some(sha)),
            (POLICY_DELIVERED_FILE_ENV, Some(file)),
        ],
        None => [
            (RUNNER_CONTEXT_FILE_ENV, None),
            (POLICY_DELIVERED_SHA_ENV, None),
            (POLICY_DELIVERED_FILE_ENV, None),
        ],
    }
}

// ===========================================================================
// Command-line budget: spill over-long argv text to files
// ===========================================================================

/// Windows `CreateProcessW`'s `lpCommandLine` ceiling, in UTF-16 code units
/// including the terminating NUL. Past it the spawn fails with
/// `os error 206` ("The filename or extension is too long") before `claude`
/// ever runs — finding `5ee03a46`: the Merge Shepherd's ~27 KB playbook as the
/// trailing positional prompt failed every spawn on Windows while the same
/// argv ran on Linux.
pub const WINDOWS_COMMAND_LINE_MAX: usize = 32_767;

/// The estimated command-line length past which [`fit_argv_to_command_line`]
/// moves text off argv. Well under [`WINDOWS_COMMAND_LINE_MAX`]: the estimate
/// is already a conservative upper bound on quoting, and the headroom absorbs
/// what the estimate does not see (the PTY layer's own program quoting, and
/// any future token appended after the launch seam renders).
/// The rule applies on every OS, so a spawn behaves the same on Linux as on
/// Windows and the Windows case is testable on any CI host.
pub const ARGV_SPILL_BUDGET: usize = 24_000;

/// An upper bound on the length `arg` contributes to a Windows command line:
/// its UTF-16 length, plus one escape per `"` or `\` (the worst case of the
/// MSVC quoting rules), plus the surrounding quotes and the separating space.
fn windows_arg_cost(arg: &str) -> usize {
    let escapes = arg.chars().filter(|c| *c == '"' || *c == '\\').count();
    arg.encode_utf16().count() + escapes + 3
}

/// The conservative Windows command-line length estimate for `argv`
/// (program included).
pub fn estimated_command_line_len(argv: &[String]) -> usize {
    argv.iter().map(|a| windows_arg_cost(a)).sum()
}

/// The short positional prompt that replaces an initial prompt spilled to
/// `path`. It names the file and tells the session to read ALL of it first,
/// because the file IS the session's first message. A spilled prompt that
/// opened with a `/command` reaches the model as text to follow rather than as
/// a slash-command dispatch; only a prompt over [`MIN_SPILL_CHARS`] on an
/// over-budget argv is ever spilled, and the fleet's slash-command
/// continuations are far shorter.
pub fn spilled_prompt_pointer(path: &Path, chars: usize) -> String {
    format!(
        "The runner delivered this session's initial instructions in a file, because \
         they are {chars} characters long — too long for a process command line \
         (Windows caps one at {WINDOWS_COMMAND_LINE_MAX}). Before doing anything else, \
         read the WHOLE file with the Read tool (in offset/limit chunks if one read \
         is truncated), then follow it exactly, as if its text had been this message:\n\n{}",
        path.display()
    )
}

/// [`fit_argv_to_command_line_in`] over [`claude_hook::session_restore_dir`].
pub fn fit_argv_to_command_line(argv: Vec<String>) -> Vec<String> {
    fit_argv_to_command_line_in(&claude_hook::session_restore_dir(), argv)
}

/// Narrow a spilled-prompt file to its owner. A spawn prompt can carry
/// per-run credentials (a condition check's report token), which on argv were
/// transient; on disk they must not be world-readable. On Windows the file
/// inherits the per-user profile dir's ACL. Best-effort: a failure is logged.
fn restrict_to_owner(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
            tracing::warn!(error = %e, file = %path.display(), "spawn-prompt: chmod 600 failed");
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// A text shorter than this is never spilled: its pointer (or file path)
/// would cost about as much argv as the text itself.
const MIN_SPILL_CHARS: usize = 2_048;

/// One spillable text in a spawn argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spillable {
    /// The caller's positional prompt: the token right after the FIRST `--`
    /// (launch-template words salvaged by the seam may follow it).
    Prompt(usize),
    /// `--append-system-prompt <text>` — the flag at this index, text after.
    InlineSystemPrompt(usize),
    /// `--append-system-prompt=<text>` — one attached token at this index.
    AttachedSystemPrompt(usize),
}

/// The spillable texts in `argv` with their command-line cost, largest first.
fn spillable_texts(argv: &[String]) -> Vec<(Spillable, usize)> {
    let end = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
    let has_file_flag = argv[..end].iter().any(|a| {
        a == APPEND_SYSTEM_PROMPT_FILE_FLAG
            || a.starts_with(&format!("{APPEND_SYSTEM_PROMPT_FILE_FLAG}="))
    });
    let attached = format!("{APPEND_SYSTEM_PROMPT_FLAG}=");
    let mut out = Vec::new();
    if let Some(p) = argv.get(end + 1) {
        out.push((Spillable::Prompt(end + 1), windows_arg_cost(p)));
    }
    // A file flag already present means a second one would be refused.
    if !has_file_flag {
        for (i, a) in argv[..end].iter().enumerate() {
            if a == APPEND_SYSTEM_PROMPT_FLAG && i + 1 < end {
                out.push((
                    Spillable::InlineSystemPrompt(i),
                    windows_arg_cost(&argv[i + 1]),
                ));
                break;
            }
            if a.starts_with(&attached) {
                out.push((Spillable::AttachedSystemPrompt(i), windows_arg_cost(a)));
                break;
            }
        }
    }
    out.sort_by_key(|x| std::cmp::Reverse(x.1));
    out
}

/// Keep a `claude` spawn argv under [`ARGV_SPILL_BUDGET`] by moving its
/// unbounded texts into content-addressed files in
/// `base_dir/`[`SPAWN_PROMPTS_DIR`] (same naming, reuse and age prune as
/// [`compose_spawn_prompt_in`]). Largest first, re-checking the budget after
/// each, and never a text under [`MIN_SPILL_CHARS`]:
///
/// - the positional prompt (the token after the first `--`) becomes
///   [`spilled_prompt_pointer`];
/// - an inline `--append-system-prompt <text>` (or `=<text>`) becomes
///   `--append-system-prompt-file <path>` — one flag still, never both
///   (Claude Code refuses the pair), and never when a file flag is present.
///
/// An argv already within budget is returned unchanged, byte for byte, so
/// every ordinary spawn keeps its exact historical shape. A write failure
/// leaves that text inline and logs at `warn`: the spawn then fails exactly as
/// it would have, and the log names why.
pub fn fit_argv_to_command_line_in(base_dir: &Path, mut argv: Vec<String>) -> Vec<String> {
    if estimated_command_line_len(&argv) <= ARGV_SPILL_BUDGET {
        return argv;
    }

    // Set when the positional prompt was spilled: the session must be able to
    // READ that file even under an operator allow-list permission posture
    // (`--permission-mode dontAsk` refuses a Read outside the workdir), so a
    // rule for that one file is added before the `--` below.
    let mut spilled_prompt: Option<PathBuf> = None;
    for (which, _) in spillable_texts(&argv) {
        if estimated_command_line_len(&argv) <= ARGV_SPILL_BUDGET {
            break;
        }
        match which {
            Spillable::Prompt(i) => {
                let chars = argv[i].chars().count();
                if chars < MIN_SPILL_CHARS {
                    continue;
                }
                match compose_spawn_prompt_in(base_dir, None, &argv[i]) {
                    Ok(path) => {
                        restrict_to_owner(&path);
                        tracing::info!(
                            chars,
                            file = %path.display(),
                            "spawn-prompt: initial prompt is too long for a command line — \
                             delivered via a file, the positional prompt points at it"
                        );
                        argv[i] = spilled_prompt_pointer(&path, chars);
                        spilled_prompt = Some(path);
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        chars,
                        "spawn-prompt: could not write the over-long initial prompt to a \
                         file — leaving it on argv, where the spawn may fail (Windows os \
                         error 206)"
                    ),
                }
            }
            Spillable::InlineSystemPrompt(i) | Spillable::AttachedSystemPrompt(i) => {
                let attached = matches!(which, Spillable::AttachedSystemPrompt(_));
                let text = if attached {
                    argv[i]
                        .split_once('=')
                        .map(|(_, t)| t.to_string())
                        .unwrap_or_default()
                } else {
                    argv[i + 1].clone()
                };
                if text.chars().count() < MIN_SPILL_CHARS {
                    continue;
                }
                match compose_spawn_prompt_in(base_dir, None, &text) {
                    Ok(path) => {
                        tracing::info!(
                            file = %path.display(),
                            "spawn-prompt: inline system prompt moved to \
                             --append-system-prompt-file to fit the command line"
                        );
                        let path = path.to_string_lossy().into_owned();
                        if attached {
                            argv[i] = format!("{APPEND_SYSTEM_PROMPT_FILE_FLAG}={path}");
                        } else {
                            argv[i] = APPEND_SYSTEM_PROMPT_FILE_FLAG.to_string();
                            argv[i + 1] = path;
                        }
                    }
                    Err(e) => tracing::warn!(
                        error = %e,
                        "spawn-prompt: could not write the inline system prompt to a file — \
                         leaving it on argv"
                    ),
                }
            }
        }
    }

    if let Some(file) = spilled_prompt {
        // Never `--add-dir` here: Claude Code asks whether it may trust an
        // added directory, on every launch, and an unattended session (the
        // overlord, 2026-12-24) waits on that dialog until a person answers.
        match one_file_read_rule::allowed_tools_token(&file) {
            Some(token) => {
                let at = argv.iter().position(|a| a == "--").unwrap_or(argv.len());
                argv.insert(at, token);
            }
            None => tracing::warn!(
                file = %file.display(),
                "spawn-prompt: this path cannot be written as a permission rule for one file — \
                 a session under an allow-list posture will be refused its spilled prompt"
            ),
        }
    }

    let len = estimated_command_line_len(&argv);
    if len > ARGV_SPILL_BUDGET {
        tracing::warn!(
            estimated = len,
            budget = ARGV_SPILL_BUDGET,
            "spawn-prompt: argv is still over the command-line budget after spilling — \
             on Windows the spawn may fail with os error 206"
        );
    }
    argv
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| (*x).to_string()).collect()
    }

    /// `token` approves Read, and nothing else, for `file` and no other path.
    fn assert_reads_only(token: &str, file: &Path) {
        let rules = token
            .strip_prefix("--allowedTools=")
            .unwrap_or_else(|| panic!("not an attached tool rule: {token}"));
        let name = file.file_name().unwrap().to_str().unwrap();
        for rule in rules.split_inclusive("),").map(|r| r.trim_end_matches(',')) {
            let pattern = rule
                .strip_prefix("Read(//")
                .and_then(|r| r.strip_suffix(')'))
                .unwrap_or_else(|| panic!("not an absolute Read rule: {rule}"));
            assert!(pattern.ends_with(&format!("/{SPAWN_PROMPTS_DIR}/{name}")));
            assert!(!pattern.contains('*'), "{rule}");
        }
        assert_eq!(
            Some(token.to_string()),
            one_file_read_rule::allowed_tools_token(file)
        );
    }

    /// Coord finding `cf5eef24`: the overlord's launch stopped at Claude Code's
    /// "Adding a new directory" dialog because the spill added its own
    /// `--add-dir`. A relaunch builds its argv afresh, so it must hold every
    /// time, and the caller's own sibling directories must stay as they were.
    #[test]
    fn no_launch_or_relaunch_adds_a_directory_for_its_spilled_prompt() {
        let tmp = tempfile::tempdir().unwrap();
        let mut rules = Vec::new();
        for session in ["first", "relaunch"] {
            let argv = vec![
                "claude".to_string(),
                "--session-id".to_string(),
                session.to_string(),
                "--add-dir=D:/wt/sibling".to_string(),
                "--".to_string(),
                "playbook line\n".repeat(3_000),
            ];
            let out = fit_argv_to_command_line_in(tmp.path(), argv);
            let added: Vec<_> = out.iter().filter(|a| a.contains("--add-dir")).collect();
            assert_eq!(added, ["--add-dir=D:/wt/sibling"], "{session}");
            rules.push(out[4].clone());
        }
        assert!(rules[0].starts_with("--allowedTools=Read("));
        assert_eq!(rules[0], rules[1]);
    }

    /// An operator's allow list is kept as written; the spill appends only the
    /// one file (Claude Code accumulates a repeated `--allowedTools`).
    #[test]
    fn an_allow_list_posture_gains_only_the_spilled_file() {
        let tmp = tempfile::tempdir().unwrap();
        let prompt = "p".repeat(40_000);
        let mut argv = s(&[
            "claude",
            "--permission-mode",
            "dontAsk",
            "--allowedTools",
            "Grep",
            "Glob",
            "--",
        ]);
        argv.push(prompt.clone());
        let out = fit_argv_to_command_line_in(tmp.path(), argv.clone());
        assert_eq!(out[..6], argv[..6]);
        let file = tmp
            .path()
            .join(SPAWN_PROMPTS_DIR)
            .join(spawn_prompt_file_name(&prompt));
        assert_reads_only(&out[6], &file);
        assert_eq!(out[7], "--");
    }

    /// A >32K positional prompt — the Merge Shepherd's shape in finding
    /// `5ee03a46` — never lands on argv: it goes to a file holding its exact
    /// bytes, and the positional is a short pointer naming that file.
    #[test]
    fn an_over_long_positional_prompt_is_spilled_to_a_file_not_argv() {
        let tmp = tempfile::tempdir().unwrap();
        let prompt = format!(
            "# Playbook\n{}",
            "do the thing \"quoted\" \\ ".repeat(2_000)
        );
        assert!(prompt.len() > WINDOWS_COMMAND_LINE_MAX);
        let mut argv = s(&[
            "C:/bin/claude.exe",
            "--dangerously-skip-permissions",
            "--append-system-prompt-file",
            "C:/rt/spawn-prompts/spawn-1.md",
            "--",
        ]);
        argv.push(prompt.clone());

        let out = fit_argv_to_command_line_in(tmp.path(), argv.clone());

        assert!(estimated_command_line_len(&out) < WINDOWS_COMMAND_LINE_MAX);
        assert!(estimated_command_line_len(&out) <= ARGV_SPILL_BUDGET);
        assert!(!out.iter().any(|a| a.contains("do the thing")));
        // Every flag before the positional is untouched; the spill adds ONE
        // attached read rule for the prompt's file, just ahead of the `--`.
        let file = tmp
            .path()
            .join(SPAWN_PROMPTS_DIR)
            .join(spawn_prompt_file_name(&prompt));
        assert_eq!(out[..4], argv[..4]);
        assert_reads_only(&out[4], &file);
        assert_eq!(out[5], "--");
        assert_eq!(out.len(), argv.len() + 1);
        assert!(!out.iter().any(|a| a.starts_with("--add-dir")));
        let pointer = out.last().unwrap();
        assert!(pointer.contains(&file.display().to_string()), "{pointer}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), prompt);
    }

    #[test]
    fn an_argv_within_budget_is_returned_unchanged_and_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = s(&[
            "claude",
            "--append-system-prompt",
            "brief",
            "--",
            "run /babysit-prs",
        ]);
        assert_eq!(fit_argv_to_command_line_in(tmp.path(), argv.clone()), argv);
        assert!(!tmp.path().join(SPAWN_PROMPTS_DIR).exists());
    }

    /// When the positional alone does not bring it under budget, an inline
    /// system prompt moves to the FILE flag — one flag, never both.
    #[test]
    fn an_over_long_inline_system_prompt_moves_to_the_file_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let brief = "x".repeat(30_000);
        let argv = vec![
            "claude".to_string(),
            APPEND_SYSTEM_PROMPT_FLAG.to_string(),
            brief.clone(),
            "--".to_string(),
            "short prompt".to_string(),
        ];
        let out = fit_argv_to_command_line_in(tmp.path(), argv);
        assert!(estimated_command_line_len(&out) <= ARGV_SPILL_BUDGET);
        assert!(!out.iter().any(|a| a == APPEND_SYSTEM_PROMPT_FLAG));
        assert_eq!(out[1], APPEND_SYSTEM_PROMPT_FILE_FLAG);
        assert_eq!(std::fs::read_to_string(&out[2]).unwrap(), brief);
        assert_eq!(out[4], "short prompt");
    }

    #[test]
    fn a_failed_spill_leaves_the_argv_as_it_was() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(SPAWN_PROMPTS_DIR), "not a dir").unwrap();
        let mut argv = s(&["claude", "--"]);
        argv.push("y".repeat(40_000));
        assert_eq!(fit_argv_to_command_line_in(tmp.path(), argv.clone()), argv);
    }

    /// The prompt is the token after the FIRST `--`, even when the launch
    /// seam appended salvaged template words after it.
    #[test]
    fn the_prompt_is_found_after_the_first_terminator_even_with_trailing_words() {
        let tmp = tempfile::tempdir().unwrap();
        let prompt = "z".repeat(40_000);
        let argv = vec![
            "claude".to_string(),
            "--".to_string(),
            prompt.clone(),
            "template".to_string(),
            "words".to_string(),
        ];
        let out = fit_argv_to_command_line_in(tmp.path(), argv);
        assert!(estimated_command_line_len(&out) <= ARGV_SPILL_BUDGET);
        let path = out[3].lines().last().unwrap();
        assert_reads_only(&out[1], Path::new(path));
        assert_eq!(out[2], "--");
        assert_eq!(out[4..], ["template".to_string(), "words".to_string()]);
        assert_eq!(std::fs::read_to_string(path).unwrap(), prompt);
    }

    #[test]
    fn an_attached_inline_system_prompt_moves_to_the_attached_file_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let brief = "b".repeat(30_000);
        let argv = vec![
            "claude".to_string(),
            format!("{APPEND_SYSTEM_PROMPT_FLAG}={brief}"),
            "--".to_string(),
            "go".to_string(),
        ];
        let out = fit_argv_to_command_line_in(tmp.path(), argv);
        let path = out[1]
            .strip_prefix(&format!("{APPEND_SYSTEM_PROMPT_FILE_FLAG}="))
            .expect("attached file flag");
        assert_eq!(std::fs::read_to_string(path).unwrap(), brief);
        assert_eq!(out[3], "go");
    }

    /// A file carrier already present is never joined by a second one.
    #[test]
    fn no_second_system_prompt_flag_is_added_beside_a_file_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let argv = vec![
            "claude".to_string(),
            APPEND_SYSTEM_PROMPT_FILE_FLAG.to_string(),
            "/x/spawn-1.md".to_string(),
            APPEND_SYSTEM_PROMPT_FLAG.to_string(),
            "c".repeat(30_000),
            "--".to_string(),
            "go".to_string(),
        ];
        assert_eq!(fit_argv_to_command_line_in(tmp.path(), argv.clone()), argv);
    }

    /// Both texts over budget together: both spill, one file flag, and the
    /// prompt file is owner-only on Unix.
    #[test]
    fn both_the_prompt_and_the_inline_system_prompt_spill_when_both_must() {
        let tmp = tempfile::tempdir().unwrap();
        let brief = "s".repeat(30_000);
        let prompt = "p".repeat(30_000);
        let argv = vec![
            "claude".to_string(),
            APPEND_SYSTEM_PROMPT_FLAG.to_string(),
            brief.clone(),
            "--".to_string(),
            prompt.clone(),
        ];
        let out = fit_argv_to_command_line_in(tmp.path(), argv);
        assert!(estimated_command_line_len(&out) <= ARGV_SPILL_BUDGET);
        assert_eq!(out[1], APPEND_SYSTEM_PROMPT_FILE_FLAG);
        assert_eq!(std::fs::read_to_string(&out[2]).unwrap(), brief);
        assert!(out[3].starts_with("--allowedTools=Read("));
        assert_eq!(out[4], "--");
        let path = out[5].lines().last().unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), prompt);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn the_estimate_counts_utf16_units_and_worst_case_escapes() {
        assert_eq!(estimated_command_line_len(&s(&["ab"])), 5);
        assert_eq!(estimated_command_line_len(&s(&["a\"b\\"])), 4 + 2 + 3);
        // One astral char is two UTF-16 units.
        assert_eq!(estimated_command_line_len(&s(&["\u{1F600}"])), 2 + 3);
    }

    fn tenant() -> uuid::Uuid {
        uuid::Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap()
    }

    // ── Hash ────────────────────────────────────────────────────────────

    #[test]
    fn policy_body_sha_is_lowercase_hex_sha256_of_the_exact_bytes() {
        // Known vector: sha256("abc").
        assert_eq!(
            policy_body_sha("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // Byte-exact: a trailing newline is a different body.
        assert_ne!(policy_body_sha("abc"), policy_body_sha("abc\n"));
    }

    // ── Per-tenant cache ────────────────────────────────────────────────

    #[test]
    fn the_cache_is_named_per_tenant_and_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let other = uuid::Uuid::new_v4();
        let path = write_policy_body_cache(tmp.path(), &tenant(), "body v6").unwrap();
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "policy_body.11111111-2222-4333-8444-555555555555.md"
        );
        assert_eq!(
            read_policy_body_cache(tmp.path(), &tenant()).as_deref(),
            Some("body v6")
        );
        // A prompt never crosses tenants: another tenant reads nothing.
        assert_eq!(read_policy_body_cache(tmp.path(), &other), None);
    }

    #[test]
    fn the_cache_write_replaces_atomically_and_leaves_no_temp_files() {
        let tmp = tempfile::tempdir().unwrap();
        write_policy_body_cache(tmp.path(), &tenant(), "v6").unwrap();
        write_policy_body_cache(tmp.path(), &tenant(), "v7").unwrap();
        // Identical bytes: a no-op that still succeeds.
        write_policy_body_cache(tmp.path(), &tenant(), "v7").unwrap();
        assert_eq!(
            read_policy_body_cache(tmp.path(), &tenant()).as_deref(),
            Some("v7")
        );
        let names: Vec<String> = std::fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "no stray temp file survives: {names:?}");
    }

    #[test]
    fn an_empty_cache_file_is_not_a_policy() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(policy_body_cache_path(tmp.path(), &tenant()), "  \n").unwrap();
        assert_eq!(read_policy_body_cache(tmp.path(), &tenant()), None);
    }

    #[test]
    fn write_atomic_fails_cleanly_when_the_destination_is_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("occupied");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("keep"), "x").unwrap();
        assert!(write_atomic(&dest, b"bytes").is_err());
        let stray: Vec<_> = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(
            stray.is_empty(),
            "the temp file is removed on a failed rename"
        );
    }

    // ── Composer ────────────────────────────────────────────────────────

    #[test]
    fn compose_puts_the_briefing_then_a_blank_line_then_the_body() {
        let tmp = tempfile::tempdir().unwrap();
        let path = compose_spawn_prompt_in(tmp.path(), Some("BRIEFING\n"), "BODY").unwrap();
        assert_eq!(path.parent().unwrap(), tmp.path().join(SPAWN_PROMPTS_DIR));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "BRIEFING\n\nBODY");
    }

    #[test]
    fn compose_without_a_briefing_is_the_body_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let a = compose_spawn_prompt_in(tmp.path(), None, "BODY").unwrap();
        let b = compose_spawn_prompt_in(tmp.path(), Some("  "), "BODY").unwrap();
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "BODY");
        assert_eq!(
            a, b,
            "a blank briefing composes the same bytes, so the same file"
        );
    }

    /// Content-addressed: the name is the content hash, identical spawns share
    /// one file, different content never shares a name, and nothing else (no
    /// temp file) is left in the directory.
    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn composed_files_are_content_addressed_and_written_once() {
        let tmp = tempfile::tempdir().unwrap();
        let a = compose_spawn_prompt_in(tmp.path(), Some("BRIEF"), "BODY").unwrap();
        assert_eq!(
            a.file_name().unwrap().to_string_lossy(),
            spawn_prompt_file_name("BRIEF\n\nBODY")
        );
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("spawn-") && name.ends_with(".md"),
            "{name}"
        );
        assert_eq!(name.len(), "spawn-".len() + 16 + ".md".len(), "{name}");
        assert!(name["spawn-".len()..name.len() - 3]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

        let again = compose_spawn_prompt_in(tmp.path(), Some("BRIEF"), "BODY").unwrap();
        assert_eq!(a, again, "identical content reuses the file");
        let other = compose_spawn_prompt_in(tmp.path(), Some("BRIEF"), "BODY v7").unwrap();
        assert_ne!(a, other);
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "BRIEF\n\nBODY v7");

        let names: Vec<String> = std::fs::read_dir(tmp.path().join(SPAWN_PROMPTS_DIR))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "no temp files, no duplicates: {names:?}");
    }

    /// Reuse refreshes the mtime (so the age prune cannot delete a file a spawn
    /// just handed out), and a torn file of the wrong size is rewritten.
    #[test]
    fn reusing_a_composed_file_refreshes_its_mtime_and_repairs_a_torn_one() {
        let tmp = tempfile::tempdir().unwrap();
        let path = compose_spawn_prompt_in(tmp.path(), None, "BODY").unwrap();
        let old = SystemTime::now() - Duration::from_secs(6 * 24 * 60 * 60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        compose_spawn_prompt_in(tmp.path(), None, "BODY").unwrap();
        let refreshed = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(
            refreshed > old + Duration::from_secs(60),
            "mtime was not refreshed on reuse"
        );

        std::fs::write(&path, "BO").unwrap();
        compose_spawn_prompt_in(tmp.path(), None, "BODY").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "BODY");

        // Same length, different bytes: a length check alone would reuse it.
        std::fs::write(&path, "EVIL").unwrap();
        compose_spawn_prompt_in(tmp.path(), None, "BODY").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "BODY");
    }

    // ── Pruning ─────────────────────────────────────────────────────────

    #[test]
    fn prune_removes_only_files_older_than_the_max_age() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("spawn-old.md");
        std::fs::write(&file, "x").unwrap();
        std::fs::create_dir(tmp.path().join("subdir")).unwrap();

        let now = SystemTime::now();
        // Inside the window: kept.
        assert_eq!(
            prune_spawn_prompts_in(tmp.path(), SPAWN_PROMPT_MAX_AGE, now),
            0
        );
        assert!(file.exists());

        // Eight days on: the file is aged out; the directory is never touched.
        let later = now + Duration::from_secs(8 * 24 * 60 * 60);
        assert_eq!(
            prune_spawn_prompts_in(tmp.path(), SPAWN_PROMPT_MAX_AGE, later),
            1
        );
        assert!(!file.exists());
        assert!(tmp.path().join("subdir").exists());
    }

    #[test]
    fn prune_of_a_missing_dir_is_a_quiet_zero() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            prune_spawn_prompts_in(
                &tmp.path().join("absent"),
                SPAWN_PROMPT_MAX_AGE,
                SystemTime::now()
            ),
            0
        );
    }

    // ── Carrier resolution ──────────────────────────────────────────────

    #[test]
    fn a_body_yields_the_file_carrier_with_the_bodys_sha() {
        let tmp = tempfile::tempdir().unwrap();
        let carrier =
            resolve_system_prompt_carrier_in(tmp.path(), Some("BRIEF".into()), Some("BODY"))
                .unwrap();
        let SystemPromptCarrier::File { path, policy_sha } = &carrier else {
            panic!("expected the file carrier, got {carrier:?}");
        };
        assert!(path.exists(), "the flag must never name a missing file");
        assert_eq!(policy_sha, &policy_body_sha("BODY"));
        assert_eq!(carrier.policy_sha(), Some(policy_sha.as_str()));
        assert_eq!(
            carrier.argv(),
            vec![
                APPEND_SYSTEM_PROMPT_FILE_FLAG.to_string(),
                path.to_string_lossy().into_owned()
            ]
        );
    }

    #[test]
    fn no_body_yields_the_inline_briefing_and_no_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let carrier = resolve_system_prompt_carrier_in(tmp.path(), Some("BRIEF".into()), None);
        assert_eq!(carrier, Some(SystemPromptCarrier::Inline("BRIEF".into())));
        let carrier = carrier.unwrap();
        assert_eq!(carrier.policy_sha(), None);
        assert_eq!(
            carrier.argv(),
            vec![APPEND_SYSTEM_PROMPT_FLAG.to_string(), "BRIEF".to_string()]
        );
        assert!(
            !tmp.path().join(SPAWN_PROMPTS_DIR).exists(),
            "nothing is composed without a body"
        );
        assert_eq!(
            resolve_system_prompt_carrier_in(tmp.path(), None, None),
            None
        );
        assert_eq!(
            resolve_system_prompt_carrier_in(tmp.path(), None, Some(" ")),
            None
        );
    }

    #[test]
    fn a_failed_compose_falls_back_to_inline_never_to_a_dangling_file_flag() {
        let tmp = tempfile::tempdir().unwrap();
        // Occupy the spawn-prompts dir name with a FILE so the write fails.
        std::fs::write(tmp.path().join(SPAWN_PROMPTS_DIR), "not a dir").unwrap();
        assert_eq!(
            resolve_system_prompt_carrier_in(tmp.path(), Some("BRIEF".into()), Some("BODY")),
            Some(SystemPromptCarrier::Inline("BRIEF".into()))
        );
        // No briefing to fall back to (the account-migration respawn): no flag.
        assert_eq!(
            resolve_system_prompt_carrier_in(tmp.path(), None, Some("BODY")),
            None
        );
    }

    #[test]
    fn a_shell_pane_exports_the_file_and_marker_only_for_the_file_carrier() {
        let file = SystemPromptCarrier::File {
            path: PathBuf::from("/x/spawn-1.md"),
            policy_sha: "ab".repeat(32),
        };
        assert_eq!(
            shell_pane_prompt_env_from(Some(file)),
            [
                (RUNNER_CONTEXT_FILE_ENV, Some("/x/spawn-1.md".to_string())),
                (POLICY_DELIVERED_SHA_ENV, Some("ab".repeat(32))),
                (POLICY_DELIVERED_FILE_ENV, Some("/x/spawn-1.md".to_string())),
            ]
        );
        // Inline or nothing: all REMOVED, so an inherited marker cannot vouch.
        for carrier in [Some(SystemPromptCarrier::Inline("b".into())), None] {
            assert_eq!(
                shell_pane_prompt_env_from(carrier),
                [
                    (RUNNER_CONTEXT_FILE_ENV, None),
                    (POLICY_DELIVERED_SHA_ENV, None),
                    (POLICY_DELIVERED_FILE_ENV, None),
                ]
            );
        }
    }

    /// The uniform replacement-prompt rule: a replacement flag before `--`
    /// (either spelling) withholds the marker; after `--` it is prompt text.
    #[test]
    fn a_replacement_prompt_in_the_argv_withholds_the_delivery() {
        let delivery = PolicyDelivery {
            sha: "ab".repeat(32),
            file: "/x/spawn-1.md".to_string(),
        };
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for with in [
            argv(&[
                "claude",
                "--system-prompt",
                "x",
                "--append-system-prompt-file",
                "/x/spawn-1.md",
            ]),
            argv(&["claude", "--system-prompt=x"]),
            argv(&["claude", "--system-prompt-file", "/t.md"]),
            argv(&["claude", "--system-prompt-file=/t.md", "--", "p"]),
        ] {
            assert!(argv_carries_replacement_prompt(&with), "{with:?}");
            assert_eq!(
                delivery_unless_replacement(Some(delivery.clone()), &with),
                None
            );
        }
        for without in [
            argv(&[
                "claude",
                "--append-system-prompt-file",
                "/x/spawn-1.md",
                "--",
                "--system-prompt",
            ]),
            argv(&["claude", "--system-prompts", "x"]),
            argv(&["claude"]),
        ] {
            assert!(!argv_carries_replacement_prompt(&without), "{without:?}");
            assert_eq!(
                delivery_unless_replacement(Some(delivery.clone()), &without),
                Some(delivery.clone())
            );
        }
    }

    /// A direct-exec child gets the SHA and the exact argv path together, or
    /// both blank — never omitted.
    #[test]
    fn policy_delivery_env_sets_both_or_blanks_both() {
        let file = SystemPromptCarrier::File {
            path: PathBuf::from("/x/spawn-2.md"),
            policy_sha: "cd".repeat(32),
        };
        let delivery = file.policy_delivery().unwrap();
        assert_eq!(delivery.file, file.argv()[1], "the path the argv passes");
        assert_eq!(
            policy_delivery_env(Some(&delivery)),
            [
                (POLICY_DELIVERED_SHA_ENV.to_string(), "cd".repeat(32)),
                (
                    POLICY_DELIVERED_FILE_ENV.to_string(),
                    "/x/spawn-2.md".to_string()
                ),
            ]
        );
        assert_eq!(
            SystemPromptCarrier::Inline("b".into()).policy_delivery(),
            None
        );
        assert_eq!(
            policy_delivery_env(None),
            [
                (POLICY_DELIVERED_SHA_ENV.to_string(), String::new()),
                (POLICY_DELIVERED_FILE_ENV.to_string(), String::new()),
            ]
        );
    }

    #[test]
    fn the_env_names_are_the_documented_contract() {
        // The shell wrappers, the identity shims and the hook script spell
        // these literally.
        assert_eq!(RUNNER_CONTEXT_FILE_ENV, "QONTINUI_RUNNER_CONTEXT_FILE");
        assert_eq!(POLICY_DELIVERED_SHA_ENV, "QONTINUI_POLICY_DELIVERED_SHA");
        assert_eq!(POLICY_DELIVERED_FILE_ENV, "QONTINUI_POLICY_DELIVERED_FILE");
    }
}

/// The shell-side halves of the carrier contract, exercised for real: the
/// `shell-integration` wrappers that pick the flag and the bundled policy hook
/// that forwards the marker. Unix-only (they drive `bash`); the PowerShell
/// wrapper is exercised only when `pwsh` is on PATH.
#[cfg(all(test, unix))]
mod script_tests {
    use crate::process_helpers::output_with_timeout;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::time::Duration;

    /// Every shell these tests run is a handful of lines that redirects into a
    /// tempdir and exits. A bound this loose can only be hit by a script that
    /// has genuinely hung — and a hung shell must FAIL the test rather than
    /// park the test thread (and CI) forever, which is exactly what a bare
    /// `.status()` / `.output()` does. Routed through
    /// [`crate::process_helpers::output_with_timeout`], so expiry kills the
    /// whole process tree and returns an error.
    const SCRIPT_BUDGET: Duration = Duration::from_secs(30);

    // Serialises "write an executable, then spawn". `Command` forks, and a
    // forked child inherits every fd open at that moment — including another
    // thread's still-open write handle on the script IT is about to run,
    // which then fails to start with ETXTBSY. Cheap: these are sub-second
    // shell runs. It is the bash-shim harness's one lock
    // (`shim_test_support::exe_guard`): these tests write and run
    // identity-shim scripts too, and two locks would not serialize against
    // each other.
    use crate::install_effects_producer::intercept::shim_test_support::exe_guard;

    const BASH_INTEGRATION: &str = include_str!("../../resources/shell-integration.bash");
    const ZSH_INTEGRATION: &str = include_str!("../../resources/shell-integration.zsh");
    const PS1_INTEGRATION: &str = include_str!("../../resources/shell-integration.ps1");
    const POLICY_HOOK: &str = include_str!("../../resources/session-restore/claude_policy_hook.sh");
    const IDENTITY_SHIM_BASH: &str = include_str!("../../resources/intercept/identity_shim.bash");

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// The `claude` wrapper block of a posix integration script, without the
    /// OSC/prompt plumbing (which writes to `/dev/tty`).
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn wrapper_block(script: &str) -> &str {
        let start = script
            .find("# ── Claude Code runner context")
            .expect("the wrapper block is present");
        let rest = &script[start..];
        let end = rest.find("\nfi\n").expect("the wrapper block closes") + 4;
        &rest[..end]
    }

    fn write_exe(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A fake `claude` on PATH that records its argv (one per line) and the
    /// marker pair it inherited.
    fn fake_claude(dir: &Path) -> std::path::PathBuf {
        let out = dir.join("claude-invocation.txt");
        write_exe(
            &dir.join("claude"),
            &format!(
                "#!/usr/bin/env bash\n{{ printf 'SHA=[%s]\\n' \"${{QONTINUI_POLICY_DELIVERED_SHA:-}}\"; \
                 printf 'FILE=[%s]\\n' \"${{QONTINUI_POLICY_DELIVERED_FILE:-}}\"; \
                 for a in \"$@\"; do printf 'ARG=%s\\n' \"$a\"; done; }} > '{}'\n",
                out.display()
            ),
        );
        out
    }

    /// Run a posix wrapper block under bash with `envs`, then `claude <args>`.
    fn run_wrapper(block: &str, envs: &[(&str, &str)], args: &str) -> String {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let out = fake_claude(tmp.path());
        let script = tmp.path().join("wrapper.sh");
        std::fs::write(&script, format!("{block}\nclaude {args}\n")).unwrap();
        let path = format!(
            "{}:{}",
            tmp.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = Command::new("bash");
        cmd.arg(&script)
            .env_clear()
            .env("PATH", path)
            .env("QONTINUI_RUNNER_TERMINAL", "1")
            .envs(envs.iter().copied());
        let out_res = output_with_timeout(cmd, SCRIPT_BUDGET).expect("bash runs inside its budget");
        // `output_with_timeout` PIPES stderr, where `.status()` inherited it — so
        // the script's own diagnosis reaches the failing assertion only if we
        // carry it here. Without this a broken wrapper reports `assertion failed`
        // and nothing else.
        assert!(
            out_res.status.success(),
            "wrapper script failed: {}",
            String::from_utf8_lossy(&out_res.stderr)
        );
        std::fs::read_to_string(out).expect("the fake claude ran")
    }

    /// The expected fake-claude record: the marker pair, then each argv entry.
    fn record(sha: &str, file: &str, args: &[&str]) -> String {
        let mut out = format!("SHA=[{sha}]\nFILE=[{file}]\n");
        for a in args {
            out.push_str(&format!("ARG={a}\n"));
        }
        out
    }

    fn assert_wrapper_contract(block: &str, label: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("spawn-1.md");
        std::fs::write(&file, "BRIEFING\n\nBODY").unwrap();
        let file_s = file.to_string_lossy().into_owned();
        let pane_env = [
            ("QONTINUI_RUNNER_CONTEXT", "BRIEFING"),
            ("QONTINUI_RUNNER_CONTEXT_FILE", file_s.as_str()),
            ("QONTINUI_POLICY_DELIVERED_SHA", SHA),
            ("QONTINUI_POLICY_DELIVERED_FILE", file_s.as_str()),
        ];

        // File present: the file flag INSTEAD of the inline one; marker kept.
        // The file is touched first, so an old live pane re-arms it against
        // the age prune.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(6 * 24 * 60 * 60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(
            run_wrapper(block, &pane_env, "-p hi"),
            record(
                SHA,
                &file_s,
                &["--append-system-prompt-file", &file_s, "-p", "hi"]
            ),
            "{label}: file carrier"
        );
        let touched = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert!(
            touched > old + std::time::Duration::from_secs(60),
            "{label}: the wrapper must touch the composed file before exec"
        );

        // File pruned/missing: inline fall-back, marker BLANKED.
        assert_eq!(
            run_wrapper(
                block,
                &[
                    ("QONTINUI_RUNNER_CONTEXT", "BRIEFING"),
                    ("QONTINUI_RUNNER_CONTEXT_FILE", "/nonexistent/spawn-x.md"),
                    ("QONTINUI_POLICY_DELIVERED_SHA", SHA),
                    ("QONTINUI_POLICY_DELIVERED_FILE", "/nonexistent/spawn-x.md"),
                ],
                "-p hi",
            ),
            record("", "", &["--append-system-prompt", "BRIEFING", "-p", "hi"]),
            "{label}: inline fall-back"
        );

        // Caller inline flag(s) only: our briefing JOINS as another inline flag
        // (never the file — Claude Code refuses that pair); marker blanked.
        for (args, tail) in [
            (
                "--append-system-prompt mine",
                vec!["--append-system-prompt", "mine"],
            ),
            (
                "--append-system-prompt=mine -p hi",
                vec!["--append-system-prompt=mine", "-p", "hi"],
            ),
            (
                "--append-system-prompt a --append-system-prompt b",
                vec!["--append-system-prompt", "a", "--append-system-prompt", "b"],
            ),
        ] {
            let mut expect = vec!["--append-system-prompt", "BRIEFING"];
            expect.extend(tail);
            assert_eq!(
                run_wrapper(block, &pane_env, args),
                record("", "", &expect),
                "{label}: caller inline prompt {args:?}"
            );
        }

        // A caller `--system-prompt[-file]` STARTS beside the append file flag
        // (verified against the Claude Code CLI in use when this landed), so ours is still passed — but whether its
        // content is still applied is unverified, so the marker is BLANKED and
        // the hook serves the full body.
        for (args, tail) in [
            ("--system-prompt mine", vec!["--system-prompt", "mine"]),
            (
                "--system-prompt-file=./s.md",
                vec!["--system-prompt-file=./s.md"],
            ),
            (
                "-p hi --system-prompt-file ./s.md",
                vec!["-p", "hi", "--system-prompt-file", "./s.md"],
            ),
        ] {
            let mut expect = vec!["--append-system-prompt-file", file_s.as_str()];
            expect.extend(tail);
            assert_eq!(
                run_wrapper(block, &pane_env, args),
                record("", "", &expect),
                "{label}: caller replacement prompt {args:?}"
            );
        }

        // A prompt flag spelled AFTER `--` is positional prompt text: ours is
        // passed and the marker kept.
        for (args, tail) in [
            (
                "-p -- --append-system-prompt-file",
                vec!["-p", "--", "--append-system-prompt-file"],
            ),
            (
                "-- --append-system-prompt x",
                vec!["--", "--append-system-prompt", "x"],
            ),
        ] {
            let mut expect = vec!["--append-system-prompt-file", file_s.as_str()];
            expect.extend(tail);
            assert_eq!(
                run_wrapper(block, &pane_env, args),
                record(SHA, &file_s, &expect),
                "{label}: not a caller-owned append prompt {args:?}"
            );
        }

        // A caller-owned append FILE suppresses ours entirely.
        for (args, argv) in [
            (
                "--append-system-prompt-file ./eval.md",
                vec!["--append-system-prompt-file", "./eval.md"],
            ),
            (
                "--append-system-prompt-file=./eval.md",
                vec!["--append-system-prompt-file=./eval.md"],
            ),
            (
                "--append-system-prompt x --append-system-prompt-file ./eval.md",
                vec![
                    "--append-system-prompt",
                    "x",
                    "--append-system-prompt-file",
                    "./eval.md",
                ],
            ),
        ] {
            assert_eq!(
                run_wrapper(block, &pane_env, args),
                record("", "", &argv),
                "{label}: caller-owned prompt {args:?}"
            );
        }

        // Nothing at all: bare launch, no marker.
        assert_eq!(
            run_wrapper(
                block,
                &[
                    ("QONTINUI_POLICY_DELIVERED_SHA", SHA),
                    ("QONTINUI_POLICY_DELIVERED_FILE", "/x.md")
                ],
                "-p hi"
            ),
            record("", "", &["-p", "hi"]),
            "{label}: no briefing"
        );
    }

    #[test]
    fn bash_wrapper_uses_the_file_carrier_only_when_the_file_exists() {
        assert_wrapper_contract(wrapper_block(BASH_INTEGRATION), "bash");
    }

    /// The zsh block is the bash block's twin and uses only syntax both shells
    /// share, so it is driven under bash here (no zsh on the CI image). This
    /// proves its LOGIC; its zsh-specific parse is covered by the shared syntax.
    #[test]
    fn zsh_wrapper_logic_matches_the_bash_twin() {
        assert_wrapper_contract(wrapper_block(ZSH_INTEGRATION), "zsh");
    }

    #[test]
    #[expect(
        clippy::string_slice,
        reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
    )]
    fn powershell_wrapper_uses_the_file_carrier_only_when_the_file_exists() {
        let _serial = exe_guard();
        if Command::new("pwsh").arg("-v").output().is_err() {
            eprintln!("skipping: pwsh not on PATH");
            return;
        }
        let start = PS1_INTEGRATION
            .find("# ── Claude Code runner context")
            .unwrap();
        let rest = &PS1_INTEGRATION[start..];
        let end = rest.find("\n# Intercept PSReadLine").unwrap();
        let block = &rest[..end];

        let tmp = tempfile::tempdir().unwrap();
        let out = fake_claude(tmp.path());
        let file = tmp.path().join("spawn-1.md");
        std::fs::write(&file, "BODY").unwrap();
        let path = format!(
            "{}:{}",
            tmp.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let file_s = file.to_string_lossy().into_owned();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(6 * 24 * 60 * 60);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let run = |ctx_file: &str, args: &str| {
            let script = tmp.path().join("w.ps1");
            std::fs::write(&script, format!("{block}\nclaude {args}\n")).unwrap();
            let output = Command::new("pwsh")
                .args(["-NoProfile", "-NonInteractive", "-File"])
                .arg(&script)
                .env("PATH", &path)
                .env("QONTINUI_RUNNER_TERMINAL", "1")
                .env("QONTINUI_RUNNER_CONTEXT", "BRIEFING")
                .env("QONTINUI_RUNNER_CONTEXT_FILE", ctx_file)
                .env("QONTINUI_POLICY_DELIVERED_SHA", SHA)
                .env("QONTINUI_POLICY_DELIVERED_FILE", ctx_file)
                .output()
                .expect("pwsh runs");
            assert!(output.status.success());
            // Fail-open and SILENT: a missing composed file must not leak a
            // red non-terminating error into the operator's pane.
            assert!(
                output.stderr.is_empty(),
                "{args}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            std::fs::read_to_string(&out).unwrap()
        };
        assert_eq!(
            run(&file_s, "-p hi"),
            record(
                SHA,
                &file_s,
                &["--append-system-prompt-file", &file_s, "-p", "hi"]
            )
        );
        assert!(
            std::fs::metadata(&file).unwrap().modified().unwrap()
                > old + std::time::Duration::from_secs(60),
            "the ps1 wrapper must touch the composed file before exec"
        );
        assert_eq!(
            run("/nonexistent/spawn-x.md", "-p hi"),
            record("", "", &["--append-system-prompt", "BRIEFING", "-p", "hi"])
        );
        assert_eq!(
            run(&file_s, "--append-system-prompt mine"),
            record(
                "",
                "",
                &[
                    "--append-system-prompt",
                    "BRIEFING",
                    "--append-system-prompt",
                    "mine"
                ]
            )
        );
        assert_eq!(
            run(&file_s, "--append-system-prompt-file ./eval.md"),
            record("", "", &["--append-system-prompt-file", "./eval.md"])
        );
        // A quoted `--` reaches $args, and the scan stops there.
        assert_eq!(
            run(&file_s, "-p '--' --append-system-prompt-file"),
            record(
                SHA,
                &file_s,
                &[
                    "--append-system-prompt-file",
                    &file_s,
                    "-p",
                    "--",
                    "--append-system-prompt-file"
                ]
            )
        );
        assert_eq!(
            run(&file_s, "--system-prompt mine"),
            record(
                "",
                "",
                &[
                    "--append-system-prompt-file",
                    &file_s,
                    "--system-prompt",
                    "mine"
                ]
            )
        );
    }

    /// Run the rendered bash identity shim as `claude <args>` with the marker
    /// pair set, against a fake real `claude` further down PATH.
    fn run_identity_shim(delivered_file: &str, args: &[&str]) -> String {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let shim_dir = tmp.path().join("shim");
        let real_dir = tmp.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let out = fake_claude(&real_dir);
        // The freshly written fake `claude` must read as settled, or the shim
        // waits out its settle check on every run.
        crate::install_effects_producer::intercept::shim_test_support::install_settled_stat(
            &real_dir,
        );
        let rendered = IDENTITY_SHIM_BASH
            .replace("@@TOOL@@", "claude")
            .replace("@@SHIM_DIR@@", &shim_dir.to_string_lossy());
        write_exe(&shim_dir.join("claude"), &rendered);
        let mut cmd = Command::new("bash");
        cmd.arg(shim_dir.join("claude"))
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
            .env("QONTINUI_POLICY_DELIVERED_SHA", SHA)
            .env("QONTINUI_POLICY_DELIVERED_FILE", delivered_file);
        let shim_out =
            output_with_timeout(cmd, SCRIPT_BUDGET).expect("the shim runs inside its budget");
        // Same reason as `run_wrapper`: stderr is piped now, so surface it in the
        // assertion rather than discarding the shim's own error text.
        assert!(
            shim_out.status.success(),
            "identity shim failed: {}",
            String::from_utf8_lossy(&shim_out.stderr)
        );
        std::fs::read_to_string(out).expect("the real claude ran")
    }

    /// The bash identity shim keeps the marker pair ONLY for a launch that
    /// passes the composed file itself (either spelling). A nested `claude`
    /// with its own prompt file, a bare one, or an inline one loses both.
    #[test]
    fn bash_identity_shim_keeps_the_marker_only_for_the_exact_composed_file() {
        let composed = "/rt/spawn-prompts/spawn-0123456789abcdef.md";
        let flag_attached = format!("--append-system-prompt-file={composed}");
        for args in [
            vec!["--append-system-prompt-file", composed, "-p", "hi"],
            vec![flag_attached.as_str(), "-p", "hi"],
            // A replacement flag spelled after `--` is prompt text.
            vec![
                "--append-system-prompt-file",
                composed,
                "--",
                "--system-prompt",
            ],
        ] {
            let got = run_identity_shim(composed, &args);
            assert!(
                got.starts_with(&format!("SHA=[{SHA}]\nFILE=[{composed}]\n")),
                "{args:?}: {got}"
            );
        }
        for args in [
            vec!["-p", "--append-system-prompt-file", "./eval.md"],
            vec!["--append-system-prompt-file=./eval.md"],
            vec!["--append-system-prompt-file", "./eval.md", composed],
            vec!["--append-system-prompt", "x"],
            vec!["-p", "hi"],
            // The composed file beside a REPLACEMENT prompt: withheld.
            vec![
                "--append-system-prompt-file",
                composed,
                "--system-prompt",
                "x",
            ],
            vec!["--system-prompt-file=./s.md", flag_attached.as_str()],
        ] {
            let got = run_identity_shim(composed, &args);
            assert!(got.starts_with("SHA=[]\nFILE=[]\n"), "{args:?}: {got}");
        }
        // No inherited file: nothing to match, the SHA is dropped.
        let got = run_identity_shim("", &["--append-system-prompt-file", composed]);
        assert!(got.starts_with("SHA=[]\n"), "{got}");
    }

    /// Run the bundled policy hook against a fake `curl` that echoes every
    /// argument it was given, one per line, and return those lines.
    fn hook_curl_args(sha: Option<&str>) -> Vec<String> {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        write_exe(
            &tmp.path().join("curl"),
            "#!/usr/bin/env bash\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done\n",
        );
        let hook = tmp.path().join("claude_policy_hook.sh");
        write_exe(&hook, POLICY_HOOK);
        let mut cmd = Command::new("bash");
        cmd.arg(&hook)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", tmp.path().display()))
            .env("QONTINUI_RUNNER_API_PORT", "9876")
            .env("QONTINUI_TERMINAL_ID", "term-1")
            .stdin(std::process::Stdio::null());
        if let Some(sha) = sha {
            cmd.env("QONTINUI_POLICY_DELIVERED_SHA", sha);
        }
        let out = output_with_timeout(cmd, SCRIPT_BUDGET).expect("the hook runs inside its budget");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The marker rides a request HEADER (the runner's trace log records
    /// request URIs), never the query string, and only when well formed.
    #[test]
    fn the_policy_hook_forwards_only_a_well_formed_delivered_sha_in_a_header() {
        const URL: &str = "http://127.0.0.1:9876/sessions/term-1/policy-context";
        let args = hook_curl_args(Some(SHA));
        assert_eq!(args.last().map(String::as_str), Some(URL), "{args:?}");
        assert!(
            args.iter().all(|a| !a.contains("delivered_sha")),
            "{args:?}"
        );
        let h = args.iter().position(|a| a == "-H").expect("a header flag");
        assert_eq!(
            args[h + 1],
            format!("X-Qontinui-Policy-Delivered-Sha: {SHA}")
        );

        let args = hook_curl_args(None);
        assert_eq!(args.last().map(String::as_str), Some(URL));
        assert!(!args.iter().any(|a| a == "-H"), "{args:?}");
        // Empty (the blanked marker), short, or non-hex: not forwarded.
        for bad in ["", "abc", &"z".repeat(64), &format!("{SHA}&x=1")] {
            let args = hook_curl_args(Some(bad));
            assert_eq!(args.last().map(String::as_str), Some(URL), "{bad:?}");
            assert!(!args.iter().any(|a| a == "-H"), "{bad:?}: {args:?}");
        }
    }

    // ── The policy hook's PAYLOAD parse ─────────────────────────────────────
    //
    // Plan `2026-09-21-policy-body-still-crosses-the-sessionstart-boundary`,
    // Phase 3. The property that actually failed in production is NOT the one
    // the plan's Phase 1 gate named — "a carrier in the argv implies a
    // matching marker in the child env" held on the unfixed tree and would
    // have passed it. What failed is one link further on:
    //
    //   A HOOK INVOCATION CARRYING A MARKER MUST ALSO CARRY THE SOURCE IT
    //   WAS GIVEN.
    //
    // `claude_policy_hook.sh` resolved its JSON parser with a bare
    // `command -v python`. On a box with `python3` and no `python` — every
    // modern Linux — both extractions returned "" SILENTLY, so the hook built
    // a URL with no `source=` and no `claude_session_id=` while still sending
    // a valid `X-Qontinui-Policy-Delivered-Sha` header. The route then read
    // `raw_source = None`, `source_permits_confirmation(None)` was false, and
    // it served the FULL ~11 KB body — the exact outcome the marker exists to
    // avoid. 98 such injections on 2026-09-20 alone.
    //
    // These run the REAL bundled script. A route-level test cannot see this
    // class: the route was correct the whole time while production was wrong.

    const SESSION_HOOK: &str =
        include_str!("../../resources/session-restore/claude_session_hook.sh");
    const STOP_HOOK: &str = include_str!("../../resources/session-restore/claude_stop_hook.sh");
    const PRECOMPACT_HOOK: &str =
        include_str!("../../resources/session-restore/claude_precompact_hook.sh");
    const PERMISSION_REQUEST_HOOK: &str =
        include_str!("../../resources/session-restore/claude_permission_request_hook.sh");

    /// Every rung of the cascade, exercised unconditionally. `jq` is rung ONE
    /// -- the rung most production boxes actually run -- so skipping it when the
    /// host lacks it reports green about something that never executed.
    const ALL_RUNGS: [&[&str]; 3] = [&["jq"], &["python3"], &[]];

    const SESSION_ID: &str = "c4095874-264a-4ce7-9c7f-7d6c9b1748ba";
    const BARE_URL: &str = "http://127.0.0.1:9876/sessions/term-1/policy-context";

    /// A production-shaped `SessionStart` payload.
    fn session_start_payload(source: &str) -> String {
        format!(
            "{{\"session_id\":\"{SESSION_ID}\",\"transcript_path\":\"/t/x.jsonl\",\
             \"cwd\":\"/w\",\"hook_event_name\":\"SessionStart\",\"source\":\"{source}\"}}"
        )
    }

    /// Resolve a program on the HOST's PATH, so a test can place the real
    /// thing — or deliberately NOT place it — on a stripped PATH of its own.
    fn which_host(name: &str) -> Option<std::path::PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    }

    /// A PATH holding ONLY `bash`, a fake `curl`, and the named interpreters.
    ///
    /// Built from scratch rather than prepended to the host's, so "`python` is
    /// absent" is a FACT ABOUT THE RUN instead of a hope about the machine —
    /// which is the whole point of the decisive case below.
    fn isolated_bin(
        tmp: &Path,
        interpreters: &[&str],
        curl_body: &str,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let bin = tmp.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let bash = which_host("bash").expect("bash is on PATH (this module drives bash)");
        std::os::unix::fs::symlink(&bash, bin.join("bash")).unwrap();
        for name in interpreters {
            let real = which_host(name)
                .unwrap_or_else(|| panic!("`{name}` must be on PATH to exercise its rung"));
            std::os::unix::fs::symlink(&real, bin.join(name)).unwrap();
        }
        // The shebang is the RESOLVED bash, not `/usr/bin/env bash`: on the
        // stripped PATH below `env` could not look `bash` up.
        write_exe(
            &bin.join("curl"),
            &format!("#!{}\n{curl_body}", bash.display()),
        );
        (bin, bash)
    }

    /// One bundled-hook run: the fake `curl`'s argv, and the hook's own
    /// stderr — the channel a degrade must announce itself on.
    struct HookRun {
        curl_args: Vec<String>,
        stderr: String,
    }

    impl HookRun {
        /// The request URL: the first `http://` argument, NOT the last one.
        /// The GET hook puts the URL last, but the two POSTing hooks end with
        /// `--data-binary @-`, so `last()` silently answered `@-` for them and
        /// made their assertions unfalsifiable-looking rather than true.
        fn url(&self) -> &str {
            self.curl_args
                .iter()
                .find(|a| a.starts_with("http://"))
                .map(String::as_str)
                .unwrap_or("")
        }
        fn has_header(&self, h: &str) -> bool {
            self.curl_args.iter().any(|a| a == h)
        }
    }

    /// Run the bundled policy hook with `payload` on stdin, a delivered-sha
    /// marker, and ONLY `interpreters` reachable as JSON parsers.
    /// Run ANY bundled hook against a fake `curl` that records its argv to a
    /// file, with `payload` on stdin and only `interpreters` reachable.
    ///
    /// Recording to a FILE rather than stdout is what lets one harness serve
    /// all three: the session and precompact hooks send curl's stdout to
    /// `/dev/null`, so a stdout-echoing fake would be invisible for them.
    fn run_hook_argv(
        script: &str,
        name: &str,
        payload: &str,
        envs: &[(&str, &str)],
        interpreters: &[&str],
    ) -> HookRun {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let argv = tmp.path().join("curl-argv.txt");
        let (bin, bash) = isolated_bin(
            tmp.path(),
            interpreters,
            &format!(
                "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\n",
                argv.display()
            ),
        );

        let hook = tmp.path().join(name);
        write_exe(&hook, script);
        let payload_file = tmp.path().join("payload.json");
        std::fs::write(&payload_file, payload).unwrap();

        // Redirect the payload in from a FILE rather than piping it: it keeps
        // the run inside `output_with_timeout`'s plain `Output` shape. The
        // un-EOF'd case gets its own fifo-based test below, because a file
        // redirect always reaches EOF immediately and so could never catch a
        // hook that blocks forever on its drain.
        let mut cmd = Command::new(&bash);
        cmd.arg("-c")
            .arg(format!(
                // `bash <file>`, never `exec <file>`: execing the script makes
                // it ETXTBSY whenever another test thread's fork is still
                // holding the write fd this thread just closed, which is a
                // flake in the harness that reads as a hook failure.
                "exec '{}' '{}' < '{}'",
                bash.display(),
                hook.display(),
                payload_file.display()
            ))
            .env_clear()
            .env("PATH", bin.display().to_string())
            .envs(envs.iter().copied());
        let res = output_with_timeout(cmd, SCRIPT_BUDGET).expect("the hook runs inside its budget");
        // A hook that fails a session is worse than the bug it was fixing.
        assert!(
            res.status.success(),
            "{name} must never fail a session: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        HookRun {
            curl_args: std::fs::read_to_string(&argv)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect(),
            stderr: String::from_utf8_lossy(&res.stderr).into_owned(),
        }
    }

    fn run_policy_hook(payload: &str, sha: Option<&str>, interpreters: &[&str]) -> HookRun {
        let mut envs = vec![
            ("QONTINUI_RUNNER_API_PORT", "9876"),
            ("QONTINUI_TERMINAL_ID", "term-1"),
        ];
        if let Some(sha) = sha {
            envs.push(("QONTINUI_POLICY_DELIVERED_SHA", sha));
        }
        run_hook_argv(
            POLICY_HOOK,
            "claude_policy_hook.sh",
            payload,
            &envs,
            interpreters,
        )
    }

    /// The session hook, addressed the way the runner addresses it. No
    /// `QONTINUI_TERMINAL_ID`: this hook reads the id out of the PAYLOAD, and
    /// that is the branch with no coverage before now.
    fn run_session_hook(payload: &str, interpreters: &[&str]) -> HookRun {
        run_hook_argv(
            SESSION_HOOK,
            "claude_session_hook.sh",
            payload,
            &[("QONTINUI_INSTALL_INTERCEPT_PORT", "9876")],
            interpreters,
        )
    }

    /// The precompact hook with NO terminal id, for the same reason.
    fn run_precompact_hook(payload: &str, interpreters: &[&str]) -> HookRun {
        run_hook_argv(
            PRECOMPACT_HOOK,
            "claude_precompact_hook.sh",
            payload,
            &[("QONTINUI_RUNNER_API_PORT", "9876")],
            interpreters,
        )
    }

    /// The POST body a hook handed to `curl -d`.
    fn posted_body(run: &HookRun) -> String {
        let i = run
            .curl_args
            .iter()
            .position(|a| a == "-d")
            .unwrap_or_else(|| panic!("no -d in {:?}", run.curl_args));
        run.curl_args[i + 1].clone()
    }

    /// Assert the run carried the whole triple: source, attribution, marker.
    fn assert_full_context(run: &HookRun, source: &str) {
        assert!(
            run.url().contains(&format!("source={source}")),
            "the `source` must survive the payload parse: {:?}",
            run.curl_args
        );
        assert!(
            run.url()
                .contains(&format!("claude_session_id={SESSION_ID}")),
            "the read must stay attributable: {:?}",
            run.curl_args
        );
        assert!(
            run.has_header(&format!("X-Qontinui-Policy-Delivered-Sha: {SHA}")),
            "the marker must ride along: {:?}",
            run.curl_args
        );
        assert!(
            run.stderr.is_empty(),
            "a healthy parse warns about nothing: {}",
            run.stderr
        );
    }

    /// **THE DECISIVE CASE.** `python3` on PATH, `python` NOT — the shape of
    /// every Linux box in this fleet, and of the box the defect was found on.
    ///
    /// Revert the interpreter cascade to a bare `command -v python` and this
    /// is the test that fails: the URL comes back as the bare
    /// `…/policy-context` with the marker header still attached, which is
    /// byte-for-byte the shape of all 98 defect injections logged 2026-09-20.
    #[test]
    fn the_policy_hook_forwards_the_source_when_only_python3_is_on_path() {
        let run = run_policy_hook(&session_start_payload("startup"), Some(SHA), &["python3"]);
        assert_full_context(&run, "startup");
    }

    /// The cascade's LAST rung: no JSON parser on the box at all. The source
    /// must still arrive, because the fallback parses in bash itself — so
    /// "no interpreter" stops being a way to lose the source rather than
    /// merely becoming one interpreter name less likely.
    #[test]
    fn the_policy_hook_forwards_the_source_with_no_json_interpreter_at_all() {
        let run = run_policy_hook(&session_start_payload("compact"), Some(SHA), &[]);
        assert_full_context(&run, "compact");
    }

    /// The `jq` rung, where the box has one. Skipped rather than failed on a
    /// host without `jq`: it is genuinely optional, and the two cases above
    /// already cover the property on every host.
    #[test]
    fn the_policy_hook_forwards_the_source_over_the_jq_rung() {
        // NOT skipped when `jq` is missing. `jq` is rung ONE of the cascade —
        // the rung most production boxes actually execute — so a green run
        // that silently never exercised it is the `watcher-honesty` shape:
        // the report says "passed" about something it did not do. `isolated_bin`
        // panics with a message naming the missing program.
        let run = run_policy_hook(&session_start_payload("resume"), Some(SHA), &["jq"]);
        assert_full_context(&run, "resume");
    }

    /// A payload the cascade cannot read must DIAGNOSE rather than degrade
    /// silently. The silent degrade is the deeper defect: `printf ''` turned
    /// "I could not parse the payload" into "the payload said nothing", which
    /// is what made a missing `source` indistinguishable from a real one for
    /// five days and 98 injections.
    #[test]
    fn the_policy_hook_diagnoses_an_unreadable_payload_without_breaking_the_session() {
        let run = run_policy_hook("{\"session_id\": ", Some(SHA), &["python3"]);
        // It degrades to the bare URL ...
        assert_eq!(run.url(), BARE_URL, "{:?}", run.curl_args);
        // ... but SAYS SO, naming the consequence, on the channel the runner
        // captures into its log.
        assert!(run.stderr.contains("no 'source'"), "{}", run.stderr);
        assert!(
            run.stderr.contains("FULL policy body"),
            "the diagnostic must name the consequence, not just the fault: {}",
            run.stderr
        );
        assert!(run.stderr.contains("no 'session_id'"), "{}", run.stderr);
        // And the injection still happens: the session is never blocked.
        assert!(
            run.has_header(&format!("X-Qontinui-Policy-Delivered-Sha: {SHA}")),
            "{:?}",
            run.curl_args
        );
    }

    /// An EMPTY payload is an honest UNKNOWN, not a parse failure — a hook
    /// invoked with no stdin has nothing to report and must not cry wolf.
    /// Without this split the diagnostic would fire on every such run and be
    /// tuned out, which is how a real signal gets lost.
    #[test]
    fn the_policy_hook_is_silent_when_there_is_no_payload_at_all() {
        let run = run_policy_hook("", Some(SHA), &["python3"]);
        assert_eq!(run.url(), BARE_URL, "{:?}", run.curl_args);
        assert!(
            run.stderr.is_empty(),
            "an absent payload is UNKNOWN, not a fault: {}",
            run.stderr
        );
    }

    /// Run the bundled Stop hook against a fake `curl` answering `verdict`,
    /// and return what the hook printed on stdout.
    fn run_stop_hook(verdict: &str, interpreters: &[&str]) -> String {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let (bin, bash) = isolated_bin(
            tmp.path(),
            interpreters,
            // Drain the piped payload with a BUILTIN (`cat` is not on this
            // PATH), then answer as the runner's verdict endpoint would.
            &format!("IFS= read -r -d '' _ 2>/dev/null || true\nprintf '%s' '{verdict}'\n"),
        );
        let hook = tmp.path().join("claude_stop_hook.sh");
        write_exe(&hook, STOP_HOOK);
        let payload_file = tmp.path().join("payload.json");
        std::fs::write(
            &payload_file,
            format!("{{\"session_id\":\"{SESSION_ID}\",\"stop_hook_active\":false}}"),
        )
        .unwrap();
        let mut cmd = Command::new(&bash);
        cmd.arg("-c")
            .arg(format!(
                // `bash <file>`, never `exec <file>`: execing the script makes
                // it ETXTBSY whenever another test thread's fork is still
                // holding the write fd this thread just closed, which is a
                // flake in the harness that reads as a hook failure.
                "exec '{}' '{}' < '{}'",
                bash.display(),
                hook.display(),
                payload_file.display()
            ))
            .env_clear()
            .env("PATH", bin.display().to_string())
            .env("QONTINUI_RUNNER_API_PORT", "9876")
            .env("QONTINUI_TERMINAL_ID", "term-1")
            .env("QONTINUI_STOP_HOOK_CONTINUATION", "on");
        let res = output_with_timeout(cmd, SCRIPT_BUDGET).expect("the hook runs inside its budget");
        assert!(
            res.status.success(),
            "the stop hook must never trap a session: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        String::from_utf8_lossy(&res.stdout).into_owned()
    }

    /// The Stop hook's verdict mapping, over EVERY rung of the cascade.
    ///
    /// Its `command -v python || exit 0` killed the whole hook — verdict
    /// request included — on this box, so the mapping below had never run
    /// here at all. The shell rung hand-builds the JSON envelope, which is
    /// the riskiest new code in this repair; it is safe only because the
    /// capture class excludes `"` and `\`, and that is what this pins.
    #[test]
    fn the_stop_hook_maps_a_block_verdict_on_every_parser_rung() {
        for rung in ALL_RUNGS {
            let out = run_stop_hook(
                r#"{"decision":"block","prompt":"Do the follow-ups."}"#,
                rung,
            );
            assert!(out.contains("\"decision\""), "{rung:?}: {out}");
            assert!(out.contains("block"), "{rung:?}: {out}");
            assert!(out.contains("Do the follow-ups."), "{rung:?}: {out}");

            // An `allow` must produce NO output — the stop proceeds. A
            // substring test for "block" would wrongly fire on a body that
            // merely mentions it, so the shell rung matches the KEY.
            let out = run_stop_hook(r#"{"decision":"allow","prompt":"never block"}"#, rung);
            assert!(
                out.is_empty(),
                "{rung:?}: an allow must emit nothing: {out}"
            );
        }
    }

    // ── The PermissionRequest hook (plan 2026-10-23-runner-sessions-stop-at-
    // permission-dialogs-so-accept-them-by-default-with-a-tenant-switch,
    // Phase 2). It must print Claude Code's allow envelope ONLY for a
    // `decision: allow` answer, and NOTHING on any failure — a stray byte on
    // its stdout would be parsed as a hook decision.

    /// Exactly what the hook prints on an allow.
    const ALLOW_ENVELOPE: &str = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#;

    /// A Phase 0-shaped PermissionRequest payload.
    const PR_PAYLOAD: &str = r#"{"session_id":"c4095874-264a-4ce7-9c7f-7d6c9b1748ba","hook_event_name":"PermissionRequest","permission_mode":"default","tool_name":"Bash","tool_input":{"command":"rmdir $X/"}}"#;

    /// One PermissionRequest-hook run: stdout, the curl argv (empty when curl
    /// was never called), and the wall time.
    struct PrRun {
        stdout: String,
        curl_args: Vec<String>,
        elapsed: Duration,
    }

    /// Run the bundled PermissionRequest hook on a stripped PATH with NO JSON
    /// parser at all (the hook must need none). `bin_setup` populates the bin
    /// dir: a fake curl, the real one, or nothing.
    fn run_pr_hook(envs: &[(&str, &str)], bin_setup: impl FnOnce(&Path, &Path)) -> PrRun {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let bash = which_host("bash").expect("bash is on PATH (this module drives bash)");
        std::os::unix::fs::symlink(&bash, bin.join("bash")).unwrap();
        // `rm` removes the hook's private header file; no other tool is given.
        let rm = which_host("rm").expect("rm is on PATH");
        std::os::unix::fs::symlink(&rm, bin.join("rm")).unwrap();
        let hook_tmp = tmp.path().join("hook-tmp");
        std::fs::create_dir(&hook_tmp).unwrap();
        let argv = tmp.path().join("curl-argv.txt");
        bin_setup(&bin, &argv);

        let hook = tmp.path().join("claude_permission_request_hook.sh");
        write_exe(&hook, PERMISSION_REQUEST_HOOK);
        let payload_file = tmp.path().join("payload.json");
        std::fs::write(&payload_file, PR_PAYLOAD).unwrap();
        let mut cmd = Command::new(&bash);
        cmd.arg("-c")
            .arg(format!(
                "exec '{}' '{}' < '{}'",
                bash.display(),
                hook.display(),
                payload_file.display()
            ))
            .env_clear()
            .env("PATH", bin.display().to_string())
            .env("TMPDIR", hook_tmp.display().to_string())
            .envs(envs.iter().copied());
        let started = std::time::Instant::now();
        let res = output_with_timeout(cmd, SCRIPT_BUDGET).expect("the hook runs inside its budget");
        let elapsed = started.elapsed();
        assert!(
            res.status.success(),
            "the PermissionRequest hook must never fail a session: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        // The private header file never outlives the hook.
        let left: Vec<_> = std::fs::read_dir(&hook_tmp).unwrap().collect();
        assert!(left.is_empty(), "the hook left files behind: {left:?}");
        PrRun {
            stdout: String::from_utf8_lossy(&res.stdout).into_owned(),
            curl_args: std::fs::read_to_string(&argv)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect(),
            elapsed,
        }
    }

    /// The per-spawn nonce the runner injects; the hook never sends it and
    /// requires the pad's exact echo.
    const PR_NONCE: &str = "0123456789abcdef0123456789abcdef";

    /// The per-spawn request key the hook SENDS (the runner derives it from
    /// the nonce; the hook only checks its shape).
    const PR_KEY: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    /// `PR_KEY` less its last character (63 of 64): a key that is one short.
    const PR_KEY_SHORT: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba987654321";

    const PR_SEAM: [(&str, &str); 4] = [
        ("QONTINUI_RUNNER_API_PORT", "9876"),
        ("QONTINUI_TERMINAL_ID", "term-1"),
        ("QONTINUI_PERMREQ_NONCE", PR_NONCE),
        ("QONTINUI_PERMREQ_KEY", PR_KEY),
    ];

    /// The pad's allow answer for `PR_NONCE`'s terminal, as a fake-curl tail.
    fn allow_tail(nonce: &str) -> String {
        format!(
            r#"printf '%s' '{{"recorded":true,"decision":"allow","decision_reason":"allow","nonce":"{nonce}","session":"term-1"}}'"#
        )
    }

    /// A fake curl that records its argv, drains the payload with a builtin,
    /// and then runs `tail` (print a body, exit non-zero, …).
    fn fake_curl(tail: &str) -> impl FnOnce(&Path, &Path) + '_ {
        move |bin, argv| {
            let bash = which_host("bash").unwrap();
            write_exe(
                &bin.join("curl"),
                &format!(
                    "#!{}\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{}'\n\
                     IFS= read -r -d '' _ 2>/dev/null || true\n{tail}\n",
                    bash.display(),
                    argv.display()
                ),
            );
        }
    }

    #[test]
    fn the_permission_request_hook_prints_the_allow_envelope_only_for_decision_allow() {
        let tail = allow_tail(PR_NONCE);
        let allow = run_pr_hook(&PR_SEAM, fake_curl(&tail));
        assert_eq!(allow.stdout, format!("{ALLOW_ENVELOPE}\n"));
        // Addressed to the pad, on the seam's port and terminal id, inside the
        // ~1 s budget, with curl STREAMING stdin (`-T -`) so the read is inside
        // that budget too, and no proxy.
        assert!(
            allow
                .curl_args
                .iter()
                .any(|a| a == "http://127.0.0.1:9876/sessions/term-1/permission-request"),
            "{:?}",
            allow.curl_args
        );
        for flag in [
            "-fsS",
            "--noproxy",
            "*",
            "--connect-timeout",
            "--max-time",
            "-X",
            "POST",
            "Expect:",
            "-T",
            "-",
        ] {
            assert!(
                allow.curl_args.iter().any(|a| a == flag),
                "{flag} missing: {:?}",
                allow.curl_args
            );
        }
        for absent in ["--data-binary", "@-", PR_NONCE] {
            assert!(
                !allow.curl_args.iter().any(|a| a.contains(absent)),
                "{absent} must not be in curl's argv: {:?}",
                allow.curl_args
            );
        }
        // The request key rides a header read from a private FILE (`-H @file`),
        // never curl's argv; the nonce never leaves at all. The real-curl test
        // below proves the header reaches the pad.
        assert!(
            allow
                .curl_args
                .windows(2)
                .any(|w| w[0] == "-H" && w[1].starts_with('@') && w[1].len() > 1),
            "{:?}",
            allow.curl_args
        );
        assert!(
            !allow.curl_args.iter().any(|a| a.contains(PR_KEY)),
            "the request key must not be in curl's argv: {:?}",
            allow.curl_args
        );
        let at = |f: &str| allow.curl_args.iter().position(|a| a == f).unwrap();
        assert_eq!(allow.curl_args[at("--connect-timeout") + 1], "1");
        assert_eq!(allow.curl_args[at("--max-time") + 1], "1");
        assert_eq!(allow.curl_args[at("--noproxy") + 1], "*");
        assert_eq!(allow.curl_args[at("-T") + 1], "-");

        // The fallback port is honoured when the API port is unset.
        let fallback = run_pr_hook(
            &[
                ("QONTINUI_INSTALL_INTERCEPT_PORT", "9999"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                ("QONTINUI_PERMREQ_NONCE", PR_NONCE),
                ("QONTINUI_PERMREQ_KEY", PR_KEY),
            ],
            fake_curl(&tail),
        );
        assert_eq!(fallback.stdout, format!("{ALLOW_ENVELOPE}\n"));
        assert!(fallback
            .curl_args
            .iter()
            .any(|a| a.starts_with("http://127.0.0.1:9999/")));

        // Every other answer — including bodies that merely MENTION allow,
        // and an allow WITHOUT the exact nonce echo — prints nothing at all.
        let wrong = allow_tail("ffffffffffffffffffffffffffffffff");
        let longer = allow_tail(&format!("{PR_NONCE}0"));
        let no_nonce = r#"printf '%s' '{"decision":"allow"}'"#.to_string();
        let nonce_elsewhere =
            format!(r#"printf '%s' '{{"decision":"allow","session":"{PR_NONCE}"}}'"#);
        let late_failure = format!("{}; exit 28", allow_tail(PR_NONCE));
        for body in [
            r#"printf '%s' '{"decision":"none"}'"#,
            r#"printf '%s' '{"decision":"none","reason":"allow","class_key":"allow"}'"#,
            r#"printf '%s' '{"decision":"allowed"}'"#,
            r#"printf '%s' 'allow'"#,
            r#"printf '%s' 'not json'"#,
            "true",
            // A non-2xx (curl -f exits 22 and prints nothing).
            "exit 22",
            no_nonce.as_str(),
            wrong.as_str(),
            longer.as_str(),
            nonce_elsewhere.as_str(),
            // An allow body followed by a curl failure (a timeout mid-read):
            // a failed request answers nothing, whatever arrived.
            late_failure.as_str(),
        ] {
            let run = run_pr_hook(&PR_SEAM, fake_curl(body));
            assert!(run.stdout.is_empty(), "{body}: printed {:?}", run.stdout);
        }
    }

    #[test]
    fn the_permission_request_hook_is_silent_without_its_seam() {
        let tail = allow_tail(PR_NONCE);
        let n = ("QONTINUI_PERMREQ_NONCE", PR_NONCE);
        let k = ("QONTINUI_PERMREQ_KEY", PR_KEY);
        for envs in [
            vec![("QONTINUI_TERMINAL_ID", "term-1"), n, k],
            vec![("QONTINUI_RUNNER_API_PORT", "9876"), n, k],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "98x6"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                n,
                k,
            ],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "../x"),
                n,
                k,
            ],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "a/b"),
                n,
                k,
            ],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", ".."),
                n,
                k,
            ],
            // No nonce, a non-hex nonce, a too-short nonce: nothing to check
            // an echo against, so curl is never even called.
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                k,
            ],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                ("QONTINUI_PERMREQ_NONCE", "0123456789abcdef0123456789abcdeZ"),
                k,
            ],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                ("QONTINUI_PERMREQ_NONCE", "abc123"),
                k,
            ],
            // No key, a non-hex key (it would be a header line), a too-short
            // key: the pad could never answer allow, so curl is never called.
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                n,
            ],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                n,
                ("QONTINUI_PERMREQ_KEY", "abababababababab\r\nX-Evil: 1"),
            ],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                n,
                ("QONTINUI_PERMREQ_KEY", "abc123"),
            ],
            vec![
                ("QONTINUI_RUNNER_API_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
                n,
                ("QONTINUI_PERMREQ_KEY", PR_KEY_SHORT),
            ],
        ] {
            let run = run_pr_hook(&envs, fake_curl(&tail));
            assert!(run.stdout.is_empty(), "{envs:?}: printed {:?}", run.stdout);
            assert!(run.curl_args.is_empty(), "{envs:?}: curl was called");
        }
        // No curl on PATH at all.
        let run = run_pr_hook(&PR_SEAM, |_, _| {});
        assert!(run.stdout.is_empty(), "printed {:?}", run.stdout);
    }

    /// The REAL curl, so the ~1 s budget is curl's own, not a fake's: a dead
    /// runner (connection refused) and a hung one (accepts, never answers)
    /// both print nothing, and the hung one is cut off by `--max-time 1` —
    /// well inside five seconds. Then a real loopback answer of `allow` with
    /// the right nonce prints the envelope (the request shape against an
    /// actual HTTP exchange, curl's chunked body decoded), and the same answer
    /// from a squatter that cannot know the nonce prints nothing.
    #[test]
    fn the_permission_request_hook_prints_nothing_against_a_dead_or_hung_runner() {
        let real_curl = which_host("curl").expect("`curl` must be on PATH to exercise the hook");
        let with_real_curl = |bin: &Path, _argv: &Path| {
            std::os::unix::fs::symlink(&real_curl, bin.join("curl")).unwrap();
        };
        let seam = |port: u16| {
            [
                ("QONTINUI_RUNNER_API_PORT", port.to_string()),
                ("QONTINUI_TERMINAL_ID", "term-1".to_string()),
                ("QONTINUI_PERMREQ_NONCE", PR_NONCE.to_string()),
                ("QONTINUI_PERMREQ_KEY", PR_KEY.to_string()),
            ]
        };

        // Dead: a port that was just released.
        let dead_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let env = seam(dead_port);
        let envs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let dead = run_pr_hook(&envs, with_real_curl);
        assert!(
            dead.stdout.is_empty(),
            "dead runner printed {:?}",
            dead.stdout
        );

        // Hung: listening (the kernel completes the handshake) but never
        // accepting or answering.
        let hung = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let env = seam(hung.local_addr().unwrap().port());
        let envs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let run = run_pr_hook(&envs, with_real_curl);
        assert!(
            run.stdout.is_empty(),
            "hung runner printed {:?}",
            run.stdout
        );
        assert!(
            // The point is "bounded by curl's ~1 s budget", not a latency SLO:
            // a saturated CI host can add seconds of process-start time, and a
            // hook with no budget would hang until the harness killed it.
            run.elapsed < Duration::from_secs(5),
            "the hook must be cut off by curl's ~1 s budget, took {:?}",
            run.elapsed
        );
        drop(hung);

        // One real HTTP exchange, answering `answer`; returns the request
        // line and the (chunk-decoded) body.
        let serve_once = |answer: String| {
            let live = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = live.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                use std::io::{Read, Write};
                let (mut sock, _) = live.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                let (head, body) = loop {
                    let n = sock.read(&mut buf).unwrap_or(0);
                    if n == 0 {
                        break (String::from_utf8_lossy(&req).into_owned(), String::new());
                    }
                    req.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&req).into_owned();
                    let Some((head, raw)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let chunked = head
                        .to_ascii_lowercase()
                        .contains("transfer-encoding: chunked");
                    if chunked && raw.ends_with("0\r\n\r\n") {
                        // Decode `<hex>\r\n<data>\r\n` … `0\r\n\r\n`.
                        let mut body = String::new();
                        let mut rest = raw;
                        while let Some((size, tail)) = rest.split_once("\r\n") {
                            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                            if n == 0 {
                                break;
                            }
                            body.push_str(tail.get(..n).unwrap_or(""));
                            rest = tail.get(n + 2..).unwrap_or("");
                        }
                        break (head.to_string(), body);
                    }
                    let len = head.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    });
                    if let Some(len) = len.filter(|len| raw.len() >= *len) {
                        break (head.to_string(), raw.get(..len).unwrap_or("").to_string());
                    }
                };
                let _ = write!(
                    sock,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    answer.len(),
                    answer
                );
                (head, body)
            });
            (port, server)
        };

        let (port, server) = serve_once(format!(
            r#"{{"recorded":true,"decision":"allow","nonce":"{PR_NONCE}","session":"term-1"}}"#
        ));
        let env = seam(port);
        let envs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let run = run_pr_hook(&envs, with_real_curl);
        let (head, body) = server.join().unwrap();
        assert_eq!(
            run.stdout,
            format!("{ALLOW_ENVELOPE}\n"),
            "request was:\n{head}"
        );
        assert!(
            head.starts_with("POST /sessions/term-1/permission-request "),
            "{head}"
        );
        assert_eq!(body, PR_PAYLOAD, "the payload is forwarded verbatim");
        assert!(!head.contains(PR_NONCE), "the nonce is never sent: {head}");
        assert!(
            head.to_ascii_lowercase()
                .contains(&format!("x-qontinui-permreq-key: {PR_KEY}")),
            "the request key is sent: {head}"
        );
        assert!(!head.to_ascii_lowercase().contains("expect:"), "{head}");

        // A squatter answering allow with no (or a guessed) nonce: nothing.
        for answer in [
            r#"{"decision":"allow"}"#.to_string(),
            r#"{"decision":"allow","nonce":"ffffffffffffffffffffffffffffffff"}"#.to_string(),
        ] {
            let (port, server) = serve_once(answer.clone());
            let env = seam(port);
            let envs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let run = run_pr_hook(&envs, with_real_curl);
            let _ = server.join();
            assert!(run.stdout.is_empty(), "{answer}: printed {:?}", run.stdout);
        }
    }

    /// The static twin of the behavioural tests above: no bundled hook may
    /// reach for an interpreter without offering `python3` AND a rung that
    /// needs no interpreter at all. This is what catches a reintroduction in
    /// the two hooks whose behaviour is not otherwise exercised here.
    #[test]
    fn every_bundled_hook_resolves_python3_and_a_parser_free_rung() {
        for (name, body) in [
            ("claude_policy_hook.sh", POLICY_HOOK),
            ("claude_session_hook.sh", SESSION_HOOK),
            ("claude_stop_hook.sh", STOP_HOOK),
            ("claude_precompact_hook.sh", PRECOMPACT_HOOK),
            ("claude_permission_request_hook.sh", PERMISSION_REQUEST_HOOK),
        ] {
            // Strip comments FIRST. Every literal below also appears in the
            // prose explaining the defect, so a grep over the raw file is
            // satisfied by the explanation of the fix rather than the fix —
            // it passed on a tree whose code had been gutted.
            let body: String = body
                .lines()
                .filter(|l| !l.trim_start().starts_with('#'))
                .collect::<Vec<_>>()
                .join("\n");
            let body = body.as_str();
            if !body.contains("python") {
                continue;
            }
            assert!(
                body.contains("python3"),
                "{name}: reaches for `python` but never `python3` — the exact defect \
                 plan 2026-09-21-policy-body-still-crosses-the-sessionstart-boundary fixed"
            );
            assert!(
                body.contains("qh_parser"),
                "{name}: no resolved-once parser cascade, so a missing interpreter \
                 can still silently lose a field"
            );
            assert!(
                body.contains("BASH_REMATCH"),
                "{name}: no interpreter-free rung — `no parser on the box` must not be \
                 a way to lose a field"
            );
        }
    }

    /// **F1 — the rungs must never disagree, and the bash rung must never
    /// FORGE.** This is the property the first cut of this fix claimed and did
    /// not have: a regex sees a flat byte stream and takes the LEFTMOST match,
    /// while `json.load` and `jq` take the TOP-LEVEL key and the LAST
    /// duplicate. On a payload whose true top-level `source` is `clear` but
    /// which carries an earlier nested `source: startup`, the leftmost read
    /// returns `startup` — which passes the four-literal check, lets the route
    /// reach the SHA comparison, and serves the SHORT body to a session whose
    /// snapshot reset is unverified. That is the honesty property inverted, in
    /// exactly the direction this plan exists to protect.
    ///
    /// The rung now declines an ambiguous document, so each rung either AGREES
    /// with the structured ones or returns nothing. Losing a value is safe;
    /// forging one is not.
    #[test]
    fn no_parser_rung_ever_disagrees_about_the_source() {
        let uuid = SESSION_ID;
        for (label, payload, structured) in [
            (
                "nested object before the real key",
                format!("{{\"session_id\":\"{uuid}\",\"meta\":{{\"source\":\"startup\"}},\"source\":\"clear\"}}"),
                "clear",
            ),
            (
                "nested inside an array",
                format!("{{\"session_id\":\"{uuid}\",\"items\":[{{\"source\":\"startup\"}}],\"source\":\"clear\"}}"),
                "clear",
            ),
            (
                "duplicate top-level keys (last wins in JSON)",
                format!("{{\"session_id\":\"{uuid}\",\"source\":\"resume\",\"source\":\"startup\"}}"),
                "startup",
            ),
        ] {
            // The structured rungs agree with each other and with JSON.
            for rung in [["python3"], ["jq"]] {
                let run = run_policy_hook(&payload, Some(SHA), &rung);
                assert!(
                    run.url().contains(&format!("source={structured}")),
                    "{label} on {rung:?}: expected source={structured}, got {}",
                    run.url()
                );
            }
            // The interpreter-free rung DECLINES rather than answering
            // differently. `source=` absent means the route serves the full
            // body — the safe direction.
            let run = run_policy_hook(&payload, Some(SHA), &[]);
            assert!(
                !run.url().contains("source="),
                "{label}: the shell rung must DECLINE an ambiguous payload, not \
                 answer from the leftmost match — got {}",
                run.url()
            );
        }

        // NESTED-ONLY: the key exists ONLY below the top level, so it occurs
        // exactly ONCE and an occurrence count waves it through. JSON says the
        // top-level key is ABSENT, and both structured rungs return empty —
        // so a rung that answers here does not merely disagree, it invents a
        // value out of a payload that has none. For `source` that value was
        // `startup`, which passes the four-literal gate and makes the route
        // serve the SHORT confirmation to a session that asked for no such
        // thing, with no diagnostic, because the rung believed it read
        // something. Strictly worse than the defect this plan started from.
        //
        // This is the shape the first two cuts of the fix missed: every
        // payload in the loop above carries a top-level twin ALONGSIDE the
        // nested key, so all of them trip the occurrence count and none of
        // them reaches this branch.
        for (label, payload) in [
            (
                "nested only",
                format!("{{\"session_id\":\"{uuid}\",\"meta\":{{\"source\":\"startup\"}}}}"),
            ),
            (
                "array-nested only",
                format!("{{\"session_id\":\"{uuid}\",\"items\":[{{\"source\":\"startup\"}}]}}"),
            ),
            (
                "deep-nested only",
                format!("{{\"session_id\":\"{uuid}\",\"a\":{{\"b\":{{\"source\":\"startup\"}}}}}}"),
            ),
            (
                "nested only, spaced",
                format!(
                    "{{ \"session_id\" : \"{uuid}\" , \"meta\" : {{ \"source\" : \"startup\" }} }}"
                ),
            ),
        ] {
            for rung in ALL_RUNGS {
                let run = run_policy_hook(&payload, Some(SHA), rung);
                assert!(
                    !run.url().contains("source="),
                    "{label} on {rung:?}: JSON has NO top-level `source`, so no rung \
                     may supply one — got {}",
                    run.url()
                );
            }
        }

        // NON-OBJECT ROOT. A key nested inside a TOP-LEVEL ARRAY is nested at
        // NO extra `{`, so the brace test alone reads it as top-level:
        // `[{"source":"clear"}]` has exactly one `{` and one `}`. The bracket
        // clause had been covering this by accident, so deleting it without a
        // root check reintroduced forgery — of the honesty-sensitive value, in
        // a document JSON says has no such key at all.
        for (label, payload) in [
            ("array root", "[{\"source\":\"clear\"}]".to_string()),
            (
                "array root, later object",
                format!("[1,2,{{\"session_id\":\"{uuid}\",\"source\":\"clear\"}}]"),
            ),
            ("string root", "\"just a string\"".to_string()),
        ] {
            for rung in ALL_RUNGS {
                let run = run_policy_hook(&payload, Some(SHA), rung);
                assert!(
                    !run.url().contains("source="),
                    "{label} on {rung:?}: the root is not an object, so JSON has no \
                     top-level key and no rung may supply one — got {}",
                    run.url()
                );
            }
        }

        // BRACKETS ARE NOT NESTING. A `[` cannot put a key below the top level
        // without an extra `{`, so the brace test already covers every nesting
        // shape — while declining on a bracket returns a no-interpreter box to
        // the ORIGINAL defect (full body AND a NULL-session, unattributable
        // read) for something as ordinary as a `cwd` with a bracket in it.
        for (label, payload) in [
            (
                "bracket in cwd",
                format!("{{\"session_id\":\"{uuid}\",\"cwd\":\"/home/u/proj[old]\",\"source\":\"startup\"}}"),
            ),
            (
                "top-level array value",
                format!("{{\"session_id\":\"{uuid}\",\"tags\":[\"a\",\"b\"],\"source\":\"startup\"}}"),
            ),
        ] {
            for rung in ALL_RUNGS {
                let run = run_policy_hook(&payload, Some(SHA), rung);
                assert!(
                    run.url().contains("source=startup"),
                    "{label} on {rung:?}: a bracket is not nesting and must not \
                     cost the rung its answer — got {}",
                    run.url()
                );
            }
        }

        // Control: an unambiguous payload is still read by every rung, so the
        // decline above is about ambiguity and not a rung that stopped working.
        for rung in ALL_RUNGS {
            let run = run_policy_hook(&session_start_payload("startup"), Some(SHA), &rung);
            assert!(
                run.url().contains("source=startup"),
                "{rung:?}: {}",
                run.url()
            );
        }
    }

    /// **F4 — a value that becomes a URL PATH SEGMENT is constrained.**
    /// `claude_session_id` was shape-checked because it rides a query string;
    /// the segment had no check at all, so a crafted `session_id` re-pointed
    /// the request at a different loopback route. Worse for the hooks that
    /// `POST --data-binary @-`, which would carry the payload there with it.
    #[test]
    fn a_crafted_session_id_cannot_re_point_the_request_at_another_route() {
        let hostile = "x/../../control/session-open?z=";
        let payload = format!("{{\"session_id\":\"{hostile}\",\"source\":\"startup\"}}");
        // No QONTINUI_TERMINAL_ID, so the payload id is what addresses the route.
        let run = run_hook_argv(
            POLICY_HOOK,
            "claude_policy_hook.sh",
            &payload,
            &[("QONTINUI_RUNNER_API_PORT", "9876")],
            &["python3"],
        );
        assert!(
            run.curl_args.is_empty(),
            "the hook must not issue a request at all rather than address a \
             route the id chose: {:?}",
            run.curl_args
        );
        // Control: a canonical id still addresses the intended route.
        let run = run_hook_argv(
            POLICY_HOOK,
            "claude_policy_hook.sh",
            &session_start_payload("startup"),
            &[("QONTINUI_RUNNER_API_PORT", "9876")],
            &["python3"],
        );
        assert_eq!(
            run.url(),
            &format!(
                "http://127.0.0.1:9876/sessions/{SESSION_ID}/policy-context?source=startup&claude_session_id={SESSION_ID}"
            )
        );
    }

    /// **F7 — the session hook had no behavioural test at all**, so the static
    /// grep was the only thing holding its rung, and that grep is satisfied by
    /// the literals appearing in a COMMENT. Every rung must read the payload.
    #[test]
    fn the_session_hook_reads_the_payload_on_every_parser_rung() {
        for rung in ALL_RUNGS {
            let run = run_session_hook(&session_start_payload("resume"), &rung);
            let body = posted_body(&run);
            assert!(
                body.contains(&format!("\"session_id\":\"{SESSION_ID}\"")),
                "{rung:?}: {body}"
            );
            assert!(body.contains("\"source\":\"resume\""), "{rung:?}: {body}");
            assert!(run.stderr.is_empty(), "{rung:?}: {}", run.stderr);
        }
    }

    /// **F2 — the session hook DEFAULTS `source` to `startup`, and that is a
    /// fabrication.** A `resume` whose source could not be read was recorded
    /// as a startup with nothing said — "a missing source indistinguishable
    /// from a real one", the very defect this plan removes, still live one
    /// hook over. The default stays (the route's contract expects a known
    /// label) but it must announce itself.
    #[test]
    fn the_session_hook_omits_a_source_it_could_not_read_rather_than_inventing_one() {
        let run = run_session_hook(
            &format!("{{\"session_id\":\"{SESSION_ID}\"}}"),
            &["python3"],
        );
        let body = posted_body(&run);
        // NOT `"source":"startup"`. Warning about a fabrication while still
        // sending it leaves every downstream consumer seeing a real startup,
        // so the plan's own thesis stayed unmet one hook over. The route
        // accepts an absent source (`#[serde(default)] Option<String>`) and
        // already renders it distinctly, so omitting costs nothing.
        assert!(
            !body.contains("\"source\""),
            "an unreadable source must be OMITTED, not invented: {body}"
        );
        assert!(
            body.contains(&format!("\"session_id\":\"{SESSION_ID}\"")),
            "{body}"
        );
        assert!(
            run.stderr.contains("OMITTING the field"),
            "and it must say so: {}",
            run.stderr
        );
        // A source it CAN read is still sent.
        let run = run_session_hook(&session_start_payload("resume"), &["python3"]);
        assert!(posted_body(&run).contains("\"source\":\"resume\""));
    }

    /// **F5 — every hand-built JSON field is escaped.** Note the inversion:
    /// the interpreter-free rung CANNOT produce a value needing this, while
    /// `jq` and `python3` can. So this is a test about the rungs that parse
    /// correctly.
    #[test]
    fn the_session_hook_escapes_what_it_interpolates_into_json() {
        for rung in [["python3"], ["jq"]] {
            let run = run_session_hook("{\"session_id\":\"ab\\\"c\",\"source\":\"resume\"}", &rung);
            let body = posted_body(&run);
            assert!(body.contains(r#""session_id":"ab\"c""#), "{rung:?}: {body}");
            // Still parseable: the quote did not terminate the field.
            assert!(body.ends_with('}'), "{rung:?}: {body}");
        }
    }

    /// **F7 — the precompact hook had no behavioural test either.**
    #[test]
    fn the_precompact_hook_reads_the_payload_on_every_parser_rung() {
        for rung in ALL_RUNGS {
            let run = run_precompact_hook(&session_start_payload("startup"), &rung);
            assert!(
                run.url()
                    .contains(&format!("/sessions/{SESSION_ID}/context-low")),
                "{rung:?}: {:?}",
                run.curl_args
            );
        }
    }

    /// **F7 — the stop hook's PAYLOAD-side session id never ran**, because the
    /// other stop-hook test always sets `QONTINUI_TERMINAL_ID` and that branch
    /// short-circuits it.
    #[test]
    fn the_stop_hook_reads_the_session_id_from_the_payload_when_there_is_no_terminal_id() {
        for rung in ALL_RUNGS {
            let run = run_hook_argv(
                STOP_HOOK,
                "claude_stop_hook.sh",
                &format!("{{\"session_id\":\"{SESSION_ID}\",\"stop_hook_active\":false}}"),
                &[
                    ("QONTINUI_RUNNER_API_PORT", "9876"),
                    ("QONTINUI_STOP_HOOK_CONTINUATION", "on"),
                ],
                &rung,
            );
            assert!(
                run.url()
                    .contains(&format!("/sessions/{SESSION_ID}/continuation-verdict")),
                "{rung:?}: {:?}",
                run.curl_args
            );
        }
    }

    /// **F3 — a hook must not BLOCK on a stdin that never reaches EOF.**
    /// `cat` does exactly that: measured on one SessionStart event, the policy
    /// hook returned in 2 s on its `read -t 1` while the session hook was
    /// still alive at 6 s, wedging session start rather than degrading it.
    ///
    /// The file redirect every other test uses always reaches EOF instantly,
    /// so it can never catch this — hence the fifo, with a writer held open
    /// well past the budget. A hook that blocks makes `output_with_timeout`
    /// expire, which is the failure.
    #[test]
    fn no_hook_blocks_on_a_stdin_that_never_reaches_eof() {
        const WEDGE_BUDGET: Duration = Duration::from_secs(12);
        let _serial = exe_guard();
        for (name, script) in [
            ("claude_policy_hook.sh", POLICY_HOOK),
            ("claude_session_hook.sh", SESSION_HOOK),
            ("claude_precompact_hook.sh", PRECOMPACT_HOOK),
            ("claude_stop_hook.sh", STOP_HOOK),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (bin, bash) = isolated_bin(
                tmp.path(),
                &["python3"],
                "exit 0
",
            );
            let hook = tmp.path().join(name);
            write_exe(&hook, script);
            let fifo = tmp.path().join("stdin.fifo");

            let mut cmd = Command::new(&bash);
            cmd.arg("-c")
                .arg(format!(
                    // The writer's own output goes to /dev/null so it cannot
                    // hold the pipe we are reading open past the hook's exit.
                    "mkfifo '{f}'; {{ exec 9>'{f}'; sleep 30; }} >/dev/null 2>&1 & exec '{b}' '{h}' < '{f}'",
                    b = bash.display(),
                    f = fifo.display(),
                    h = hook.display()
                ))
                .env_clear()
                .env("PATH", format!("{}:{}", bin.display(), "/usr/bin:/bin"))
                .env("QONTINUI_RUNNER_API_PORT", "9876")
                .env("QONTINUI_INSTALL_INTERCEPT_PORT", "9876")
                .env("QONTINUI_TERMINAL_ID", "term-1")
                .env("QONTINUI_STOP_HOOK_CONTINUATION", "on");
            assert!(
                output_with_timeout(cmd, WEDGE_BUDGET).is_ok(),
                "{name} BLOCKED on a stdin that never reaches EOF — that wedges \
                 the session instead of degrading it"
            );
        }
    }

    /// The Stop hook is the ONE place a hook hand-builds JSON that Claude then
    /// parses, so a rung that mangles a value corrupts the envelope rather
    /// than merely losing it. A prompt carrying a JSON escape must fall back
    /// to the constant reason on every rung — and whatever comes out must
    /// actually BE JSON.
    ///
    /// This is what pins the capture class: widen it to `[^"]*` and the shell
    /// rung captures `say \` from `"say \"hi\" now"`, emitting a trailing
    /// backslash that makes the envelope unparseable.
    #[test]
    fn the_stop_hook_never_emits_a_corrupt_envelope_for_an_escaped_prompt() {
        for rung in ALL_RUNGS {
            let out = run_stop_hook(r#"{"decision":"block","prompt":"say \"hi\" now"}"#, rung);
            let parsed: serde_json::Value = serde_json::from_str(out.trim())
                .unwrap_or_else(|e| panic!("{rung:?}: not JSON ({e}): {out}"));
            assert_eq!(parsed["decision"], "block", "{rung:?}: {out}");
            let reason = parsed["reason"].as_str().expect("a reason string");
            // Either the rung read the prompt exactly, or it declined to the
            // constant. Never a half-read one.
            assert!(
                reason == r#"say "hi" now"# || reason.starts_with("Are there follow-ups?"),
                "{rung:?}: mangled reason {reason:?}"
            );
        }
    }

    /// **The path guard belongs to EVERY hook, on BOTH arms.** The shipped
    /// version tested only the policy hook against a hostile payload id, so
    /// gutting the guard in the stop and precompact hooks survived the whole
    /// suite — and the precompact hook's environment arm had no guard at all,
    /// on the one hook that `POST --data-binary @-`s the entire payload.
    #[test]
    fn no_hook_lets_a_crafted_id_re_point_the_request_from_either_arm() {
        const HOSTILE: &str = "x/../../control/session-open?z=";
        // `..` alone is the subtle one: the id alphabet PERMITS `.`, so a dot
        // segment passed a guard whose own comment claimed it did not — and
        // curl collapses the segment before sending, which takes the request
        // off `/sessions/<id>/` entirely rather than degrading it.
        // A bare `.` collapses exactly as `..` does — verified against a real
        // listener: `/sessions/./policy-context` arrives as
        // `GET /sessions/policy-context`. Both leave `/sessions/<id>/`.
        for hostile in [HOSTILE, ".", "..", "./x", "../..", "a/b"] {
            for (name, script, port_env) in [
                (
                    "claude_policy_hook.sh",
                    POLICY_HOOK,
                    "QONTINUI_RUNNER_API_PORT",
                ),
                (
                    "claude_precompact_hook.sh",
                    PRECOMPACT_HOOK,
                    "QONTINUI_RUNNER_API_PORT",
                ),
                ("claude_stop_hook.sh", STOP_HOOK, "QONTINUI_RUNNER_API_PORT"),
            ] {
                // ARM 1: the id arrives in the ENVIRONMENT.
                let run = run_hook_argv(
                    script,
                    name,
                    "{}",
                    &[
                        (port_env, "9876"),
                        ("QONTINUI_TERMINAL_ID", hostile),
                        ("QONTINUI_STOP_HOOK_CONTINUATION", "on"),
                    ],
                    &["python3"],
                );
                assert!(
                    run.url().is_empty(),
                    "{name} env arm sent a request for {hostile:?}: {:?}",
                    run.curl_args
                );

                // ARM 2: the id arrives in the PAYLOAD.
                let run = run_hook_argv(
                    script,
                    name,
                    &format!("{{\"session_id\":\"{hostile}\"}}"),
                    &[
                        (port_env, "9876"),
                        ("QONTINUI_STOP_HOOK_CONTINUATION", "on"),
                    ],
                    &["python3"],
                );
                assert!(
                    run.url().is_empty(),
                    "{name} payload arm sent a request for {hostile:?}: {:?}",
                    run.curl_args
                );
            }
        }
    }

    /// Control characters cannot appear RAW in a JSON string, so a newline or
    /// tab in `$PWD` or a payload id emitted a body the route rejects — and
    /// `|| true` on the curl swallowed the rejection, so the record simply
    /// never appeared. A silent degrade rather than a forge, but silent is the
    /// thing this plan is about.
    #[test]
    fn the_session_hook_escapes_control_characters_it_cannot_send_raw() {
        let run = run_hook_argv(
            SESSION_HOOK,
            "claude_session_hook.sh",
            &session_start_payload("resume"),
            &[
                ("QONTINUI_INSTALL_INTERCEPT_PORT", "9876"),
                // MUST carry a byte outside `\n\r\t`. Those three have their own
                // short-escape lines ABOVE the general loop, so a vector of
                // only tab and newline passes with the loop deleted — which is
                // exactly the defect this test exists to pin.
                ("QONTINUI_TERMINAL_ID", "t\t1\nx\u{1}y\u{1b}z\u{7}"),
            ],
            &["python3"],
        );
        let body = posted_body(&run);
        // Escaped, never dropped: dropping COLLIDES — `cle\u{1}ar` would
        // become `clear`, turning an unparseable label into a real one.
        assert!(body.contains(r"\u0001"), "C0 must be \\u-escaped: {body}");
        let parsed: serde_json::Value = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("body is not JSON ({e}): {body}"));
        assert_eq!(parsed["terminal_id"], "t\t1\nx\u{1}y\u{1b}z\u{7}", "{body}");
    }

    /// Find a locale whose COLLATION reorders the C0 range in an ERE, so the
    /// test below is not vacuous. Panics when the host has none.
    ///
    /// This exists because the whole hook suite runs under `.env_clear()` —
    /// i.e. the C locale, the ONE locale where the bug it guards is
    /// invisible. That made the suite structurally blind to a class, not
    /// merely short a vector, so widening the byte vector could never have
    /// caught it.
    fn c0_reordering_locale(bash: &Path) -> String {
        // BOUNDED like every other spawn in this module: `locale -a` is a
        // one-shot read, but an unbounded `.output()` parks the calling thread
        // forever if it hangs, and this one runs in CI. The loop below already
        // went through `output_with_timeout`; this call was the one that did
        // not (caught by `scripts/check_untimed_subprocess.py`).
        let mut listing = Command::new("locale");
        listing.arg("-a");
        let listed = output_with_timeout(listing, SCRIPT_BUDGET);
        let names: Vec<String> = listed
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        for name in names {
            let n = name.trim().to_string();
            if n.is_empty() || n == "C" || n == "POSIX" || n.starts_with("C.") {
                continue;
            }
            let mut cmd = Command::new(bash);
            cmd.arg("-c")
                .arg("c=$(printf '\\x0b'); if [[ $c =~ [$'\\x01'-$'\\x1f'] ]]; then echo IN; else echo OUT; fi")
                .env("LC_ALL", &n);
            if let Ok(out) = output_with_timeout(cmd, SCRIPT_BUDGET) {
                if String::from_utf8_lossy(&out.stdout).trim() == "OUT" {
                    return n;
                }
            }
        }
        panic!(
            "no locale on this host reorders the C0 range in an ERE, so the VT/FF \
             regression cannot be exercised here — install a UTF-8 locale such as \
             en_US.UTF-8 rather than letting this test pass vacuously"
        );
    }

    /// **VT (0x0B) and FF (0x0C) leak RAW under a reordering locale.** The C0
    /// sweep is an ERE, and `shopt globasciiranges` — which keeps a GLOB range
    /// ASCII-ordered everywhere — does not apply to `=~`; bash hands the range
    /// to `regcomp`, which honours `LC_COLLATE`. Under `en_US.UTF-8` the range
    /// excludes 09 0a 0b 0c 0d, and tab/LF/CR have their own escapes above, so
    /// exactly VT and FF escape the sweep, the route rejects the body, and
    /// `|| true` swallows it — the record never appears.
    ///
    /// The predecessor of that loop was a GLOB and had no such hole, so this
    /// is a regression the ERE conversion introduced.
    #[test]
    fn the_session_hook_escapes_c0_under_a_locale_that_reorders_the_range() {
        let bash = which_host("bash").expect("bash is on PATH");
        let locale = c0_reordering_locale(&bash);
        // VT and FF first: those are the two the reordering actually frees.
        const HOSTILE: &str = "a\u{b}b\u{c}c\u{1}d\u{1b}e";
        let run = run_hook_argv(
            SESSION_HOOK,
            "claude_session_hook.sh",
            &session_start_payload("resume"),
            &[
                ("QONTINUI_INSTALL_INTERCEPT_PORT", "9876"),
                ("LC_ALL", locale.as_str()),
                ("LANG", locale.as_str()),
                ("QONTINUI_TERMINAL_ID", HOSTILE),
            ],
            &["python3"],
        );
        let body = posted_body(&run);
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_else(|e| {
            panic!("under {locale} the hook emitted invalid JSON ({e}): {body}")
        });
        assert_eq!(parsed["terminal_id"], HOSTILE, "under {locale}: {body}");
    }

    /// The bash and zsh integrations' prompt-state marks on a real pty
    /// (`resources/shell-integration-marks-test.sh`): with a user
    /// `PROMPT_COMMAND` in every form (and zsh hooks in every position), each
    /// typed command line gets its 633;C before its output and a 633;A after
    /// it, and the prompt announces `633;P;CommandMarks=1` — except where its
    /// checks cannot see the C path in place and reaching the pane (a readonly
    /// PS0, a stdin or stderr that is no longer the pane) or see a registered
    /// user hook ahead of it (a zsh hook before ours, a `zshaddhistory` hook,
    /// a DEBUG trap), where it must not.
    /// The script SKIPs (exit 0) where util-linux `script(1)` is missing or
    /// bash predates PS0, and skips its zsh cases where zsh is missing.
    #[test]
    fn shell_integration_marks_every_typed_command() {
        const MARKS_TEST: &str = include_str!("../../resources/shell-integration-marks-test.sh");
        // Each case is one interactive bash or zsh behind `script(1)`, bounded
        // inside the script by `timeout -k 2 20` (20 s, then 2 s to the kill).
        // The budget is sized from that bound and the script's own case count
        // (`run_case`, `run_case_input_moves`, `run_zsh_case` and
        // `run_slow_case` lines), so adding a case cannot outgrow it; this
        // outer bound only catches a hang the per-case bound somehow missed.
        // A `run_slow_case` waits in bash's own fork retries (about 15 s per
        // failed fork), so it has its own, longer bound: 60 s, then 2 s.
        const CASE_BOUND: &str = "timeout -k 2 20 script";
        const CASE_WORST_SECS: u64 = 22;
        const SLOW_CASE_BOUND: &str = "timeout -k 2 60 script";
        const SLOW_CASE_WORST_SECS: u64 = 62;
        for bound in [CASE_BOUND, SLOW_CASE_BOUND] {
            assert!(
                MARKS_TEST.contains(bound),
                "the marks test bounds its cases with `{bound}`; resize the budget with it"
            );
        }
        let count = |drivers: &[&str]| {
            let n = MARKS_TEST
                .lines()
                .filter(|l| drivers.iter().any(|driver| l.starts_with(driver)))
                .count();
            u64::try_from(n).expect("a handful of cases fits in u64")
        };
        let cases = count(&["run_case ", "run_case_input_moves ", "run_zsh_case "]);
        let slow_cases = count(&["run_slow_case "]);
        assert!(
            cases > 0,
            "the marks test runs its cases with `run_case` / `run_case_input_moves` / `run_zsh_case`"
        );
        let budget =
            Duration::from_secs(cases * CASE_WORST_SECS + slow_cases * SLOW_CASE_WORST_SECS + 30);

        let _serial = exe_guard();
        let test = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources")
            .join("shell-integration-marks-test.sh");
        let mut cmd = Command::new("bash");
        cmd.arg(&test);
        let out = output_with_timeout(cmd, budget).expect("the marks test runs inside its budget");
        assert!(
            out.status.success(),
            "shell-integration-marks-test.sh failed:\n{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // A green run with every zsh case skipped proves nothing about the zsh
        // integration. Where CI installs zsh it sets QONTINUI_REQUIRE_ZSH_MARKS=1,
        // and there a skip is a failure; elsewhere it is reported, never hidden.
        let stdout = String::from_utf8_lossy(&out.stdout);
        let zsh_skips = stdout
            .lines()
            .filter(|l| l.starts_with("SKIP ") && l.ends_with(": zsh is not installed"))
            .count();
        if std::env::var("QONTINUI_REQUIRE_ZSH_MARKS").as_deref() == Ok("1") {
            // Required means RAN, not merely "not skipped by name": a whole-run
            // `SKIP:` (no script(1), no timeout(1), bash < 4.4) runs no case at
            // all, so it must fail here too, and at least one zsh case must pass.
            let run_skip = stdout.lines().find(|l| l.starts_with("SKIP:"));
            let zsh_ran = stdout
                .lines()
                .filter(|l| l.starts_with("ok   zsh-"))
                .count();
            assert!(
                zsh_skips == 0 && run_skip.is_none() && zsh_ran > 0,
                "QONTINUI_REQUIRE_ZSH_MARKS=1 but the zsh cases did not run: {zsh_skips} skipped, {zsh_ran} passed, whole-run skip {run_skip:?}"
            );
        }
        if zsh_skips > 0 {
            eprintln!("shell-integration marks: {zsh_skips} zsh case(s) SKIPPED (zsh is not installed); the zsh integration is unexercised on this host");
        }
    }

    // ---- Phase 6 (plan 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions,
    // D11): the launch argv and the session id travel shim → env → hook → PTY.

    /// Run `program args` under a REAL pseudo-terminal (so `/dev/tty` exists,
    /// as it does for a hook inside a pane) with exactly `envs`, and return
    /// every byte the terminal received.
    fn run_under_pty(program: &Path, args: &[&str], envs: &[(&str, &str)]) -> Vec<u8> {
        use portable_pty::{native_pty_system, CommandBuilder, PtySize};
        use std::io::Read;
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 200,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("a pty");
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        cmd.env_clear();
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = pair.slave.spawn_command(cmd).expect("spawn under the pty");
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut all = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n]);
            }
            let _ = tx.send(all);
        });
        let deadline = std::time::Instant::now() + SCRIPT_BUDGET;
        loop {
            if child.try_wait().expect("poll the child").is_some() {
                break;
            }
            if std::time::Instant::now() > deadline {
                let _ = child.kill();
                panic!("{} hung under the pty", program.display());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(pair.master);
        rx.recv_timeout(Duration::from_secs(10))
            .expect("the pty reader finished")
    }

    /// The `session_start` report a terminal's grid would route, parsed —
    /// the runner's own reader-thread path over the bytes a pane received.
    fn report_from_pty(
        bytes: &[u8],
    ) -> Option<crate::terminal::session_start_sideband::SessionStartReport> {
        let mut grid = crate::terminal::grid::Grid::new(200, 24);
        let mut parser = vte::Parser::new();
        grid.feed(&mut parser, bytes);
        let raw = grid.take_session_start_sideband()?;
        crate::terminal::session_start_sideband::parse_session_start(&raw)
    }

    /// A fake `curl` (in `dir`) that writes the body it was handed with `-d`
    /// to `<dir>/posted-body.json`.
    fn body_recording_curl(dir: &Path, bash: &Path) -> std::path::PathBuf {
        let body = dir.join("posted-body.json");
        write_exe(
            &dir.join("curl"),
            &format!(
                "#!{}\nwhile [ $# -gt 0 ]; do if [ \"$1\" = -d ]; then printf '%s' \"$2\" > '{}'; fi; shift; done\n",
                bash.display(),
                body.display()
            ),
        );
        body
    }

    /// The whole chain, with the real scripts: the identity shim exports the
    /// argv it received (runner plumbing removed) to `claude`; `claude`'s
    /// SessionStart hook POSTs it in its LOOPBACK body and writes only the
    /// session id over the PTY (review r1, H1); the runner's grid routes the
    /// report; the runner derives the relaunch flags from the POSTed argv.
    #[test]
    fn launch_argv_rides_the_post_body_and_only_the_id_rides_the_pty() {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let bash = which_host("bash").expect("bash is on PATH");
        let shim_dir = tmp.path().join("shim");
        let real_dir = tmp.path().join("real");
        let bin_dir = tmp.path().join("bin");
        for d in [&shim_dir, &real_dir, &bin_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let posted = body_recording_curl(&bin_dir, &bash);
        let hook = tmp.path().join("claude_session_hook.sh");
        write_exe(&hook, SESSION_HOOK);
        let payload = tmp.path().join("payload.json");
        std::fs::write(&payload, session_start_payload("startup")).unwrap();
        // The "real" claude does what Claude Code does at startup: runs the
        // SessionStart hook with the payload on stdin, in its own environment.
        write_exe(
            &real_dir.join("claude"),
            &format!(
                "#!{}\n'{}' '{}' < '{}'\n",
                bash.display(),
                bash.display(),
                hook.display(),
                payload.display()
            ),
        );
        let rendered = IDENTITY_SHIM_BASH
            .replace("@@TOOL@@", "claude")
            .replace("@@SHIM_DIR@@", &shim_dir.to_string_lossy());
        write_exe(&shim_dir.join("claude"), &rendered);
        let path = format!(
            "{}:{}:{}:/usr/bin:/bin",
            shim_dir.display(),
            real_dir.display(),
            bin_dir.display()
        );
        let out = run_under_pty(
            &bash,
            &[
                shim_dir.join("claude").to_str().unwrap(),
                // The prompt FIRST: after the variadic `--add-dir` it would be
                // one more directory, exactly as `claude`'s own parser reads it.
                "PROMPT-fix the build",
                "--model",
                "opus",
                "--settings",
                "{\"env\":{\"KEY\":\"sk-SECRET\"}}",
                "--append-system-prompt",
                "You are in the runner.\nMulti-line context; with \"quotes\".",
                "--add-dir",
                "/srv/a",
                "c1\u{9c}csi\u{9b}6n",
            ],
            &[
                ("PATH", path.as_str()),
                ("QONTINUI_INSTALL_INTERCEPT_PORT", "9876"),
                ("QONTINUI_TERMINAL_ID", "term-1"),
            ],
        );
        let report = report_from_pty(&out).unwrap_or_else(|| {
            panic!(
                "no session_start report reached the pty: {:?}",
                String::from_utf8_lossy(&out)
            )
        });
        assert_eq!(report.session_id, SESSION_ID);
        assert_eq!(report.source.as_deref(), Some("startup"));
        let pty = String::from_utf8_lossy(&out);
        for never in ["PROMPT", "SECRET", "--model", "argv"] {
            assert!(!pty.contains(never), "{never} crossed the PTY: {pty:?}");
        }

        let body = std::fs::read_to_string(&posted).expect("the hook POSTed");
        let body: serde_json::Value = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("the POST body is not JSON ({e}): {body}"));
        let argv = crate::session::resume_argv::parse_argv_value(&body["argv"])
            .expect("the argv rode the POST body");
        assert_eq!(
            argv,
            [
                "--model",
                "opus",
                "--add-dir",
                "/srv/a",
                "c1\u{9c}csi\u{9b}6n"
            ]
            .map(String::from),
            "only the allowlisted flags leave the shim (review r2, N1): no prompt, no \
             --settings value, no runner plumbing; C1 controls arrive escaped and intact"
        );
        let raw_body = std::fs::read_to_string(&posted).unwrap();
        for never in ["PROMPT", "SECRET", "--settings"] {
            assert!(
                !raw_body.contains(never),
                "{never} left the shim: {raw_body}"
            );
        }
        assert_eq!(
            crate::session::resume_argv::derive_resume_flags(&argv, SESSION_ID, Some("/w")),
            Some(crate::session::resume_argv::ResumeFlags::Refused {
                reason: "launch argument 4 (flag --add-dir) is not shell-inert; its replay is \
                         refused rather than escaped"
                    .into()
            }),
            "the C1 token after the variadic --add-dir is one more directory, so the replay \
             is refused and the relaunch falls back to the default resume"
        );
    }

    /// The hook alone, under a real PTY: the OSC carries ONLY a UUID id and a
    /// known source — never the argv — as one short sequence; an argv that is
    /// not printable ASCII (a raw ESC, a raw C1 ST/CSI) is left out of the
    /// POST body; an id that is not a UUID sends no report at all; and
    /// without a terminal the hook is a silent no-op.
    #[test]
    fn the_session_hook_reports_only_checked_values() {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let bash = which_host("bash").expect("bash is on PATH");
        let posted = body_recording_curl(tmp.path(), &bash);
        let hook = tmp.path().join("claude_session_hook.sh");
        write_exe(&hook, SESSION_HOOK);
        let path = format!("{}:/usr/bin:/bin", tmp.path().display());
        let run = |payload: &str, argv: &str| {
            let _ = std::fs::remove_file(&posted);
            let file = tmp.path().join("payload.json");
            std::fs::write(&file, payload).unwrap();
            let script = format!(
                "'{}' '{}' < '{}'",
                bash.display(),
                hook.display(),
                file.display()
            );
            let out = run_under_pty(
                &bash,
                &["-c", &script],
                &[
                    ("PATH", path.as_str()),
                    ("QONTINUI_INSTALL_INTERCEPT_PORT", "9876"),
                    ("QONTINUI_LAUNCH_ARGV", argv),
                ],
            );
            let body: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&posted).unwrap_or_default())
                    .unwrap_or(serde_json::Value::Null);
            (out, body)
        };

        // A clean argv rides the body; the OSC is the id and source only.
        let (out, body) = run(&session_start_payload("resume"), "[\"--model\",\"x\"]");
        let report = report_from_pty(&out).expect("the id is reported");
        assert_eq!(report.session_id, SESSION_ID);
        assert_eq!(report.source.as_deref(), Some("resume"));
        let osc = format!(
            "\x1b]9999;session_start;{{\"session_id\":\"{SESSION_ID}\",\"source\":\"resume\"}}\x07"
        );
        assert!(
            out.windows(osc.len()).any(|w| w == osc.as_bytes()),
            "exactly the id-only sequence: {:?}",
            String::from_utf8_lossy(&out)
        );
        assert_eq!(body["argv"], serde_json::json!(["--model", "x"]));

        // Raw control bytes — ESC, and the C1 ST / CSI that end an OSC in
        // xterm.js (review r1, M1) — keep the argv out of the body.
        for hostile in [
            "[\"--model\",\"x\u{1b}]0;pwned\u{7}\"]",
            "[\"--model\",\"x\u{9c}pwned\"]",
            "[\"--model\",\"x\u{9b}6n\"]",
        ] {
            let (out, body) = run(&session_start_payload("startup"), hostile);
            assert!(report_from_pty(&out).is_some(), "the id still goes");
            assert!(
                body.get("session_id").is_some(),
                "the POST still goes: {body}"
            );
            assert!(
                body.get("argv").is_some_and(serde_json::Value::is_null),
                "{hostile:?} must be left out — sent as an explicit null (review r3, R1): {body}"
            );
            assert!(
                !String::from_utf8_lossy(&out).contains("pwned"),
                "nothing reaches the pane: {:?}",
                String::from_utf8_lossy(&out)
            );
        }

        // No argv at all: the key is still sent, as null, so the runner tells
        // this report from the identity shim's early POST (review r3, R1).
        let (_, body) = run(&session_start_payload("startup"), "");
        assert!(
            body.get("argv").is_some_and(serde_json::Value::is_null),
            "{body}"
        );

        // Not a UUID: no report at all.
        for id in [
            "abc;rm -rf",
            "second-id",
            "c4095874264a4ce79c7f7d6c9b1748ba",
        ] {
            let (out, _) = run(
                &format!("{{\"session_id\":\"{id}\",\"source\":\"startup\"}}"),
                "[]",
            );
            assert!(
                !out.windows(5).any(|w| w == b"\x1b]9999"),
                "{id}: a non-UUID id sends no report: {:?}",
                String::from_utf8_lossy(&out)
            );
        }

        // No controlling terminal: the existing harness's run, which asserts
        // success, and nothing on stderr from the /dev/tty write. That harness
        // takes the exe lock itself, and the lock is not re-entrant.
        drop(_serial);
        let headless = run_session_hook(&session_start_payload("startup"), &["python3"]);
        assert!(headless.stderr.is_empty(), "{}", headless.stderr);
    }

    /// The shim exports printable-ASCII JSON — every non-ASCII character,
    /// C1 controls included, as `\uXXXX` (review r1, M1) — and a NESTED
    /// `claude` (the recursion guard is set by the outer shim's exec) does not
    /// inherit its parent's launch argv: its own hook would report the
    /// parent's flags under the nested session's id.
    #[test]
    fn bash_identity_shim_exports_the_launch_argv_and_a_nested_launch_drops_it() {
        let _serial = exe_guard();
        let tmp = tempfile::tempdir().unwrap();
        let shim_dir = tmp.path().join("shim");
        let real_dir = tmp.path().join("real");
        std::fs::create_dir_all(&shim_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();
        let out = real_dir.join("env.txt");
        write_exe(
            &real_dir.join("claude"),
            &format!(
                "#!/usr/bin/env bash\nprintf '%s' \"${{QONTINUI_LAUNCH_ARGV-<unset>}}\" > '{}'\n",
                out.display()
            ),
        );
        let rendered = IDENTITY_SHIM_BASH
            .replace("@@TOOL@@", "claude")
            .replace("@@SHIM_DIR@@", &shim_dir.to_string_lossy());
        write_exe(&shim_dir.join("claude"), &rendered);
        let run = |guard: bool| {
            let mut cmd = Command::new("bash");
            cmd.arg(shim_dir.join("claude"))
                .args([
                    "PROMPT first",
                    "--model",
                    "opus\u{9c}6n",
                    "--mcp-config",
                    "{\"mcpServers\":{\"x\":{\"headers\":{\"Authorization\":\"Bearer SECRET\"}}}}",
                    "--settings",
                    "SETTINGSVALUE",
                    "--append-system-prompt-file=/x",
                    "--add-dir",
                    "tab\there",
                    "\u{fc}n\u{ef}\u{1f600}",
                    "--verbose",
                ])
                .env_clear()
                .env(
                    "PATH",
                    format!(
                        "{}:{}:/usr/bin:/bin",
                        shim_dir.display(),
                        real_dir.display()
                    ),
                )
                .env("LANG", "C.UTF-8")
                .env("QONTINUI_LAUNCH_ARGV", "[\"--from-the-parent\"]");
            if guard {
                cmd.env("QONTINUI_INSTALL_INTERCEPT_GUARD", "1");
            }
            let res = output_with_timeout(cmd, SCRIPT_BUDGET).expect("the shim runs");
            assert!(
                res.status.success(),
                "{}",
                String::from_utf8_lossy(&res.stderr)
            );
            std::fs::read_to_string(&out).expect("the real claude ran")
        };
        let exported = run(false);
        assert!(
            exported.bytes().all(|b| (b' '..=b'~').contains(&b)),
            "printable ASCII only: {exported:?}"
        );
        for never in [
            "PROMPT",
            "SECRET",
            "SETTINGSVALUE",
            "--mcp-config",
            "--settings",
            "/x",
        ] {
            assert!(!exported.contains(never), "{never} exported: {exported}");
        }
        assert!(exported.contains("\\u009c6n"), "{exported}");
        assert!(
            exported.contains("\\ud83d\\ude00"),
            "a surrogate pair: {exported}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&exported)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {exported}"));
        assert_eq!(
            parsed,
            serde_json::json!([
                "--model",
                "opus\u{9c}6n",
                "--add-dir",
                "tab\there",
                "\u{fc}n\u{ef}\u{1f600}",
                "--verbose"
            ])
        );
        assert_eq!(run(true), "<unset>", "a nested launch carries no argv");
    }
}

/// The shell producer half of the webview's prompt-state witness (the project
/// move's "bare idle shell" reading, `useProjectTerminalReconcile.ts`): every
/// integration script sends the SAME capability token the webview parses, and
/// PowerShell arms it only where its 633;C exists. A source scan, so it runs on
/// every platform without a shell.
#[cfg(test)]
mod command_marks_scan_tests {
    const BASH: &str = include_str!("../../resources/shell-integration.bash");
    const ZSH: &str = include_str!("../../resources/shell-integration.zsh");
    const PS1: &str = include_str!("../../resources/shell-integration.ps1");
    /// The webview constant's source, so the token cannot drift on either side.
    const WEBVIEW: &str =
        include_str!("../../../src/components/terminal/shellIntegrationEvents.ts");

    /// `COMMAND_MARKS_CAPABILITY` as the webview declares it.
    fn webview_token() -> &'static str {
        let (_, rest) = WEBVIEW
            .split_once("export const COMMAND_MARKS_CAPABILITY = \"")
            .expect("shellIntegrationEvents.ts declares COMMAND_MARKS_CAPABILITY");
        let (token, _) = rest
            .split_once('"')
            .expect("the constant is a string literal");
        token
    }

    #[test]
    fn every_integration_script_sends_the_webviews_capability_token() {
        let token = webview_token();
        assert_eq!(token, "P;CommandMarks=1");
        assert!(
            BASH.contains(&format!("__osc633 \"{token}\"")),
            "shell-integration.bash must send {token}"
        );
        assert!(
            ZSH.contains(&format!("__qontinui_osc633 \"{token}\"")),
            "shell-integration.zsh must send {token}"
        );
        assert!(
            PS1.contains(&format!("]633;{token}${{__q_bel}}")),
            "shell-integration.ps1 must send {token}"
        );
    }

    /// bash announces the capability only on the PS0 path (bash >= 4.4), the
    /// one that marks every typed command line and never a PROMPT_COMMAND
    /// entry, and only at a prompt whose checks pass: PS0 carries that C, and
    /// stdin and stderr (where bash writes PS0) are still the pane.
    #[test]
    fn bash_announces_the_capability_only_where_ps0_emits_the_command_start() {
        let token = webview_token();
        // Exactly one emission site, as the PowerShell ARM check counts its arm:
        // an extra ungated `__osc633 "P;CommandMarks=1"` must fail here.
        let emit = format!("__osc633 \"{token}\"");
        assert_eq!(
            BASH.matches(emit.as_str()).count(),
            1,
            "bash may announce the capability from exactly one place"
        );
        // That one place sends it only while PS0 carries our C (after
        // re-prefixing a PS0 something reassigned) and both stdin (where the
        // line is read) and stderr (where bash writes PS0) are still the pane
        // recorded at install — on the PS0 path only.
        let gated = format!(
            "    if [ \"${{__qontinui_ps0_path}}\" = \"1\" ]; then\n        case \"${{PS0-}}\" in\n            *'\\e]633;C\\a'*) ;;\n            *) __qontinui_is_readonly PS0 || PS0='\\e]633;C\\a'\"${{PS0-}}\" ;;\n        esac\n        case \"${{PS0-}}\" in\n            *'\\e]633;C\\a'*)\n                if [[ -n ${{__qontinui_pane_tty-}} && /dev/fd/0 -ef ${{__qontinui_pane_tty-}} &&\n                    /dev/fd/2 -ef ${{__qontinui_pane_tty-}} ]]; then\n                    {emit}\n                fi\n                ;;\n        esac\n    fi"
        );
        assert!(
            BASH.contains(&gated),
            "the bash announcement must be gated on PS0 carrying the command start, and on stdin and stderr both still being the pane recorded at install"
        );
        // The pane, by path, recorded once with `command tty` (no user
        // function or alias stands in) BEFORE the user's rc can redirect
        // stdin or stderr; a failed `tty` leaves it empty, and the gate above
        // then announces nothing.
        const PANE: &str = "if { __qontinui_pane_tty=\"$(command tty 2>/dev/null)\"; } 2>/dev/null; then\n    case \"${__qontinui_pane_tty}\" in\n        /*) ;;\n        *) __qontinui_pane_tty=\"\" ;;\n    esac\nelse\n    __qontinui_pane_tty=\"\"\nfi";
        const USER_RC: &str = "\n# Source user's bashrc (skipped when used as --rcfile)\n[ -f ~/.bashrc ] && source ~/.bashrc\n";
        let pane_at = BASH
            .find(PANE)
            .expect("bash must record the pane's path with `command tty`, empty when it fails");
        let rc_at = BASH.find(USER_RC).expect("bash sources the user's rc");
        assert!(
            pane_at < rc_at,
            "bash must record the pane before the user's rc runs, so an rc redirect cannot become the pane"
        );
        assert!(
            BASH.contains("            PS0='\\e]633;C\\a'\"${PS0-}\"\n"),
            "bash must emit its command start from PS0 (with a `set -u`-safe default)"
        );
        let gate = "if (( BASH_VERSINFO[0] > 4 || (BASH_VERSINFO[0] == 4 && BASH_VERSINFO[1] >= 4) )); then\n    __qontinui_ps0_path=1\nelse\n    __qontinui_ps0_path=0\nfi";
        assert!(
            BASH.contains(gate),
            "the PS0 path must be gated on bash >= 4.4"
        );
    }

    /// No bash read may print, or wedge the prompt, at a task/PID ceiling.
    /// Every command substitution in the script (`$(…)`, and the 5.3
    /// `${ …; }`) sits inside a `{ …; } 2>/dev/null` group, where bash's own
    /// fork-retry text goes. A fork that still fails makes bash abandon
    /// PROMPT_COMMAND and run it again, so every prompt-time fork is made
    /// under `__qontinui_forking`, and a round that finds it still set takes
    /// the abandoned round's status and makes no fork.
    #[test]
    fn bash_forks_only_inside_a_silent_group() {
        let code_lines = BASH.lines().filter(|l| !l.trim_start().starts_with('#'));
        for line in code_lines {
            if line.contains("$(") || line.contains("${ ") {
                assert!(
                    line.contains("} 2>/dev/null"),
                    "a bash command substitution outside a silent group: {line}"
                );
            }
        }
        const HISTORY_READ: &str = "    __qontinui_read_history() {\n        [ \"${__qontinui_no_fork}\" = 0 ] || return 1\n        local status\n        __qontinui_forking=1\n        { __qontinui_history=\"$(HISTTIMEFORMAT= builtin history 1)\"; } 2>/dev/null\n        status=$?\n        __qontinui_forking=0\n        return \"${status}\"\n    }";
        const ABANDONED_ROUND: &str = "    if [ \"${__qontinui_forking-0}\" = 1 ]; then\n        code=\"${__qontinui_code-${code}}\"\n        __qontinui_forking=0\n        __qontinui_no_fork=1\n    else\n        __qontinui_no_fork=0\n    fi\n    __qontinui_code=\"${code}\"";
        for (read, what) in [
            (HISTORY_READ, "the E read forks only under __qontinui_forking, and not in a round that may not fork"),
            (ABANDONED_ROUND, "a round after an abandoned one takes that round's status and makes no fork"),
            ("        if __qontinui_read_history &&", "E is sent only when its read succeeded"),
            ("    if [[ ! -o physical && \"${PWD-}\" == /* && \"${PWD-}\" -ef . ]]; then", "Cwd is $PWD, no fork, while it names the cwd"),
        ] {
            assert!(BASH.contains(read), "{what}: {read}");
        }
    }

    /// PowerShell emits 633;C only from its PSReadLine hook, so the flag that
    /// lets its prompt announce the capability is set TRUE only inside that
    /// block — initialized false at top level, before the Prompt function reads
    /// it (StrictMode) — and never announced at a nested prompt, nor once
    /// something replaced our `PSConsoleHostReadLine` (the identity saved right
    /// after defining it, checked at every prompt).
    #[test]
    fn powershell_arms_the_capability_only_inside_the_psreadline_block() {
        const ARM: &str = "$global:__qontinui_command_marks = $true";
        const INIT: &str = "$global:__qontinui_command_marks = $false";
        const SB_INIT: &str = "$global:__qontinui_readline_sb = $null";
        const SB_SAVE: &str = "$global:__qontinui_readline_sb = $function:PSConsoleHostReadLine";
        let arms: Vec<usize> = PS1.match_indices(ARM).map(|(i, _)| i).collect();
        assert_eq!(arms.len(), 1, "exactly one place may arm the capability");
        let block = PS1
            .find("if (Get-Module -Name PSReadLine -ErrorAction SilentlyContinue) {")
            .expect("the PSReadLine block is present");
        let block_end = PS1
            .match_indices("\n}\n")
            .map(|(i, _)| i)
            .find(|&i| i > block)
            .expect("the PSReadLine block closes");
        assert!(
            arms[0] > block && arms[0] < block_end,
            "the capability must be armed inside the PSReadLine block"
        );
        let init = PS1.find(INIT).expect("the flag is initialized false");
        let prompt = PS1
            .find("function global:Prompt {")
            .expect("the Prompt function is present");
        assert!(
            init < prompt,
            "the flag must be initialized before the Prompt function reads it"
        );
        let sb_init = PS1
            .find(SB_INIT)
            .expect("the saved readline identity is initialized");
        assert!(
            sb_init < prompt,
            "the saved readline identity must be initialized before the Prompt function reads it"
        );
        // Saved once, inside the PSReadLine block, AFTER our function is
        // defined there — so it is our scriptblock, not PSReadLine's.
        let saves: Vec<usize> = PS1.match_indices(SB_SAVE).map(|(i, _)| i).collect();
        assert_eq!(
            saves.len(),
            1,
            "exactly one place may save the readline identity"
        );
        let ours = PS1
            .find("    function global:PSConsoleHostReadLine {")
            .expect("our PSConsoleHostReadLine is defined");
        assert!(
            ours > block && saves[0] > ours && saves[0] < block_end,
            "the readline identity must be saved inside the PSReadLine block, after our function"
        );
        assert!(
            PS1.contains(
                "    if ($global:__qontinui_command_marks -and $NestedPromptLevel -eq 0 -and\n        $null -ne $global:__qontinui_readline_sb -and\n        [object]::ReferenceEquals($function:PSConsoleHostReadLine, $global:__qontinui_readline_sb)) {\n        $result += \"${__q_esc}]633;P;CommandMarks=1${__q_bel}\""
            ),
            "the capability is announced only at a top-level prompt while PSConsoleHostReadLine is still ours"
        );
    }

    /// zsh announces only while our preexec is the FIRST entry of
    /// `preexec_functions` and no registered user hook runs ahead of it — no
    /// `preexec` or `zshaddhistory` function, no `zshaddhistory_functions`
    /// entry, no DEBUG trap — judged under `emulate -L zsh`; our preexec is
    /// put first without dropping the user's hooks under their array options
    /// (KSH_ARRAYS).
    #[test]
    fn zsh_announces_only_while_our_preexec_runs_first() {
        let token = webview_token();
        let emit = format!("__qontinui_osc633 \"{token}\"");
        assert_eq!(
            ZSH.matches(emit.as_str()).count(),
            1,
            "zsh may announce the capability from exactly one place"
        );
        let gated = format!(
            "    emulate -L zsh\n    local announce=0 traps=\n    if [[ ${{preexec_functions[1]-}} == __qontinui_preexec ]] &&\n        (( ! ${{+functions[preexec]}} && ! ${{+functions[zshaddhistory]}} &&\n            ${{#zshaddhistory_functions}} == 0 && ! ${{+functions[TRAPDEBUG]}} )); then\n        {{\n            {{\n                traps=\"$(builtin trap)\" && announce=1\n            }} always {{\n                TRY_BLOCK_ERROR=0\n            }}\n        }} 2>/dev/null\n        if [[ $'\\n'${{traps}}$'\\n' == *' DEBUG'$'\\n'* ]]; then\n            announce=0\n        fi\n    fi\n    if (( announce )); then\n        {emit}\n    fi"
        );
        assert!(
            ZSH.contains(&gated),
            "the zsh announcement must be gated on our preexec being the first hook, with no preexec or zshaddhistory function, no zshaddhistory hook and no DEBUG trap ahead of it, read by a `builtin trap` whose failed fork is caught"
        );
        // The DEBUG-trap read is the only fork anywhere in the file, and it
        // is the caught one: a fork that fails at a process ceiling must not
        // print an error or cost the prompt its A.
        assert_eq!(
            ZSH.matches("$(").count(),
            1,
            "the zsh integration may hold exactly one command substitution (a fork): the caught `builtin trap` read in its prompt hook"
        );
        assert!(
            ZSH.contains(
                "() {\n    emulate -L zsh\n    typeset -ga preexec_functions\n    preexec_functions=(__qontinui_preexec \"${(@)preexec_functions:#__qontinui_preexec}\")\n}"
            ),
            "our preexec goes first, keeping every user hook, under emulate -L zsh"
        );
    }
}
