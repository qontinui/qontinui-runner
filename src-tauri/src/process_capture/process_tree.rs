//! Process-tree discovery for managed processes.
//!
//! The runner spawns dev services through deep wrapper chains
//! (`cmd → poetry → python → uvicorn → uvicorn worker` on Windows).
//! `tokio::process::Child::id()` only knows the outer wrapper; the
//! service-bearing PID is several hops down. This module enumerates the
//! descendant tree of a spawned PID and identifies which descendant is the
//! "service" — the inner PID whose liveness determines whether the managed
//! process is doing its job. Phase 1 populates `ProcessRuntime.descendant_pids`
//! / `service_pid`; Phase 2 reads `service_pid` to detect inner-worker death.
//!
//! The table itself comes from [`super::process_table`], the runner's one
//! shared, in-process provider: `sysinfo` on Windows (with
//! `Get-CimInstance Win32_Process` via PowerShell kept only as its
//! circuit-protected fallback), and on Unix `/proc/<pid>/stat` for the parent
//! and start time and `/proc/<pid>/comm` for the image name. BFS runs in Rust.
//! The image name is one of the two witnesses of a live `claude`; the
//! session-liveness reads that combine it with Claude Code's own session
//! registry live in `crate::terminal::graceful_exit::PaneLook`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// A descendant PID + its creation time, used by Phase 4 to detect PID
/// reuse across runner restarts (the kernel recycles PIDs aggressively on
/// Windows; a long-running orphan's PID may belong to a brand-new unrelated
/// process by the next runner startup).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PidWithSpawnedAt {
    pub pid: u32,
    /// Process creation time as Unix epoch seconds. `0` if the platform
    /// helper failed to resolve it (e.g. permission-denied on `/proc/<pid>/stat`).
    pub spawned_at_unix: i64,
    /// The exact creation time (Windows FILETIME, 100 ns) when the table that
    /// produced this record carried one ([`ProcessSnapshot::creation_filetimes`]).
    /// A kill compares it EXACTLY against the live process's own; a record
    /// without it (the WMI fallback, a non-Windows walk, or a file persisted
    /// before this field) falls back to the second-granular window
    /// (`health::is_same_process`). `serde(default)`: older persisted state
    /// loads as `None`.
    ///
    /// Only an EXACT source may fill this: a `GetProcessTimes` value — the
    /// in-process walk's, or the CIM fallback's claude-image overlay
    /// ([`overlay_exact_creation_filetimes`]). CIM's own `CreationDate` is
    /// microsecond-truncated and can be an hour off in the DST fall-back hour;
    /// the exact compare would refuse every such record — fail safe, but the
    /// reap would silently stop — which is why the fallback never writes a
    /// CIM-derived value into `creation_filetimes`. A CIM-sourced time belongs
    /// in `spawned_at_unix` (the window), not here.
    #[serde(default)]
    pub spawned_at_ft: Option<u64>,
}

impl PidWithSpawnedAt {
    /// `pid`'s record as `snapshot` saw it: its creation time in Unix seconds
    /// (`0` when absent or unreadable) and its exact FILETIME when the
    /// snapshot carries one.
    pub fn from_snapshot(pid: u32, snapshot: &ProcessSnapshot) -> Self {
        PidWithSpawnedAt {
            pid,
            spawned_at_unix: snapshot.creation_times.get(&pid).copied().unwrap_or(0),
            spawned_at_ft: snapshot.creation_filetimes.get(&pid).copied(),
        }
    }
}

/// Snapshot of the process table relevant to one discovery pass.
///
/// `parent_map[parent_pid] -> [child_pid, ...]` is the BFS index;
/// `creation_times[pid] -> unix_secs` carries the lookup table built from
/// the same snapshot so Phase 4 can sanity-filter persisted PIDs without
/// re-querying WMI; `names[pid] -> image_name` carries each process's image
/// (e.g. `claude.exe` on Windows, `comm` on Unix) so the session liveness
/// poll can ask "is a live Claude process present in this subtree?" — the
/// image witness `crate::terminal::graceful_exit::PaneLook` reads.
#[derive(Debug, Clone)]
pub struct ProcessSnapshot {
    /// `true` when this is NOT a fresh read: the last good snapshot served
    /// after a failed one, or (with none) an empty table. `Default` sets it,
    /// so a degrade arm can never present a fabricated table as fresh; only a
    /// read that succeeded clears it ([`super::process_table`]). A kill or an
    /// absence decision must treat it as UNKNOWN ([`Self::is_unknown`]).
    pub stale: bool,
    /// Wall-clock epoch millis at which the read that produced this table
    /// BEGAN — a lower bound on when every row was observed. A memoized or
    /// stale answer carries its original read's time, not the time it was
    /// served. `0` when no read produced it (`Default`).
    pub observed_at_ms: i64,
    pub parent_map: HashMap<u32, Vec<u32>>,
    pub creation_times: HashMap<u32, i64>,
    pub names: HashMap<u32, String>,
    /// `exe_paths[pid] -> full executable path` (WMI `ExecutablePath` on
    /// Windows, `/proc/<pid>/exe` on Unix), when resolvable. Powers the
    /// qontinui-shim exclusion in [`is_countable_ai_cli`]: the path-identity
    /// shim is ALSO named `claude.exe`, and the one fact that distinguishes it
    /// from a real claude is the directory it lives in. Fail-open: a pid
    /// absent here (access denied, protected process) is treated as a real
    /// image — never as a shim.
    pub exe_paths: HashMap<u32, String>,
    /// `creation_filetimes[pid] -> Windows FILETIME` — 100-ns ticks since
    /// 1601-01-01 UTC, the kernel's own creation time (`GetProcessTimes`), the
    /// same domain Claude Code writes as `procStart` in
    /// `<config_dir>/sessions/<pid>.json` (`pidDomain: "win32:<host>"`). Filled
    /// by the in-process walk ([`super::process_table`]) for every row whose
    /// creation time it could read and did not withhold as a pid reused
    /// mid-walk. The PowerShell/CIM fallback ([`powershell_snapshot`]) fills it
    /// ONLY for the pids a registry row can be valid for (claude images and the
    /// JS runtimes an npm-installed Claude Code runs as), and only from
    /// `GetProcessTimes` ([`overlay_exact_creation_filetimes`]) — never from CIM's
    /// `CreationDate`, which is microsecond-truncated and can be an hour off in
    /// the DST fall-back hour (see [`PidWithSpawnedAt::spawned_at_ft`]). Every
    /// value here is therefore exact. The registry-row validity check
    /// ([`crate::session::claude_session_registry::registry_row_validity`])
    /// compares a row's `procStart` against it.
    ///
    /// Populated on Windows only. Empty elsewhere, and absent for a pid whose
    /// creation time could not be read — which a consumer must read as
    /// UNKNOWN, never as a match and never as a mismatch.
    pub creation_filetimes: HashMap<u32, u64>,
    /// `start_ticks[pid] -> /proc/<pid>/stat field 22`: the start time in clock
    /// ticks since boot, exactly as the kernel records it. Constant for the
    /// process's life and finer than `creation_times`' seconds (which divide
    /// these ticks and add `btime`, a value a wall-clock step can move between
    /// two reads), so a caller that binds a pid across two reads compares
    /// these. Filled by the `/proc` walk ([`snapshot_process_table_sync`]) for
    /// every row with a positive start.
    ///
    /// Populated on Linux only. Empty elsewhere, and absent for a pid whose
    /// `stat` did not parse — UNKNOWN, as for `creation_filetimes`.
    pub start_ticks: HashMap<u32, u64>,
}

/// Skew tolerance (millis) for the PID-reuse creation-time vs the reference
/// instant comparison in `crate::terminal::graceful_exit::PaneLook::claude_present`. Creation
/// times come from WMI at second granularity, so a beat of rounding slack is
/// always allowed before treating a tracked PID as reused.
pub(crate) const PID_REUSE_SKEW_MS: i64 = 5_000;

impl Default for ProcessSnapshot {
    /// An empty table flagged `stale`: absence of a read is UNKNOWN.
    fn default() -> Self {
        ProcessSnapshot {
            stale: true,
            observed_at_ms: 0,
            parent_map: HashMap::new(),
            creation_times: HashMap::new(),
            names: HashMap::new(),
            exe_paths: HashMap::new(),
            creation_filetimes: HashMap::new(),
            start_ticks: HashMap::new(),
        }
    }
}

impl ProcessSnapshot {
    /// True when nothing may be concluded from this snapshot's absences: it is
    /// `stale`, or its table is empty (the runner itself is always live, so an
    /// empty table is a failed read). A caller that kills, closes, or respawns
    /// because a process is NOT listed must not act when this is true.
    pub fn is_unknown(&self) -> bool {
        self.stale || self.parent_map.is_empty()
    }
}

/// Every PID in the **inclusive** subtree rooted at `root_pid`: the root
/// first — only when
/// the table holds it, so a root that has already exited is not reported as a
/// live process — then its descendants breadth-first. The walk the
/// graceful-exit probe classifies pid by pid
/// (`crate::terminal::graceful_exit::probe_from_snapshot`), where an image
/// name is one witness of a `claude` and Claude Code's own registry record is
/// the other.
pub fn inclusive_subtree_pids(root_pid: u32, snapshot: &ProcessSnapshot) -> Vec<u32> {
    let mut out = Vec::new();
    if snapshot.names.contains_key(&root_pid) || snapshot.creation_times.contains_key(&root_pid) {
        out.push(root_pid);
    }
    out.extend(
        bfs_descendants_from(root_pid, &snapshot.parent_map, &snapshot.creation_times)
            .iter()
            .map(|d| d.pid),
    );
    out
}

/// Extract the session id a process command line NAMES, returning it ONLY when
/// it is UUID-shaped (8-4-4-4-12 hex, case-insensitive). Handles every flag
/// that carries a concrete id in some CLI profile
/// ([`qontinui_runner_lib::cli_profile::id_flags`]), in each spelling the CLI
/// accepts — for Claude Code:
///   - `--session-id <uuid>` / `--session-id=<uuid>` / `--session-id "<uuid>"`
///   - `--resume <uuid>`     / `--resume=<uuid>`     / `--resume "<uuid>"`
///   - `-r <uuid>`  (the profile's short alias of `--resume`)
///
/// A long (`--`) flag is scanned as a substring; a short alias only at a token
/// boundary (see [`find_flag_uuid`]).
///
/// The resume forms matter because a resumed session's argv carries ONLY
/// `--resume` — `session::launch_spec::render_argv` drops `--session-id`
/// when a resume id is present. Reading them here is the SAME class of evidence
/// as reading `--session-id`: this is the live anchor process's own argv, which
/// names the id that process is demonstrably running under, so the resulting
/// bind stays [`crate::session::reconcile::BindOrigin::Authoritative`] and still
/// confirms only against a transcript for that exact id.
///
/// `--continue` / `-c` name no id and are deliberately not matched.
///
/// PRECEDENCE: `--resume` beats `--session-id`, mirroring
/// `launch_spec::render_argv` step 3 ("resume takes precedence over
/// session-id", `session/launch_spec.rs` `compose_flags` step 3) — the resume id is the
/// one the process actually runs under.
///
/// FORK: `--resume X --fork-session` names the PARENT, while the process runs a
/// new id (`--session-id` when it was given one, otherwise one this argv does
/// not carry). So a fork answers only from `--session-id`.
///
/// The UUID-shape gate is the safety net: a stray token that merely follows the
/// flag text (or a `--session-idX` false prefix) can never be mistaken for a
/// real id. `None` when no such flag is present or no value is UUID-shaped.
pub fn parse_session_id_from_cmdline(cmdline: &str) -> Option<String> {
    use qontinui_runner_lib::cli_profile;
    if cmdline
        .split_whitespace()
        .any(|t| t.trim_matches(|c| c == '"' || c == '\'') == "--fork-session")
    {
        // Claude Code's profile, not a lookup: `--fork-session` is Claude
        // Code's own flag, and the manifest has no fork field to find it by.
        return cli_profile::pin_flag(&cli_profile::claude::PROFILE)
            .and_then(|flag| find_flag_uuid(cmdline, flag, false));
    }
    let flags: Vec<(&str, bool)> = cli_profile::all()
        .iter()
        .flat_map(cli_profile::id_flags)
        .collect();
    // resume flags first — see PRECEDENCE above.
    let resumes = flags.iter().filter(|(_, resumes)| *resumes);
    let pins = flags.iter().filter(|(_, resumes)| !*resumes);
    resumes
        .chain(pins)
        .find_map(|&(flag, _)| find_flag_uuid(cmdline, flag, !flag.starts_with("--")))
}

/// Scan `cmdline` for `<needle>=<uuid>` / `<needle> <uuid>` (quotes tolerated)
/// and return the first UUID-shaped value.
///
/// `require_token_start` additionally demands the needle sit at a token
/// boundary (start of line, or after whitespace/quote). Required for the short
/// `-r`, which as a bare substring also occurs inside `--resume` and inside
/// ordinary paths (`C:\foo-r bar`); the long flags keep their historical
/// substring scan so their behavior is byte-identical to before.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn find_flag_uuid(cmdline: &str, needle: &str, require_token_start: bool) -> Option<String> {
    let mut search_from = 0usize;
    while let Some(rel) = cmdline[search_from..].find(needle) {
        let idx = search_from + rel;
        let after = &cmdline[idx + needle.len()..];
        search_from = idx + needle.len();
        if require_token_start {
            let prev = cmdline[..idx].chars().next_back();
            if !prev.is_none_or(|c| c.is_whitespace() || c == '"' || c == '\'') {
                continue;
            }
        }
        // Accept `=value` or ` value`; reject a glued `--session-idX` prefix.
        let value_part = if let Some(eq) = after.strip_prefix('=') {
            eq
        } else if after.starts_with(char::is_whitespace) || after.is_empty() {
            after
        } else {
            continue;
        };
        let tok = extract_first_token(value_part).trim_matches(|c| c == '"' || c == '\'');
        if is_uuid_shaped(tok) {
            return Some(tok.to_string());
        }
    }
    None
}

