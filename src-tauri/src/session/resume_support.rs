//! Whether the runner can bring a recorded provider's conversation back by
//! relaunching it — the ONE predicate the resume door
//! ([`super::resume_door`]) and the recovery executor
//! ([`super::failure_recovery`]) share, so the two never disagree about which
//! records they may respawn.
//!
//! Both relaunch through
//! [`crate::terminal::account_migration::spawn_resumed_pane`], which execs the
//! Claude Code binary with Claude Code's resume flags. A record of any other
//! CLI is refused here, by name, rather than relaunched as
//! `claude --resume <another CLI's id>`.

use std::fmt;

use qontinui_runner_lib::cli_profile;
use qontinui_types::cli_session::{CliProfile, RestoreTier};

/// Why a record's provider cannot be resumed by relaunch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ResumeRefusal {
    /// The runner has no profile for the recorded provider (blank included).
    UnknownProvider(String),
    /// The provider's profile does not promise the conversation back by id
    /// ([`cli_profile::restore_tier`] below `Full`).
    NotFullTier(String),
    /// The conversation could come back, but `spawn_resumed_pane` cannot
    /// launch this CLI.
    NotLaunchable(String),
}

impl ResumeRefusal {
    /// The resume door's machine-readable skip reason.
    pub(crate) fn code(&self) -> String {
        match self {
            Self::UnknownProvider(p) => format!("provider_unknown({p})"),
            Self::NotFullTier(p) => format!("provider_not_resumable({p})"),
            Self::NotLaunchable(p) => format!("provider_not_launchable({p})"),
        }
    }
}

impl fmt::Display for ResumeRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownProvider(p) => {
                write!(f, "the runner has no CLI profile for provider {p:?}")
            }
            Self::NotFullTier(p) => write!(
                f,
                "the {p} CLI profile does not promise the conversation back by id"
            ),
            Self::NotLaunchable(p) => write!(
                f,
                "in-place resume launches the Claude CLI and cannot resume a {p} session"
            ),
        }
    }
}

/// Can `spawn_resumed_pane` bring back a conversation recorded under
/// `provider`?
pub(crate) fn provider_resumable(provider: &str) -> Result<(), ResumeRefusal> {
    let profile = cli_profile::profile_for(provider)
        .ok_or_else(|| ResumeRefusal::UnknownProvider(provider.to_string()))?;
    profile_resumable(profile)
}

fn profile_resumable(profile: &CliProfile) -> Result<(), ResumeRefusal> {
    if cli_profile::restore_tier(profile) != RestoreTier::Full {
        return Err(ResumeRefusal::NotFullTier(profile.id.clone()));
    }
    // Claude Code by name, not a manifest fact: `spawn_resumed_pane` execs the
    // resolved Claude Code binary, so no profile field can make it launch
    // another CLI.
    if profile.id != cli_profile::claude::ID {
        return Err(ResumeRefusal::NotLaunchable(profile.id.clone()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_tier_cli_the_spawn_path_launches_is_resumable() {
        assert_eq!(provider_resumable("claude"), Ok(()));
        for unknown in ["gemini", "unknown", "", "Claude"] {
            assert_eq!(
                provider_resumable(unknown),
                Err(ResumeRefusal::UnknownProvider(unknown.to_string()))
            );
        }
        assert_eq!(
            provider_resumable("codex"),
            Err(ResumeRefusal::NotFullTier("codex".to_string()))
        );
        // A Codex whose profile one day promises the conversation back is
        // still not launchable through the Claude-only spawn path.
        let mut full_codex = cli_profile::codex::PROFILE.clone();
        full_codex.restore_tier = RestoreTier::Full;
        assert_eq!(
            profile_resumable(&full_codex),
            Err(ResumeRefusal::NotLaunchable("codex".to_string()))
        );
        // …and a Claude profile without the promise is refused by its tier.
        let mut terminal_only = cli_profile::claude::PROFILE.clone();
        terminal_only.restore_tier = RestoreTier::TerminalOnly;
        assert_eq!(
            profile_resumable(&terminal_only),
            Err(ResumeRefusal::NotFullTier("claude".to_string()))
        );
    }

    #[test]
    fn each_refusal_has_its_own_code_and_names_the_provider() {
        let p = || "codex".to_string();
        let refusals = [
            ResumeRefusal::UnknownProvider(p()),
            ResumeRefusal::NotFullTier(p()),
            ResumeRefusal::NotLaunchable(p()),
        ];
        let codes: std::collections::HashSet<String> = refusals.iter().map(|r| r.code()).collect();
        assert_eq!(codes.len(), refusals.len());
        for r in &refusals {
            assert!(r.code().contains("codex") && r.to_string().contains("codex"));
        }
    }
}
