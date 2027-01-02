//! What the person at the computer is told when the window freezes.
//!
//! `health_monitor` finds the freeze and calls this module from its own thread.
//! While the window thread is blocked, the OS notification is the only channel:
//! a dialog waits for that very thread, so it would open once the freeze is over
//! and say that the window does not answer. When it is over, the page shows
//! when it was and how long (`WindowTroubleNotices.tsx`).
//!
//! The notification is there to prevent one act: closing the frozen runner,
//! which ends the sessions in it. So that comes first, and the texts are short,
//! because a Windows notification has little room. It is sent for every freeze:
//! whoever faces a frozen window needs it then, however often it was frozen
//! before.

use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use tauri::{AppHandle, Emitter, Manager};
use tracing::warn;

use crate::terminal::TerminalManager;
use crate::webview_recovery::notify;

/// Tells the page about a freeze that is over, with a [`Froze`] in it.
const FROZE_EVENT: &str = "window-froze";

/// A page that starts to listen this long after a freeze may have missed that
/// event: the window can freeze while the page is still loading.
const LOADING: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Froze {
    /// When it began, in milliseconds since 1970.
    at_ms: i64,
    secs: u64,
    /// For whoever looks into it.
    details: String,
}

/// The freezes of one day so far.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Count {
    since: DateTime<Local>,
    freezes: u32,
    /// When the last of them began.
    last: DateTime<Local>,
}

static COUNT: Mutex<Option<Count>> = Mutex::new(None);

/// The last freeze that is over, and when that was.
static LAST: Mutex<Option<(Instant, Froze)>> = Mutex::new(None);

/// The open terminals that end with the runner.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Terminals {
    /// When its window is closed.
    closed: usize,
    /// When its process is ended: one in a PTY holder outlives that.
    killed: usize,
}

/// The window has not answered for `frozen_for`.
pub fn froze(app: &AppHandle, frozen_for: Duration) {
    let count = count(
        &mut COUNT.lock().unwrap_or_else(|e| e.into_inner()),
        Local::now() - frozen_for,
    );
    let (title, body) = froze_text(&runner(), count, terminals(app).map(|t| t.closed));
    notify(app, &title, &body);
}

/// It has not answered for minutes, and may never again.
pub fn still_frozen(app: &AppHandle, frozen_for: Duration) {
    let at = began(frozen_for);
    let (title, body) = still_frozen_text(&runner(), at, terminals(app).map(|t| t.killed));
    notify(app, &title, &body);
}

/// It answers again, after `frozen_for`.
pub fn over(app: &AppHandle, frozen_for: Duration) {
    let at = began(frozen_for);
    let secs = frozen_for.as_secs();
    let froze = Froze {
        at_ms: at.timestamp_millis(),
        secs,
        details: format!(
            "The window of {} (process {}) froze at {} for {secs} s. What the runner recorded \
             is in wedge-incidents.log and wedge-diagnostics.jsonl.* in {}",
            runner(),
            std::process::id(),
            at.to_rfc3339(),
            crate::paths::get_dev_logs_dir().display()
        ),
    };
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), froze.clone()));
    tell(app, froze);
}

/// A page has started to listen. One that knows the freeze ignores this.
pub fn tell_again(app: &AppHandle) {
    let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(froze) = missed(last, Instant::now()) {
        tell(app, froze);
    }
}

fn missed(last: Option<(Instant, Froze)>, now: Instant) -> Option<Froze> {
    last.filter(|(over, _)| now.duration_since(*over) < LOADING)
        .map(|(_, froze)| froze)
}

/// On a thread of its own, because `emit` can wait for the window thread, and
/// the caller is the monitor that watches it.
fn tell(app: &AppHandle, froze: Froze) {
    let app = app.clone();
    let telling = std::thread::Builder::new().spawn(move || {
        if let Err(error) = app.emit(FROZE_EVENT, froze) {
            warn!(%error, "could not tell the page about the freeze");
        }
    });
    if let Err(error) = telling {
        warn!(%error, "no thread to tell the page about the freeze");
    }
}

/// Count the freeze that began at `at`.
fn count(counting: &mut Option<Count>, at: DateTime<Local>) -> Count {
    let (since, before) = match *counting {
        Some(c) if c.since.date_naive() == at.date_naive() => (c.since, c.freezes),
        _ => (at, 0),
    };
    *counting.insert(Count {
        since,
        freezes: before + 1,
        last: at,
    })
}

/// When the freeze began, as [`froze`] said it: every text about one freeze
/// names the same minute.
fn began(frozen_for: Duration) -> DateTime<Local> {
    let counting = COUNT.lock().unwrap_or_else(|e| e.into_inner());
    counting.map_or_else(|| Local::now() - frozen_for, |c| c.last)
}

