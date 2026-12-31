//! Pre-accept the Claude **workspace trust** dialog for a directory we are
//! about to spawn a session in, so an autonomous session never stalls on it.
//!
//! ## Why this exists
//!
//! Workspace trust is a SEPARATE gate from permission prompts. Neither
//! `--permission-mode bypassPermissions` nor `--dangerously-skip-permissions`
//! (nor the `skipDangerousModePermissionPrompt` setting) suppresses it, so an
//! autonomous spawn into a not-yet-trusted directory hangs forever on a TUI
//! prompt no one is there to answer. In non-interactive (`--print`) mode it does
//! not hang, but the CLI silently *ignores* the workspace's hooks and MCP
//! servers — "this workspace has not been trusted" — which is the quieter and
//! nastier half of the same failure.
//!
//! ## The contract we are writing against
//!
//! Trust is persisted per ACCOUNT, in `$CLAUDE_CONFIG_DIR/.claude.json`, as
//! `projects[<key>].hasTrustDialogAccepted = true`. Two properties of `<key>`
//! are load-bearing:
//!
//! 1. **The key is the enclosing git root, not the cwd.** A session started in
//!    `<repo>/src-tauri/src` keys to `<repo>`. Only when the directory is in no
//!    git repository at all is the key the directory itself. See
//!    [`project_key`].
//! 2. **Trust inheritance stops at that git root.** The CLI walks parent
//!    directories looking for an accepted entry, but refuses to ascend past the
//!    git root, so trusting a workspace root does NOT cover the repos checked
//!    out beneath it — each repo, and each linked worktree (whose `.git` is a
//!    *file*, so it is its own root), needs its own entry.
//!
//! **Evidence for (2)**, since it is the claim that justifies writing per spawn
//! rather than backfilling once. Two independent sources, recorded here because
//! a design note is not evidence:
//!
//! - *Observed*: on the operator box, `D:/qontinui-root` was present and
//!   trusted in the `.claude-hotmail` account while a session spawned into
//!   `D:/qontinui-root/ui-bridge` — a git repo beneath it — still raised the
//!   trust dialog. That entry existed with the flag explicitly `false`.
//! - *Mechanism*: in the 2.1.251 CLI the ancestor walk is bounded by the git
//!   root. The lookup resolves the git root first and only searches at or below
//!   it; a negative git-root probe is a distinct sentinel from "no entry", and
//!   the walk terminates when the candidate is no longer under that root.
//!
//! **(2) covers plain trust only.** The CLI has a second, *explicit* reading
//! that gates a workspace's project permission grants, and for a linked
//! worktree it is keyed on the PRIMARY checkout (the canonical root reached via
//! `.git` → `gitdir` → `commondir`), not on the worktree root this module keys.
//! A worktree trusted only here still raises the CLI's backstop dialog.
//! [`super::trust_gate::mints_primary_checkout_trust`] owns that second key.
//!
//! Property (1) is corroborated by the same corpus: across the machine's
//! account configs, every existing project key was either a git-repo root or a
//! directory in no repo — never a subdirectory of a repo.
//!
//! ## Safety posture
//!
//! `.claude.json` is live, mutable, ~70-120KB of real account state (OAuth
//! account, MCP servers, per-project history) that every running CLI session
//! rewrites. The CLI saves it under a lock, the directory `<file>.lock`, which
//! it takes over once that is [`LOCK_STALE`] old. (Measured on CLI 2.1.358,
//! 2026-12-31, with `claude mcp add` against planted locks: it waited about 14 s
//! on a fresh one, took a 30 s old one at once, and saved through a symlinked
//! config, keeping the link.) This module therefore:
//!
//! - **never writes when nothing needs writing** — the trust flag is set and
//!   onboarding is complete (or the account has no login, see below). That is
//!   the common case after the first spawn into a repo, which keeps writes rare
//!   rather than per-spawn;
//! - **never writes a file it could not parse** — an unreadable or non-object
//!   config is left strictly alone rather than replaced with a "repaired" one;
//! - **writes to a UNIQUE temp file** in the same directory and renames it over
//!   the target, so a concurrent reader sees either the old file or the new one
//!   and two concurrent writers cannot interleave through one path;
//! - **saves under the CLI's lock, and only over the bytes it read**: when the
//!   file changed since the read, the edit is made again on the new content;
//! - **makes one edit of a file at a time** within this process, so spawns
//!   starting on one account at once all land;
//! - **fsyncs before the rename**, so a crash cannot leave a short file
//!   installed over live account state;
//! - **creates a missing `.claude.json` only for an account with a usable
//!   login**, and never over an existing file: the create fails if one appeared
//!   meanwhile, and that file is then read and edited like any other. An
//!   account with neither a file nor a login is skipped.
//!
//! ## Onboarding
//!
//! An account that has a login but was never opened by a person stops an
//! interactive session on Claude Code's first-run screens (the theme picker),
//! ahead of any trust dialog. The CLI shows them until the top-level
//! `hasCompletedOnboarding` in the same file is `true`; a first launch that
//! never finished leaves a file without it. So for an account with a usable
//! login, the write that grants trust also sets that flag, and
//! [`complete_onboarding_in`] sets it for a target that already reads trusted.
//! Without a login the flag is left alone: those screens are where a person
//! logs in.
//!
//! Which file that is, is [`config_file_for`]'s to say, for the reader and the
//! writer alike: a grant in a file the child does not read is no grant.
//!
//! The login test takes the account's config DIR, never the config file's
//! parent: the ambient default account keeps its config at `~/.claude.json` and
//! its login under `~/.claude`.
//!
//! ### What this does NOT guarantee
//!
//! Two honest limits:
//!
//! - **The write is a whole-document replace, not a leaf update.** We edit one
//!   leaf of a parsed document, but we then write the whole file. The lock keeps
//!   that apart from the CLI's saves, but it is advisory, and we go on without
//!   it when it stays busy for [`LOCK_WAIT`], because a spawn is not refused
//!   over a busy lock. Without it a save landing between our last compare and
//!   the rename is lost, and a CLI that read the file before our write can
//!   save over our grant after we reported it.
//! - **Layout is not preserved; key order is.** serde_json's `preserve_order`
//!   is on for this build (pulled in by `agent-client-protocol`), so a
//!   `serde_json::Value` keeps the document's key order. Values and order
//!   survive; whitespace and layout do not. (Before that dependency the
//!   rewritten document was alphabetized.)
//!
//! The exposure is bounded by writing only the account a spawn actually
//! resolved wherever that is known ([`TrustTargets::Account`]), and by the
//! write-only-when-needed rule. [`TrustTargets::EveryKnownAccount`] is for the
//! one surface that cannot know the account yet, and multiplies the write count
//! by the roster size — use it deliberately.
//!
//! ### On the shape of a newly-created entry
//!
//! A key we add carries exactly `{"hasTrustDialogAccepted": true}` rather than
//! the ~10-key object the CLI writes for a project it has opened. That minimal
//! shape is producer-sanctioned, not invented: the CLI's own cloud provisioning
//! path seeds pre-trusted repos with exactly this one-key object, and the CLI
//! fills the remaining keys from its defaults on first use. A config file we
//! create carries only the onboarding flag and that entry, for the same reason.
//!
//! Every failure here is best-effort and non-fatal: a spawn that cannot be
//! pre-trusted is still a spawn, it just may face the dialog.

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use tracing::{debug, info, warn};