/// First whitespace-delimited token of `s`, leading whitespace/quote trimmed.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn extract_first_token(s: &str) -> &str {
    let s = s.trim_start();
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    &s[..end]
}

/// True iff `s` is a canonical 8-4-4-4-12 hex UUID (case-insensitive).
fn is_uuid_shaped(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    let lens = [8usize, 4, 4, 4, 12];
    if parts.len() != lens.len() {
        return false;
    }
    parts
        .iter()
        .zip(lens.iter())
        .all(|(p, &l)| p.len() == l && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// An image name as every image check compares it: the last path component,
/// lowercased, `.exe` stripped, and the ` (deleted)` the kernel appends to a
/// `/proc/<pid>/exe` target whose binary was replaced on disk (a package
/// upgrade under a running process) dropped first, so an exe path compares
/// like a name.
pub(crate) fn image_stem(name: &str) -> String {
    let name = name.strip_suffix(" (deleted)").unwrap_or(name);
    let base = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    match base.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => base,
    }
}

/// The Claude Code config dir a live process was started under. Read by the
/// resume door (`session::resume_door`) and by the graceful-exit probe's
/// registry witness, which adds each candidate's own config dir to the
/// discovered ones.
///
/// Claude Code's profile, not a lookup: every caller joins the answer to Claude
/// Code's own files (its session registry, its transcripts). A reader of
/// another CLI's account passes that profile to [`account_dir_of_pid`].
pub(crate) fn config_dir_of_pid(pid: u32) -> Option<String> {
    account_dir_of_pid(pid, &qontinui_runner_lib::cli_profile::claude::PROFILE)
}

/// The account dir a live process was started under, read from the variable
/// `profile` isolates accounts by. Linux only (`/proc/<pid>/environ`);
/// elsewhere `None`, which is "could not say", never a match. `None` too for a
/// profile whose accounts are not selected by a variable.
#[cfg(target_os = "linux")]
pub(crate) fn account_dir_of_pid(
    pid: u32,
    profile: &qontinui_types::cli_session::CliProfile,
) -> Option<String> {
    let var = qontinui_runner_lib::cli_profile::account_env_var(profile)?;
    environ_value(&std::fs::read(format!("/proc/{pid}/environ")).ok()?, var)
}

/// See the Linux twin: no portable way to read another process's environment.
#[cfg(not(target_os = "linux"))]
pub(crate) fn account_dir_of_pid(
    _pid: u32,
    _profile: &qontinui_types::cli_session::CliProfile,
) -> Option<String> {
    None
}

/// The non-empty value of `var` in a raw `/proc/<pid>/environ` buffer
/// (NUL-separated `KEY=value` entries).
#[cfg(target_os = "linux")]
fn environ_value(environ: &[u8], var: &str) -> Option<String> {
    environ
        .split(|b| *b == 0)
        .filter_map(|kv| std::str::from_utf8(kv).ok()?.split_once('='))
        .find(|(name, _)| *name == var)
        .map(|(_, value)| value.to_string())
        .filter(|value| !value.is_empty())
}

/// The images a JS-runtime Claude Code is known to run as: the npm install is
/// `node … cli.js` (`nodejs` where the distro names the binary so), and a build
/// run under Bun is `bun`. These are the known images [`is_ai_cli_image`] can
/// miss a live `claude` behind — not the only possible ones: `deno`, or a
/// version-suffixed `node22`, would escape this list too — and they are the
/// ones the graceful-exit probe leaves UNDECIDED when Claude Code's session
/// registry cannot answer (`crate::terminal::graceful_exit::RegistryWitness`);
/// every other image is judged by itself, and a shell is never a `claude`.
/// Compared after [`image_stem`], so `node.exe` and `/usr/bin/node` match too.
///
/// `mainthread` is not an image: it is the `comm` Node ≥ 24 gives itself on
/// Linux (measured with v24.19.0), and `comm` is what the `/proc` walk records
/// as the name. Without it an npm-installed `claude` there reads as a
/// non-runtime by name; the exe path (below) catches it too where readable.
const JS_RUNTIME_IMAGES: &[&str] = &["node", "nodejs", "bun", "mainthread"];

/// Could `pid` be a JS-runtime Claude Code that its image alone cannot
/// recognise? `true` for a [`JS_RUNTIME_IMAGES`] name or executable path, and
/// for a pid whose image the snapshot could not read — an unknown image cannot
/// rule it out. The exe path matters on Linux, where the name is the settable
/// thread name (`comm`), not the image.
pub(crate) fn may_be_js_runtime_claude(pid: u32, snapshot: &ProcessSnapshot) -> bool {
    let is_runtime = |n: &String| JS_RUNTIME_IMAGES.contains(&image_stem(n).as_str());
    match snapshot.names.get(&pid) {
        None => true,
        Some(name) => is_runtime(name) || snapshot.exe_paths.get(&pid).is_some_and(is_runtime),
    }
}

/// Whether a process image names an AI CLI some profile claims
/// ([`qontinui_runner_lib::cli_profile::profile_for_program`]: basename,
/// case-insensitive, a Windows launcher suffix such as `.exe` tolerated).
fn is_ai_cli_image(name: Option<&String>) -> bool {
    name.is_some_and(|n| qontinui_runner_lib::cli_profile::profile_for_program(n).is_some())
}

/// A pid counts as a live AI CLI iff its image is one ([`is_ai_cli_image`])
/// AND its executable does NOT live in one of qontinui's own shim directories.
/// The path-identity shim (the `qontinui-shim` stub materialized as
/// `claude.exe`) is indistinguishable from a real claude by basename — it
/// exists precisely to shadow the name — so counting by image alone double-counts
/// every shim-launched session (measured live 2026-07: 36 of 156 claude-named
/// processes were the shim). The one fact that defines the shim is where it
/// lives on disk, so the exclusion keys on the exe's directory (never on
/// tree-shape heuristics like parent-is-also-claude, which miscount legitimate
/// nested claude launches). Fail-open: a pid with no resolved exe path counts
/// as real.
pub(crate) fn is_countable_ai_cli(pid: u32, snapshot: &ProcessSnapshot) -> bool {
    if !is_ai_cli_image(snapshot.names.get(&pid)) {
        return false;
    }
    match snapshot.exe_paths.get(&pid) {
        Some(exe_path) => !is_shim_dir_exe_path(exe_path, persistent_identity_shim_dir()),
        None => true,
    }
}

/// [`is_countable_ai_cli`] narrowed to the CLI the Claude profile claims — for
/// a reader whose subject is Claude Code itself (its session registry, the
/// agent-kind label `claude`), where a Codex process must not count.
pub(crate) fn is_countable_claude(pid: u32, snapshot: &ProcessSnapshot) -> bool {
    is_countable_ai_cli(pid, snapshot)
        && snapshot
            .names
            .get(&pid)
            .and_then(|name| qontinui_runner_lib::cli_profile::profile_for_program(name))
            .is_some_and(|profile| profile.id == qontinui_runner_lib::cli_profile::claude::ID)
}

/// The persistent identity-shim dir (`~/.qontinui/runner/identity-shim`) as a
/// normalized-string, resolved once per process. Single source of truth is
/// [`qontinui_runner_lib::profile_cli::identity_shim_dir`] — the same function
/// the shim materializer installs into, so the exclusion can never drift from
/// the install location. `None` when the home dir is unresolvable.
fn persistent_identity_shim_dir() -> Option<&'static str> {
    static DIR: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        qontinui_runner_lib::profile_cli::identity_shim_dir()
            .map(|p| p.to_string_lossy().into_owned())
    })
    .as_deref()
}

/// True iff `exe_path` points into one of qontinui's own claude-shim
/// directories:
///
/// - any qontinui shim dir, by the shared predicate
///   [`is_qontinui_shim_dir`](crate::install_effects_producer::intercept::shim_materializer::is_qontinui_shim_dir)
///   applied to the containing dir (an identity dir `qontinui-identity-*` or
///   install-intercept dir `qontinui-shim-*` by name, or any dir sealed by the
///   identity-build marker; a name miss costs one `stat` for that marker), or
/// - the persistent identity dir (`persistent_identity_dir`, in prod
///   `profile_cli::identity_shim_dir()` = `~/.qontinui/runner/identity-shim`),
///   matched by the full containing dir (separator- and case-normalized —
///   Windows paths are case-insensitive).
///
/// Pure over its inputs apart from that marker probe; parsed with manual
/// `/`+`\` splitting (not `std::path`) so Windows-style snapshot paths behave
/// identically on every host, mirroring [`is_ai_cli_image`].
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn is_shim_dir_exe_path(exe_path: &str, persistent_identity_dir: Option<&str>) -> bool {
    use crate::install_effects_producer::intercept::shim_materializer::is_qontinui_shim_dir;
    let trimmed = exe_path.trim_end_matches(['/', '\\']);
    // Split off the file name; what remains is the containing directory.
    let Some(sep_idx) = trimmed.rfind(['/', '\\']) else {
        return false; // bare name — no directory to key on
    };
    let dir = &trimmed[..sep_idx];
    // The name half splits on `/` AND `\` whatever the host and case-folds
    // (WMI can report case-mangled paths; a miss fails open to counting the
    // shim as real).
    if is_qontinui_shim_dir(std::path::Path::new(dir)) {
        return true;
    }
    if let Some(stable) = persistent_identity_dir {
        if normalize_dir(dir) == normalize_dir(stable) {
            return true;
        }
    }
    false
}

/// Normalize a directory path for equality: unify separators to `/`, trim any
/// trailing separator, lowercase (Windows filesystems are case-insensitive;
/// the false-positive window this opens on case-sensitive Unix is an
/// exact-string collision with `~/.qontinui/runner/identity-shim` — ours by
/// construction).
fn normalize_dir(p: &str) -> String {
    p.replace('\\', "/")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

/// One fresh descendant-discovery pass ([`discover_descendants_with_parent_map`]).
#[derive(Debug, Clone)]
pub struct DescendantDiscovery {
    /// The root's OWN record — its creation time as the same table saw it, so
    /// the orphan reclaim's pid-reuse guard compares against when the root
    /// was created, not when it was discovered.
    pub root: PidWithSpawnedAt,
    /// Every descendant (NOT the root), each with its exact FILETIME when the
    /// table carries one.
    pub descendants: Vec<PidWithSpawnedAt>,
    /// The fresh table the pass read: its parent map for service
    /// identification, and its creation times for [`merge_tracked`].
    pub snapshot: ProcessSnapshot,
}

/// The tracked set after a discovery pass: every descendant the walk found
/// (`walked`), plus each PREVIOUSLY tracked entry the walk did not find that
/// is still the same process in the SAME fresh `snapshot`
/// (`health::is_same_process`: the exact FILETIME when both sides carry one,
/// the 2 s window otherwise). An entry the table no longer lists, or whose
/// pid now names another process, is dropped.
///
/// Why not replace: a walk from the root cannot reach a worker whose parent
/// (a reloader) exited, yet that orphan may hold the health port; replacing
/// the set would forget it, and `stop()` reaps only what is tracked.
pub fn merge_tracked(
    previous: &[PidWithSpawnedAt],
    walked: Vec<PidWithSpawnedAt>,
    snapshot: &ProcessSnapshot,
) -> Vec<PidWithSpawnedAt> {
    let mut merged = walked;
    for prev in previous {
        if merged.iter().any(|w| w.pid == prev.pid) {
            continue;
        }
        let Some(&live_unix) = snapshot.creation_times.get(&prev.pid) else {
            continue;
        };
        let live_ft = snapshot.creation_filetimes.get(&prev.pid).copied();
        if super::health::is_same_process(*prev, live_unix, live_ft) {
            merged.push(*prev);
        }
    }
    merged
}

/// Discover every descendant of `root_pid` (NOT including the root itself).
///
/// Returns the root's own record, the descendants and the parent map. The
/// parent map is restricted to the system-wide snapshot —
/// `identify_service_pid` only walks the descendant subset, but the full map
/// is useful for §3.5 sibling-tree reasoning.
///
/// Reads a table whose walk began after this call (never the memo): the
/// caller runs once, seconds after a spawn, and a memoized table could predate
/// the service process it is looking for — `identify_service_pid` would then
/// settle on an intermediate wrapper for the life of the spawn.
///
/// `None` when the table is UNKNOWN ([`ProcessSnapshot::is_unknown`]: the read
/// failed, or only a `stale` table describing the tree as it WAS is
/// available) — distinct from a `Some` with no descendants, a read that found
/// none.
pub async fn discover_descendants_with_parent_map(root_pid: u32) -> Option<DescendantDiscovery> {
    let snapshot = snapshot_process_table_fresh().await;
    if snapshot.is_unknown() {
        return None;
    }
    let root = PidWithSpawnedAt::from_snapshot(root_pid, &snapshot);
    let descendants = collect_descendants_from_snapshot(root_pid, &snapshot);
    Some(DescendantDiscovery {
        root,
        descendants,
        snapshot,
    })
}

/// A process-table snapshot, at most [`super::process_table::MEMO_TTL`] old,
/// from the shared in-process provider. Check [`ProcessSnapshot::is_unknown`]
/// before acting on an absence.
pub async fn snapshot_process_table_public() -> ProcessSnapshot {
    snapshot_process_table().await
}

/// A process-table snapshot whose read began after this call (never the
/// memo) — for a caller that closes, kills or respawns because a process is
/// absent.
pub async fn snapshot_process_table_fresh() -> ProcessSnapshot {
    super::process_table::snapshot_fresh().await
}

/// Every snapshot in this module comes from the shared provider.
async fn snapshot_process_table() -> ProcessSnapshot {
    super::process_table::snapshot().await
}

/// TARGETED command-line lookup for EXACTLY the given pids — never a
/// table-wide fetch. Read in-process by the shared provider
/// ([`super::process_table::command_lines_for`]: `sysinfo` on Windows, with the
/// WMI query as its fallback; `/proc/<pid>/cmdline` on Unix). Empty `pids` ⇒
/// `Some(empty)`. A process missing from a `Some` map (dead, access-denied, no
/// command-line) is simply absent.
///
/// `None` = UNKNOWN: the read failed and no fallback answered. A caller that
/// decides from ABSENCE (nobody holds this session) must not read `None` as
/// an empty map.
pub async fn command_lines_for_pids(pids: &[u32]) -> Option<HashMap<u32, String>> {
    super::process_table::command_lines_for(pids).await
}

/// The RAW argv of exactly `pids`, as each process was started with it, for a
/// caller that matches command lines against a measured shape
/// ([`super::process_table::raw_argvs_for`]): Windows answers its PEB's
/// command line, Unix `/proc/<pid>/cmdline` split on NUL with every element
/// kept. Use this, not [`command_lines_for_pids`], whenever the exact argv
/// matters: that door's Windows answer is `sysinfo`'s argv rejoined, which
/// loses cmd's `^"` escapes, and its Unix answer joins the argv with spaces, in
/// which distinct argvs collapse. In-process only, with no fallback, bounded by
/// `budget`; `hold` stays on the blocking thread until the read itself returns
/// (see [`super::process_table::snapshot_unshared`]). `None` = UNKNOWN; a pid
/// absent from a `Some` map is unreadable.
pub async fn raw_argvs_for_pids<H: Send + 'static>(
    pids: &[u32],
    budget: std::time::Duration,
    hold: H,
) -> Option<HashMap<u32, session_lifecycle::Argv>> {
    super::process_table::raw_argvs_for(pids, budget, hold).await
}

