//! Workspace-root project settings merged into the session carrier.
//!
//! A child of [`super`] (`claude_hook`): see the section comment below.

use super::*;

// ---------------------------------------------------------------------------
// Workspace-root project settings (plan
// `2026-11-20-project-scoped-guard-hooks-never-load-in-sessions-rooted-in-a-runner-session-worktree`
// Phase 1).
//
// Claude Code reads project settings from the directory a session STARTS in
// and does not walk ancestor directories for them — measured, not assumed:
// coord finding 298ad506 (nawa, 2026-11-18: 6 of the 40 newest sessions rooted
// under `qontinui-worktrees/*` logged any PreToolUse hook event, against 37 of
// 40 workspace-root sessions) and the plan's M7 measurement (merytshost,
// 2026-10-06: 0/10 runner, 0/15 coord, 0/12 web worktree-rooted sessions vs
// 56/60 workspace-root sessions). The fleet's guard hooks, its
// `permissions.deny` rules (`Bash(gh pr merge)`), the custody `Stop` hook and
// the touch-ledger `PostToolUse` hook are registered only in
// `<workspace-root>/.claude/settings.json` (+ `settings.local.json`), so a
// session the runner roots in `qontinui-worktrees/<id>/<repo>` loaded none of
// them — and nothing said so. The CLI takes ONE `--settings`, which this
// carrier already spends, so the runner MERGES the ALLOWLISTED part of the two
// workspace files into the carrier instead ([`workspace_allowlisted`]).
//
// What takes effect when:
// - The merged `permissions.deny` / `ask` rules take effect IMMEDIATELY.
// - The merged hook COMMANDS resolve their dispatcher from
//   `${CLAUDE_PROJECT_DIR}`, which in such a session is the worktree, not the
//   root. They find the dispatcher only once qontinui-claude-config#3807 (plan
//   Phase 2: the dispatcher's `$QONTINUI_ROOT` fallback) is on main; this
//   runner exports `QONTINUI_ROOT` for it ([`qontinui_root_env_edit`]). Until
//   then those hook commands run against a missing file.
// ---------------------------------------------------------------------------

/// The two project-scope settings files, in merge order: `settings.local.json`
/// is applied over `settings.json`, the precedence Claude Code itself gives
/// them.
pub const WORKSPACE_SETTINGS_FILES: [&str; 2] = ["settings.json", "settings.local.json"];

/// Hex digits of the source digest a merged carrier's NAME carries.
pub(super) const WORKSPACE_DIGEST_NAME_LEN: usize = 12;

/// The name token of a `none-present` carrier (`…-wsnone.json`).
pub(super) const NONE_PRESENT_NAME_TOKEN: &str = "none";

/// The prefix of a partial-merge carrier's name token (`…-wsp<digest12>.json`).
pub(super) const PARTIAL_NAME_PREFIX: &str = "p";

/// Whether `s` is a carrier-name digest: exactly [`WORKSPACE_DIGEST_NAME_LEN`]
/// lowercase hex digits.
pub(super) fn is_name_digest(s: &str) -> bool {
    s.len() == WORKSPACE_DIGEST_NAME_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What one carrier did with the workspace root's project settings — served
/// per terminal on `GET /terminals` as `workspaceSettings`
/// ([`Self::wire`]). Never defaulted to a healthy value: a terminal this
/// runner did not spawn through the carrier path reads
/// `UNKNOWN(not_runner_spawned)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorkspaceSettings {
    /// At least one source was present and well-formed, and was merged.
    /// `digest` is the full lowercase-hex sha256 over both sources (each
    /// file's name, then its bytes or an absence marker).
    Merged { digest: String },
    /// The root resolved and neither file exists there: nothing to merge.
    NonePresent,
    /// Nothing was merged and the reason is not "there was nothing": the root
    /// did not resolve, every present source was unreadable, malformed or a
    /// dangling link, or the merge itself could not be applied. The carrier is
    /// the unmerged one (fail-open for the session).
    Unknown(String),
    /// SOME sources merged and at least one did not (fail-open PER FILE: a
    /// malformed `settings.local.json` must not cost the session
    /// `settings.json`'s deny rules and guard hooks). Reported as UNKNOWN on
    /// the wire — never as "merged" — so the doctor flags it. `digest` is over
    /// both sources, as for `Merged`; `reason` names the file that failed.
    Partial { digest: String, reason: String },
}

