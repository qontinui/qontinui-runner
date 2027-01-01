//! An error in plain words: which part of the runner logged it, and what it
//! met. The page shows both; a module without words shows its own name.

use super::kind::{Facts, Failure};
use super::ledger::Source;

/// Parts of the runner by module, without the crate. The longest that fits
/// counts.
const PARTS: &[(&str, &[&str])] = &[
    (
        "Sign-in and tokens",
        &[
            "agent_token",
            "auth",
            "commands::auth",
            "commands::web_integration",
            "coord_mcp",
            "mcp::agent_tokens",
            "mcp::device_jwt_refresher",
            "secure_storage",
        ],
    ),
    (
        "The connection to coord",
        &[
            "commands::coord_sync_settings",
            "coord_doctor",
            "coord_drain_state",
            "coord_findings",
            "coord_http",
            "coord_outside_observer",
            "coord_questions",
            "coord_ws",
            "fleet",
            "heartbeat",
            "mcp::fleet_policy_poller",
            "plan_workunit_adapter",
            "session::coord_sync",
        ],
    ),
    (
        "The connection to the web console",
        &["mcp::backend_relay", "mcp::ws_relay", "mcp::command_relay"],
    ),
    (
        "Terminal sessions",
        &[
            "claude_session",
            "commands::session",
            "commands::terminal",
            "mcp::sessions",
            "mcp::terminals",
            "session",
            "terminal",
            "unified_ai_session",
        ],
    ),
    (
        "The runner's window",
        &[
            "commands::window_manager",
            "mcp::ui_bridge",
            "renderer_watchdog",
            "ui_bridge_invoke_probe",
            "ui_error",
            "webview_recovery",
            "window",
        ],
    ),
    (
        "The runner's database",
        &[
            "commands::database",
            "database",
            "mcp::pg_guard",
            "mcp::query_tool",
            "tiered_info",
        ],
    ),
    (
        "Worktrees and disk space",
        &[
            "agent_worktree",
            "commands::worktrees",
            "mcp::agent_worktrees",
            "mcp::disk_reclaim",
            "worktree",
            "zombie_sweep",
        ],
    ),
    (
        "Automation",
        &[
            "commands::state_machine",
            "dom_capture",
            "execution_core",
            "executor",
            "macros",
            "mcp::state_machine",
            "playwright",
            "screen",
            "state_discovery",
            "state_explorer",
            "vga",
            "video_recorder",
        ],
    ),
    (
        "Workflows",
        &[
            "ai_workflows",
            "check_executor",
            "commands::dag_workflows",
            "mcp::unified_workflows",
            "orchestration_loop",
            "orchestrator",
            "reflection",
            "restate",
            "step_executor",
            "test_executor",
            "test_orchestrator",
            "unified_workflow_executor",
            "workflow",
            "workflow_generation",
        ],
    ),
    (
        "The scheduler",
        &[
            "commands::scheduler",
            "mcp::scheduler",
            "scheduler",
            "scheduler_service",
        ],
    ),
    ("Triggers", &["mcp::triggers", "trigger_system"]),
    (
        "AI programs",
        &[
            "agent_runtime",
            "ai_provider",
            "commands::ai_session",
            "mcp::ai_session",
            "model_gateway",
        ],
    ),
    (
        "Processes you manage",
        &["mcp::processes", "process_capture"],
    ),
    ("Updates", &["runner_upgrade", "updates"]),
    (
        "Backups",
        &["backup", "commands::backup", "mcp::backup_restore"],
    ),
    (
        "Settings",
        &["config_facade", "mcp::settings", "paths", "settings"],
    ),
    (
        "The Error Monitor",
        &["error_monitor", "mcp::error_monitor"],
    ),
    (
        "The runner's checks of itself",
        &[
            "health_monitor",
            "os_health",
            "wedge_diagnostics",
            "worker_supervisor",
        ],
    ),
    (
        "The runner's interface for other programs",
        &["mcp", "mcp_api"],
    ),
    ("The runner itself", &["crash", "main", "panic"]),
];

/// The part of the runner the module `target` belongs to.
pub fn part(target: &str) -> Option<&'static str> {
    let module = target
        .strip_prefix("qontinui_runner_lib::")
        .or_else(|| target.strip_prefix("qontinui_runner::"))
        .unwrap_or(target);
    let fits = |name: &str| {
        let rest = module.strip_prefix(name)?;
        (rest.is_empty() || rest.starts_with("::")).then_some(name.len())
    };
    PARTS
        .iter()
        .flat_map(|(words, names)| names.iter().map(move |name| (*words, *name)))
        .filter_map(|(words, name)| Some((fits(name)?, words)))
        .max_by_key(|(length, _)| *length)
        .map(|(_, words)| words)
}

