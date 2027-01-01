//! Claude Code's own slash commands that act on the session and start no work.
//!
//! The run ledger records a session's first command as the kind of work it does.
//! `/clear` or `/model` says nothing about that, so the search goes on past these.
//!
//! Source: the command table at <https://code.claude.com/docs/en/commands>, read
//! 2027-01-01, when the current CLI was 2.1.358. Left out on purpose, because they
//! hand the model work of their own: everything the table marks as a skill or a
//! workflow, and `/autofix-pr`, `/background`, `/big-bets`, `/fork`, `/goal`,
//! `/init`, `/insights`, `/plan`, `/plugin-authoring`, `/pr-comments`, `/project`,
//! `/review`, `/schedule` (also `/routines`), `/security-review`, `/statusline`, `/subtask`, `/team-onboarding`,
//! `/ultraplan` and `/ultrareview`. A command that is missing here counts as the
//! session's first command.

/// Sorted, aliases included, without the leading `/`.
const BUILTIN_COMMANDS: &[&str] = &[
    "access",
    "add-dir",
    "advisor",
    "agents",
    "allowed-tools",
    "android",
    "app",
    "artifacts",
    "auto-mode-setup",
    "autocompact",
    "bashes",
    "branch",
    "btw",
    "buddy",
    "bug",
    "cd",
    "changelog",
    "checkpoint",
    "chrome",
    "clear",
    "color",
    "compact",
    "config",
    "context",
    "continue",
    "copy",
    "cost",
    "design-login",
    "desktop",
    "diff",
    "effort",
    "exit",
    "export",
    "extra-usage",
    "fast",
    "feedback",
    "focus",
    "heapdump",
    "help",
    "hooks",
    "ide",
    "import",
    "install-github-app",
    "install-slack-app",
    "ios",
    "keybindings",
    "list-agents",
    "login",
    "logout",
    "mcp",
    "memory",
    "mobile",
    "model",
    "new",
    "notifications",
    "output-style",
    "passes",
    "peers",
    "permissions",
    "plugin",
    "powerup",
    "privacy-settings",
    "quit",
    "radio",
    "rate-limit-options",
    "rc",
    "recap",
    "release-notes",
    "reload-plugins",
    "reload-skills",
    "remote-control",
    "remote-env",
    "rename",
    "reset",
    "restart",
    "resume",
    "rewind",
    "sandbox",
    "scroll-speed",
    "settings",
    "setup-bedrock",
    "setup-vertex",
    "share",
    "skill-doctor",
    "skills",
    "stats",
    "status",
    "stickers",
    "stop",
    "tags",
    "tasks",
    "teleport",
    "terminal-setup",
    "theme",
    "tp",
    "tui",
    "undo",
    "update",
    "upgrade",
    "usage",
    "usage-credits",
    "vim",
    "voice",
    "web-setup",
    "workflows",
];

/// Whether `raw`, a command name as the transcript spells it (`/clear`), is one
/// of them.
pub(crate) fn is_builtin_command(raw: &str) -> bool {
    BUILTIN_COMMANDS
        .binary_search(&raw.strip_prefix('/').unwrap_or(raw))
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_command_builtins_are_sorted_and_hold_no_work() {
        assert!(BUILTIN_COMMANDS.is_sorted());
        assert!(is_builtin_command("/clear") && is_builtin_command("/new"));
        for work in [
            "/vet-imp",
            "/init",
            "/code-review",
            "/clearing",
            "/Clear",
            "",
        ] {
            assert!(!is_builtin_command(work), "{work}");
        }
    }
}