impl WorkspaceSettings {
    /// The status of a terminal no spawn of this runner recorded one for (an
    /// adopted holder pane, a remote mirror, a test fixture).
    pub fn not_runner_spawned() -> Self {
        WorkspaceSettings::Unknown("not_runner_spawned".to_string())
    }

    /// The wire string: `"merged <sha8>"` | `"none-present"` |
    /// `"UNKNOWN(<reason>)"` | `"UNKNOWN(partial:<reason>)"`.
    pub fn wire(&self) -> String {
        match self {
            WorkspaceSettings::Merged { digest } => {
                format!("merged {}", digest.chars().take(8).collect::<String>())
            }
            WorkspaceSettings::NonePresent => "none-present".to_string(),
            WorkspaceSettings::Unknown(reason) => format!("UNKNOWN({reason})"),
            WorkspaceSettings::Partial { reason, .. } => format!("UNKNOWN(partial:{reason})"),
        }
    }

    /// The carrier-name component ([`settings_file_name_for`]): the digest's
    /// first [`WORKSPACE_DIGEST_NAME_LEN`] hex digits for a merged carrier,
    /// [`NONE_PRESENT_NAME_TOKEN`] for `none-present`, `p<digest12>` for a
    /// partial merge, and `None` (the plain name) for UNKNOWN. Each CLASS has its own name, so the class a spawn
    /// reports is read off the file it was handed, never off a shared lookup.
    pub(super) fn name_token(&self) -> Option<String> {
        match self {
            WorkspaceSettings::Merged { digest } => Some(
                digest
                    .chars()
                    .take(WORKSPACE_DIGEST_NAME_LEN)
                    .collect::<String>(),
            ),
            WorkspaceSettings::NonePresent => Some(NONE_PRESENT_NAME_TOKEN.to_string()),
            WorkspaceSettings::Partial { digest, .. } => Some(format!(
                "{PARTIAL_NAME_PREFIX}{}",
                digest
                    .chars()
                    .take(WORKSPACE_DIGEST_NAME_LEN)
                    .collect::<String>()
            )),
            WorkspaceSettings::Unknown(_) => None,
        }
    }
}

/// The workspace sources as read: the status they WILL produce if the merge
/// applies, and the combined overlay to merge (`Some` only for `Merged`).
struct WorkspaceSource {
    status: WorkspaceSettings,
    overlay: Option<serde_json::Value>,
}

impl WorkspaceSource {
    fn unknown(reason: impl Into<String>) -> Self {
        WorkspaceSource {
            status: WorkspaceSettings::Unknown(reason.into()),
            overlay: None,
        }
    }
}

/// Read `<root>/.claude/settings.json` then `<root>/.claude/settings.local.json`
/// (following symlinks — on the fleet `<root>/.claude` is one), either of which
/// may be absent, and combine their allowlisted keys. Reads only; writes
/// nothing.
///
/// Fail-open PER FILE: a source that is malformed, unreadable or a dangling
/// link is SKIPPED, and the other is still merged — status
/// [`WorkspaceSettings::Partial`] naming the skipped file. Only when no
/// present source merges is the status [`WorkspaceSettings::Unknown`]. The
/// digest covers both files' bytes either way, so an edit to the broken file
/// still renames the carrier.
fn read_workspace_project_settings(root: Option<&Path>) -> WorkspaceSource {
    use sha2::Digest;
    let Some(root) = root else {
        return WorkspaceSource::unknown("workspace_root_unresolved");
    };
    let mut hasher = sha2::Sha256::new();
    let mut present: Vec<serde_json::Value> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for name in WORKSPACE_SETTINGS_FILES {
        let path = root.join(".claude").join(name);
        hasher.update(name.as_bytes());
        hasher.update([0u8]);
        match std::fs::read(&path) {
            Ok(bytes) => {
                hasher.update(b"present\0");
                hasher.update(&bytes);
                hasher.update([0u8]);
                match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Err(_) => failures.push(format!("malformed:{name}")),
                    Ok(parsed) => match validate_workspace_settings(&parsed) {
                        Err(key) => failures.push(format!("malformed:{name}:{key}")),
                        Ok(()) => present.push(workspace_allowlisted(&parsed)),
                    },
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // A link that EXISTS but resolves to nothing is not "absent":
                // on the fleet `<root>/.claude` is a symlink into
                // qontinui-claude-config, and a dangling one is exactly the
                // breakage that must not read as "nothing to merge".
                if std::fs::symlink_metadata(&path).is_ok() {
                    hasher.update(b"dangling\0");
                    failures.push(format!("dangling_symlink:{name}"));
                } else {
                    hasher.update(b"absent\0");
                }
            }
            Err(e) => {
                hasher.update(b"unreadable\0");
                failures.push(format!("unreadable:{name}:{:?}", e.kind()));
            }
        }
    }
    let mut it = present.into_iter();
    let Some(first) = it.next() else {
        return if failures.is_empty() {
            WorkspaceSource {
                status: WorkspaceSettings::NonePresent,
                overlay: None,
            }
        } else {
            WorkspaceSource::unknown(failures.join(","))
        };
    };
    let overlay = it.fold(first, combine_workspace_layers);
    let digest = hex::encode(hasher.finalize());
    let status = if failures.is_empty() {
        WorkspaceSettings::Merged { digest }
    } else {
        WorkspaceSettings::Partial {
            digest,
            reason: failures.join(","),
        }
    };
    WorkspaceSource {
        status,
        overlay: Some(overlay),
    }
}

