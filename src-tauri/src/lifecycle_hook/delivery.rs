//! Are the hooks reaching the runner, and if not, why (plan Phase 4)?

use serde::Serialize;

/// A submitted prompt followed by this much silence, in a terminal whose hooks
/// were never heard, proves they are not arriving.
pub const ABSENT_AFTER_SUBMIT_MS: u64 = 10_000;

/// CLI versions a probe recorded fixtures for
/// (`tests/fixtures/claude-events/<version>/`), pinned to that directory by
/// `runner-repo-tests/tests/claude_event_fixtures.rs`.
pub const PROBED_CLI_VERSIONS: &[&str] = &["2.1.285", "2.1.358"];

/// What the `--settings` carrier this runner writes holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Carrier {
    #[default]
    Unread,
    /// On disk with the http hooks.
    WithHooks,
    /// Written without them: no route served, or no port resolved.
    WithoutHooks,
    /// Not on disk.
    Missing,
}

/// Everything [`hook_delivery`] weighs. Times share one clock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeliveryEvidence {
    pub carrier: Carrier,
    /// The identity shim's beacon: did it append `--settings`?
    pub shim_delivered: Option<bool>,
    pub last_event_ms: Option<u64>,
    /// The first prompt a runner producer submitted into the pane since the
    /// last event, or since the pane's present `claude` started.
    pub unanswered_submit_ms: Option<u64>,
    /// The setting that disables hooks for this pane, and where.
    pub shadowed_by: Option<String>,
}

/// Whether hook events reach the runner for one terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum HookDelivery {
    /// An event from this terminal's own CLI arrived. Always wins.
    Observed {
        last_event_ms: u64,
    },
    /// The hooks were handed over; none has fired yet.
    Installed,
    /// A settings file disables them.
    Shadowed {
        by: String,
    },
    Absent {
        reason: String,
    },
    Unknown,
}

/// `cli`'s version when no fixture covers it: an annotation beside the
/// delivery, never a downgrade of it.
pub fn unprobed_cli_version(cli: Option<&str>) -> Option<String> {
    let bare = cli?.split_whitespace().next()?.trim_start_matches('v');
    (!bare.is_empty() && !PROBED_CLI_VERSIONS.contains(&bare)).then(|| bare.to_string())
}

/// Decide from the evidence, strongest first: an arrived event, a setting that
/// disables hooks, a carrier without them, a submit met by silence, then the
/// hand-over.
pub fn hook_delivery(e: &DeliveryEvidence, now_ms: u64) -> HookDelivery {
    let absent = |reason: &str| HookDelivery::Absent {
        reason: reason.to_string(),
    };
    if let Some(last_event_ms) = e.last_event_ms {
        return HookDelivery::Observed { last_event_ms };
    }
    if let Some(by) = &e.shadowed_by {
        return HookDelivery::Shadowed { by: by.clone() };
    }
    match e.carrier {
        Carrier::WithoutHooks => return absent("route_not_served"),
        Carrier::Missing => return absent("carrier_missing"),
        Carrier::Unread | Carrier::WithHooks => {}
    }
    let silent = e
        .unanswered_submit_ms
        .is_some_and(|at| now_ms.saturating_sub(at) >= ABSENT_AFTER_SUBMIT_MS);
    if silent {
        return absent("observed_silent");
    }
    match (e.carrier, e.shim_delivered) {
        (_, Some(false)) => absent("settings_not_passed"),
        (Carrier::WithHooks, Some(true)) => HookDelivery::Installed,
        _ => HookDelivery::Unknown,
    }
}