/// A fresh process table for an OBSERVER, walked privately and bounded by
/// `budget` ([`super::process_table::snapshot_unshared`]): it shares nothing
/// with the provider every other read goes through — no walk another caller
/// can join, no memo, no fallback slot, no circuit — so it can change nothing
/// any other caller is served. A failed or late walk answers stale (UNKNOWN);
/// `hold` stays on the blocking thread until the walk itself returns, so a
/// caller can count its walks still on the pool.
pub async fn snapshot_process_table_unshared<H: Send + 'static>(
    budget: std::time::Duration,
    hold: H,
) -> ProcessSnapshot {
    super::process_table::snapshot_unshared(budget, hold).await
}

/// Whether `QONTINUI_PROCESS_TABLE_IN_PROCESS=0` has switched the in-process
/// process-table read off (Windows only; never elsewhere). A caller whose every
/// read is in-process only has nothing to read while it is set.
pub fn in_process_table_read_disabled() -> bool {
    super::process_table::in_process_disabled()
}

/// Identify which descendant is "the service" — port owner → leaf →
/// fallback to `spawned_pid`. See module-level docs for rules.
pub fn identify_service_pid(
    descendants: &[PidWithSpawnedAt],
    parent_map: &HashMap<u32, Vec<u32>>,
    health_port: Option<u16>,
    spawned_pid: u32,
) -> Option<u32> {
    identify_service_pid_with_lookup(descendants, parent_map, health_port, spawned_pid, |port| {
        port_owner_pid(port)
    })
}

/// Pure version with an injectable port-owner lookup; used by unit tests.
pub fn identify_service_pid_with_lookup<F>(
    descendants: &[PidWithSpawnedAt],
    parent_map: &HashMap<u32, Vec<u32>>,
    health_port: Option<u16>,
    spawned_pid: u32,
    port_owner_lookup: F,
) -> Option<u32>
where
    F: Fn(u16) -> Option<u32>,
{
    // Rule 1: port owner wins, but only if that owner is in our tracked tree
    // (otherwise some unrelated process happens to bind the port and we'd
    // incorrectly link it as ours).
    if let Some(port) = health_port {
        if let Some(owner) = port_owner_lookup(port) {
            if descendants.iter().any(|d| d.pid == owner) || owner == spawned_pid {
                return Some(owner);
            }
        }
    }

    // Rule 2: leaf wins. The deepest descendant with no children in the
    // tracked tree is the service. Walk every descendant; the candidate is
    // the one whose subtree-depth from spawned_pid is greatest among those
    // with zero children in `parent_map`.
    if !descendants.is_empty() {
        let descendant_set: std::collections::HashSet<u32> =
            descendants.iter().map(|d| d.pid).collect();
        let mut best: Option<(u32, usize)> = None;
        for d in descendants {
            let has_tracked_children = parent_map
                .get(&d.pid)
                .map(|kids| kids.iter().any(|k| descendant_set.contains(k)))
                .unwrap_or(false);
            if has_tracked_children {
                continue;
            }
            let depth = depth_from_root(d.pid, spawned_pid, parent_map);
            if best.map(|(_, bd)| depth > bd).unwrap_or(true) {
                best = Some((d.pid, depth));
            }
        }
        if let Some((leaf, _)) = best {
            return Some(leaf);
        }
    }

    // Rule 3: fallback. The outer spawned PID is "the service" by default —
    // equivalent to today's behavior before this module existed.
    Some(spawned_pid)
}

/// Compute the depth of `pid` from `root` by walking up the inverted parent
/// map. Used by the leaf-wins rule when multiple leaves exist (deepest wins).
fn depth_from_root(pid: u32, root: u32, parent_map: &HashMap<u32, Vec<u32>>) -> usize {
    // Invert parent_map: child -> parent. (Cheap because we only do this
    // for the candidate set, which is small.)
    let mut parent_of: HashMap<u32, u32> = HashMap::new();
    for (parent, kids) in parent_map.iter() {
        for k in kids {
            parent_of.insert(*k, *parent);
        }
    }
    let mut cur = pid;
    let mut depth = 0;
    while let Some(&p) = parent_of.get(&cur) {
        depth += 1;
        if p == root {
            return depth;
        }
        cur = p;
        if depth > 64 {
            // Cycle guard — process trees on real systems are shallow.
            break;
        }
    }
    depth
}

/// BFS from `root` over `parent_map`, returning every descendant (NOT the
/// root). Pure helper extracted for unit testing.
fn bfs_descendants_from(
    root: u32,
    parent_map: &HashMap<u32, Vec<u32>>,
    creation_times: &HashMap<u32, i64>,
) -> Vec<PidWithSpawnedAt> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    seen.insert(root);
    let mut queue = std::collections::VecDeque::new();
    if let Some(kids) = parent_map.get(&root) {
        for k in kids {
            queue.push_back(*k);
        }
    }
    while let Some(pid) = queue.pop_front() {
        if !seen.insert(pid) {
            continue;
        }
        out.push(PidWithSpawnedAt {
            pid,
            spawned_at_unix: creation_times.get(&pid).copied().unwrap_or(0),
            spawned_at_ft: None,
        });
        if let Some(kids) = parent_map.get(&pid) {
            for k in kids {
                queue.push_back(*k);
            }
        }
    }
    out
}

/// Every descendant of `root` in `snapshot`, each with the exact FILETIME the
/// snapshot carries for it (W2: a later kill compares it exactly).
pub(crate) fn collect_descendants_from_snapshot(
    root: u32,
    snapshot: &ProcessSnapshot,
) -> Vec<PidWithSpawnedAt> {
    bfs_descendants_from(root, &snapshot.parent_map, &snapshot.creation_times)
        .into_iter()
        .map(|d| PidWithSpawnedAt::from_snapshot(d.pid, snapshot))
        .collect()
}

/// How many processes descend from `root_pid` in `snapshot`, at any depth
/// (`root_pid` itself excluded). The same walk every subtree reading here
/// uses, so a count and a `claude` enumeration over one snapshot agree. PURE.
pub fn descendant_count(root_pid: u32, snapshot: &ProcessSnapshot) -> usize {
    collect_descendants_from_snapshot(root_pid, snapshot).len()
}

// ============================================================================
// Bounded external-probe seam (platform-independent)
// ============================================================================

/// Budget for one `Get-CimInstance Win32_Process` process-table snapshot.
///
/// **Why 8 seconds.** A warm WMI query on this shape returns in well under a
/// second; a *cold* one — first call after the `Winmgmt` service restarts, or
/// a box with several hundred live processes — has been observed several
/// seconds slower, so a 1-2s budget would turn a healthy-but-slow machine into
/// a permanently degraded one. At the other end, this must NOT be the 30s used
/// by `transcript_session_digests`: eight independent callers each re-firing on
/// their own timer means the budget is the per-tick ceiling on how long one
/// blocking-pool thread is held, and 30s x 8 callers x a 45s tick is enough
/// overlap to matter. 8s clears the slowest healthy query with room to spare
/// while keeping a degraded-WMI machine's steady-state hold at well under one
/// blocking-pool thread per caller.
///
/// Not `cfg(windows)`: `process_table::JOIN_WAIT_MAX` is defined from it on
/// every platform, so a caller never gives up on a fallback snapshot that is
/// still inside its own budget.
pub(super) const WMI_SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// Budget for the per-PID `Win32_Process -Filter ProcessId=...` command-line
/// query. Same WMI subsystem and the same degradation mode as
/// [`WMI_SNAPSHOT_TIMEOUT`], but a far smaller result set, so it gets the same
/// ceiling rather than a larger one.
#[cfg(windows)]
const WMI_CMDLINE_TIMEOUT: std::time::Duration = WMI_SNAPSHOT_TIMEOUT;

/// Budget for a single port-owner lookup (`Get-NetTCPConnection` on Windows,
/// `lsof -ti` on Unix). Deliberately tighter than the WMI table snapshot: this
/// runs per managed process from the health loop, it reads one connection
/// table rather than the whole process table, and a slow answer is worth less
/// than a fast `None` (the caller already treats `None` as "unknown owner").
const PORT_OWNER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// This module's local alias for the shared bounded-probe seam
// (`crate::process_helpers::run_probe`).
//
// **The bound is load-bearing — do not inline a bare `Command::output()` back
// into any caller below.** Every WMI / `Get-NetTCPConnection` / `lsof` call in
// this file is `#[cfg]`-gated, so routing them all through one un-gated helper
// is what makes the bounded-execution behaviour testable on every platform CI
// runs on (see `bounded_probe_tests`) rather than only on Windows. See
// `powershell_snapshot` for the incident this closes.
use crate::process_helpers::{run_probe as bounded_probe, ProbeOutcome};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;

// ============================================================================
// Windows implementation
// ============================================================================

/// Snapshot the whole Windows process table via `Get-CimInstance Win32_Process`.
///
/// **The [`WMI_SNAPSHOT_TIMEOUT`] bound is load-bearing — do not remove it.**
/// This function is the site of the 2026-08-30 runner wedge. It is called from
/// eight independent periodic callers, each on its own timer (session poll,
/// session reconcile, tracking-health, the per-tracked-process health loop,
/// coord-mcp, the MCP probe executor, the terminal command handler, the
/// orphan-state check). The PowerShell child used to be run by a bare
/// `Command::output()` inside `spawn_blocking`, i.e. with no bound at all.
///
/// WMI hangs for real: a degraded `Winmgmt` service or CIM repository under a
/// large, bursty fleet of concurrently-spawned processes is a well-known
/// Windows failure mode. The moment it degraded once, EVERY caller's next tick
/// spawned its own `powershell.exe` that never returned, each permanently
/// consuming one tokio blocking-pool thread. Because the callers re-fire
/// independently, stuck threads accumulated continuously rather than as one
/// discrete event, until the pool's 512-thread default was exhausted (540
/// threads observed live, 119 of them in `EventPairLow` — blocked mid
/// `CreateProcess`). Pool exhaustion then starved the Postgres path, which
/// disabled `zombie_sweep` — the one loop that would have reaped the
/// accumulating children — so the spiral was self-reinforcing until `/livez`
/// went dark.
///
/// Routing through [`bounded_probe`] makes the worst case "this pass returns an
/// empty snapshot and the thread goes back to the pool" instead of "one thread
/// is gone forever". Degrading to [`ProcessSnapshot::default`] (empty, and
/// `stale`) is the behaviour every other failure arm here already had.
///
/// **Since plan `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`
/// Phase 5 this is the FALLBACK**, reached only through
/// [`super::process_table`] when its in-process read fails, and skipped by its
/// circuit after a failure. The eight callers above read the shared provider.
#[cfg(windows)]
pub(super) async fn powershell_snapshot() -> ProcessSnapshot {
    // `@(...) | ConvertTo-Json` does NOT keep the array: the pipeline unrolls
    // it, so a one-row result serializes as a bare object. `-InputObject`
    // hands the array itself to ConvertTo-Json; `parse_json_rows` accepts
    // either shape regardless.
    const SCRIPT: &str = "$ErrorActionPreference='SilentlyContinue'; \
        ConvertTo-Json -InputObject @(Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId,CreationDate,Name,ExecutablePath)         -Compress -Depth 3";

    let probe = match spawn_blocking_tracked(|| {
        let mut cmd = crate::process_helpers::no_window("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT]);
        bounded_probe(
            cmd,
            WMI_SNAPSHOT_TIMEOUT,
            "process_tree: PowerShell snapshot",
        )
    })
    .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("process_tree: PowerShell snapshot join error: {e}");
            return ProcessSnapshot::default();
        }
    };

    // Non-success status, spawn error and timeout all already WARNed inside
    // `bounded_probe`; all three degrade to an empty snapshot, exactly as
    // before.
    let ProbeOutcome::Captured(stdout) = probe else {
        return ProcessSnapshot::default();
    };

    let mut snap = parse_powershell_snapshot(&String::from_utf8_lossy(&stdout));
    // Exact creation FILETIMEs for every pid a registry row can validate
    // against — the only `creation_filetimes` this fallback carries (CIM's are
    // never used; see [`ProcessSnapshot::creation_filetimes`]) — off the
    // runtime: a handful of OpenProcess/GetProcessTimes calls, but still
    // syscalls.
    let pids = registry_candidate_pids(&snap);
    let exact = spawn_blocking_tracked(move || {
        pids.into_iter()
            .filter_map(|pid| process_creation_filetime(pid).map(|ft| (pid, ft)))
            .collect::<HashMap<u32, u64>>()
    })
    .await
    .unwrap_or_default();
    overlay_exact_creation_filetimes(&mut snap, &exact);
    snap
}