/// The program's name, and which one it is when it is not the main one.
pub(crate) fn runner() -> String {
    match qontinui_runner_lib::instance_env::instance_name() {
        Some(name) => format!("Qontinui Runner {name}"),
        None => "Qontinui Runner".to_string(),
    }
}

/// How many open terminals end with the runner. `None`: not known. The command
/// that froze the window may hold the lock this needs, so it is given a second,
/// and the machine may have no thread left to give.
fn terminals(app: &AppHandle) -> Option<Terminals> {
    let manager = app.try_state::<Arc<TerminalManager>>()?.inner().clone();
    let (answer, answered) = mpsc::channel();
    let counting = std::thread::Builder::new().spawn(move || {
        let count = manager.holder_states().map(|panes| {
            let open = panes.values().flatten();
            Terminals {
                closed: open.clone().count(),
                killed: open.filter(|pane| !pane.upgrade_safe).count(),
            }
        });
        let _ = answer.send(count.ok());
    });
    counting.ok()?;
    answered.recv_timeout(Duration::from_secs(1)).ok()?
}

/// Terminals are what can be counted here, not all that ends with the runner:
/// AI sessions, agents and builds do too. So no text says that nothing would.
///
/// What must be read comes first: Windows cuts off what does not fit, and the
/// name of a runner can be long. It costs the number of freezes at most.
fn froze_text(runner: &str, count: Count, terminals: Option<usize>) -> (String, String) {
    let mut title = format!(
        "Don't close {runner}: it froze at {}",
        count.last.format("%H:%M")
    );
    if count.freezes > 1 {
        let since = count.since.format("%H:%M");
        title += &format!(" ({} times since {since})", count.freezes);
    }
    let body = match terminals {
        None | Some(0) => "The window usually comes back by itself, so wait. Closing or ending \
                           the runner also ends whatever is running in it."
            .to_string(),
        Some(n) => {
            let (yours, them) = if n == 1 {
                ("Your terminal session is".to_string(), "it")
            } else {
                (format!("Your {n} terminal sessions are"), "them")
            };
            format!(
                "{yours} still running and the window usually comes back by itself, so wait. \
                 Closing or ending the runner ends {them}."
            )
        }
    };
    (title, format!("{body} If the window is back, ignore this."))
}

/// How to end a runner that cannot be closed.
const ENDING: &str = if cfg!(windows) {
    "Ending Qontinui Runner in Task Manager"
} else {
    "Ending the Qontinui Runner process"
};

fn still_frozen_text(
    runner: &str,
    at: DateTime<Local>,
    terminals: Option<usize>,
) -> (String, String) {
    let title = format!("{runner} still frozen since {}", at.format("%H:%M"));
    let lost = match terminals {
        None | Some(0) => "whatever is running in it".to_string(),
        Some(1) => "your terminal session".to_string(),
        Some(n) => format!("your {n} terminal sessions"),
    };
    let body = format!(
        "It may not come back. {ENDING} and starting it again ends \
         {lost}. Claude conversations can be resumed, other programs cannot."
    );
    (title, body)
}

/// Give this program a name in the notifications of Windows.
///
/// The notification plugin sends them as `com.qontinui.runner`, and as
/// PowerShell from a program in `target\debug` or `target\release`. Windows
/// shows nothing, and reports no error, for a sender it does not know. An
/// installed runner is known by its Start menu entry; one that is started from
/// another build directory has none.
#[cfg(windows)]
pub fn introduce_to_windows(identifier: &str) {
    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    let named = hkcu
        .create_subkey(format!("Software\\Classes\\AppUserModelId\\{identifier}"))
        .and_then(|(key, _)| key.set_value("DisplayName", &"Qontinui Runner"));
    if let Err(error) = named {
        warn!(%error, "Windows may not show the runner's notifications");
    }
}