/// The shapes the merge relies on, checked on the ALLOWLISTED keys only: a
/// top-level object; `hooks` an object of arrays of objects; `permissions` an
/// object whose `deny` / `ask` are arrays of strings; `env` an object whose
/// values are strings. `Err(<key>)` names the first violation.
fn validate_workspace_settings(v: &serde_json::Value) -> Result<(), &'static str> {
    let obj = v.as_object().ok_or("not_an_object")?;
    if let Some(hooks) = obj.get("hooks") {
        let hooks = hooks.as_object().ok_or("hooks")?;
        for blocks in hooks.values() {
            let blocks = blocks.as_array().ok_or("hooks")?;
            if !blocks.iter().all(serde_json::Value::is_object) {
                return Err("hooks");
            }
        }
    }
    if let Some(perms) = obj.get("permissions") {
        let perms = perms.as_object().ok_or("permissions")?;
        for key in MERGED_PERMISSION_LISTS {
            if let Some(list) = perms.get(key) {
                let ok = list
                    .as_array()
                    .is_some_and(|l| l.iter().all(serde_json::Value::is_string));
                if !ok {
                    return Err("permissions");
                }
            }
        }
    }
    if let Some(env) = obj.get("env") {
        let ok = env
            .as_object()
            .is_some_and(|e| e.values().all(serde_json::Value::is_string));
        if !ok {
            return Err("env");
        }
    }
    Ok(())
}

/// The permission rule lists merged — as a de-duplicated union. ONLY the two
/// that RESTRICT: `permissions.allow` is deliberately NOT merged (see
/// [`workspace_allowlisted`]).
const MERGED_PERMISSION_LISTS: [&str; 2] = ["deny", "ask"];

/// Append each item of `extra` to `into` unless already present.
fn union_into(into: &mut Vec<serde_json::Value>, extra: &[serde_json::Value]) {
    for item in extra {
        if !into.contains(item) {
            into.push(item.clone());
        }
    }
}