/// Every pid in the table a registry row can be VALID for — a claude image
/// (shim or not), or a JS runtime an npm-installed Claude Code runs as
/// ([`may_be_js_runtime_claude`]: `node`, `bun`, …) — the set
/// [`registry_row_validity`](crate::session::claude_session_registry::registry_row_validity)'s
/// liveness test accepts. The CIM fallback overlays an exact FILETIME for each
/// of them. Overlaying claude images alone left every npm-installed claude's
/// row UNKNOWN on that path (no FILETIME to compare), so each of its panes
/// refused account migration (2026-12 review A6).
#[cfg_attr(not(windows), allow(dead_code))]
fn registry_candidate_pids(snap: &ProcessSnapshot) -> Vec<u32> {
    snap.names
        .iter()
        .filter(|(pid, name)| image_stem(name) == "claude" || may_be_js_runtime_claude(**pid, snap))
        .map(|(pid, _)| *pid)
        .collect()
}

/// Set the creation FILETIME of each pid in `exact` ([`registry_candidate_pids`],
/// from `GetProcessTimes`) to the kernel's own value (2026-10-23 review fix 10),
/// replacing any value already there. CIM reports `CreationDate` as a LOCAL
/// time with a UTC offset, and `ToFileTimeUtc()` of a local time inside the
/// autumn DST fall-back hour is ambiguous — a claude started then would read
/// an hour off and its live registry row `Stale(ProcStartMismatch)` — so the
/// fallback never takes a FILETIME from CIM at all. `GetProcessTimes` returns
/// the UTC FILETIME the process was created at, which is what Claude Code
/// writes as `procStart`. A pid it could not open gets no entry (UNKNOWN), and
/// a pid not in the table is not added.
#[cfg_attr(not(windows), allow(dead_code))]
fn overlay_exact_creation_filetimes(snap: &mut ProcessSnapshot, exact: &HashMap<u32, u64>) {
    for (pid, ft) in exact {
        if *ft > 0 && snap.names.contains_key(pid) {
            snap.creation_filetimes.insert(*pid, *ft);
        }
    }
}

/// The kernel's creation FILETIME (100-ns ticks since 1601 UTC) for `pid`, or
/// `None` when it cannot be opened (exited, access denied).
#[cfg(windows)]
fn process_creation_filetime(pid: u32) -> Option<u64> {
    use std::mem::MaybeUninit;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: the handle is checked for null before use and closed exactly
    // once; the four out-pointers are valid for the call and only the
    // creation one is read, after a successful return.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut creation = MaybeUninit::<FILETIME>::uninit();
        let mut exit = MaybeUninit::<FILETIME>::uninit();
        let mut kernel = MaybeUninit::<FILETIME>::uninit();
        let mut user = MaybeUninit::<FILETIME>::uninit();
        let ok = GetProcessTimes(
            handle,
            creation.as_mut_ptr(),
            exit.as_mut_ptr(),
            kernel.as_mut_ptr(),
            user.as_mut_ptr(),
        );
        CloseHandle(handle);
        if ok == 0 {
            return None;
        }
        let creation = creation.assume_init();
        Some(((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64)
    }
}

#[cfg(windows)]
#[derive(Debug, Deserialize)]
struct WmiProcessRow {
    #[serde(rename = "ProcessId")]
    process_id: u32,
    #[serde(rename = "ParentProcessId", default)]
    parent_process_id: Option<u32>,
    #[serde(rename = "CreationDate", default)]
    creation_date: Option<serde_json::Value>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
    /// Full exe path; `null` for protected/system processes (fail-open —
    /// absent means "not a shim", see [`ProcessSnapshot::exe_paths`]).
    #[serde(rename = "ExecutablePath", default)]
    executable_path: Option<String>,
}

/// The rows of a PowerShell `ConvertTo-Json` answer, whatever shape it took:
/// an array (the normal case), a bare object (one row whose array the
/// pipeline unrolled), or empty / `null` (no rows). `Err` only when the text
/// is none of those.
#[cfg(any(windows, test))]
fn parse_json_rows<T: serde::de::DeserializeOwned>(
    json: &str,
) -> Result<Vec<T>, serde_json::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        Many(Vec<T>),
        One(T),
    }
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        // Parsed directly so a bad row keeps serde's detailed error (the
        // untagged enum below reports only "did not match any variant").
        return serde_json::from_str(trimmed);
    }
    let parsed: Option<OneOrMany<T>> = serde_json::from_str(trimmed)?;
    Ok(match parsed {
        None => Vec::new(),
        Some(OneOrMany::Many(rows)) => rows,
        Some(OneOrMany::One(row)) => vec![row],
    })
}

#[cfg(windows)]
fn parse_powershell_snapshot(json: &str) -> ProcessSnapshot {
    let rows: Vec<WmiProcessRow> = match parse_json_rows(json) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("process_tree: failed to parse WMI JSON: {e}");
            return ProcessSnapshot::default();
        }
    };

    let mut snap = ProcessSnapshot::default();
    for row in rows {
        let parent = row.parent_process_id.unwrap_or(0);
        snap.parent_map
            .entry(parent)
            .or_default()
            .push(row.process_id);
        let secs = row
            .creation_date
            .as_ref()
            .map(parse_wmi_creation_date)
            .unwrap_or(0);
        snap.creation_times.insert(row.process_id, secs);
        if let Some(name) = row.name {
            snap.names.insert(row.process_id, name);
        }
        if let Some(path) = row.executable_path.filter(|p| !p.trim().is_empty()) {
            snap.exe_paths.insert(row.process_id, path);
        }
    }
    snap
}

/// CIM/WMI `CreationDate` via `ConvertTo-Json` comes through as either:
///   - a string like `/Date(1715911300000)/` (older PowerShell encoders),
///   - a string like `2026-05-16T18:50:06.123Z` (newer encoders), or
///   - an object containing `value`/`DateTime` fields.
/// Return Unix epoch seconds, or 0 on parse failure.
#[cfg(windows)]
fn parse_wmi_creation_date(v: &serde_json::Value) -> i64 {
    use chrono::{DateTime, Utc};

    if let Some(s) = v.as_str() {
        // /Date(ms)/ or /Date(ms+ZZZZ)/
        if let Some(rest) = s.strip_prefix("/Date(") {
            if let Some(num) = rest.split(['+', '-', ')']).next() {
                if let Ok(ms) = num.parse::<i64>() {
                    return ms / 1000;
                }
            }
        }
        // ISO-8601
        if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
            return dt.timestamp();
        }
        if let Ok(dt) = s.parse::<DateTime<Utc>>() {
            return dt.timestamp();
        }
    }
    0
}

/// TARGETED working-directory lookup for EXACTLY the given pids — never a
/// table-wide fetch.
///
/// **Windows always returns an empty map.** A process's current directory lives
/// in its PEB; `Win32_Process` does not expose it, and reading another
/// process's PEB needs `PROCESS_VM_READ` plus an undocumented offset walk. An
/// honest `null` beats a fabricated path on the one surface that gates a
/// destructive restart, so this arm reports UNKNOWN by omission and
/// [`crate::mcp::restart_readiness::BOUNDARY`] says so out loud.
///
/// Deliberately spawns no subprocess on either arm.
#[cfg(windows)]
pub async fn working_directories_for_pids(_pids: &[u32]) -> HashMap<u32, String> {
    HashMap::new()
}

/// The WMI fallback for [`command_lines_for_pids`]: one call filtered to the
/// requested ProcessIds (`ProcessId=A or ProcessId=B ...`) selecting only
/// `ProcessId,CommandLine`. `None` when the query degraded (join error,
/// spawn failure, non-zero exit, timeout); empty `pids` ⇒ `Some(empty)` with
/// NO PowerShell spawn.
#[cfg(windows)]
pub(super) async fn command_lines_for_pids_powershell(
    pids: &[u32],
) -> Option<HashMap<u32, String>> {
    if pids.is_empty() {
        return Some(HashMap::new());
    }
    let filter = pids
        .iter()
        .map(|p| format!("ProcessId={p}"))
        .collect::<Vec<_>>()
        .join(" or ");
    // `@(...) | ConvertTo-Json` unrolls the array through the pipeline, so a
    // single-pid answer came back as a bare JSON object and failed to parse
    // ("invalid type: map, expected a sequence" — 505 times in one box's log).
    // `-InputObject` passes the array itself; `parse_json_rows` also accepts
    // the object shape, so either half alone would fix it.
    let script = format!(
        "$ErrorActionPreference='SilentlyContinue'; \
        ConvertTo-Json -InputObject @(Get-CimInstance Win32_Process -Filter \"{filter}\" | Select-Object ProcessId,CommandLine) \
        -Compress -Depth 3"
    );

    // Bounded for the same reason as `powershell_snapshot`: this is the same
    // WMI subsystem, reached from the periodic session-reconcile pass, and an
    // untimed `.output()` inside `spawn_blocking` is exactly the leak that
    // wedged the runner.
    let probe = match spawn_blocking_tracked(move || {
        let mut cmd = crate::process_helpers::no_window("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        bounded_probe(cmd, WMI_CMDLINE_TIMEOUT, "process_tree: command-line query")
    })
    .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!("process_tree: command-line query join error: {e}");
            return None;
        }
    };

    let ProbeOutcome::Captured(stdout) = probe else {
        return None;
    };

    let lines = parse_command_lines_json(&String::from_utf8_lossy(&stdout))?;
    // The pids were just listed live, and under `SilentlyContinue` a failed
    // CIM query prints `[]`: no command line for ANY asked pid is UNKNOWN,
    // never "none of them holds anything". (A pid that died in between reads
    // UNKNOWN too, which only ever makes a caller refuse.)
    if lines.is_empty() {
        tracing::debug!(
            pids = pids.len(),
            "process_tree: WMI command-line query named none of the asked pids; UNKNOWN"
        );
        return None;
    }
    Some(lines)
}

#[cfg(windows)]
#[derive(Debug, Deserialize)]
struct WmiCmdlineRow {
    #[serde(rename = "ProcessId")]
    process_id: u32,
    #[serde(rename = "CommandLine", default)]
    command_line: Option<String>,
}

/// `None` when the answer is not parseable: an unreadable answer is UNKNOWN,
/// never "none of these pids has a command line" (the resume fork guard reads
/// an empty map as "nobody holds this session"), and `None` also keeps the
/// provider's fallback circuit counting it as a failure.
#[cfg(windows)]
fn parse_command_lines_json(json: &str) -> Option<HashMap<u32, String>> {
    let rows: Vec<WmiCmdlineRow> = match parse_json_rows(json) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!("process_tree: failed to parse command-line JSON: {e}");
            return None;
        }
    };
    let mut out = HashMap::new();
    for row in rows {
        if let Some(cl) = row.command_line {
            out.insert(row.process_id, cl);
        }
    }
    Some(out)
}

/// The pid owning the listening socket on local TCP `port`, read in-process
/// from the listener table ([`super::process_table::port_owner`]); the
/// `Get-NetTCPConnection` query below is its circuit-protected fallback.
#[cfg(windows)]
pub fn port_owner_pid(port: u16) -> Option<u32> {
    super::process_table::port_owner(port)
}