#[cfg(not(windows))]
pub fn introduce_to_windows(_identifier: &str) {}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 12, day, hour, minute, 0)
            .unwrap()
    }

    fn froze(freezes: u32, terminals: Option<usize>) -> (String, String) {
        let count = Count {
            since: at(29, 13, 0),
            freezes,
            last: at(29, 14, 32),
        };
        froze_text("Qontinui Runner", count, terminals)
    }

    #[test]
    fn the_first_notice_says_wait_and_what_closing_costs() {
        let (title, body) = froze(1, Some(102));
        assert_eq!(title, "Don't close Qontinui Runner: it froze at 14:32");
        assert_eq!(
            body,
            "Your 102 terminal sessions are still running and the window usually comes back by \
             itself, so wait. Closing or ending the runner ends them. If the window is back, \
             ignore this."
        );
        assert_eq!(
            froze(1, Some(1)).1,
            "Your terminal session is still running and the window usually comes back by itself, \
             so wait. Closing or ending the runner ends it. If the window is back, ignore this."
        );
    }

    /// AI sessions, agents and builds end with the runner too, and nobody
    /// counted them.
    #[test]
    fn no_open_terminal_is_no_leave_to_close_the_runner() {
        for terminals in [None, Some(0)] {
            let (title, body) = froze(1, terminals);
            assert_eq!(title, "Don't close Qontinui Runner: it froze at 14:32");
            assert_eq!(
                body,
                "The window usually comes back by itself, so wait. Closing or ending the runner \
                 also ends whatever is running in it. If the window is back, ignore this."
            );
        }
    }

    #[test]
    fn a_later_notice_differs_in_the_number_of_freezes_only() {
        let (title, body) = froze(4, Some(102));
        assert_eq!(
            title,
            "Don't close Qontinui Runner: it froze at 14:32 (4 times since 13:00)"
        );
        assert_eq!(body, froze(1, Some(102)).1);
    }

    #[test]
    fn the_second_notice_says_what_to_do_and_what_it_costs() {
        let text = |terminals| still_frozen_text("Qontinui Runner", at(29, 14, 32), terminals);
        let (title, body) = text(Some(102));
        assert_eq!(title, "Qontinui Runner still frozen since 14:32");
        assert_eq!(
            body,
            format!(
                "It may not come back. {ENDING} and starting it again ends your 102 terminal \
                 sessions. Claude conversations can be resumed, other programs cannot."
            )
        );
        assert_eq!(body.contains("Task Manager"), cfg!(windows), "{body}");
        for (terminals, lost) in [
            (Some(1), "your terminal session"),
            (Some(0), "whatever is running in it"),
            (None, "whatever is running in it"),
        ] {
            let same_but_for_the_loss = body.replace("your 102 terminal sessions", lost);
            assert_eq!(text(terminals).1, same_but_for_the_loss);
        }
    }

    #[test]
    fn a_long_name_costs_the_number_of_freezes_at_most() {
        let count = Count {
            since: at(29, 13, 0),
            freezes: 112,
            last: at(29, 14, 32),
        };
        let (title, _) = froze_text("Qontinui Runner test-1a2c158b9e8-0", count, None);
        let (needed, number) = title.split_once(" (").unwrap();
        assert_eq!(
            needed,
            "Don't close Qontinui Runner test-1a2c158b9e8-0: it froze at 14:32"
        );
        assert!(needed.chars().count() <= 70);
        assert_eq!(number, "112 times since 13:00)");
    }

    fn over() -> Froze {
        Froze {
            at_ms: 1_798_551_120_000,
            secs: 25,
            details: "what to pass on".to_string(),
        }
    }

    /// `Froze` in `WindowTroubleNotices.tsx`, whose test looks for this line.
    #[test]
    fn the_page_is_told_in_the_words_it_knows() {
        assert_eq!(
            serde_json::to_string(&over()).unwrap(),
            r#"{"atMs":1798551120000,"secs":25,"details":"what to pass on"}"#
        );
    }

    #[test]
    fn a_page_that_was_loading_meanwhile_is_told_later() {
        let ended = Instant::now();
        let after = |secs| missed(Some((ended, over())), ended + Duration::from_secs(secs));
        assert_eq!(after(0), Some(over()));
        assert_eq!(after(299), Some(over()));
        assert_eq!(after(300), None, "a window opened later has missed nothing");
        assert_eq!(missed(None, ended), None);
    }

    /// A Windows notification has room for two lines of title and four of text.
    /// How many characters that is depends on the font: these are estimates.
    #[test]
    fn every_text_is_short_enough_for_a_windows_notification() {
        for terminals in [None, Some(0), Some(1), Some(1_250)] {
            for (title, body) in [
                froze(112, terminals),
                still_frozen_text("Qontinui Runner", at(29, 14, 32), terminals),
            ] {
                assert!(title.chars().count() <= 70, "{title}");
                assert!(body.chars().count() <= 180, "{body}");
            }
        }
    }

    #[test]
    fn the_freezes_of_a_day_are_counted_together() {
        let mut counting = None;
        let first = at(28, 13, 0);
        for (freezes, last) in [(1, first), (2, at(28, 13, 20)), (3, at(28, 23, 59))] {
            let of_the_day = Count {
                since: first,
                freezes,
                last,
            };
            assert_eq!(count(&mut counting, last), of_the_day);
        }

        let next_day = at(29, 0, 5);
        let anew = Count {
            since: next_day,
            freezes: 1,
            last: next_day,
        };
        assert_eq!(count(&mut counting, next_day), anew);
    }
}