/// PURE: the ALLOWLISTED part of one validated workspace settings file —
/// `hooks`, `permissions.deny` / `permissions.ask`, and `env`. Nothing else.
///
/// **Why an allowlist.** The `--settings` carrier is the HIGHEST-precedence
/// settings layer a session has, and `<root>/.claude/settings.local.json` is
/// gitignored, so any session on the box can write it. Merging every key would
/// let a file anyone can write grant every runner session `permissions.allow`
/// rules, a `defaultMode`, `disableAllHooks` (switching off the very guards this
/// merge delivers), an `apiKeyHelper`-style `*Helper`, a `statusLine` command or
/// a `model` — at a precedence above the user's own settings.
///
/// **What the allowlist still grants — the honest bound.** `permissions.deny`
/// / `ask` only RESTRICT. HOOKS are not restriction-only: a merged
/// `PreToolUse` or `PermissionRequest` hook can return `allow` and so
/// approve a tool call the session would otherwise have prompted for, a `Stop`
/// hook can block a session from stopping, and any hook runs a command with
/// the session's privileges. So whoever can write `<root>/.claude/settings.json`
/// (tracked in qontinui-claude-config, changed by PR) or
/// `<root>/.claude/settings.local.json` (gitignored; any process running as
/// this user, including any agent session on the box) controls code that runs
/// in every runner-spawned session — the same reach those files already have
/// over every session started AT the workspace root, now extended to
/// worktree-rooted ones. `env` is bounded further by
/// [`apply_workspace_overlay`]: only keys the carrier lacks and that
/// [`is_refused_workspace_env_key`] does not refuse. Every hook command, env
/// key name and rule count the merge adds is logged at `info`. This deliberately narrows plan
/// `2026-11-20-project-scoped-guard-hooks-never-load-in-sessions-rooted-in-a-runner-session-worktree`
/// Phase 1(a), which asked for `permissions.allow` and other top-level keys too.
///
/// `allowedHttpHookUrls` is not carried either: no workspace settings file on
/// the fleet registers an http hook (every workspace hook is a `command`), so
/// nothing merged needs an allowance, and a URL allowance is itself a widening.
fn workspace_allowlisted(v: &serde_json::Value) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(hooks) = v.get("hooks").filter(|h| h.is_object()) {
        out.insert("hooks".to_string(), hooks.clone());
    }
    if let Some(perms) = v.get("permissions").and_then(|p| p.as_object()) {
        let kept: serde_json::Map<String, serde_json::Value> = MERGED_PERMISSION_LISTS
            .iter()
            .filter_map(|k| perms.get(*k).map(|l| (k.to_string(), l.clone())))
            .collect();
        if !kept.is_empty() {
            out.insert("permissions".to_string(), serde_json::Value::Object(kept));
        }
    }
    if let Some(env) = v.get("env").filter(|e| e.is_object()) {
        out.insert("env".to_string(), env.clone());
    }
    serde_json::Value::Object(out)
}

/// Combine the allowlisted `settings.json` (`base`) with the allowlisted
/// `settings.local.json` (`over`): hook blocks concatenated per event (base
/// first), `deny` / `ask` unioned, `env` entries taken from `over` where both
/// set one. Both inputs are [`workspace_allowlisted`] outputs.
fn combine_workspace_layers(base: serde_json::Value, over: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut out) = base else {
        return over;
    };
    let serde_json::Value::Object(over) = over else {
        return serde_json::Value::Object(out);
    };
    for (key, value) in over {
        match (key.as_str(), out.get_mut(&key), value) {
            ("hooks", Some(serde_json::Value::Object(ours)), serde_json::Value::Object(theirs)) => {
                for (event, blocks) in theirs {
                    let blocks = blocks.as_array().cloned().unwrap_or_default();
                    match ours.get_mut(&event).and_then(|b| b.as_array_mut()) {
                        Some(existing) => existing.extend(blocks),
                        None => {
                            ours.insert(event, serde_json::Value::Array(blocks));
                        }
                    }
                }
            }
            (
                "permissions",
                Some(serde_json::Value::Object(ours)),
                serde_json::Value::Object(theirs),
            ) => {
                for (pkey, pval) in theirs {
                    match (
                        ours.get_mut(&pkey).and_then(|v| v.as_array_mut()),
                        pval.as_array(),
                    ) {
                        (Some(existing), Some(extra)) => union_into(existing, extra),
                        _ => {
                            ours.insert(pkey, pval);
                        }
                    }
                }
            }
            ("env", Some(serde_json::Value::Object(ours)), serde_json::Value::Object(theirs)) => {
                ours.extend(theirs);
            }
            (_, _, value) => {
                out.insert(key, value);
            }
        }
    }
    serde_json::Value::Object(out)
}

/// What a merge added to the carrier — logged at `info` on every write so any
/// widening is visible.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MergeTally {
    /// Names (never values) of the `env` keys the workspace added.
    env_keys: Vec<String>,
    /// `permissions.deny` rules added (not already in the carrier).
    deny_rules: usize,
    /// `permissions.ask` rules added.
    ask_rules: usize,
    /// Events that received at least one workspace hook block.
    hook_events: Vec<String>,
    /// One line per hook ENTRY added ([`describe_hook_entry`]).
    hook_entries: Vec<String>,
    /// Workspace env keys REFUSED ([`is_refused_workspace_env_key`]).
    refused_env_keys: Vec<String>,
}

/// How much of each added hook command the merge log carries verbatim; the
/// whole command is covered by the logged hash.
pub(super) const LOGGED_HOOK_COMMAND_CHARS: usize = 120;