/// The PowerShell fallback for [`port_owner_pid`]. The outer `None` means
/// the query degraded (spawn failure, non-zero exit, timeout); `Some(None)`
/// that it answered with no owner.
#[cfg(windows)]
pub(super) fn port_owner_pid_powershell(port: u16) -> Option<Option<u32>> {
    let script = format!(
        "$ErrorActionPreference='SilentlyContinue'; \
        $c = Get-NetTCPConnection -LocalPort {port} -ErrorAction SilentlyContinue | \
            Where-Object {{ $_.OwningProcess -gt 0 }} | \
            Select-Object -ExpandProperty OwningProcess -First 1; \
        if ($c) {{ Write-Output $c }}"
    );

    // Bounded: this runs synchronously on a blocking-pool thread from the
    // per-managed-process health loop, so an unbounded `Get-NetTCPConnection`
    // would leak one pool thread per tick — the same shape as the WMI snapshot
    // leak above.
    let mut cmd = crate::process_helpers::no_window("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    let ProbeOutcome::Captured(stdout) =
        bounded_probe(cmd, PORT_OWNER_TIMEOUT, "process_tree: port-owner query")
    else {
        return None;
    };
    let s = String::from_utf8_lossy(&stdout);
    Some(s.trim().lines().next().and_then(|l| l.trim().parse().ok()))
}

// ============================================================================
// Unix implementation
// ============================================================================

/// The `/proc` walk — the Unix in-process read behind
/// [`super::process_table`], which validates it (an unreadable `/proc` yields
/// an empty table, which the provider treats as a failed read).
#[cfg(unix)]
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
pub(super) fn snapshot_process_table_sync() -> ProcessSnapshot {
    let mut snap = ProcessSnapshot::default();

    let btime = read_btime().unwrap_or(0);
    let ticks_per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as i64;

    let proc_root = match std::fs::read_dir("/proc") {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("process_tree: failed to read /proc: {e}");
            return snap;
        }
    };

    for entry in proc_root.flatten() {
        let name = entry.file_name();
        let s = match name.to_str() {
            Some(s) => s,
            None => continue,
        };
        let pid: u32 = match s.parse() {
            Ok(p) => p,
            Err(_) => continue,
        };
        let stat_path = format!("/proc/{pid}/stat");
        let stat = match std::fs::read_to_string(&stat_path) {
            Ok(s) => s,
            Err(_) => continue,
        };
        // /proc/<pid>/stat: pid (comm) state ppid ... starttime ...
        // comm can contain spaces and parens; field 4 (ppid) is the first
        // word AFTER the last ')' in comm.
        let close = match stat.rfind(')') {
            Some(i) => i,
            None => continue,
        };
        let tail = &stat[close + 1..];
        let fields: Vec<&str> = tail.split_whitespace().collect();
        // tail starts at field 3 (state); ppid is fields[1]; starttime is
        // fields[19] (22 - 3 = 19).
        let ppid: u32 = fields.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let starttime_ticks: i64 = fields.get(19).and_then(|s| s.parse().ok()).unwrap_or(0);
        let spawned_at_unix = if btime > 0 && starttime_ticks > 0 {
            btime + (starttime_ticks / ticks_per_sec)
        } else {
            0
        };
        snap.parent_map.entry(ppid).or_default().push(pid);
        snap.creation_times.insert(pid, spawned_at_unix);
        // The same field 22, undivided: the exact stamp a pid is bound by
        // across two reads (`ProcessSnapshot::start_ticks`).
        if let Ok(ticks) = u64::try_from(starttime_ticks) {
            if ticks > 0 {
                snap.start_ticks.insert(pid, ticks);
            }
        }
        // Image name for the claude-present liveness signal. `/proc/<pid>/comm`
        // is the kernel's `TASK_COMM` (≤15 chars, no path) — `claude` fits.
        // Fall back to the `comm` field already parsed out of `stat` (the text
        // between the first '(' and last ')') if the dedicated file is gone.
        let name = std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let open = stat.find('(')?;
                Some(stat[open + 1..close].to_string())
            });
        if let Some(name) = name {
            snap.names.insert(pid, name);
        }
        // Full exe path for the qontinui-shim exclusion. Best-effort: the
        // readlink fails for other users' processes (permission) — fail-open
        // absent, mirroring the Windows `ExecutablePath: null` case.
        if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            snap.exe_paths
                .insert(pid, exe.to_string_lossy().into_owned());
        }
    }
    snap
}

/// A `/proc/<pid>/stat` line's state (field 3) and start time in Unix
/// seconds (field 22, clock ticks since boot, plus `btime`): the start time
/// [`snapshot_process_table_sync`] records. `None` when a field does not
/// parse or a time is not positive. Pure, so it is tested on every OS.
pub(super) fn parse_proc_stat(stat: &str, btime: i64, ticks_per_sec: i64) -> Option<(char, i64)> {
    // comm may hold spaces and parens; the fields follow its LAST ')'.
    let (_, tail) = stat.rsplit_once(')')?;
    let mut fields = tail.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // The state was field 0 of the tail; the start time is field 19.
    let ticks: i64 = fields.nth(18)?.parse().ok()?;
    (btime > 0 && ticks > 0 && ticks_per_sec > 0).then(|| (state, btime + ticks / ticks_per_sec))
}

/// `pid`'s state and start time ([`parse_proc_stat`]) from
/// `/proc/<pid>/stat`, against a `btime` the caller read once for the whole
/// tick ([`read_btime`]). `None` when the pid is gone or `/proc` is absent.
#[cfg(unix)]
pub(super) fn proc_stat(pid: u32, btime: i64) -> Option<(char, i64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let per_sec = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as i64;
    parse_proc_stat(&stat, btime, per_sec)
}

/// The boot time (`btime`, Unix seconds) from `/proc/stat`.
#[cfg(unix)]
pub(super) fn read_btime() -> Option<i64> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    for line in s.lines() {
        if let Some(rest) = line.strip_prefix("btime ") {
            return rest.trim().parse().ok();
        }
    }
    None
}

/// TARGETED working-directory lookup for EXACTLY the given pids — never a
/// table-wide fetch. Unix resolves `/proc/<pid>/cwd` (a symlink to the
/// process's current directory) per pid. Empty `pids` ⇒ empty map.
///
/// Fail-open: a pid that is dead, permission-denied, or whose link does not
/// resolve is simply ABSENT from the map — the caller renders that as `null`,
/// never as a guess. On this fleet the resolved path is an agent worktree,
/// which is the single most useful identifier a headless operator has for
/// "what is this `claude` process actually doing?".
///
/// Deliberately spawns no subprocess: this is a `readlink`, run on the
/// blocking pool alongside the other `/proc` readers.
#[cfg(unix)]
pub async fn working_directories_for_pids(pids: &[u32]) -> HashMap<u32, String> {
    if pids.is_empty() {
        return HashMap::new();
    }
    let pids = pids.to_vec();
    spawn_blocking_tracked(move || {
        let mut out = HashMap::new();
        for pid in pids {
            let Ok(link) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
                continue;
            };
            let s = link.to_string_lossy().into_owned();
            if !s.is_empty() {
                out.insert(pid, s);
            }
        }
        out
    })
    .await
    .unwrap_or_default()
}

