//! Whether this computer closes finished tabs by itself: the setting (Settings →
//! General → Sessions), the two switches in the runner's environment that win
//! over it, and a pause (D8). It is read again on every pass, so a change needs
//! no restart.
//!
//! A request for one tab ([`super::on_request`]) does not ask here.

use std::sync::atomic::{AtomicBool, Ordering};

use session_lifecycle::closing::{OffBy, PausedBy, Switch};
use tracing::{info, warn};

use crate::settings::{self, FinishedSessionClose};

/// Exactly `0` in the environment the runner was started with switches closing
/// off, whatever the setting says. Absent, `1` or anything else leaves it to the
/// setting.
pub(crate) const KILL_ENV: &str = "QONTINUI_FINISHED_SESSION_CLOSE";

/// The setting under the raw value of [`KILL_ENV`], which can only switch closing
/// off: it never turns on what the operator switched off, and never makes
/// `shadow` into `on`.
pub(crate) fn effective_mode(
    setting: FinishedSessionClose,
    env: Option<&str>,
) -> FinishedSessionClose {
    if env.map(str::trim) == Some("0") {
        FinishedSessionClose::Off
    } else {
        setting
    }
}

/// Does [`KILL_ENV`] switch closing off here?
pub(crate) fn kill_switch_engaged() -> bool {
    effective_mode(
        FinishedSessionClose::On,
        std::env::var(KILL_ENV).ok().as_deref(),
    ) == FinishedSessionClose::Off
}

/// Whether this computer closes tabs by itself now. `paused`: what has stopped it
/// (D8).
pub(super) fn switch(paused: Option<PausedBy>) -> Switch {
    let by_the_machine = kill_switch_engaged() || !crate::session::wind_down_executor::enabled();
    let setting = settings::get_finished_session_close();
    log_when_unreadable(&setting);
    switch_from(by_the_machine, setting.ok(), paused)
}

/// `setting`: `None` when `settings.json` could not be read. Closing is off then,
/// because a damaged file cannot say that the operator had not switched it off.
fn switch_from(
    by_the_machine: bool,
    setting: Option<FinishedSessionClose>,
    paused: Option<PausedBy>,
) -> Switch {
    match setting {
        _ if by_the_machine => Switch::Off(OffBy::MachineSwitch),
        None => Switch::Off(OffBy::SettingsUnreadable),
        Some(FinishedSessionClose::Off) => Switch::Off(OffBy::Setting),
        Some(FinishedSessionClose::Shadow) => Switch::Shadow,
        Some(FinishedSessionClose::On) => paused.map_or(Switch::On, Switch::Paused),
    }
}

/// Once when `settings.json` becomes unreadable and once when it reads again, not
/// on every pass.
fn log_when_unreadable(setting: &Result<FinishedSessionClose, String>) {
    static UNREADABLE: AtomicBool = AtomicBool::new(false);
    if UNREADABLE.swap(setting.is_err(), Ordering::Relaxed) == setting.is_err() {
        return;
    }
    match setting {
        Err(why) => warn!(
            %why,
            "closing: settings.json cannot be read, so no finished tab closes by itself until it can"
        ),
        Ok(_) => info!("closing: settings.json can be read again"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_env_kill_switch_wins_over_the_setting_and_never_widens_it() {
        use FinishedSessionClose::*;
        for setting in [On, Shadow, Off] {
            assert_eq!(effective_mode(setting, Some("0")), Off, "{setting:?}");
            assert_eq!(effective_mode(setting, Some(" 0 ")), Off, "{setting:?}");
            for env in [None, Some("1"), Some(""), Some("yes")] {
                assert_eq!(effective_mode(setting, env), setting, "{setting:?} {env:?}");
            }
        }
    }

    #[test]
    fn closing_is_on_only_when_nothing_says_otherwise() {
        use FinishedSessionClose as Setting;
        let off = Switch::Off;
        let lost = Some(PausedBy::MemoryUnreadable);
        let stopped = Switch::Paused(PausedBy::MemoryUnreadable);
        for (by_the_machine, setting, paused, expected) in [
            (false, Some(Setting::On), None, Switch::On),
            (false, Some(Setting::On), lost, stopped),
            (false, Some(Setting::Shadow), lost, Switch::Shadow),
            (false, Some(Setting::Off), lost, off(OffBy::Setting)),
            (false, None, None, off(OffBy::SettingsUnreadable)),
            (true, Some(Setting::On), None, off(OffBy::MachineSwitch)),
        ] {
            assert_eq!(switch_from(by_the_machine, setting, paused), expected);
        }
    }
}