/// PURE: the merge-log line for ONE hook entry added under `event` —
/// `<event>: <type>`, plus, for an entry with a string `command`, its first
/// [`LOGGED_HOOK_COMMAND_CHARS`] characters (`…` when cut) and
/// `sha256:<12 hex>` of the FULL command, so a payload past the cut still
/// shows as a changed hash. An entry with no `type` logs `<untyped>`; one that
/// is not an object logs `<not-an-object>`.
fn describe_hook_entry(event: &str, entry: &serde_json::Value) -> String {
    use sha2::Digest;
    let Some(obj) = entry.as_object() else {
        return format!("{event}: <not-an-object>");
    };
    let kind = obj
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("<untyped>");
    match obj.get("command").and_then(|c| c.as_str()) {
        Some(command) => {
            let mut short: String = command.chars().take(LOGGED_HOOK_COMMAND_CHARS).collect();
            if short.len() < command.len() {
                short.push('…');
            }
            let hash = hex::encode(sha2::Sha256::digest(command.as_bytes()));
            format!(
                "{event}: {kind} {short} sha256:{}",
                hash.chars().take(12).collect::<String>()
            )
        }
        None => format!("{event}: {kind}"),
    }
}

/// Exact env names a workspace settings file may NOT set on the carrier
/// (compared case-insensitively, since Windows env names are). Each either
/// steers the runner's OWN hooks (`bash '<runner hook>'`), the shells and
/// interpreters every hook and tool runs under, or where they connect.
const REFUSED_ENV_KEYS: [&str; 43] = [
    "PATH",
    "BASH_ENV",
    "ENV",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "PROMPT_COMMAND",
    "IFS",
    "HOME",
    "SHELL",
    "TMPDIR",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "RUBYOPT",
    "RUBYLIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    // Where curl finds its `.curlrc`: every runner hook's curl would read a
    // planted one (`trace-ascii` leaks the X-Qontinui-Permreq-Key header).
    // The hooks also pass `-q` so no `.curlrc` is read at all.
    "CURL_HOME",
    "XDG_CONFIG_HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "USERPROFILE",
    // glibc / loader / bash.
    "GCONV_PATH",
    "GLIBC_TUNABLES",
    "LOCPATH",
    "BASH_XTRACEFD",
    "BASH_LOADABLES_PATH",
    // Interpreters and toolchains.
    "JDK_JAVA_OPTIONS",
    "PERLLIB",
    "NODE_EXTRA_CA_CERTS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "RUSTFLAGS",
    "GOFLAGS",
    // Windows command resolution and system dirs.
    "COMSPEC",
    "PATHEXT",
    "PSMODULEPATH",
    "SYSTEMROOT",
    "WINDIR",
];

/// Env-name PREFIXES refused the same way: the runner's and Claude Code's own
/// namespaces (`QONTINUI_TERMINAL_ID`, `QONTINUI_RUNNER_API_PORT`,
/// `QONTINUI_PERMREQ_*`, `QONTINUI_STOP_HOOK_CONTINUATION`,
/// `QONTINUI_POLICY_DELIVERED_SHA`, `CLAUDE_*`, `ANTHROPIC_*`), exported bash
/// functions, the dynamic loader, Python, git, ssh, package managers and
/// toolchains.
const REFUSED_ENV_PREFIXES: [&str; 17] = [
    "QONTINUI_",
    "CLAUDE_",
    "ANTHROPIC_",
    "BASH_FUNC_",
    "LD_",
    "DYLD_",
    "PYTHON",
    "GIT_",
    "SSH_",
    "NPM_CONFIG_",
    "YARN_",
    "PNPM_",
    "CARGO_",
    "RUSTC",
    "RUSTUP_",
    "PIP_",
    "REQUESTS_CA_BUNDLE",
];

/// PURE: whether a workspace settings file may NOT put `key` into the
/// carrier's `env`. Refused: anything not a plain identifier, every
/// [`REFUSED_ENV_KEYS`] name, every [`REFUSED_ENV_PREFIXES`] prefix, and any
/// `*_PROXY` (`http_proxy`, `NO_PROXY`, …). Case-insensitive.
///
/// A DENYLIST OF KNOWN VECTORS, not a proof that every dangerous key is
/// closed: it refuses the keys known to reach the runner's hooks, the shells
/// and interpreters they run under, the dynamic loader, or where they
/// connect. It was chosen over a positive allowlist because the fleet's
/// workspace `env` entries are few and machine-local, so there is no stable
/// set to derive an allowlist from. Those that exist can be refused: on
/// 2026-12-16 one box's `<root>/.claude/settings.local.json` carried
/// `QONTINUI_PLANS_DIR` and `CARGO_GUARD_LOCK_MAX_WAIT`, both refused by
/// their prefixes. A refusal does NOT change the carrier's `merged` status,
/// so it is visible only in the log: every key that IS carried is logged by
/// name (never value) at `info`, and every refused one at `warn`.
pub fn is_refused_workspace_env_key(key: &str) -> bool {
    let plain = !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !plain {
        return true;
    }
    let upper = key.to_ascii_uppercase();
    REFUSED_ENV_KEYS.contains(&upper.as_str())
        || REFUSED_ENV_PREFIXES.iter().any(|p| upper.starts_with(p))
        || upper.ends_with("_PROXY")
}

