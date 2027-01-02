//! The per-child account pin of a gate continuation.
//!
//! Coord places a continuation on a (device, account) pair and names the
//! account on the pushed frame: `account` is the label this device reports for
//! it, `account_hash` the identity coord booked. This module turns the pair
//! into the [`AccountChoice`] both spawn arms run the child under, or into a
//! typed refusal that coord re-places on. A pin that cannot be honoured is
//! never replaced by the runner's own pick: coord booked that account's budget,
//! and a child under another one spends a budget nobody reserved.

use crate::ai_provider::{AccountChoice, AccountSelectError, ResolvedAccount};

/// Advertised in the heartbeat's capability vector by a build in which BOTH
/// continuation arms, terminal and headless, launch the child under the pinned
/// account. Coord puts `account` on a frame only for a device advertising it.
///
/// The spelling is frozen: coord matches it exactly.
pub(crate) const FRAME_ACCOUNT_PIN_CAPABILITY: &str = "frame:account-pin";

/// The frame capabilities this build honours.
/// `tests::frame_account_pin_advertised_only_with_per_child_dir` ties the token
/// to the two arms: take the pin out of either and it goes red until the token
/// goes too.
///
/// Not advertised while a model gateway is declared: every session then runs
/// under the gateway's config dir and no subscription account is used, so no
/// pin can be honoured.
pub(crate) fn frame_capabilities() -> Vec<String> {
    frame_capabilities_given(crate::model_gateway::gateway_declared())
}

fn frame_capabilities_given(gateway_declared: bool) -> Vec<String> {
    if gateway_declared {
        return Vec::new();
    }
    vec![FRAME_ACCOUNT_PIN_CAPABILITY.to_string()]
}

/// Why a pin was refused. [`Self::as_str`] is wire vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinRefusalReason {
    /// This device's roster has no such account.
    NotInRoster,
    /// The account is in the roster but could not be shown to be logged in, or
    /// a declared model gateway has switched subscription accounts off.
    NoCredentials,
    /// The account's config dir holds another identity than the one coord
    /// booked, or one that could not be read: unknown is not a match.
    HashMismatch,
}

impl PinRefusalReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NotInRoster => "not_in_roster",
            Self::NoCredentials => "no_credentials",
            Self::HashMismatch => "hash_mismatch",
        }
    }
}

/// A pin this device cannot honour. `why` is for the runner's own log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PinRefusal {
    pub(crate) reason: PinRefusalReason,
    pub(crate) why: String,
}

impl PinRefusal {
    /// The `spawn_failed` detail. Coord classifies on the
    /// `account_pin_refused:` prefix and re-places the continuation elsewhere.
    pub(crate) fn detail(&self) -> String {
        format!("account_pin_refused: {}", self.reason.as_str())
    }
}