/// The config filename holding per-project trust, inside a `CLAUDE_CONFIG_DIR`.
pub(crate) const CONFIG_FILE: &str = ".claude.json";

/// The older name of that file. The CLI (2.1.358) still uses one with content,
/// ahead of [`CONFIG_FILE`].
const LEGACY_CONFIG_FILE: &str = ".config.json";

/// The `projects` map key, and the trust flag within one project's entry.
pub(crate) const PROJECTS_KEY: &str = "projects";
pub(crate) const TRUST_FLAG: &str = "hasTrustDialogAccepted";

/// Top-level flag the CLI sets once its first-run screens are done.
const ONBOARDING_FLAG: &str = "hasCompletedOnboarding";

/// How old the CLI's lock on the file must be before anyone may take it over.
const LOCK_STALE: Duration = Duration::from_secs(10);

/// How long a save waits for that lock before it goes on without it. The CLI
/// holds it for one save. Kept short because spawn paths block on it.
const LOCK_WAIT: Duration = Duration::from_millis(300);

/// The pause before the one retry of a rename that failed.
const RENAME_BACKOFF: Duration = Duration::from_millis(50);

/// How often an edit is made again because the file changed under it.
const SAVE_ATTEMPTS: usize = 8;

/// Marker the runner leaves beside a trust flag it CREATED rather than derived:
/// the trust gate's underived mints (worktree key and primary-checkout key) and
/// every write of the ungated [`ensure_workspace_trusted`]. The trust gate
/// refuses to count a marked entry as a human grant, so a mint made under one
/// autonomy dial cannot later satisfy conjunct 2 as "derived" trust under a
/// stricter one. Entries written by builds that predate this marker carry no
/// stamp and still read as human grants — the guard is forward-only.
///
/// The marker survives the CLI's own writes: its trust writer spreads the
/// existing entry (`{...projects[key] ?? defaults, hasTrustDialogAccepted:
/// true}`, read out of the 2.1.285 bundle, 2026-09-30). The cost is a
/// permanent false negative if a human later accepts the dialog for a stamped
/// key — that grant is not counted, which fails closed.
pub(crate) const RUNNER_MINTED_FLAG: &str = "qontinuiRunnerMintedTrust";

/// Which account configs a pre-trust should reach.
#[derive(Debug, Clone, Copy)]
pub enum TrustTargets<'a> {
    /// Exactly the account this spawn resolved — `None` meaning the child will
    /// inherit the ambient default (`~/.claude.json`). Preferred: it writes one
    /// file, and it writes the file the child will actually read.
    Account(Option<&'a str>),
    /// Every account this machine knows about, plus the ambient default. For
    /// the one surface where the account is chosen *after* us: the frontend
    /// composes its own `CLAUDE_CONFIG_DIR=… claude …` line and types it into a
    /// PTY, so at terminal-creation time the directory is known and the account
    /// is not.
    EveryKnownAccount,
}

/// What happened for one (config file, project key) pair. Returned for logging
/// and for the unit tests, and read by `trust_gate::finish`: on an interactive
/// PTY spawn a grant whose outcome leaves the flag untrusted (`Skipped`,
/// `Failed`) refuses the spawn (`trust_gate::promote_unlanded_grant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustOutcome {
    /// The flag was already `true` and nothing else needed writing — no write
    /// was attempted.
    AlreadyTrusted,
    /// The flag was already `true`; the file was rewritten only to mark the
    /// account's onboarding complete. No trust was created.
    OnboardingCompleted,
    /// The flag was absent or false and has been set to `true` (in a file this
    /// call created, when the account had a login but no config yet).
    Trusted,
    /// Deliberately left alone; the reason is a fixed, greppable label.
    Skipped(&'static str),
    /// An IO or serialization failure. Non-fatal for a `--print` child, which
    /// degrades and proceeds; an interactive PTY spawn is refused instead
    /// (`trust_gate::promote_unlanded_grant`).
    Failed(String),
}

impl TrustOutcome {
    /// Whether the flag reads trusted now. `Err` says why it does not.
    pub fn landed(&self) -> Result<(), String> {
        match self {
            Self::AlreadyTrusted | Self::OnboardingCompleted | Self::Trusted => Ok(()),
            Self::Skipped(_) | Self::Failed(_) => Err(format!("{self:?}")),
        }
    }
}

/// Why a save did not happen.
#[derive(Debug, PartialEq, Eq)]
enum SaveError {
    /// The file no longer holds the bytes the edit was made on.
    Changed,
    Io(String),
}

/// Render a resolved path the way the CLI keys it: forward slashes, no Windows
/// verbatim prefix.
///
/// Both verbatim forms must be handled. `canonicalize` returns `\\?\D:\x` for a
/// drive path and `\\?\UNC\server\share` for a network path; the latter must
/// become `//server/share`, NOT `UNC/server/share`. Drive-letter CASE is
/// preserved deliberately — the CLI does not fold it, so neither may we.
pub(crate) fn to_key_string(path: &Path) -> String {
    let s = path.to_string_lossy().into_owned();
    let s = if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
    };
    s.replace('\\', "/")
}