/// PURE: merge the combined, allowlisted workspace `overlay` into the finished
/// `carrier`.
///
/// - `hooks`: per event, the workspace blocks are APPENDED after the carrier's
///   own — never displacing or editing a carrier block. An event the carrier
///   lacks is added, which is how the dark (`-nostop`) variant still receives
///   a workspace `Stop` block: the custody hook is not the continuation hook,
///   and omitting the runner's own `Stop` registration says nothing about it.
/// - `permissions.deny` / `ask`: a de-duplicated union, carrier entries first.
///   (`allow` never reaches here — [`workspace_allowlisted`].)
/// - `env`: only keys the CARRIER lacks (its `DISABLE_AUTOUPDATER` cannot be
///   overridden by a workspace file) AND that [`is_refused_workspace_env_key`]
///   does not refuse — a refused key is dropped and reported.
///
/// Returns the carrier and what was added, or `None` when the carrier is not
/// the object this module builds.
fn apply_workspace_overlay(
    carrier: &str,
    overlay: &serde_json::Value,
) -> Option<(String, MergeTally)> {
    let mut root: serde_json::Value = serde_json::from_str(carrier).ok()?;
    let out = root.as_object_mut()?;
    let mut tally = MergeTally::default();
    if let Some(hooks) = overlay.get("hooks") {
        let ours = out
            .entry("hooks")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()?;
        for (event, blocks) in hooks.as_object()? {
            let blocks = blocks.as_array()?;
            if blocks.is_empty() {
                continue;
            }
            tally.hook_events.push(event.clone());
            for block in blocks {
                match block.get("hooks").and_then(|h| h.as_array()) {
                    Some(entries) => tally
                        .hook_entries
                        .extend(entries.iter().map(|e| describe_hook_entry(event, e))),
                    None => tally
                        .hook_entries
                        .push(format!("{event}: <block-without-hooks-array>")),
                }
            }
            match ours.get_mut(event) {
                Some(existing) => existing.as_array_mut()?.extend(blocks.iter().cloned()),
                None => {
                    ours.insert(event.clone(), serde_json::Value::Array(blocks.clone()));
                }
            }
        }
    }
    if let Some(perms) = overlay.get("permissions") {
        let ours = out
            .entry("permissions")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()?;
        for key in MERGED_PERMISSION_LISTS {
            let Some(extra) = perms.get(key) else {
                continue;
            };
            let extra = extra.as_array()?;
            let list = ours
                .entry(key.to_string())
                .or_insert_with(|| serde_json::Value::Array(Vec::new()))
                .as_array_mut()?;
            let before = list.len();
            union_into(list, extra);
            let added = list.len() - before;
            if key == "deny" {
                tally.deny_rules = added;
            } else {
                tally.ask_rules = added;
            }
        }
    }
    if let Some(env) = overlay.get("env") {
        let ours = out
            .entry("env")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()?;
        for (k, v) in env.as_object()? {
            if is_refused_workspace_env_key(k) {
                tally.refused_env_keys.push(k.clone());
            } else if !ours.contains_key(k) {
                ours.insert(k.clone(), v.clone());
                tally.env_keys.push(k.clone());
            }
        }
    }
    Some((serde_json::to_string_pretty(&root).ok()?, tally))
}

/// The result of [`merge_workspace_project_settings`]: the carrier to write,
/// the status it earns, and what the merge added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMerge {
    /// The carrier JSON — merged, or the input unchanged when nothing was.
    pub carrier: String,
    /// What this carrier did with the workspace settings.
    pub status: WorkspaceSettings,
    /// Names (never values) of the `env` keys added.
    pub env_keys: Vec<String>,
    /// `permissions.deny` rules added.
    pub deny_rules: usize,
    /// `permissions.ask` rules added.
    pub ask_rules: usize,
    /// Events that received workspace hook blocks.
    pub hook_events: Vec<String>,
    /// One line per hook entry added ([`describe_hook_entry`]).
    pub hook_entries: Vec<String>,
    /// Workspace env keys refused ([`is_refused_workspace_env_key`]).
    pub refused_env_keys: Vec<String>,
}

