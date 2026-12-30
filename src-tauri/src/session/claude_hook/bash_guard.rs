//! The `PreToolUse` `Bash` guard half of the carrier: a command Claude Code's
//! built-in command-safety check would stop on is denied with a reason that
//! says how to rewrite it, so the agent rewrites instead of an operator (or the
//! `PermissionRequest` hook) approving it unread. Plan
//! `2026-10-03-runner-sessions-stop-on-builtin-command-safety-prompts`.
//!
//! What the guard matches, what was probed and its fail-open contract are in
//! the script's own header.

use std::path::Path;

/// Whether the delivered carrier registers the `PreToolUse` `Bash` guard
/// ([`BASH_GUARD_HOOK_SCRIPT`]). Independent of `StopHookRegistration` and
/// `LifecycleHooks`: each owns its own filename component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BashGuard {
    /// Register it (the dial's default, and every level but an explicit `off`).
    Registered,
    /// Omit it: Claude Code never starts `bash` for it.
    Omitted,
}

impl BashGuard {
    /// PURE: the variant for "is the guard active?".
    pub fn from_active(active: bool) -> Self {
        if active {
            BashGuard::Registered
        } else {
            BashGuard::Omitted
        }
    }

    /// Live read of the tenant's `command_safety_rewrite` dial as the poller
    /// last cached it. Read at SPAWN, so a flip reaches terminals and sessions
    /// started after it, never an open one.
    pub fn from_dial() -> Self {
        Self::from_active(
            crate::mcp::fleet_policy_poller::command_safety::current()
                .level
                .guard_active(),
        )
    }

    /// The carrier FILENAME component. The dial is per tenant and per process
    /// while the carrier dir is machine-global, so the two contents must never
    /// share a name (see `HOOK_SETTINGS_NAME_NOSTOP`).
    pub(super) fn file_suffix(self) -> &'static str {
        match self {
            BashGuard::Registered => BASH_GUARD_NAME_SUFFIX,
            BashGuard::Omitted => "",
        }
    }

    /// Stable wire string, for diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            BashGuard::Registered => "registered",
            BashGuard::Omitted => "omitted",
        }
    }
}

/// [`BashGuard::Registered`]'s carrier-name component.
pub(super) const BASH_GUARD_NAME_SUFFIX: &str = "-bg";

/// PreToolUse `Bash` guard script (bundled) — the command-safety rewrite
/// guard. Its rule, what was probed, and its fail-open contract are in the
/// script's own header. Always materialized; REGISTERED only under
/// [`BashGuard::Registered`], by [`merge_bash_guard`].
pub(super) const BASH_GUARD_HOOK_SCRIPT: &str =
    include_str!("../../../resources/session-restore/claude_bash_guard_hook.sh");
/// File name of the materialized PreToolUse `Bash` guard script.
pub(super) const BASH_GUARD_HOOK_SCRIPT_NAME: &str = "claude_bash_guard_hook.sh";

/// PURE: the carrier `build_settings` produced (`built`), plus the
/// `PreToolUse` `Bash` guard when `guard` registers it.
///
/// `Omitted` returns `built` UNCHANGED, byte for byte — the property that lets
/// a guardless carrier keep the name older `-lc` builds use (module docs).
/// `Registered` appends the guard as its OWN matcher block, so a `PreToolUse`
/// block from another source is kept beside it.
///
/// The hook-level `if` is a permission-rule pattern Claude Code evaluates
/// itself (probed on 2.1.288 and 2.1.358): no `bash` is started for a command
/// with no `rm` in it. `None` only when `built` is not the shape
/// `build_settings` emits.
pub(super) fn merge_bash_guard(built: &str, script: &Path, guard: BashGuard) -> Option<String> {
    if guard == BashGuard::Omitted {
        return Some(built.to_string());
    }
    let block = serde_json::json!({
        "matcher": "Bash",
        "hooks": [{
            "type": "command",
            "if": "Bash(*rm *)",
            "command": format!("bash {}", shell_quote(script)),
            // Seconds: bounds what a slow match can cost one tool call.
            "timeout": 10,
        }],
    });
    let mut root: serde_json::Value = serde_json::from_str(built).ok()?;
    root.get_mut("hooks")?
        .as_object_mut()?
        .entry("PreToolUse")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()?
        .push(block);
    serde_json::to_string_pretty(&root).ok()
}

/// `path` as one single-quoted shell word. Claude Code runs a hook `command`
/// through a shell, and an unescaped `'` in the home directory would make that
/// a syntax error, which exits 2 and so BLOCKS every matching command.
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests;