/// Walk `start` and its ancestors for a `.git` entry, returning the directory
/// that holds it.
///
/// A `.git` **file** counts: that is how a linked worktree marks its root, and
/// treating it as a root is exactly what makes each agent worktree its own
/// trust key. Returns `None` when no ancestor has one — the "not in a git repo"
/// case, where the key is the directory itself.
pub(crate) fn git_root(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

/// The `projects` key the CLI will look up for a session whose cwd is `dir`:
/// the canonicalized enclosing git root, else the canonicalized directory.
///
/// `None` when `dir` is relative or does not resolve. Both cases are refusals
/// rather than guesses: a relative path would silently resolve against the
/// *runner's* cwd, and either way we would write a permanent key into an
/// account file that the CLI is never going to look up.
pub fn project_key(dir: &Path) -> Option<String> {
    if !dir.is_absolute() {
        return None;
    }
    let resolved = std::fs::canonicalize(dir).ok()?;
    let root = git_root(&resolved).unwrap_or(resolved);
    Some(to_key_string(&root))
}

/// Set `projects[key].hasTrustDialogAccepted = true` in one account's config
/// file, atomically and idempotently, completing the account's onboarding in
/// the same write when it has a usable login. See the module docs for the rules
/// this enforces; each is a distinct [`TrustOutcome`] variant.
///
/// `config_dir` is the `CLAUDE_CONFIG_DIR` that `config_file` belongs to
/// (`None` = the ambient default); it is only used to find the login.
pub fn ensure_trusted_in(config_file: &Path, config_dir: Option<&str>, key: &str) -> TrustOutcome {
    ensure_trusted(config_file, key, false, &|| has_login(config_dir))
}

/// [`ensure_trusted_in`], additionally stamping [`RUNNER_MINTED_FLAG`] on an
/// entry this call creates trust for. An entry that already reads trusted is
/// NOT stamped: that trust predates the runner's write.
pub fn ensure_runner_minted_trust_in(
    config_file: &Path,
    config_dir: Option<&str>,
    key: &str,
) -> TrustOutcome {
    ensure_trusted(config_file, key, true, &|| has_login(config_dir))
}

/// The config file a child of the account `config_dir` reads. `None` is a child
/// given no `CLAUDE_CONFIG_DIR`: it inherits the runner's own when that is set,
/// and otherwise uses the ambient default. No answer only without a home.
pub(crate) fn config_file_for(config_dir: Option<&str>) -> Option<PathBuf> {
    config_file_in(effective_config_dir(config_dir), dirs::home_dir())
}

/// [`config_file_for`] over an already-effective config dir.
fn config_file_in(config_dir: Option<String>, home: Option<PathBuf>) -> Option<PathBuf> {
    let (dir, beside) = match config_dir {
        Some(dir) => (PathBuf::from(&dir), PathBuf::from(dir)),
        // The default account keeps its files in `~/.claude`, but this one
        // beside it.
        None => home.map(|h| (h.join(".claude"), h))?,
    };
    let legacy = dir.join(LEGACY_CONFIG_FILE);
    if std::fs::metadata(&legacy).is_ok_and(|m| m.len() > 0) {
        return Some(legacy);
    }
    Some(beside.join(CONFIG_FILE))
}

/// The `CLAUDE_CONFIG_DIR` the child runs under: the one the spawn chose, else
/// the runner's own, which the child inherits.
fn effective_config_dir(config_dir: Option<&str>) -> Option<String> {
    config_dir.map(str::to_string).or_else(|| {
        std::env::var("CLAUDE_CONFIG_DIR")
            .ok()
            .filter(|dir| !dir.is_empty())
    })
}

/// Does the account whose `CLAUDE_CONFIG_DIR` is `config_dir` (`None` = the
/// ambient default) have a usable login? It asks about the same account
/// [`config_file_for`] names, so a login under `~/.claude` never vouches for an
/// inherited `CLAUDE_CONFIG_DIR` that has none.
fn has_login(config_dir: Option<&str>) -> bool {
    use crate::ai_provider::oauth_refresh;
    use qontinui_runner_lib::claude_oauth_token;
    if let Some(dir) = config_dir {
        return oauth_refresh::has_valid_credentials(dir);
    }
    match effective_config_dir(None) {
        Some(dir) => {
            oauth_refresh::has_valid_credentials(&dir)
                || claude_oauth_token::ambient_with(
                    std::env::var(claude_oauth_token::ENV_VAR).ok(),
                    None,
                    None,
                )
                .is_some()
        }
        None => oauth_refresh::default_location_has_valid_credentials(),
    }
}

/// Mark onboarding complete in an account's EXISTING config file, for a spawn
/// whose target already reads trusted and so reaches no trust write. Touches no
/// trust entry, creates no file, and does nothing for an account without a
/// usable login. Best-effort: a failure is logged and the spawn goes ahead.
pub fn complete_onboarding_in(config_file: &Path, config_dir: Option<&str>) {
    complete_onboarding(config_file, &|| has_login(config_dir));
}

fn complete_onboarding(config_file: &Path, has_login: &dyn Fn() -> bool) {
    if read_doc_quietly(config_file).is_some_and(|doc| is_onboarded(&doc)) {
        return;
    }
    let _editing = one_edit_at_a_time(config_file);
    let saved = retry_on_change(|| {
        let Ok(Some(raw)) = read_config(config_file) else {
            return Ok(None);
        };
        let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return Ok(None);
        };
        let Some(root) = doc.as_object_mut() else {
            return Ok(None);
        };
        if !set_onboarding_flag(root, has_login) {
            return Ok(None);
        }
        write_atomically(config_file, &doc, &raw).map(Some)
    });
    match saved {
        Ok(None) => {}
        Ok(Some(bytes)) => info!(
            config = %config_file.display(),
            bytes,
            "workspace trust: marked onboarding complete (rewrote account config)"
        ),
        Err(e) => warn!(
            config = %config_file.display(),
            error = %e,
            "workspace trust: could not mark onboarding complete; the session may stop on the \
             first-run screens"
        ),
    }
}

/// True when `projects[key]` carries [`RUNNER_MINTED_FLAG`]` = true`. Any read
/// or parse failure answers `false`; the caller only uses a `true` to REFUSE a
/// derivation, so a failed read can never widen trust.
pub fn is_runner_minted(config_file: &Path, key: &str) -> bool {
    reads_true(config_file, key, RUNNER_MINTED_FLAG)
}

/// True when `projects[key][flag]` reads `true`; any failure answers `false`.
fn reads_true(config_file: &Path, key: &str, flag: &str) -> bool {
    read_doc_quietly(config_file).is_some_and(|doc| entry_is_true(&doc, key, flag))
}

/// The parsed config, or `None` on any read or parse failure.
fn read_doc_quietly(config_file: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(config_file).ok()?).ok()
}

fn entry_is_true(doc: &serde_json::Value, key: &str, flag: &str) -> bool {
    doc.get(PROJECTS_KEY)
        .and_then(|projects| projects.get(key)?.get(flag)?.as_bool())
        .unwrap_or(false)
}

fn is_onboarded(doc: &serde_json::Value) -> bool {
    doc.get(ONBOARDING_FLAG).and_then(|v| v.as_bool()) == Some(true)
}

/// Read an account config. `Ok(None)` is a file that does not exist; any other
/// read failure is logged here, because it says nothing about the account and
/// must not pass for "no config".
fn read_config(config_file: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(config_file) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => {
            warn!(
                config = %config_file.display(),
                error = %e,
                "workspace trust: account config could not be read; left alone"
            );
            Err(format!("read: {e}"))
        }
    }
}

/// Set the onboarding flag unless it is already `true` or the account has no
/// usable login. Returns whether it changed anything. The login is only looked
/// up when the flag is missing.
fn set_onboarding_flag(
    root: &mut serde_json::Map<String, serde_json::Value>,
    has_login: &dyn Fn() -> bool,
) -> bool {
    if root.get(ONBOARDING_FLAG).and_then(|v| v.as_bool()) == Some(true) || !has_login() {
        return false;
    }
    root.insert(ONBOARDING_FLAG.to_string(), serde_json::Value::Bool(true));
    true
}

/// Set the trust flag (and the runner's marker) on `projects[key]`. Returns
/// whether it changed anything; `Err` is the [`TrustOutcome::Skipped`] label
/// for a document whose shape we do not understand.
fn set_trust_flag(
    root: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    mark_runner_minted: bool,
) -> Result<bool, &'static str> {
    let projects = root
        .entry(PROJECTS_KEY)
        .or_insert_with(|| serde_json::Value::Object(Default::default()))
        .as_object_mut()
        .ok_or("projects is not a JSON object")?;
    let entry = projects
        .entry(key)
        .or_insert_with(|| serde_json::Value::Object(Default::default()))
        .as_object_mut()
        .ok_or("project entry is not a JSON object")?;

    if entry.get(TRUST_FLAG).and_then(|v| v.as_bool()) == Some(true) {
        return Ok(false);
    }
    entry.insert(TRUST_FLAG.to_string(), serde_json::Value::Bool(true));
    if mark_runner_minted {
        entry.insert(
            RUNNER_MINTED_FLAG.to_string(),
            serde_json::Value::Bool(true),
        );
    }
    Ok(true)
}

/// Run `edit` (read, change, save) again while another writer changes the file
/// between its read and its save.
fn retry_on_change<T>(mut edit: impl FnMut() -> Result<T, SaveError>) -> Result<T, String> {
    for _ in 0..SAVE_ATTEMPTS {
        match edit() {
            Err(SaveError::Changed) => {
                debug!("workspace trust: config changed under us; editing the new content")
            }
            Err(SaveError::Io(e)) => return Err(e),
            Ok(done) => return Ok(done),
        }
    }
    Err(format!(
        "config changed under us {SAVE_ATTEMPTS} times; not clobbering"
    ))
}