/// Read `<root>/.claude/settings.json` then `<root>/.claude/settings.local.json`
/// and merge their ALLOWLISTED keys ([`workspace_allowlisted`]) into the
/// carrier JSON `carrier` — THE function the production materialize path runs
/// ([`materialize_carrier_from_template`]). See [`apply_workspace_overlay`] for
/// the merge rules. Never fails: an absent root or source, or a malformed one,
/// returns `carrier` unchanged with a `NonePresent` / `Unknown` status, and a
/// merge that cannot be applied returns it unchanged with
/// `UNKNOWN(merge_failed)` (fail-open for the session, loud for reporting).
pub fn merge_workspace_project_settings(root: Option<&Path>, carrier: &str) -> WorkspaceMerge {
    let source = read_workspace_project_settings(root);
    let unmerged = |status: WorkspaceSettings| WorkspaceMerge {
        carrier: carrier.to_string(),
        status,
        env_keys: Vec::new(),
        deny_rules: 0,
        ask_rules: 0,
        hook_events: Vec::new(),
        hook_entries: Vec::new(),
        refused_env_keys: Vec::new(),
    };
    match (source.status, source.overlay) {
        (
            status @ (WorkspaceSettings::Merged { .. } | WorkspaceSettings::Partial { .. }),
            Some(overlay),
        ) => match apply_workspace_overlay(carrier, &overlay) {
            Some((merged, tally)) => WorkspaceMerge {
                carrier: merged,
                status,
                env_keys: tally.env_keys,
                deny_rules: tally.deny_rules,
                ask_rules: tally.ask_rules,
                hook_events: tally.hook_events,
                hook_entries: tally.hook_entries,
                refused_env_keys: tally.refused_env_keys,
            },
            None => unmerged(WorkspaceSettings::Unknown("merge_failed".to_string())),
        },
        (WorkspaceSettings::Merged { .. } | WorkspaceSettings::Partial { .. }, None) => {
            unmerged(WorkspaceSettings::Unknown("merge_failed".to_string()))
        }
        (status, _) => unmerged(status),
    }
}

/// The UNKNOWN reason each plain-named (UNKNOWN-class) carrier path was last
/// written under. Only the REASON text is looked up here: the merged /
/// none-present / unknown CLASS is in the carrier's name
/// ([`workspace_settings_from_name`]), so concurrent spawns cannot read each
/// other's class — at worst each other's UNKNOWN reason.
static CARRIER_UNKNOWN_REASON: once_cell::sync::Lazy<
    std::sync::Mutex<std::collections::HashMap<PathBuf, String>>,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

pub(super) fn record_carrier_workspace_settings(path: &Path, status: &WorkspaceSettings) {
    let reason = match status {
        WorkspaceSettings::Unknown(reason) | WorkspaceSettings::Partial { reason, .. } => reason,
        WorkspaceSettings::Merged { .. } | WorkspaceSettings::NonePresent => return,
    };
    if let Ok(mut map) = CARRIER_UNKNOWN_REASON.lock() {
        map.insert(path.to_path_buf(), reason.clone());
    }
}

/// The status a CURRENT carrier's name encodes ([`settings_file_name_for`]):
/// `-ws<digest12>` ⇒ merged, `-wsnone` ⇒ none-present, `-wsp<digest12>` ⇒
/// partial, plain ⇒ UNKNOWN — the latter two with the reason this process
/// recorded for that path.
pub(super) fn workspace_settings_from_name(path: &Path) -> WorkspaceSettings {
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".json"))
        .unwrap_or_default();
    let recorded = |fallback: &str| {
        CARRIER_UNKNOWN_REASON
            .lock()
            .ok()
            .and_then(|m| m.get(path).cloned())
            .unwrap_or_else(|| fallback.to_string())
    };
    match stem.rsplit_once("-ws") {
        Some((_, NONE_PRESENT_NAME_TOKEN)) => WorkspaceSettings::NonePresent,
        Some((_, digest)) if is_name_digest(digest) => WorkspaceSettings::Merged {
            digest: digest.to_string(),
        },
        Some((_, token)) => match token
            .strip_prefix(PARTIAL_NAME_PREFIX)
            .filter(|d| is_name_digest(d))
        {
            Some(digest) => WorkspaceSettings::Partial {
                digest: digest.to_string(),
                reason: recorded("partial_reason_unrecorded"),
            },
            None => WorkspaceSettings::Unknown(recorded("unmerged_reason_unrecorded")),
        },
        _ => WorkspaceSettings::Unknown(recorded("unmerged_reason_unrecorded")),
    }
}