/// Resolve a frame's pin over injected lookups. `Ok(None)` is a frame that
/// names no account.
///
/// `hash_of` answers a config dir's identity hash, `None` when unreadable. A
/// frame with no `account_hash` is honoured on its label alone.
pub(crate) fn resolve_pin_with(
    account: Option<&str>,
    account_hash: Option<&str>,
    resolve: impl FnOnce(&str) -> Result<ResolvedAccount, AccountSelectError>,
    hash_of: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<ResolvedAccount>, PinRefusal> {
    let booked = account_hash.map(str::trim).filter(|h| !h.is_empty());
    let mut reason = PinRefusalReason::NotInRoster;
    let resolved = crate::agent_runtime::resolve_spawn_account_with(account, |requested| {
        resolve(requested).inspect_err(|e| {
            reason = match e {
                AccountSelectError::NotInRoster { .. } => PinRefusalReason::NotInRoster,
                AccountSelectError::NotLoggedIn { .. } => PinRefusalReason::NoCredentials,
            };
        })
    });
    let resolved = match resolved {
        Ok(resolved) => resolved,
        Err(e) => {
            return Err(PinRefusal {
                reason,
                why: format!("{e:#}"),
            })
        }
    };
    let Some(resolved) = resolved else {
        // A hash with no account is a pin whose account cannot be named, not
        // the absence of one.
        return match booked {
            None => Ok(None),
            Some(_) => Err(PinRefusal {
                reason: PinRefusalReason::NotInRoster,
                why: "the frame carries an account_hash but names no account".to_string(),
            }),
        };
    };
    if booked.is_none() {
        tracing::warn!(
            account = %resolved.account_name,
            "the frame pins an account without its account_hash: launching on the label alone"
        );
    }
    if let Some(booked) = booked {
        match hash_of(&resolved.config_dir) {
            Some(actual) if actual.eq_ignore_ascii_case(booked) => {}
            Some(_) => {
                return Err(PinRefusal {
                    reason: PinRefusalReason::HashMismatch,
                    why: format!(
                        "account '{}' is logged in as another identity than the one booked",
                        resolved.account_name
                    ),
                })
            }
            None => {
                return Err(PinRefusal {
                    reason: PinRefusalReason::HashMismatch,
                    why: format!(
                        "the identity account '{}' is logged in as could not be read",
                        resolved.account_name
                    ),
                })
            }
        }
    }
    Ok(Some(resolved))
}

/// A gateway can be declared between the heartbeat that advertised the pin and
/// the frame that carries one. The child would then run under the gateway's
/// config dir whatever the pin says, so the pin is refused.
fn refuse_under_gateway(gateway_declared: bool) -> Result<(), PinRefusal> {
    if !gateway_declared {
        return Ok(());
    }
    Err(PinRefusal {
        reason: PinRefusalReason::NoCredentials,
        why: "a model gateway is declared, or its state is unreadable, so no subscription account is used here".to_string(),
    })
}

/// [`resolve_pin_with`] against this device's live roster, credentials and
/// identities, on the blocking pool (it reads settings and credential files,
/// and may refresh a token).
pub(crate) async fn resolve_frame_pin(
    account: Option<&str>,
    account_hash: Option<&str>,
) -> Result<Option<AccountChoice>, PinRefusal> {
    if account.is_none() && account_hash.is_none() {
        return Ok(None);
    }
    let (account, account_hash) = (
        account.map(str::to_string),
        account_hash.map(str::to_string),
    );
    let resolved = qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked(move || {
        refuse_under_gateway(crate::model_gateway::gateway_declared())?;
        resolve_pin_with(
            account.as_deref(),
            account_hash.as_deref(),
            crate::ai_provider::resolve_requested_account,
            |dir| crate::commands::ai_settings::account_hash_for(dir, dirs::home_dir().as_deref()),
        )
    })
    .await
    .unwrap_or_else(|e| {
        Err(PinRefusal {
            reason: PinRefusalReason::NoCredentials,
            why: format!("the account lookup did not complete: {e}"),
        })
    })?;
    Ok(resolved.map(|acct| {
        tracing::info!(
            "gate continuation frame pins Claude account '{}' (a child that takes an account runs \
             under it, not under account_selection_mode's pick)",
            acct.account_name
        );
        if let Some(secs) = acct.cooldown_remaining_secs {
            tracing::warn!(
                "pinned account '{}' is rate-limited here for another {secs}s; spawning anyway \
                 per the explicit pin",
                acct.account_name
            );
        }
        AccountChoice::Pinned(acct.config_dir)
    }))
}

/// Parse a pin key without ever failing the whole continuation frame. A value
/// that is not a string is carried as its JSON text, which names no roster
/// account and matches no hash, so an unreadable pin is refused rather than
/// read as "no pin".
pub(crate) fn deserialize_pin_key<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize;
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s),
        other => Some(other.to_string()),
    })
}

#[cfg(test)]
#[path = "account_pin_tests.rs"]
mod tests;