/// The core of both `ensure_*_in` doors. `has_login` is injected so that tests
/// never read a real credential; it runs between the read and the write.
fn ensure_trusted(
    config_file: &Path,
    key: &str,
    mark_runner_minted: bool,
    has_login: &dyn Fn() -> bool,
) -> TrustOutcome {
    // The common case. It must not queue behind another spawn's save.
    if read_doc_quietly(config_file)
        .is_some_and(|doc| is_onboarded(&doc) && entry_is_true(&doc, key, TRUST_FLAG))
    {
        return TrustOutcome::AlreadyTrusted;
    }
    let _editing = one_edit_at_a_time(config_file);
    retry_on_change(|| edit_trust(config_file, key, mark_runner_minted, has_login)).unwrap_or_else(
        |e| {
            if !reads_true(config_file, key, TRUST_FLAG) {
                return TrustOutcome::Failed(e);
            }
            // Trust is there, so the spawn need not be refused.
            warn!(
                config = %config_file.display(),
                error = %e,
                "workspace trust: already trusted, but the config could not be saved; the session \
                 may stop on the first-run screens"
            );
            TrustOutcome::AlreadyTrusted
        },
    )
}

/// Held for one read-change-save of `config_file`, so that this runner's own
/// threads do not edit it under each other. It goes by the path as spelled; the
/// CLI's lock and the compare stand behind two spellings of one file.
fn one_edit_at_a_time(config_file: &Path) -> MutexGuard<'static, ()> {
    // One entry per account config file, for the life of the process.
    static FILES: LazyLock<Mutex<HashMap<PathBuf, &'static Mutex<()>>>> =
        LazyLock::new(Default::default);
    let file: &'static Mutex<()> = FILES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(config_file.to_path_buf())
        .or_insert_with(|| Box::leak(Box::default()));
    file.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One attempt of [`ensure_trusted`].
fn edit_trust(
    config_file: &Path,
    key: &str,
    mark_runner_minted: bool,
    has_login: &dyn Fn() -> bool,
) -> Result<TrustOutcome, SaveError> {
    let mut read = read_config(config_file);
    if matches!(read, Ok(None)) {
        // The CLI creates this file itself at first launch, but it also stops
        // that launch on its first-run screens. With a login there is nothing
        // left for a person to do there; without one there is.
        if !has_login() {
            return Ok(TrustOutcome::Skipped("no config file"));
        }
        match create_config(config_file, key, mark_runner_minted) {
            Ok(true) => return Ok(TrustOutcome::Trusted),
            // A file appeared since the read. It is someone else's state, so
            // edit it like any existing config.
            Ok(false) => read = read_config(config_file),
            Err(e) => return Err(SaveError::Io(e)),
        }
    }
    let raw = match read {
        Ok(Some(raw)) => raw,
        // Not there to read, but in the way of a create: retrying cannot help.
        Ok(None) if config_file.is_symlink() => {
            return Err(SaveError::Io("config is a link to a missing file".into()))
        }
        Ok(None) => return Err(SaveError::Changed),
        Err(e) => return Err(SaveError::Io(e)),
    };

    // Never overwrite a config we could not parse — that is someone else's
    // half-written state, or a format we do not understand.
    let mut doc: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return Ok(TrustOutcome::Skipped(leak_parse_reason(e))),
    };
    let Some(root) = doc.as_object_mut() else {
        return Ok(TrustOutcome::Skipped("config is not a JSON object"));
    };

    let trust_added = match set_trust_flag(root, key, mark_runner_minted) {
        Ok(added) => added,
        Err(why) => return Ok(TrustOutcome::Skipped(why)),
    };
    let onboarding_completed = set_onboarding_flag(root, has_login);
    if !trust_added && !onboarding_completed {
        return Ok(TrustOutcome::AlreadyTrusted);
    }

    match write_atomically(config_file, &doc, &raw) {
        Ok(bytes) => {
            info!(
                config = %config_file.display(),
                project = %key,
                bytes,
                trust_added,
                onboarding_completed,
                "workspace trust: pre-accepted (rewrote account config)"
            );
            Ok(if trust_added {
                TrustOutcome::Trusted
            } else {
                TrustOutcome::OnboardingCompleted
            })
        }
        Err(e) => Err(e),
    }
}

/// Create the config of an account that has a login but was never opened:
/// onboarding complete, plus the trust entry for `key`. `Ok(false)` means a file
/// is there now and was NOT touched.
fn create_config(config_file: &Path, key: &str, mark_runner_minted: bool) -> Result<bool, String> {
    let mut root = serde_json::Map::new();
    root.insert(ONBOARDING_FLAG.to_string(), serde_json::Value::Bool(true));
    set_trust_flag(&mut root, key, mark_runner_minted)?;
    let body = serde_json::to_vec_pretty(&root).map_err(|e| format!("serialize: {e}"))?;

    let _lock = ConfigLock::take(config_file, LOCK_WAIT);
    for attempt in 0..2 {
        match staged_temp(config_file, &body)?.persist_noclobber(config_file) {
            Ok(_) => {
                info!(
                    config = %config_file.display(),
                    project = %key,
                    bytes = body.len(),
                    "workspace trust: pre-accepted (created config for a logged-in account that had none)"
                );
                return Ok(true);
            }
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            // The sharing violation `write_atomically` also waits out.
            Err(e) if attempt == 0 => {
                debug!(error = %e.error, "workspace trust: create failed, retrying once");
                std::thread::sleep(RENAME_BACKOFF);
            }
            Err(e) => return Err(format!("create: {}", e.error)),
        }
    }
    unreachable!("loop returns on both the success and the final-failure arm")
}

/// The CLI's lock on one config file, held for the length of a save.
///
/// A takeover has a gap that a directory lock cannot close: between reading its
/// age and removing it, another process may have taken it over already. The
/// compare in [`write_atomically`] still stands behind it.
struct ConfigLock {
    dir: PathBuf,
    taken: Option<SystemTime>,
}