/// A carrier [`materialize_carrier`] built, WITH the status it was built under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedCarrier {
    /// The `--settings` file.
    pub path: PathBuf,
    /// What it did with the workspace root's project settings.
    pub workspace: WorkspaceSettings,
}

/// [`materialize`] returning the [`MaterializedCarrier`] — the identity
/// seam's form, so the spawn records the status the build produced rather
/// than one looked up by path.
pub fn materialize_carrier(
    base_dir: &Path,
    workspace_root: Option<&Path>,
) -> Option<MaterializedCarrier> {
    materialize_carrier_from_template(
        base_dir,
        StopHookRegistration::from_env(),
        LifecycleHooks::from_env(),
        workspace_root,
        HOOK_SETTINGS,
    )
}

/// One edit the spawn seam applies to the child env.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEnvEdit {
    /// `cmd.env(name, value)`.
    Set(&'static str, String),
    /// `cmd.env_remove(name)`.
    Remove(&'static str),
}

impl ChildEnvEdit {
    /// Apply this edit to a PTY child's env — `Set` sets, `Remove` removes
    /// (so a value inherited from the runner's own env does not survive).
    /// The identity seam applies the `QONTINUI_ROOT` edit through this.
    pub fn apply_to(self, cmd: &mut portable_pty::CommandBuilder) {
        match self {
            ChildEnvEdit::Set(name, value) => cmd.env(name, value),
            ChildEnvEdit::Remove(name) => cmd.env_remove(name),
        }
    }
}

/// PURE: the `QONTINUI_ROOT` edit for a spawn whose workspace root resolved
/// to `root`. Unresolved ⇒ REMOVE, never "leave it": a value inherited from
/// the runner's own environment (a runner started inside a runner session)
/// would otherwise name a root this spawn's carrier did not merge.
pub fn qontinui_root_env_edit(root: Option<&Path>) -> ChildEnvEdit {
    match root {
        Some(root) => ChildEnvEdit::Set(QONTINUI_ROOT_ENV, root.to_string_lossy().into_owned()),
        None => ChildEnvEdit::Remove(QONTINUI_ROOT_ENV),
    }
}

/// What a terminal spawned with `command` reports as `workspaceSettings`,
/// given the carrier its identity seam materialized (`seam`, with the status
/// that build returned). The carrier is chosen by the same three delivery
/// paths as [`permission_request_hook_for`].
///
/// - No carrier reaches the child ⇒ `UNKNOWN(no_carrier)`.
/// - The seam's own carrier ⇒ the status its build returned.
/// - An argv carrier (a direct exec, built by its caller) that is a current
///   carrier ⇒ the status its NAME encodes ([`workspace_settings_from_name`]).
/// - Any other file ⇒ `UNKNOWN(carrier_not_materialized_by_this_runner)`.
pub fn workspace_settings_for(
    command: Option<&[String]>,
    seam: Option<&MaterializedCarrier>,
) -> WorkspaceSettings {
    let argv = command.unwrap_or(&[]);
    let seam_path = seam.map(|s| s.path.clone());
    let carrier: Option<PathBuf> = match (argv_settings_path(argv), argv.first()) {
        (Some(path), _) => Some(PathBuf::from(path)),
        (None, Some(program)) if is_direct_claude_exec(program) => None,
        (None, None) => seam_path,
        (None, Some(program)) if is_shell_program(program) => seam_path,
        (None, Some(_)) => None,
    };
    let Some(carrier) = carrier else {
        return WorkspaceSettings::Unknown("no_carrier".to_string());
    };
    if let Some(seam) = seam.filter(|s| s.path == carrier) {
        return seam.workspace.clone();
    }
    if !is_current_carrier(&carrier) {
        return WorkspaceSettings::Unknown("carrier_not_materialized_by_this_runner".to_string());
    }
    workspace_settings_from_name(&carrier)
}