/// What the runner met; `None`: nothing typed is known about it.
pub fn met(facts: &Facts, source: Source) -> Option<&'static str> {
    if source == Source::Crash {
        return Some("the runner crashed");
    }
    match facts.http {
        Some(401 | 403) => return Some("the server refused the sign-in"),
        Some(404) => return Some("a server did not know what was asked for"),
        Some(429) => return Some("a server asked to wait"),
        Some(500..=599) => return Some("a server answered with an error"),
        Some(400..=499) => return Some("a server refused the request"),
        _ => {}
    }
    let failure = facts.failures.iter().find_map(|failure| match failure {
        Failure::AllocationFailed => Some("the memory ran out"),
        Failure::Certificate => Some("a server's certificate was not accepted"),
        Failure::ConnectionRefused
        | Failure::ConnectionReset
        | Failure::NameNotResolved
        | Failure::RequestNotSent
        | Failure::TimedOut
        | Failure::Unreachable => Some("a server did not answer"),
        Failure::NoSpaceLeft => Some("there was no space left"),
        Failure::NoSuchFile => Some("a file was missing"),
        Failure::PermissionDenied => Some("access was denied"),
        Failure::ChannelClosed | Failure::MissingField => None,
    });
    if failure.is_some() {
        return failure;
    }
    if facts.sqlstate.is_some() {
        return Some("the database refused a query");
    }
    if facts.exit.is_some_and(|code| code != 0) {
        return Some("a program the runner started failed");
    }
    None
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use qontinui_types::runner_error_triage::{OutcomeKind, ReasonCode, SessionState, WaitsFor};
    use serde_json::{json, to_value};

    use super::*;
    use crate::runner_errors::capture::Trouble;
    use crate::runner_errors::kind::Os;
    use crate::runner_errors::ledger::State;
    use crate::runner_errors::sender::{Declined, Hold};

    /// Every word of a type; a variant left out does not compile.
    macro_rules! words {
        ($type:ident: $($variant:ident)*) => {{
            let _ = |word: $type| match word { $($type::$variant => ()),* };
            vec![$(to_value($type::$variant).unwrap()),*]
        }};
    }

    /// The page has a sentence for every word it can be served. Its test reads
    /// this list.
    #[test]
    fn the_page_knows_every_word() {
        let _ = |word: Declined| match word {
            Declined::Held(_)
            | Declined::LimitUntil(_)
            | Declined::Refused(_)
            | Declined::Failed(_)
            | Declined::NotInTheList
            | Declined::AlreadyOpen
            | Declined::Answered
            | Declined::NothingToSend => (),
        };
        let _ = |word: Trouble| match word {
            Trouble::OtherProcess | Trouble::Failed(_) => (),
        };
        let now = chrono::DateTime::UNIX_EPOCH;
        let said = json!({
            "hold": words!(Hold: NotYetChecked NotPrimary OwnerUnknown NotOurs SignedOut
                TelemetryUnread TelemetryOff TelemetryOffThere StatusUnread NotDelivered NoList),
            "trouble": [Trouble::OtherProcess, Trouble::Failed("why".into())],
            "state": words!(State: Counting Waiting Refused Reported FixedLater Answered OwnCheck
                Relayed),
            "outcome": words!(OutcomeKind: FixProposed Dossier Owned Noted Unknown),
            "reason": words!(ReasonCode: OwnerUnknown SwitchedOff SwitchUnreadable PlaybookMissing
                ReportsUnreadable NothingOpen ReportsStillArriving SessionWaiting SessionRunning
                GaveUp Pause NoComputer StoreError Unknown),
            "waits_for": words!(WaitsFor: Computer Turn Focus Refused Unknown),
            "session": words!(SessionState: Waiting Running Unknown),
            "declined": [
                Declined::NotInTheList,
                Declined::Held(Hold::TelemetryOff),
                Declined::AlreadyOpen,
                Declined::Answered,
                Declined::NothingToSend,
                Declined::LimitUntil(now),
                Declined::Refused("why".into()),
                Declined::Failed("why".into()),
            ],
        });
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../src/components/settings/runner-errors.words.json");
        if std::env::var_os("UPDATE_RUNNER_ERROR_WORDS").is_some() {
            let text = serde_json::to_string_pretty(&said).unwrap() + "\n";
            std::fs::write(&path, text).unwrap();
        }
        let listed = std::fs::read(&path).unwrap_or_default();
        let listed: serde_json::Value = serde_json::from_slice(&listed).unwrap_or_default();
        assert_eq!(
            listed, said,
            "run this test with UPDATE_RUNNER_ERROR_WORDS=1"
        );
    }

    #[test]
    fn every_measured_error_has_a_part_in_words() {
        let rows = include_str!("testdata/census.tsv").lines().skip(1);
        let targets: Vec<&str> = rows.filter_map(|row| row.split('\t').nth(4)).collect();
        assert!(targets.len() > 60, "{}", targets.len());
        for target in targets {
            assert!(part(target).is_some(), "{target}");
        }
    }

    #[test]
    fn the_longest_module_that_fits_gives_the_words() {
        let words = |target| part(target).unwrap();
        assert_eq!(
            words("qontinui_runner::commands::auth"),
            "Sign-in and tokens"
        );
        assert_eq!(
            words("qontinui_runner::mcp::query_tool"),
            "The runner's database"
        );
        assert_eq!(
            words("qontinui_runner::mcp::skills"),
            "The runner's interface for other programs"
        );
        assert_eq!(words("window"), "The runner's window");
        // `auth` is no beginning of `authority`
        assert_eq!(part("qontinui_runner::authority"), None);
    }

    #[test]
    fn what_was_met_is_said_from_the_facts_alone() {
        let met = |text| met(&Facts::read(text, Os::Linux), Source::Log);
        for (text, words) in [
            ("could not post: HTTP 401", "the server refused the sign-in"),
            (
                "could not post: HTTP 503",
                "a server answered with an error",
            ),
            ("could not post: timed out", "a server did not answer"),
            ("write failed: No space left", "there was no space left"),
            ("open failed: Permission denied", "access was denied"),
        ] {
            assert_eq!(met(text), Some(words), "{text}");
        }
        assert_eq!(met("it broke"), None);
        let crash = super::met(&Facts::default(), Source::Crash);
        assert_eq!(crash, Some("the runner crashed"));
    }
}