impl ConfigLock {
    /// `None` when the lock stays busy for `wait` or cannot be made.
    fn take(config_file: &Path, wait: Duration) -> Option<Self> {
        let mut dir = config_file.as_os_str().to_owned();
        dir.push(".lock");
        let dir = PathBuf::from(dir);
        let give_up = Instant::now() + wait;
        loop {
            match std::fs::create_dir(&dir) {
                Ok(()) => {
                    let taken = lock_stamp(&dir);
                    return Some(Self { dir, taken });
                }
                // Windows denies access while a removed directory is still open.
                Err(e)
                    if e.kind() == std::io::ErrorKind::AlreadyExists
                        || (cfg!(windows) && e.kind() == std::io::ErrorKind::PermissionDenied) =>
                {
                    let age = lock_stamp(&dir).and_then(|t| t.elapsed().ok());
                    if age.is_some_and(|a| a > LOCK_STALE) {
                        // Its holder died. Only an empty directory goes.
                        let _ = std::fs::remove_dir(&dir);
                    }
                }
                Err(e) => {
                    debug!(error = %e, "workspace trust: cannot make the config lock");
                    return None;
                }
            }
            if Instant::now() >= give_up {
                debug!(lock = %dir.display(), "workspace trust: config lock stays busy");
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        // Not ours any more when someone took it over as stale.
        if self.taken.is_none() || lock_stamp(&self.dir) == self.taken {
            let _ = std::fs::remove_dir(&self.dir);
        }
    }
}

fn lock_stamp(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

/// A parse failure is a `Skipped`, not a `Failed`: the file is left strictly
/// alone, which is the documented "never write what we could not parse" rule.
/// The label is fixed so it stays greppable.
fn leak_parse_reason(_e: serde_json::Error) -> &'static str {
    "config did not parse"
}

/// Write `body` to a UNIQUE temp file beside `target`, fsynced and 0600, ready
/// to be renamed into place.
///
/// The temp file must be unique per *call*, not per process: several threads in
/// one runner (the terminal pool, the axum handlers, each spawn path) can reach
/// the same account directory at once, and a shared temp path lets one thread's
/// rename publish another thread's half-written document.
fn staged_temp(target: &Path, body: &[u8]) -> Result<tempfile::NamedTempFile, String> {
    let dir = target
        .parent()
        .ok_or_else(|| "config path has no parent".to_string())?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| format!("temp create: {e}"))?;
    tmp.write_all(body)
        .map_err(|e| format!("temp write: {e}"))?;
    // Atomic for readers is not the same as durable. Without this, a crash
    // just after the rename can leave a zero-length file where live account
    // state used to be.
    tmp.as_file()
        .sync_all()
        .map_err(|e| format!("temp fsync: {e}"))?;

    // The CLI stores this 0600. A rename carries the TEMP file's mode, so
    // set it before the rename — a window at 0644 would expose OAuth
    // account state to other local users.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("temp chmod: {e}"))?;
    }
    Ok(tmp)
}

/// Serialize `doc` to a [`staged_temp`] file, then rename it over `target`.
/// Returns the byte count written.
///
/// `read` is the content the document was made from. If the file holds anything
/// else immediately before the rename, another writer got there first and our
/// document is stale: [`SaveError::Changed`], and nothing is written. The compare
/// and the rename run under the CLI's lock when it can be had ([`LOCK_WAIT`]).
fn write_atomically(
    target: &Path,
    doc: &serde_json::Value,
    read: &str,
) -> Result<usize, SaveError> {
    let body =
        serde_json::to_vec_pretty(doc).map_err(|e| SaveError::Io(format!("serialize: {e}")))?;
    let _lock = ConfigLock::take(target, LOCK_WAIT);
    // The CLI saves through a link and keeps it, so the rename must hit its target.
    let target = &std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());

    for attempt in 0..2 {
        let tmp = staged_temp(target, &body).map_err(SaveError::Io)?;

        match std::fs::read(target) {
            Ok(now) if now == read.as_bytes() => {}
            Ok(_) => return Err(SaveError::Changed),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(SaveError::Changed),
            Err(e) if attempt == 0 => {
                debug!(error = %e, "workspace trust: re-read failed, retrying once");
                std::thread::sleep(RENAME_BACKOFF);
                continue;
            }
            Err(e) => return Err(SaveError::Io(format!("re-read: {e}"))),
        }

        match tmp.persist(target) {
            Ok(_) => return Ok(body.len()),
            // A live CLI session or an AV scanner holding the target open shows
            // up as a sharing violation on Windows. One short backoff converts
            // most of those into a success instead of a trust dialog.
            Err(e) if attempt == 0 => {
                debug!(error = %e, "workspace trust: rename failed, retrying once");
                std::thread::sleep(RENAME_BACKOFF);
            }
            Err(e) => return Err(SaveError::Io(format!("rename: {e}"))),
        }
    }
    unreachable!("loop returns on both the success and the final-failure arm")
}

/// Pre-trust `working_dir` in the account configs named by `targets`.
///
/// Best-effort and never fatal — callers ignore the result and spawn either
/// way. A `working_dir` that is relative or does not resolve is skipped
/// outright rather than turned into a key no CLI will read.
pub fn ensure_workspace_trusted(working_dir: &str, targets: TrustTargets<'_>) {
    if working_dir.trim().is_empty() {
        return;
    }
    let Some(key) = project_key(Path::new(working_dir)) else {
        debug!(
            dir = %working_dir,
            "workspace trust: skipped (path is relative or did not resolve)"
        );
        return;
    };

    match targets {
        TrustTargets::Account(config_dir) => report(config_dir, &key),
        TrustTargets::EveryKnownAccount => {
            // Read the roster file directly. `settings::get_claude_config_dirs`
            // routes through the full settings load, which is a WRITER by side
            // effect (it can rewrite `claude-accounts.json`, mint a
            // `local_user_id` and reach the OS keyring) — far too much to put
            // on the terminal-creation path.
            let dirs_list = crate::claude_accounts::load()
                .map(|r| r.claude_config_dirs)
                .unwrap_or_default();
            for dir in &dirs_list {
                report(Some(dir), &key);
            }
            report(None, &key);
        }
    }
}