/// `/proc/<pid>/cmdline` for exactly `pids` (NUL-separated args → one
/// space-joined string) — the Unix in-process command-line read behind
/// [`command_lines_for_pids`]. An unreadable pid (dead, permission-denied) is
/// simply absent from the map.
#[cfg(unix)]
pub(super) fn proc_command_lines(pids: &[u32]) -> HashMap<u32, String> {
    let mut out = HashMap::new();
    for &pid in pids {
        let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let joined = bytes
            .split(|b| *b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let joined = joined.trim().to_string();
        if !joined.is_empty() {
            out.insert(pid, joined);
        }
    }
    out
}

/// `/proc/<pid>/cmdline` for exactly `pids`, as the argv each process was
/// started with ([`split_proc_cmdline`]): every element kept, empty ones too,
/// so two different argvs never read as one. The raw read behind
/// [`super::process_table::raw_argvs_for`]; [`proc_command_lines`] keeps
/// serving the space-joined line its own callers want. A pid that is dead,
/// unreadable, or whose argv is not UTF-8 is absent.
#[cfg(unix)]
pub(super) fn proc_argvs(pids: &[u32]) -> HashMap<u32, Vec<String>> {
    let mut out = HashMap::new();
    for &pid in pids {
        let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if let Some(argv) = split_proc_cmdline(&bytes) {
            out.insert(pid, argv);
        }
    }
    out
}

/// PURE: a `/proc/<pid>/cmdline` read as an argv. The kernel writes each
/// argument followed by a NUL, so exactly ONE trailing NUL terminates the last
/// argument and every other NUL separates two: an empty argument is an empty
/// element, never dropped. `None` for an empty read (a kernel thread, a
/// zombie) and for an argument that is not UTF-8 — unreadable, rather than
/// rewritten lossily into text another argv could also produce. Pure, so it is
/// tested on every OS.
pub(super) fn split_proc_cmdline(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.is_empty() {
        return None;
    }
    let body = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    body.split(|b| *b == 0)
        .map(|part| String::from_utf8(part.to_vec()).ok())
        .collect()
}

#[cfg(unix)]
pub fn port_owner_pid(port: u16) -> Option<u32> {
    // Reuse the lsof shape already used by health.rs::kill_port_process Unix
    // branch. `-ti :<port>` prints PIDs (one per line) of any process owning
    // a socket bound to that port.
    // Bounded for the same reason as the Windows branch: `lsof` can block
    // indefinitely on a hung mount or an unresponsive NFS handle, and this call
    // sits on a blocking-pool thread driven by the health loop.
    let mut cmd = crate::process_helpers::no_window("lsof");
    cmd.args(["-ti", &format!(":{port}")]);
    let ProbeOutcome::Captured(stdout) =
        bounded_probe(cmd, PORT_OWNER_TIMEOUT, "process_tree: port-owner query")
    else {
        return None;
    };
    String::from_utf8_lossy(&stdout)
        .lines()
        .next()
        .and_then(|l| l.trim().parse().ok())
}

// ============================================================================
// Tests
// ============================================================================

/// Regression tests for the bounded-probe seam (2026-08-30 blocking-pool
/// wedge, Phase 2).
///
/// Deliberately NOT `#[cfg(windows)]`: the leaking call site is Windows-gated,
/// but [`bounded_probe`] — the seam every one of those call sites now goes
/// through — is not, so the *behaviour* the fix buys is exercised on every
/// platform CI runs on. A regression test that only runs on one OS is not a
/// regression test.
///
/// Each of these fails if the `run_with_timeout` routing is reverted to a bare
/// `Command::output()`: the sleeper blocks for ~60s, which blows both the
/// per-call elapsed assertion and the whole-test outer bound.
#[cfg(test)]
mod bounded_probe_tests {
    use super::*;
    use crate::process_helpers::DegradeReason;
    use std::time::{Duration, Instant};

    /// A child that blocks far longer than any budget we hand it. Mirrors
    /// `process_helpers::timeout_tests::sleeper`.
    fn sleeper() -> std::process::Command {
        #[cfg(target_os = "windows")]
        {
            let mut c = crate::process_helpers::no_window("cmd.exe");
            c.args(["/C", "ping -n 60 127.0.0.1"]);
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut c = crate::process_helpers::no_window("sh");
            c.args(["-c", "sleep 60"]);
            c
        }
    }

    fn echoer(text: &str) -> std::process::Command {
        #[cfg(target_os = "windows")]
        {
            let mut c = crate::process_helpers::no_window("cmd.exe");
            c.args(["/C", &format!("echo {text}")]);
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            let mut c = crate::process_helpers::no_window("sh");
            c.args(["-c", &format!("echo {text}")]);
            c
        }
    }

    /// The core Site-1 assertion: a probe whose child never returns must give
    /// the calling thread back, kill the child, and reap it.
    #[test]
    fn a_hung_probe_degrades_within_budget_and_reaps_the_child() {
        let budget = Duration::from_millis(300);
        let started = Instant::now();
        let outcome = bounded_probe(sleeper(), budget, "process_tree: test probe");
        let elapsed = started.elapsed();

        match outcome {
            ProbeOutcome::Degraded(DegradeReason::TimedOut { pid, reaped }) => {
                assert!(pid > 0, "the killed child must report its pid");
                assert!(
                    reaped,
                    "a timed-out child must be reaped, not left a zombie"
                );
            }
            other => panic!("expected a TimedOut degrade, got {other:?}"),
        }
        assert!(
            elapsed < budget * 8,
            "bounded_probe held its thread for {elapsed:?} against a {budget:?} budget"
        );
    }

    /// The happy path must be untouched: a fast child's stdout still comes
    /// back verbatim.
    #[test]
    fn a_fast_probe_captures_its_stdout() {
        match bounded_probe(
            echoer("snapshot-ok"),
            Duration::from_secs(20),
            "process_tree: test probe",
        ) {
            ProbeOutcome::Captured(bytes) => {
                let s = String::from_utf8_lossy(&bytes);
                assert!(s.contains("snapshot-ok"), "got stdout {s:?}");
            }
            other => panic!("a trivial echo must be Captured, got {other:?}"),
        }
    }

    /// A non-zero exit is a `Status` degrade, not a timeout — so the WARN and
    /// the test signal stay distinguishable.
    #[test]
    fn a_failing_probe_degrades_as_status_not_timeout() {
        #[cfg(target_os = "windows")]
        let cmd = {
            let mut c = crate::process_helpers::no_window("cmd.exe");
            c.args(["/C", "exit 3"]);
            c
        };
        #[cfg(not(target_os = "windows"))]
        let cmd = {
            let mut c = crate::process_helpers::no_window("sh");
            c.args(["-c", "exit 3"]);
            c
        };
        assert!(matches!(
            bounded_probe(cmd, Duration::from_secs(20), "process_tree: test probe"),
            ProbeOutcome::Degraded(DegradeReason::Status)
        ));
    }

    /// **The wedge itself.** Before the fix, a degraded WMI meant every
    /// periodic caller's probe permanently consumed one blocking-pool thread,
    /// and because the callers re-fire independently the stuck threads
    /// accumulated until tokio's 512-thread pool was exhausted and
    /// `spawn_blocking` stopped scheduling anything at all.
    ///
    /// This reproduces that at miniature scale: a pool capped at `K` threads,
    /// `N > K` concurrent probes that ALL hang. The assertions are (a) every
    /// probe returns rather than parking forever, and (b) — the one that
    /// actually distinguishes fixed from broken — a *subsequent* `spawn_blocking`
    /// still gets scheduled promptly afterwards, i.e. the threads went back to
    /// the pool. With an unbounded `.output()` the follow-up call never runs
    /// and the outer `timeout` fails the test instead of hanging CI.
    #[test]
    fn hung_probes_do_not_permanently_consume_the_blocking_pool() {
        const K: usize = 4; // blocking-pool cap
        const N: usize = 16; // concurrent hanging probes, comfortably > K
        let budget = Duration::from_millis(300);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(K)
            .enable_all()
            .build()
            .expect("build runtime");

        rt.block_on(async move {
            // Whole-test outer bound: a regression must FAIL here, never hang
            // CI for the sleeper's full 60s.
            let all = tokio::time::timeout(Duration::from_secs(30), async move {
                let mut handles = Vec::with_capacity(N);
                for _ in 0..N {
                    handles.push(spawn_blocking_tracked(move || {
                        bounded_probe(sleeper(), budget, "process_tree: pool-pressure probe")
                    }));
                }
                let mut timed_out = 0usize;
                for h in handles {
                    match h.await.expect("blocking task must not panic") {
                        ProbeOutcome::Degraded(DegradeReason::TimedOut { reaped, .. }) => {
                            assert!(reaped, "every timed-out child must be reaped");
                            timed_out += 1;
                        }
                        other => panic!("expected every probe to time out, got {other:?}"),
                    }
                }
                timed_out
            })
            .await
            .expect("the hanging probes never returned — the blocking pool is wedged");

            assert_eq!(all, N, "every probe must report a bounded timeout");

            // The load-bearing half: the pool must be usable again. If the
            // threads had leaked, this never gets a slot.
            let reused =
                tokio::time::timeout(Duration::from_secs(10), spawn_blocking_tracked(|| 7u32))
                    .await
                    .expect("the blocking pool was still saturated after the probes returned")
                    .expect("blocking task must not panic");
            assert_eq!(reused, 7);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pids(items: &[(u32, i64)]) -> Vec<PidWithSpawnedAt> {
        items
            .iter()
            .map(|(p, t)| PidWithSpawnedAt {
                pid: *p,
                spawned_at_unix: *t,
                spawned_at_ft: None,
            })
            .collect()
    }

    /// A record taken from a snapshot carries the pid's CREATION time and,
    /// when the table has it, the exact FILETIME (W2) — for the discovered
    /// root as for every descendant (N7: the root used to be recorded with
    /// the discovery instant). A pid the table does not list records `0` and
    /// no FILETIME, which the reclaim and the kill treat as unknown.
    #[test]
    fn records_from_a_snapshot_carry_creation_time_and_filetime() {
        let mut snap = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        snap.parent_map.insert(7, vec![8]);
        snap.creation_times.insert(7, 1_715_911_000);
        snap.creation_times.insert(8, 1_715_911_001);
        snap.creation_filetimes.insert(7, 133_000_000_000_000_007);
        assert_eq!(
            PidWithSpawnedAt::from_snapshot(7, &snap),
            PidWithSpawnedAt {
                pid: 7,
                spawned_at_unix: 1_715_911_000,
                spawned_at_ft: Some(133_000_000_000_000_007),
            }
        );
        assert_eq!(
            PidWithSpawnedAt::from_snapshot(9, &snap),
            PidWithSpawnedAt {
                pid: 9,
                spawned_at_unix: 0,
                spawned_at_ft: None,
            }
        );
        assert_eq!(
            collect_descendants_from_snapshot(7, &snap),
            vec![PidWithSpawnedAt {
                pid: 8,
                spawned_at_unix: 1_715_911_001,
                spawned_at_ft: None,
            }]
        );
        snap.creation_filetimes.insert(8, 133_000_000_000_000_018);
        assert_eq!(
            collect_descendants_from_snapshot(7, &snap)[0].spawned_at_ft,
            Some(133_000_000_000_000_018)
        );
    }

    /// B1: rediscovery merges instead of replacing. A tracked orphan the new
    /// walk cannot reach (its parent exited) is kept while it is still the
    /// same process; a tracked entry the table no longer lists is dropped,
    /// and so is one whose pid now names another process (exact FILETIME,
    /// or the 2 s window without one). The walk's own record wins on a pid
    /// it found.
    #[test]
    fn merge_tracked_keeps_a_live_orphan_and_drops_the_dead_and_the_reused() {
        let rec = |pid, unix, ft| PidWithSpawnedAt {
            pid,
            spawned_at_unix: unix,
            spawned_at_ft: ft,
        };
        let mut snap = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        // 11: the walk's worker; 21: the orphan, same process; 23: reused
        // (window arm); 24: reused (exact arm, same second); 22: gone.
        for (pid, unix) in [(11, 1_000), (21, 1_005), (23, 1_100), (24, 1_006)] {
            snap.parent_map.entry(0).or_default().push(pid);
            snap.creation_times.insert(pid, unix);
        }
        snap.creation_filetimes.insert(21, 210);
        snap.creation_filetimes.insert(24, 241);
        let previous = [
            rec(11, 999, None),
            rec(21, 1_005, Some(210)),
            rec(22, 1_004, None),
            rec(23, 1_000, None),
            rec(24, 1_006, Some(240)),
        ];
        let walked = vec![rec(11, 1_000, None)];
        assert_eq!(
            merge_tracked(&previous, walked, &snap),
            vec![rec(11, 1_000, None), rec(21, 1_005, Some(210))]
        );
    }

    /// The stat parser takes the state and start time from after comm's
    /// LAST ')' (comm may hold both), and reports a zombie's `Z`.
    #[test]
    fn proc_stat_parser_reads_state_and_start_time_after_the_last_paren() {
        let tail = "1 1234 1234 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 5000 0 0";
        let zombie = format!("1234 (my (odd) proc) Z {tail}");
        assert_eq!(
            parse_proc_stat(&zombie, 1_700_000_000, 100),
            Some(('Z', 1_700_000_050))
        );
        let running = format!("1234 (svc) S {tail}");
        assert_eq!(
            parse_proc_stat(&running, 1_700_000_000, 100),
            Some(('S', 1_700_000_050))
        );
        assert_eq!(
            parse_proc_stat("1234 (svc) S 1 2", 1_700_000_000, 100),
            None
        );
        assert_eq!(parse_proc_stat(&running, 0, 100), None, "no boot time");
    }

    /// `/proc/<pid>/cmdline` → argv: one trailing NUL is a terminator, every
    /// other NUL a separator, and an empty argument survives — so argvs that
    /// join to the same space-separated line stay apart.
    #[test]
    fn proc_cmdline_splits_on_nul_and_keeps_empty_arguments() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            split_proc_cmdline(b"/usr/bin/python3\0/x/shim.py\0--credential\0/p.json\0"),
            Some(s(&[
                "/usr/bin/python3",
                "/x/shim.py",
                "--credential",
                "/p.json"
            ]))
        );
        // The collapse a space-joined read could not tell apart.
        assert_eq!(
            split_proc_cmdline(b"python3\0shim.py\0--credential x\0"),
            Some(s(&["python3", "shim.py", "--credential x"]))
        );
        assert_ne!(
            split_proc_cmdline(b"python3\0shim.py\0--credential x\0"),
            split_proc_cmdline(b"python3\0shim.py\0--credential\0x\0")
        );
        // Empty arguments, in the middle and at the end, are elements.
        assert_eq!(
            split_proc_cmdline(b"a\0\0b\0\0"),
            Some(s(&["a", "", "b", ""]))
        );
        assert_eq!(split_proc_cmdline(b"\0"), Some(s(&[""])));
        // A rewritten title with no terminator is one argument.
        assert_eq!(
            split_proc_cmdline(b"next-server (v16)"),
            Some(s(&["next-server (v16)"]))
        );
        assert_eq!(split_proc_cmdline(b""), None, "an empty read says nothing");
        assert_eq!(
            split_proc_cmdline(b"a\0\xff\0"),
            None,
            "not UTF-8 is unreadable"
        );
    }

    /// The live `/proc` read of this very test process: the argv it was
    /// started with, element for element.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_argvs_reads_this_process_as_started() {
        let me = std::process::id();
        let read = proc_argvs(&[me]);
        let expected: Vec<String> = std::env::args().collect();
        assert_eq!(read.get(&me), Some(&expected));
        assert!(proc_argvs(&[u32::MAX]).is_empty(), "no such pid: absent");
    }

    /// The `/proc` walk stamps every row with field 22's ticks as well as the
    /// derived seconds, and the ticks are the ones a second read agrees on.
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_walk_carries_start_ticks_that_a_second_walk_repeats() {
        let me = std::process::id();
        let a = snapshot_process_table_sync();
        let b = snapshot_process_table_sync();
        let ticks = a.start_ticks.get(&me).copied();
        assert!(ticks.is_some_and(|t| t > 0), "{ticks:?}");
        assert_eq!(ticks, b.start_ticks.get(&me).copied());
    }

    #[test]
    fn bfs_collects_full_subtree() {
        // Tree: 1 → 2 → 3 → 4, and 1 → 5
        let mut parent_map: HashMap<u32, Vec<u32>> = HashMap::new();
        parent_map.insert(1, vec![2, 5]);
        parent_map.insert(2, vec![3]);
        parent_map.insert(3, vec![4]);
        let creation_times: HashMap<u32, i64> = [(2, 100), (3, 101), (4, 102), (5, 103)]
            .into_iter()
            .collect();
        let out = bfs_descendants_from(1, &parent_map, &creation_times);
        let mut got: Vec<u32> = out.iter().map(|p| p.pid).collect();
        got.sort();
        assert_eq!(got, vec![2, 3, 4, 5]);
    }

    /// `Default` is UNKNOWN (stale and empty); a read that succeeded clears
    /// `stale`, and only then do its absences count; a stale table is unknown
    /// however full it is.
    #[test]
    fn process_tree_snapshot_default_is_stale_and_unknown() {
        let d = ProcessSnapshot::default();
        assert!(d.stale);
        assert!(d.is_unknown());
        let mut fresh = ProcessSnapshot::default();
        fresh.parent_map.insert(1, vec![2]);
        assert!(fresh.is_unknown(), "built from Default: still stale");
        fresh.stale = false;
        assert!(!fresh.is_unknown());
        let empty_fresh = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        assert!(empty_fresh.is_unknown(), "an empty table is a failed read");
    }

    #[test]
    fn bfs_excludes_root_and_handles_no_children() {
        let parent_map: HashMap<u32, Vec<u32>> = HashMap::new();
        let creation_times: HashMap<u32, i64> = HashMap::new();
        let out = bfs_descendants_from(42, &parent_map, &creation_times);
        assert!(out.is_empty());
    }

    fn snap_with(
        parent_map: &[(u32, &[u32])],
        creation: &[(u32, i64)],
        names: &[(u32, &str)],
    ) -> ProcessSnapshot {
        let mut s = ProcessSnapshot::default();
        for (p, kids) in parent_map {
            s.parent_map.insert(*p, kids.to_vec());
        }
        for (pid, t) in creation {
            s.creation_times.insert(*pid, *t);
        }
        for (pid, n) in names {
            s.names.insert(*pid, n.to_string());
        }
        s
    }

    // `reference_unix_millis` (millis) models the runner primary's own boot
    // time. A non-reused PID (spawned by this boot's TerminalManager) has
    // `creation_secs * 1000 >= reference` (minus skew). The alive fixtures
    // below use creation 1_000s (== 1_000_000ms) with a reference at/just-
    // before that instant so the PID-reuse guard is a no-op and the tests
    // exercise the image-name logic, not reuse.
    const REFERENCE_FRESH: i64 = 1_000_000;

    // The subtree liveness reads live on `graceful_exit::PaneLook` (plan
    // 2026-11-05-npm-installed-claude-is-invisible-…). These tests pin their
    // IMAGE arm: a complete registry read that names nothing, over a look
    // covering every pid in the table, judges each pid by its image alone.
    fn image_look(snap: &ProcessSnapshot) -> crate::terminal::graceful_exit::PaneLook {
        crate::terminal::graceful_exit::PaneLook::image_only(snap)
    }

    fn image_present(root: u32, snap: &ProcessSnapshot, reference: i64) -> bool {
        image_look(snap)
            .claude_present(root, reference)
            .expect("an image-only reading is always decided")
    }

    fn image_pids(root: u32, snap: &ProcessSnapshot) -> Vec<u32> {
        image_look(snap)
            .claude_pids(root)
            .expect("an image-only reading is always decided")
    }

    fn image_anchor(root: u32, snap: &ProcessSnapshot) -> Option<(u32, i64)> {
        image_look(snap)
            .claude_anchor(root)
            .expect("an image-only reading is always decided")
    }

    #[test]
    fn claude_present_root_is_claude() {
        // Agent / gate-continuation session: tracked PID *is* claude, zero
        // children — the exact idle shape the old descendant-count heuristic
        // mis-closed as poll-dead.
        let snap = snap_with(&[], &[(100, 1_000)], &[(100, "claude.exe")]);
        assert!(image_present(100, &snap, REFERENCE_FRESH));
        // Case-insensitive, no extension, path-qualified — all match.
        let snap2 = snap_with(&[], &[(100, 1_000)], &[(100, "C:/bin/Claude")]);
        assert!(image_present(100, &snap2, REFERENCE_FRESH));
    }

    #[test]
    fn claude_present_descendant_is_claude() {
        // Operator session: tracked PID is the shell; claude is a child.
        let snap = snap_with(
            &[(200, &[201])],
            &[(200, 1_000), (201, 1_001)],
            &[(200, "powershell.exe"), (201, "claude")],
        );
        assert!(image_present(200, &snap, REFERENCE_FRESH));
    }

    #[test]
    fn claude_present_false_when_no_claude() {
        // Bare shell, operator quit claude: no claude anywhere in the subtree
        // → genuine poll-dead (the cleanup Option B preserves). The reference
        // is fresh so this exercises genuine absence, not the reuse guard.
        let snap = snap_with(
            &[(300, &[301])],
            &[(300, 1_000), (301, 1_001)],
            &[(300, "pwsh.exe"), (301, "node.exe")],
        );
        assert!(!image_present(300, &snap, REFERENCE_FRESH));
    }

    #[test]
    fn claude_present_false_on_pid_reuse() {
        // Tracked PID's image says claude, but its creation time predates the
        // reference instant (the primary's boot time) by more than the skew →
        // the PID cannot belong to this boot's process tree → don't trust the
        // name. (1_000s == 1_000_000ms, reference 2_000_000ms — i.e. boot
        // happened 1000s after this PID was created: a genuine cross-boot
        // PID recycle.)
        let reused = snap_with(&[], &[(400, 1_000)], &[(400, "claude.exe")]);
        assert!(!image_present(400, &reused, 2_000_000));
        // Within the skew window (3ms later) it is NOT reuse — a freshly
        // spawned claude whose creation rounds just past the reference.
        let fresh = snap_with(&[], &[(400, 1_000)], &[(400, "claude.exe")]);
        assert!(image_present(400, &fresh, 1_000_003));
        // Unresolved creation time (0) must never count as reuse.
        let unknown = snap_with(&[], &[(400, 0)], &[(400, "claude.exe")]);
        assert!(image_present(400, &unknown, 2_000_000));
    }

    /// Regression test for the live 2026-07-03 false-poll-dead-close incident
    /// (found during Phase 1 verification of PR #630). A terminal spawned at
    /// boot (PID created at 1_000s == 1_000_000ms) later gets a SECOND session
    /// record opened against it — e.g. a reconnect into the same pane — whose
    /// own `opened_at` is much later (2_000_000ms). Passing that later
    /// record's `opened_at` as the reference (the old, buggy call site) would
    /// wrongly conclude the PID was recycled and return `false`, eventually
    /// flipping a genuinely live, idle session to `poll-dead`. Passing the
    /// primary's own boot time instead (1_000_000ms, at/before the PID's
    /// creation) is the fix: the same live PID is correctly still trusted.
    #[test]
    fn claude_present_true_when_terminal_reused_by_later_record() {
        let snap = snap_with(&[], &[(500, 1_000)], &[(500, "claude.exe")]);
        // The bug: a per-record `opened_at` well after this PID's creation
        // falsely reads as PID reuse.
        assert!(!image_present(500, &snap, 2_000_000));
        // The fix: the primary's own boot time (at/before the PID's creation)
        // correctly reads the same live PID as present, regardless of how
        // much later a reused terminal's newest session record was opened.
        assert!(image_present(500, &snap, REFERENCE_FRESH));
    }

    /// The pure shim-dir predicate: per-terminal identity/install-intercept
    /// dirs match by basename prefix; the persistent identity dir matches by
    /// normalized full-dir equality; ordinary claude installs never match.
    #[test]
    fn shim_dir_exe_path_detection() {
        // Per-terminal identity dir (Windows temp path, backslashes).
        assert!(is_shim_dir_exe_path(
            r"C:\Users\x\AppData\Local\Temp\qontinui-identity-term-1\claude.exe",
            None
        ));
        // Per-terminal install-intercept dir (forward slashes).
        assert!(is_shim_dir_exe_path(
            "/tmp/qontinui-shim-term-1/cargo",
            None
        ));
        // Persistent identity dir: separator + case normalized.
        let stable = r"C:\Users\x\.qontinui\runner\identity-shim";
        assert!(is_shim_dir_exe_path(
            r"C:\Users\x\.qontinui\RUNNER\identity-shim\claude.exe",
            Some(stable)
        ));
        assert!(is_shim_dir_exe_path(
            "C:/Users/x/.qontinui/runner/identity-shim/claude.exe",
            Some(stable)
        ));
        // A real claude at an ordinary path is NOT a shim.
        assert!(!is_shim_dir_exe_path(
            r"C:\Users\x\AppData\Local\Programs\claude\claude.exe",
            Some(stable)
        ));
        // A dir merely CONTAINING the stable dir as an ancestor is not it.
        assert!(!is_shim_dir_exe_path(
            r"C:\Users\x\.qontinui\runner\identity-shim-backup\claude.exe",
            Some(stable)
        ));
        // Bare name — no directory to key on.
        assert!(!is_shim_dir_exe_path("claude.exe", Some(stable)));
    }

    /// A qontinui path-identity shim (image `claude.exe`, exe path inside a
    /// shim dir) must NOT count as a live claude — while a real `claude.exe`
    /// at a non-shim path (and one with NO resolved path — fail-open) still
    /// does, in both the enumeration and the presence signal.
    #[test]
    fn shim_claude_is_not_counted_as_live_claude() {
        let _amb = crate::test_env::isolated_ambient();
        // Shell 600 → shim 601 → real claude 602; sibling claude 603 with no
        // resolved exe path (access denied — must fail open to "real").
        let mut snap = snap_with(
            &[(600, &[601, 603]), (601, &[602])],
            &[(600, 1_000), (601, 1_000), (602, 1_000), (603, 1_000)],
            &[
                (600, "powershell.exe"),
                (601, "claude.exe"),
                (602, "claude.exe"),
                (603, "claude.exe"),
            ],
        );
        snap.exe_paths.insert(
            601,
            r"C:\Users\x\AppData\Local\Temp\qontinui-identity-t1\claude.exe".to_string(),
        );
        snap.exe_paths.insert(
            602,
            r"C:\Users\x\AppData\Local\Programs\claude\claude.exe".to_string(),
        );

        let mut pids = image_pids(600, &snap);
        pids.sort();
        assert_eq!(
            pids,
            vec![602, 603],
            "shim 601 excluded; real + unknown-path kept"
        );
        assert!(image_present(600, &snap, REFERENCE_FRESH));

        // Subtree holding ONLY the shim (real claude gone): claude-absent.
        let mut shim_only = snap_with(
            &[(700, &[701])],
            &[(700, 1_000), (701, 1_000)],
            &[(700, "pwsh.exe"), (701, "claude.exe")],
        );
        shim_only
            .exe_paths
            .insert(701, "/tmp/qontinui-identity-t2/claude".to_string());
        assert!(image_pids(700, &shim_only).is_empty());
        assert!(!image_present(700, &shim_only, REFERENCE_FRESH));
    }

    #[test]
    fn claude_anchor_picks_earliest_known_creation() {
        // Two claude images under a shell: the OLDER (earlier creation) is the
        // anchor. Shell (200) is not claude and must be ignored.
        let snap = snap_with(
            &[(200, &[201, 202])],
            &[(200, 900), (201, 1_100), (202, 1_050)],
            &[(200, "pwsh.exe"), (201, "claude.exe"), (202, "claude")],
        );
        assert_eq!(image_anchor(200, &snap), Some((202, 1_050)));

        // Root itself is claude with a known creation → anchor is the root.
        let root = snap_with(&[], &[(300, 1_000)], &[(300, "claude")]);
        assert_eq!(image_anchor(300, &root), Some((300, 1_000)));

        // Unknown (0) creation sorts LAST: the one with a known time wins.
        let mixed = snap_with(
            &[(400, &[401, 402])],
            &[(400, 900), (401, 0), (402, 2_000)],
            &[(400, "sh"), (401, "claude"), (402, "claude")],
        );
        assert_eq!(image_anchor(400, &mixed), Some((402, 2_000)));

        // No claude image anywhere → None.
        let none = snap_with(&[(500, &[501])], &[], &[(500, "sh"), (501, "node")]);
        assert_eq!(image_anchor(500, &none), None);
    }

    /// Linux, Node ≥ 24: the recorded name is the thread name `MainThread`,
    /// and the exe link may carry ` (deleted)` after an in-place upgrade.
    /// Either must leave an npm-installed `claude` a JS-runtime candidate.
    #[test]
    fn may_be_js_runtime_claude_sees_renamed_threads_and_exe_paths() {
        let mut s = snap_with(
            &[],
            &[],
            &[
                (1, "MainThread"),
                (2, "libuv-worker"),
                (3, "bash"),
                (4, "node"),
            ],
        );
        s.exe_paths.insert(2, "/usr/bin/node (deleted)".to_string());
        s.exe_paths.insert(3, "/usr/bin/bash".to_string());
        assert!(may_be_js_runtime_claude(1, &s), "renamed main thread");
        assert!(may_be_js_runtime_claude(2, &s), "exe path decides");
        assert!(!may_be_js_runtime_claude(3, &s), "a shell is not a runtime");
        assert!(may_be_js_runtime_claude(4, &s), "plain node");
        assert!(may_be_js_runtime_claude(5, &s), "unreadable image");
        assert_eq!(image_stem("/usr/bin/node (deleted)"), "node");
    }

    #[test]
    fn parse_session_id_handles_space_equals_and_quoted_forms() {
        let id = "1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6d";
        // Space-separated.
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --session-id {id} --resume")),
            Some(id.to_string())
        );
        // Equals.
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --session-id={id}")),
            Some(id.to_string())
        );
        // Quoted.
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --session-id \"{id}\" -p")),
            Some(id.to_string())
        );
        // Reject: value present but not UUID-shaped.
        assert_eq!(
            parse_session_id_from_cmdline("claude --session-id not-a-uuid"),
            None
        );
        // Reject: `--resume` IS recognized now, but its value is not UUID-shaped
        // (and no other id-naming flag is present) → still None.
        assert_eq!(parse_session_id_from_cmdline("claude --resume abc"), None);
    }

    /// Each CLI's account is read from its own variable, out of a real child's
    /// environment, and never from another CLI's.
    #[cfg(target_os = "linux")]
    #[test]
    fn account_dir_of_pid_reads_the_profiles_own_variable() {
        use qontinui_runner_lib::cli_profile;
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("CODEX_HOME", "/acct/codex")
            .spawn()
            .expect("spawn sleep");
        let codex = account_dir_of_pid(child.id(), &cli_profile::codex::PROFILE);
        let claude = config_dir_of_pid(child.id());
        child.kill().ok();
        child.wait().ok();
        assert_eq!(codex.as_deref(), Some("/acct/codex"));
        assert_eq!(claude, None, "CODEX_HOME is not Claude's account");

        let environ = b"XCODEX_HOME=/no\0CODEX_HOME=/a=b\0EMPTY=\0";
        assert_eq!(
            environ_value(environ, "CODEX_HOME").as_deref(),
            Some("/a=b")
        );
        assert_eq!(environ_value(environ, "EMPTY"), None);
        assert_eq!(environ_value(environ, "ABSENT"), None);
    }

    #[test]
    fn parse_session_id_on_a_fork_never_names_the_parent() {
        let parent = "11111111-2222-3333-4444-555555555555";
        let child = "99999999-8888-7777-6666-555555555555";
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --resume {parent} --fork-session")),
            None
        );
        assert_eq!(
            parse_session_id_from_cmdline(&format!(
                "claude --resume {parent} --session-id {child} --fork-session"
            )),
            Some(child.to_string())
        );
    }

    #[test]
    fn parse_session_id_reads_resume_space_equals_and_quoted_forms() {
        // A resumed session's argv carries ONLY `--resume` (render_argv drops
        // `--session-id`), so the anchor's own cmdline must still name its id.
        let id = "1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6d";
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --resume {id}")),
            Some(id.to_string())
        );
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --resume={id}")),
            Some(id.to_string())
        );
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --resume \"{id}\" -p")),
            Some(id.to_string())
        );
    }

    #[test]
    fn parse_session_id_reads_short_r_only_at_a_token_boundary() {
        let id = "1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6d";
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude -r {id}")),
            Some(id.to_string())
        );
        // `-r` at the very start of the line is still a token start.
        assert_eq!(
            parse_session_id_from_cmdline(&format!("-r {id}")),
            Some(id.to_string())
        );
        // Glued mid-token `-r` (a path) must NOT capture the following token.
        assert_eq!(
            parse_session_id_from_cmdline(&format!("C:/tools/foo-r {id}")),
            None
        );
    }

    #[test]
    fn parse_session_id_ignores_continue_flags_that_name_no_id() {
        // `--continue` / `-c` pick "the most recent session" — they name no id,
        // so there is nothing to read and nothing may be invented.
        assert_eq!(parse_session_id_from_cmdline("claude --continue"), None);
        assert_eq!(parse_session_id_from_cmdline("claude -c"), None);
    }

    #[test]
    fn parse_session_id_never_captures_a_following_flag_or_missing_value() {
        assert_eq!(
            parse_session_id_from_cmdline("claude --resume --verbose"),
            None
        );
        assert_eq!(parse_session_id_from_cmdline("claude --resume"), None);
        assert_eq!(parse_session_id_from_cmdline("claude -r"), None);
        // Glued false prefix.
        let id = "1a2b3c4d-5e6f-7a8b-9c0d-1e2f3a4b5c6d";
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --resumeX {id}")),
            None
        );
    }

    #[test]
    fn parse_session_id_prefers_resume_over_session_id_when_both_present() {
        // Matches launch_spec::render_argv step 3 ("resume takes precedence
        // over session-id") — the resume id is the one the process runs under.
        let sid = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let rid = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --session-id {sid} --resume {rid}")),
            Some(rid.to_string())
        );
        // Order in the cmdline must not change the answer.
        assert_eq!(
            parse_session_id_from_cmdline(&format!("claude --resume {rid} --session-id {sid}")),
            Some(rid.to_string())
        );
    }

    #[cfg(windows)]
    #[test]
    fn parse_command_lines_json_maps_pid_to_cmdline() {
        let json = r#"[
            {"ProcessId":10,"CommandLine":"C:/bin/claude.exe --session-id abc"},
            {"ProcessId":11,"CommandLine":null},
            {"ProcessId":12,"CommandLine":"powershell.exe"}
        ]"#;
        let map = parse_command_lines_json(json).expect("parses");
        assert_eq!(
            map.get(&10).map(|s| s.as_str()),
            Some("C:/bin/claude.exe --session-id abc")
        );
        assert!(!map.contains_key(&11), "null command line is absent");
        assert_eq!(map.get(&12).map(|s| s.as_str()), Some("powershell.exe"));
        // Single-row (array-forced) shape still parses.
        let single = r#"[{"ProcessId":20,"CommandLine":"claude"}]"#;
        assert_eq!(
            parse_command_lines_json(single)
                .expect("parses")
                .get(&20)
                .map(|s| s.as_str()),
            Some("claude")
        );
        // Empty stdout parses as no rows; the query wrapper, not the
        // parser, reads "no row for any asked pid" as UNKNOWN.
        assert_eq!(parse_command_lines_json("").map(|m| m.len()), Some(0));
        // Unparseable output is UNKNOWN, never an empty map.
        assert!(parse_command_lines_json("WARNING: something").is_none());
        assert!(parse_command_lines_json(r#"[{"ProcessId":"x"}]"#).is_none());
    }

    /// The single-pid shape `@(...) | ConvertTo-Json` actually emits: the
    /// pipeline unrolls the one-element array into a bare object. Before the
    /// fix this failed with "invalid type: map, expected a sequence" and read
    /// as no command line at all.
    #[cfg(windows)]
    #[test]
    fn parse_command_lines_json_accepts_a_single_row_object() {
        let single = r#"{"ProcessId":20,"CommandLine":"claude --resume abc"}"#;
        let map = parse_command_lines_json(single).expect("parses");
        assert_eq!(map.len(), 1);
        assert_eq!(
            map.get(&20).map(|s| s.as_str()),
            Some("claude --resume abc")
        );
        assert_eq!(parse_command_lines_json("null").map(|m| m.len()), Some(0));
    }

    /// Same hardening on the snapshot fallback: one row as a bare object.
    #[cfg(windows)]
    #[test]
    fn parse_powershell_snapshot_accepts_a_single_row_object() {
        let single = r#"{"ProcessId":7,"ParentProcessId":1,"CreationDate":"/Date(1715911000000)/","Name":"claude.exe","ExecutablePath":null}"#;
        let snap = parse_powershell_snapshot(single);
        assert_eq!(
            snap.parent_map.get(&1).map(|v| v.as_slice()),
            Some(&[7u32][..])
        );
        assert_eq!(snap.names.get(&7).map(|s| s.as_str()), Some("claude.exe"));
    }

    /// The shape-tolerant row reader every PowerShell JSON parser here uses,
    /// tested on every OS since the parsers themselves are Windows-only.
    #[test]
    fn parse_json_rows_accepts_array_object_null_and_empty() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Row {
            #[serde(rename = "ProcessId")]
            pid: u32,
        }
        let many: Vec<Row> = parse_json_rows(r#"[{"ProcessId":1},{"ProcessId":2}]"#).unwrap();
        assert_eq!(many, vec![Row { pid: 1 }, Row { pid: 2 }]);
        let one: Vec<Row> = parse_json_rows(r#"{"ProcessId":3}"#).unwrap();
        assert_eq!(one, vec![Row { pid: 3 }]);
        assert!(parse_json_rows::<Row>("null").unwrap().is_empty());
        assert!(parse_json_rows::<Row>("  \r\n").unwrap().is_empty());
        assert!(parse_json_rows::<Row>("[]").unwrap().is_empty());
        assert!(parse_json_rows::<Row>("not json").is_err());
        assert!(parse_json_rows::<Row>(r#"{"Other":1}"#).is_err());
    }

    #[test]
    fn identify_service_pid_port_owner_wins() {
        // descendants = {2, 3, 4}; port_owner = 3 → returns Some(3).
        let mut parent_map: HashMap<u32, Vec<u32>> = HashMap::new();
        parent_map.insert(1, vec![2]);
        parent_map.insert(2, vec![3]);
        parent_map.insert(3, vec![4]);
        let descendants = pids(&[(2, 0), (3, 0), (4, 0)]);
        let got =
            identify_service_pid_with_lookup(&descendants, &parent_map, Some(8000), 1, |_port| {
                Some(3)
            });
        assert_eq!(got, Some(3));
    }

    #[test]
    fn identify_service_pid_port_owner_outside_tree_falls_through_to_leaf() {
        // port_owner returns a PID not in our tracked descendants → don't
        // claim it; fall through to leaf rule.
        let mut parent_map: HashMap<u32, Vec<u32>> = HashMap::new();
        parent_map.insert(1, vec![2]);
        parent_map.insert(2, vec![3]);
        let descendants = pids(&[(2, 0), (3, 0)]);
        let got = identify_service_pid_with_lookup(
            &descendants,
            &parent_map,
            Some(8000),
            1,
            |_port| Some(9999), // unrelated PID
        );
        // Leaf is 3 (no tracked children).
        assert_eq!(got, Some(3));
    }

    #[test]
    fn identify_service_pid_leaf_wins() {
        // No health_port; 4-deep chain 1 → 2 → 3 → 4. Leaf = 4.
        let mut parent_map: HashMap<u32, Vec<u32>> = HashMap::new();
        parent_map.insert(1, vec![2]);
        parent_map.insert(2, vec![3]);
        parent_map.insert(3, vec![4]);
        let descendants = pids(&[(2, 0), (3, 0), (4, 0)]);
        let got = identify_service_pid_with_lookup(&descendants, &parent_map, None, 1, |_| None);
        assert_eq!(got, Some(4));
    }

    #[test]
    fn identify_service_pid_fallback_when_no_descendants() {
        let parent_map: HashMap<u32, Vec<u32>> = HashMap::new();
        let descendants: Vec<PidWithSpawnedAt> = Vec::new();
        let got =
            identify_service_pid_with_lookup(&descendants, &parent_map, Some(8000), 42, |_| None);
        assert_eq!(got, Some(42));
    }

    #[cfg(windows)]
    #[test]
    fn parse_wmi_creation_date_dotnet_style() {
        let v = serde_json::Value::String("/Date(1715911300000)/".to_string());
        assert_eq!(parse_wmi_creation_date(&v), 1715911300);
    }

    #[cfg(windows)]
    #[test]
    fn parse_wmi_creation_date_iso_style() {
        let v = serde_json::Value::String("2026-05-16T18:50:06.000Z".to_string());
        // Just assert non-zero — exact value depends on UTC epoch, but
        // this verifies the ISO branch wasn't dropped.
        assert!(parse_wmi_creation_date(&v) > 1_700_000_000);
    }

    #[cfg(windows)]
    #[test]
    fn parse_powershell_snapshot_builds_parent_map() {
        let json = r#"[
            {"ProcessId":1,"ParentProcessId":0,"CreationDate":"/Date(1715911000000)/"},
            {"ProcessId":2,"ParentProcessId":1,"CreationDate":"/Date(1715911100000)/"},
            {"ProcessId":3,"ParentProcessId":2,"CreationDate":"/Date(1715911200000)/"}
        ]"#;
        let snap = parse_powershell_snapshot(json);
        assert_eq!(
            snap.parent_map.get(&1).map(|v| v.as_slice()),
            Some(&[2u32][..])
        );
        assert_eq!(
            snap.parent_map.get(&2).map(|v| v.as_slice()),
            Some(&[3u32][..])
        );
        assert_eq!(snap.creation_times.get(&2).copied(), Some(1715911100));
    }

    /// The CIM parse never fills `creation_filetimes`: CIM's creation time is
    /// microsecond-truncated and can be an hour off across DST, and that map
    /// is compared EXACTLY (`PidWithSpawnedAt::spawned_at_ft`, the registry-row
    /// validity check). Only the `GetProcessTimes` overlay
    /// ([`overlay_exact_creation_filetimes`]) fills it on this path, so a pid
    /// the overlay did not answer for stays ABSENT (UNKNOWN), never 0 and never
    /// a CIM value — even if a future script emits a FILETIME column.
    #[cfg(windows)]
    #[test]
    fn parse_powershell_snapshot_takes_no_creation_filetime_from_cim() {
        let json = r#"[
            {"ProcessId":28448,"ParentProcessId":0,"Name":"claude.exe","CreationDate":"/Date(1715911300000)/","CreationFileTime":134369923919058640},
            {"ProcessId":5,"ParentProcessId":0,"Name":"x.exe"}
        ]"#;
        let snap = parse_powershell_snapshot(json);
        assert!(snap.creation_times.contains_key(&28448));
        assert!(
            snap.creation_filetimes.is_empty(),
            "{:?}",
            snap.creation_filetimes
        );
    }

    #[cfg(windows)]
    #[test]
    fn parse_powershell_snapshot_captures_name() {
        let json = r#"[
            {"ProcessId":10,"ParentProcessId":0,"CreationDate":"/Date(1715911000000)/","Name":"powershell.exe","ExecutablePath":null},
            {"ProcessId":11,"ParentProcessId":10,"CreationDate":"/Date(1715911000000)/","Name":"claude.exe","ExecutablePath":"C:\\Users\\x\\AppData\\Local\\Programs\\claude\\claude.exe"}
        ]"#;
        let snap = parse_powershell_snapshot(json);
        assert_eq!(
            snap.names.get(&10).map(|s| s.as_str()),
            Some("powershell.exe")
        );
        assert_eq!(snap.names.get(&11).map(|s| s.as_str()), Some("claude.exe"));
        // ExecutablePath: null is absent (fail-open); a real path is captured.
        assert!(!snap.exe_paths.contains_key(&10));
        assert_eq!(
            snap.exe_paths.get(&11).map(|s| s.as_str()),
            Some(r"C:\Users\x\AppData\Local\Programs\claude\claude.exe")
        );
        // End-to-end: the inclusive-subtree helper sees claude under the shell.
        // reference == the shell's creation in millis so the reuse guard is a
        // no-op (creation does not predate the reference).
        assert!(image_present(10, &snap, 1_715_911_000_000));
    }

    /// Review fix 10: a claude whose recorded creation time is an hour off
    /// (the DST fall-back ambiguity CIM has) gets the kernel's exact FILETIME,
    /// so its live registry row validates; a pid the overlay did not answer
    /// for keeps whatever the table already held (the fallback holds none —
    /// the pre-set values here only prove the overlay touches nothing else).
    ///
    /// Mutation check: making `overlay_exact_creation_filetimes` a no-op
    /// leaves the row `Stale(ProcStartMismatch)`.
    #[test]
    fn exact_creation_filetimes_override_an_ambiguous_cim_time() {
        use crate::session::claude_session_registry::{registry_row_validity, RowValidity};
        const EXACT: u64 = 134_369_923_919_058_648;
        const HOUR: u64 = 36_000_000_000;
        let mut snap = ProcessSnapshot::default();
        snap.stale = false; // a filled fixture is a fresh read (`Default` is UNKNOWN)
        snap.names.insert(46416, "claude.exe".into());
        snap.names.insert(7, "pwsh.exe".into());
        snap.names.insert(8, "claude.exe".into());
        snap.creation_filetimes.insert(46416, EXACT - HOUR);
        snap.creation_filetimes.insert(7, 5);
        snap.creation_filetimes.insert(8, 6);
        let mut pids = registry_candidate_pids(&snap);
        pids.sort_unstable();
        assert_eq!(pids, vec![8, 46416]);

        let before =
            registry_row_validity(46416, Some("134369923919058648"), Some("win32:x"), &snap);
        assert!(matches!(before, RowValidity::Stale(_)), "{before:?}");

        let exact: HashMap<u32, u64> = [(46416, EXACT), (999, 1)].into_iter().collect();
        overlay_exact_creation_filetimes(&mut snap, &exact);
        assert_eq!(
            registry_row_validity(46416, Some("134369923919058648"), Some("win32:x"), &snap),
            RowValidity::Valid
        );
        assert_eq!(snap.creation_filetimes.get(&7), Some(&5));
        assert_eq!(snap.creation_filetimes.get(&8), Some(&6));
        assert!(
            !snap.creation_filetimes.contains_key(&999),
            "a pid not in the table is not added"
        );
    }

    /// A6: the CIM fallback overlays an exact FILETIME for an npm-installed
    /// claude (`node.exe`, `bun`) too — every pid the registry-row validity
    /// rule may accept — so its live registry row validates instead of
    /// reading UNKNOWN; a shell is still left alone.
    ///
    /// Mutation check: restricting `registry_candidate_pids` to claude images
    /// again drops 501/502 and fails the first assertion and the `Valid` one.
    #[test]
    fn the_filetime_overlay_covers_js_runtime_claudes() {
        use crate::session::claude_session_registry::{registry_row_validity, RowValidity};
        const EXACT: u64 = 134_369_923_919_058_648;
        let mut snap = ProcessSnapshot {
            stale: false,
            names: HashMap::from([
                (500, "claude.exe".to_string()),
                (501, "node.exe".to_string()),
                (502, "bun".to_string()),
                (503, "pwsh.exe".to_string()),
            ]),
            ..Default::default()
        };
        let mut pids = registry_candidate_pids(&snap);
        pids.sort_unstable();
        assert_eq!(pids, vec![500, 501, 502]);

        let before = registry_row_validity(501, Some("134369923919058648"), Some("win32:x"), &snap);
        assert!(matches!(before, RowValidity::Unknown(_)), "{before:?}");
        let exact: HashMap<u32, u64> = pids.iter().map(|pid| (*pid, EXACT)).collect();
        overlay_exact_creation_filetimes(&mut snap, &exact);
        assert_eq!(
            registry_row_validity(501, Some("134369923919058648"), Some("win32:x"), &snap),
            RowValidity::Valid
        );
        assert!(!snap.creation_filetimes.contains_key(&503));
    }
}