/// Run one pre-trust and log the non-steady-state outcomes. Every write is
/// logged inside [`ensure_trusted`] at `info!`, because that is the only record
/// that we rewrote a live, credential-bearing account file.
fn report(config_dir: Option<&str>, key: &str) {
    let Some(config_file) = config_file_for(config_dir) else {
        return;
    };
    let config_file = config_file.as_path();
    // This path mints with no derivation and no dial check, so every write it
    // makes is stamped runner-minted.
    match ensure_runner_minted_trust_in(config_file, config_dir, key) {
        TrustOutcome::AlreadyTrusted
        | TrustOutcome::OnboardingCompleted
        | TrustOutcome::Trusted => {}
        TrustOutcome::Skipped(reason) => {
            debug!(
                config = %config_file.display(),
                project = %key,
                reason,
                "workspace trust: skipped"
            );
        }
        TrustOutcome::Failed(e) => {
            warn!(
                config = %config_file.display(),
                project = %key,
                error = %e,
                "workspace trust: could not pre-accept; the session may face the trust dialog"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
    }

    fn trust_flag(path: &Path, key: &str) -> Option<bool> {
        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        doc.get(PROJECTS_KEY)?.get(key)?.get(TRUST_FLAG)?.as_bool()
    }

    const KEY: &str = "D:/w/repo";

    /// Grant [`KEY`] with the login answer given, so no test here reads a real
    /// credential.
    fn trust(cfg: &Path, login: bool) -> TrustOutcome {
        ensure_trusted(cfg, KEY, false, &|| login)
    }

    fn read_doc(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The core promise: an untrusted project becomes trusted.
    #[test]
    fn sets_the_flag_for_a_new_project() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(&cfg, r#"{"projects":{}}"#);

        assert_eq!(trust(&cfg, false), TrustOutcome::Trusted);
        assert_eq!(trust_flag(&cfg, "D:/w/repo"), Some(true));
    }

    /// An entry that exists but carries the flag as `false` — exactly the shape
    /// observed for the repo that raised the dialog on the operator box — must
    /// be upgraded, not mistaken for already-trusted.
    #[test]
    fn upgrades_an_entry_whose_flag_is_false() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(
            &cfg,
            r#"{"projects":{"D:/w/repo":{"hasTrustDialogAccepted":false,"allowedTools":[]}}}"#,
        );

        assert_eq!(trust(&cfg, false), TrustOutcome::Trusted);
        assert_eq!(trust_flag(&cfg, "D:/w/repo"), Some(true));
    }

    /// Idempotence is what keeps writes rare against a live file — the second
    /// call must not rewrite it.
    #[test]
    fn already_trusted_does_not_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(
            &cfg,
            r#"{"projects":{"D:/w/repo":{"hasTrustDialogAccepted":true}}}"#,
        );
        let before = std::fs::read_to_string(&cfg).unwrap();

        assert_eq!(trust(&cfg, false), TrustOutcome::AlreadyTrusted);
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            before,
            "the file must be byte-identical when nothing needed changing"
        );
    }

    /// Every sibling VALUE survives. Order is not asserted: it follows from a
    /// serde_json feature this crate does not choose (see the module docs).
    #[test]
    fn preserves_unrelated_account_state() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(
            &cfg,
            r#"{"oauthAccount":{"emailAddress":"a@b.c"},"numStartups":41,
                "mcpServers":{"coord":{"url":"http://x"}},
                "projects":{"D:/w/other":{"hasTrustDialogAccepted":true,"history":[1,2]}}}"#,
        );

        assert_eq!(trust(&cfg, false), TrustOutcome::Trusted);

        let doc: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(doc["oauthAccount"]["emailAddress"], "a@b.c");
        assert_eq!(doc["numStartups"], 41);
        assert_eq!(doc["mcpServers"]["coord"]["url"], "http://x");
        assert_eq!(trust_flag(&cfg, "D:/w/other"), Some(true));
        assert_eq!(doc[PROJECTS_KEY]["D:/w/other"]["history"][1], 2);
        assert_eq!(trust_flag(&cfg, "D:/w/repo"), Some(true));
    }

    /// A config we cannot parse is left strictly alone — we would otherwise
    /// replace a concurrently-half-written file with a "repaired" one that has
    /// lost the account's state. A login does not change that.
    #[test]
    fn refuses_to_rewrite_an_unparseable_config() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(&cfg, "{ this is not json");

        for login in [false, true] {
            assert_eq!(
                trust(&cfg, login),
                TrustOutcome::Skipped("config did not parse")
            );
            complete_onboarding(&cfg, &|| login);
            assert_eq!(
                std::fs::read_to_string(&cfg).unwrap(),
                "{ this is not json",
                "the original bytes must survive"
            );
        }
    }

    /// An account with neither a config nor a login gets no invented file: its
    /// first-run screens are where a person logs in.
    #[test]
    fn missing_config_without_a_login_is_skipped_not_created() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);

        assert_eq!(trust(&cfg, false), TrustOutcome::Skipped("no config file"));
        assert!(!cfg.exists(), "must not create the file");
    }

    /// A logged-in account that was never opened gets a config that is past
    /// onboarding and trusts the target, readable by its owner only. The entry
    /// is stamped, so it cannot later pass for a human's grant.
    #[test]
    fn missing_config_with_a_login_is_created_onboarded_and_trusted() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);

        assert_eq!(
            ensure_trusted(&cfg, KEY, true, &|| true),
            TrustOutcome::Trusted
        );
        assert_eq!(
            read_doc(&cfg),
            serde_json::json!({
                "hasCompletedOnboarding": true,
                "projects": { KEY: { TRUST_FLAG: true, RUNNER_MINTED_FLAG: true } }
            })
        );
        assert!(is_runner_minted(&cfg, KEY));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cfg).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Everything is in place now, so the next call writes nothing.
        assert_eq!(trust(&cfg, true), TrustOutcome::AlreadyTrusted);
    }

    /// The child's file, for the writer and the readers alike: the account's
    /// own, `~/.claude.json` for the default account, and the older
    /// `.config.json` ahead of either once it has content.
    #[test]
    fn the_config_file_is_the_one_the_child_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let account = tmp.path().join("account");
        let default_dir = home.join(".claude");
        std::fs::create_dir_all(&default_dir).unwrap();
        std::fs::create_dir_all(&account).unwrap();
        let chosen = || {
            let dir = account.to_string_lossy().into_owned();
            config_file_in(Some(dir), Some(home.clone())).unwrap()
        };
        let default = || config_file_in(None, Some(home.clone())).unwrap();

        assert_eq!(chosen(), account.join(CONFIG_FILE));
        assert_eq!(default(), home.join(CONFIG_FILE));
        assert_eq!(config_file_in(None, None), None);

        for (dir, file) in [
            (&account, &chosen as &dyn Fn() -> PathBuf),
            (&default_dir, &default),
        ] {
            let legacy = dir.join(LEGACY_CONFIG_FILE);
            write(&legacy, "");
            assert_ne!(file(), legacy, "an empty one is ignored");
            write(&legacy, "{}");
            assert_eq!(file(), legacy);
        }
    }

    /// A child given no account inherits the runner's `CLAUDE_CONFIG_DIR`. A
    /// login under `~/.claude` is another account's, so nothing is seeded.
    ///
    /// Unix only: Windows takes the home from the OS, not from the fixture's
    /// variables, so these writes would replace the real login there.
    #[cfg(unix)]
    #[test]
    fn an_inherited_config_dir_is_the_account_written_and_asked_for_a_login() {
        let amb = crate::ambient::test_support::isolated_ambient();
        let home = dirs::home_dir().unwrap();
        assert_eq!(home, amb.dir(), "about to write a login under this home");
        let login = r#"{"claudeAiOauth":{"accessToken":"x","expiresAt":9999999999999}}"#;
        std::fs::create_dir_all(home.join(".claude")).unwrap();
        write(&home.join(".claude/.credentials.json"), login);
        assert_eq!(config_file_for(None), Some(home.join(CONFIG_FILE)));
        assert!(has_login(None));

        let inherited = tempfile::tempdir().unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", inherited.path());
        let cfg = inherited.path().join(CONFIG_FILE);
        assert_eq!(config_file_for(None), Some(cfg.clone()));
        assert_eq!(
            ensure_trusted_in(&cfg, None, "D:/w/repo"),
            TrustOutcome::Skipped("no config file")
        );

        write(&inherited.path().join(".credentials.json"), login);
        assert_eq!(
            ensure_trusted_in(&cfg, None, "D:/w/repo"),
            TrustOutcome::Trusted
        );
        assert!(!home.join(CONFIG_FILE).exists());
    }

    /// The part of the test above that touches no home, for every platform.
    #[test]
    fn a_child_with_no_account_reads_the_inherited_dir() {
        let _amb = crate::ambient::test_support::isolated_ambient();
        let inherited = tempfile::tempdir().unwrap();
        std::env::set_var("CLAUDE_CONFIG_DIR", inherited.path());
        let file = inherited.path().join(CONFIG_FILE);
        assert_eq!(config_file_for(None), Some(file));
        assert!(!has_login(None), "a login elsewhere is another account's");
        write(
            &inherited.path().join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"x","expiresAt":9999999999999}}"#,
        );
        assert!(has_login(None));
    }

    /// The create refuses the link and the read finds nothing behind it, so
    /// this is no race to retry.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_missing_config_is_named_as_such() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        std::os::unix::fs::symlink(tmp.path().join("gone.json"), &cfg).unwrap();
        assert_eq!(
            trust(&cfg, true),
            TrustOutcome::Failed("config is a link to a missing file".into())
        );
        assert!(cfg.is_symlink());
    }

    /// The public door reads the login of the dir it is given, not of the
    /// machine's default account.
    #[test]
    fn the_login_is_looked_up_in_the_given_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        let dir = tmp.path().to_string_lossy().into_owned();

        assert_eq!(
            ensure_trusted_in(&cfg, Some(&dir), KEY),
            TrustOutcome::Skipped("no config file")
        );
        write(
            &tmp.path().join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"test"}}"#,
        );
        assert_eq!(
            ensure_trusted_in(&cfg, Some(&dir), KEY),
            TrustOutcome::Trusted
        );
    }

    /// A first launch that never finished leaves a file without the onboarding
    /// flag. With a login it is completed even though trust is already there;
    /// the entry is not re-stamped and nothing else changes.
    #[test]
    fn completes_onboarding_when_trust_is_already_present() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        for flag in ["", r#""hasCompletedOnboarding":false,"#] {
            write(
                &cfg,
                &format!(
                    r#"{{{flag}"numStartups":3,"projects":{{"D:/w/repo":
                        {{"hasTrustDialogAccepted":true,"history":[1]}}}}}}"#
                ),
            );
            assert_eq!(
                ensure_trusted(&cfg, KEY, true, &|| true),
                TrustOutcome::OnboardingCompleted
            );
            assert_eq!(
                read_doc(&cfg),
                serde_json::json!({
                    "hasCompletedOnboarding": true,
                    "numStartups": 3,
                    "projects": { KEY: { TRUST_FLAG: true, "history": [1] } }
                })
            );
        }
    }

    /// Trust and onboarding land together when both are missing; without a
    /// login only trust does.
    #[test]
    fn onboarding_is_completed_with_the_grant_only_for_a_logged_in_account() {
        for login in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = tmp.path().join(CONFIG_FILE);
            write(&cfg, r#"{"projects":{}}"#);

            assert_eq!(trust(&cfg, login), TrustOutcome::Trusted);
            assert_eq!(trust_flag(&cfg, KEY), Some(true));
            assert_eq!(read_doc(&cfg).get(ONBOARDING_FLAG).is_some(), login);
        }
    }

    /// A file that appears between the read and the create is never
    /// overwritten: its content stays, and trust and the flag are added to it.
    /// The login lookup runs in that window, so the test writes the file there.
    #[test]
    fn a_config_that_appears_before_the_create_is_kept_and_completed() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        let cli_writes_first = || {
            if !cfg.exists() {
                write(&cfg, r#"{"userID":"from-the-cli"}"#);
            }
            true
        };

        assert_eq!(
            ensure_trusted(&cfg, KEY, true, &cli_writes_first),
            TrustOutcome::Trusted
        );
        assert_eq!(
            read_doc(&cfg),
            serde_json::json!({
                "userID": "from-the-cli",
                "hasCompletedOnboarding": true,
                "projects": { KEY: { TRUST_FLAG: true, RUNNER_MINTED_FLAG: true } }
            })
        );
    }

    /// A config that cannot be read is a failure, not a missing file: nothing
    /// is created or replaced. (A directory stands in for an unreadable file.)
    #[test]
    fn an_unreadable_config_is_a_failure_and_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        std::fs::create_dir(&cfg).unwrap();

        let outcome = trust(&cfg, true);
        assert!(
            matches!(&outcome, TrustOutcome::Failed(e) if e.starts_with("read:")),
            "{outcome:?}"
        );
        assert!(cfg.is_dir());
    }

    /// The step for an already-trusted target sets only the flag, only with a
    /// login, and never creates a file or a trust entry.
    #[test]
    fn complete_onboarding_sets_only_the_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        complete_onboarding(&cfg, &|| true);
        assert!(!cfg.exists(), "must not create the file");

        write(&cfg, r#"{"numStartups":1}"#);
        complete_onboarding(&cfg, &|| false);
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            r#"{"numStartups":1}"#
        );
        complete_onboarding(&cfg, &|| true);
        assert_eq!(
            read_doc(&cfg),
            serde_json::json!({ "numStartups": 1, "hasCompletedOnboarding": true })
        );
    }

    /// A config with no `projects` map at all still gets one.
    #[test]
    fn creates_the_projects_map_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(&cfg, r#"{"numStartups":1}"#);

        assert_eq!(trust(&cfg, false), TrustOutcome::Trusted);
        assert_eq!(trust_flag(&cfg, "D:/w/repo"), Some(true));
    }

    /// The key is the GIT ROOT, not the cwd — the property that makes the entry
    /// the one the CLI actually looks up.
    #[test]
    fn key_is_the_enclosing_git_root_not_the_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let nested = repo.join("src").join("deep");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();

        assert_eq!(project_key(&nested), project_key(&repo));
        let key = project_key(&nested).unwrap();
        assert!(key.ends_with("/repo"), "got {key}");
    }

    /// A linked worktree marks its root with a `.git` FILE, and is therefore its
    /// own trust key — never covered by the parent repo's entry. This is the
    /// case that makes a one-time backfill insufficient.
    #[test]
    fn a_linked_worktree_is_its_own_key() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        let wt = repo.join("agent-worktrees").join("abc");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir(repo.join(".git")).unwrap();
        write(&wt.join(".git"), "gitdir: ../../.git/worktrees/abc");

        assert_ne!(project_key(&wt), project_key(&repo));
        let key = project_key(&wt).unwrap();
        assert!(key.ends_with("/abc"), "got {key}");
    }

    /// Outside any repository the key is the directory itself.
    #[test]
    fn key_falls_back_to_the_directory_outside_a_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();

        assert!(project_key(&plain).unwrap().ends_with("/plain"));
    }

    /// A relative path would resolve against the RUNNER's cwd, and an absent
    /// one cannot resolve at all. Both are refused rather than guessed, so we
    /// never write a key no CLI will look up.
    #[test]
    fn relative_or_missing_paths_yield_no_key() {
        assert_eq!(project_key(Path::new("some/relative/dir")), None);
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(project_key(&tmp.path().join("does-not-exist")), None);
    }

    /// Keys are forward-slashed with no verbatim prefix. The UNC form is the
    /// one that silently produced a `UNC/server/...` key that the CLI could
    /// never match.
    #[test]
    fn keys_strip_both_verbatim_prefixes() {
        assert_eq!(
            to_key_string(Path::new(r"\\?\D:\qontinui-root\ui-bridge")),
            "D:/qontinui-root/ui-bridge"
        );
        assert_eq!(
            to_key_string(Path::new(r"\\?\UNC\server\share\dir")),
            "//server/share/dir"
        );
    }

    /// The stale-document guard: if the file changed between our read and our
    /// rename, we abort rather than clobber the other writer's document. The two
    /// contents here have the same length.
    #[test]
    fn refuses_to_clobber_a_config_that_changed_under_us() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(&cfg, r#"{"numStartups":2}"#);
        let doc = serde_json::json!({ "numStartups": 1 });

        assert_eq!(
            write_atomically(&cfg, &doc, r#"{"numStartups":1}"#),
            Err(SaveError::Changed)
        );
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            r#"{"numStartups":2}"#
        );
        assert!(!lock_of(&cfg).exists(), "the lock is given back");
    }

    fn lock_of(cfg: &Path) -> PathBuf {
        cfg.with_file_name(format!("{CONFIG_FILE}.lock"))
    }

    /// A save that lands between the read and the write is kept, and the edit is
    /// made on top of it. The login lookup runs in that window.
    #[test]
    fn an_edit_is_made_again_on_a_config_that_changed_under_it() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(&cfg, r#"{"numStartups":1}"#);
        let cli_saves_once = || {
            if read_doc(&cfg)["numStartups"] == 1 {
                write(&cfg, r#"{"numStartups":2}"#);
            }
            true
        };

        assert_eq!(
            ensure_trusted(&cfg, KEY, false, &cli_saves_once),
            TrustOutcome::Trusted
        );
        assert_eq!(
            read_doc(&cfg),
            serde_json::json!({
                "numStartups": 2,
                "hasCompletedOnboarding": true,
                "projects": { KEY: { TRUST_FLAG: true } }
            })
        );

        write(&cfg, r#"{"numStartups":1}"#);
        complete_onboarding(&cfg, &cli_saves_once);
        assert_eq!(
            read_doc(&cfg),
            serde_json::json!({ "numStartups": 2, "hasCompletedOnboarding": true })
        );
    }

    /// A file that changes on every attempt is left alone in the end.
    #[test]
    fn a_config_that_never_holds_still_is_a_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(&cfg, r#"{"numStartups":0}"#);
        let cli_always_saves = || {
            let n = read_doc(&cfg)["numStartups"].as_u64().unwrap() + 1;
            write(&cfg, &format!(r#"{{"numStartups":{n}}}"#));
            true
        };

        let outcome = ensure_trusted(&cfg, KEY, false, &cli_always_saves);
        assert!(
            matches!(&outcome, TrustOutcome::Failed(e) if e.contains("changed under us")),
            "{outcome:?}"
        );
        assert_eq!(
            read_doc(&cfg),
            serde_json::json!({ "numStartups": SAVE_ATTEMPTS })
        );
    }

    /// Several sessions starting at once on one account: every grant lands,
    /// whether the config has to be created first (with a login) or is there
    /// already (without one, so the lookup runs inside every edit). The runner
    /// makes one edit of a file at a time, so there may be more of them than
    /// [`SAVE_ATTEMPTS`].
    #[test]
    fn grants_made_at_once_on_one_account_all_land() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const SPAWNS: usize = SAVE_ATTEMPTS + 4;
        for never_opened in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let cfg = tmp.path().join(CONFIG_FILE);
            if !never_opened {
                write(&cfg, "{}");
            }
            let start = std::sync::Barrier::new(SPAWNS);
            let editing = AtomicUsize::new(0);
            let login = || {
                assert_eq!(
                    editing.fetch_add(1, Ordering::SeqCst),
                    0,
                    "two edits at once"
                );
                std::thread::sleep(Duration::from_millis(2));
                editing.fetch_sub(1, Ordering::SeqCst);
                never_opened
            };
            let key = |n: usize| format!("{KEY}-{n}");

            std::thread::scope(|s| {
                for n in 0..SPAWNS {
                    let (cfg, start, login, key) = (&cfg, &start, &login, &key);
                    s.spawn(move || {
                        start.wait();
                        assert_eq!(
                            ensure_trusted(cfg, &key(n), false, login),
                            TrustOutcome::Trusted
                        );
                    });
                }
            });
            for n in 0..SPAWNS {
                assert_eq!(trust_flag(&cfg, &key(n)), Some(true), "grant {n} was lost");
            }
            assert!(!lock_of(&cfg).exists(), "the lock is given back");
        }
    }

    /// A trusted, onboarded target does not wait for another edit of the file.
    #[test]
    fn a_spawn_with_nothing_to_write_waits_for_no_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        assert_eq!(trust(&cfg, true), TrustOutcome::Trusted);

        let _another_edit = one_edit_at_a_time(&cfg);
        let (done, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            complete_onboarding(&cfg, &|| true);
            let _ = done.send(trust(&cfg, true));
        });
        assert_eq!(
            answer.recv_timeout(Duration::from_secs(10)),
            Ok(TrustOutcome::AlreadyTrusted)
        );
    }

    /// The lock is had once its holder gives it back.
    #[test]
    fn the_lock_is_waited_for() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        let lock = lock_of(&cfg);
        let given_back = AtomicBool::new(false);
        std::fs::create_dir(&lock).unwrap();

        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                given_back.store(true, Ordering::SeqCst);
                std::fs::remove_dir(&lock).unwrap();
            });
            // Far longer than any scheduling delay, and shorter than the age at
            // which the lock may be taken over.
            let mine = ConfigLock::take(&cfg, LOCK_STALE / 2);
            assert!(mine.is_some() && given_back.load(Ordering::SeqCst));
        });
        assert!(!lock.exists(), "given back when dropped");
    }

    /// Both ways of saving wait for a busy lock, then go on without it and leave
    /// it to its holder. One whose holder died is taken over.
    #[test]
    fn a_save_goes_on_without_a_busy_lock_and_takes_over_a_dead_one() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        let lock = lock_of(&cfg);
        std::fs::create_dir(&lock).unwrap();

        for what in ["create", "rewrite"] {
            let begun = Instant::now();
            let outcome = ensure_trusted(&cfg, &format!("{KEY}-{what}"), false, &|| true);
            assert_eq!(outcome, TrustOutcome::Trusted, "{what}");
            assert!(begun.elapsed() >= LOCK_WAIT, "{what} did not try the lock");
            assert!(lock.exists(), "a live holder keeps its lock");
        }

        #[cfg(unix)]
        {
            let died = SystemTime::now() - LOCK_STALE * 2;
            std::fs::File::open(&lock)
                .unwrap()
                .set_modified(died)
                .unwrap();
            assert!(ConfigLock::take(&cfg, LOCK_WAIT).is_some());
            assert!(!lock.exists());
        }
    }

    /// A config file that is a link stays one, and its target gets the grant.
    #[cfg(unix)]
    #[test]
    fn a_linked_config_is_written_through() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        let real = tmp.path().join("real.json");
        write(&real, "{}");
        std::os::unix::fs::symlink(&real, &cfg).unwrap();

        assert_eq!(trust(&cfg, false), TrustOutcome::Trusted);
        assert!(cfg.symlink_metadata().unwrap().is_symlink());
        assert_eq!(trust_flag(&real, KEY), Some(true));
    }

    /// Trust that is already there never becomes a failure because the
    /// onboarding flag could not be saved.
    #[cfg(unix)]
    #[test]
    fn an_unsaved_onboarding_flag_does_not_undo_trust() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join(CONFIG_FILE);
        write(
            &cfg,
            r#"{"projects":{"D:/w/repo":{"hasTrustDialogAccepted":true}}}"#,
        );
        let mode = |m| std::fs::set_permissions(tmp.path(), PermissionsExt::from_mode(m)).unwrap();
        mode(0o500);
        // Root writes there all the same, and then there is nothing to test.
        let writable = tempfile::NamedTempFile::new_in(tmp.path()).is_ok();
        let outcome = trust(&cfg, true);
        mode(0o700);
        if !writable {
            assert_eq!(outcome, TrustOutcome::AlreadyTrusted);
        }
    }

    /// Exactly the outcomes that leave the flag set count as a landed grant.
    #[test]
    fn a_grant_landed_when_the_flag_reads_trusted() {
        for ok in [
            TrustOutcome::Trusted,
            TrustOutcome::OnboardingCompleted,
            TrustOutcome::AlreadyTrusted,
        ] {
            assert_eq!(ok.landed(), Ok(()));
        }
        assert_eq!(
            TrustOutcome::Skipped("no config file").landed(),
            Err(r#"Skipped("no config file")"#.to_string())
        );
        assert!(TrustOutcome::Failed("x".to_string()).landed().is_err());
    }
}
