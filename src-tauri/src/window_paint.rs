//! Does the main window paint, and are its page's commands answered?
//!
//! The page's pong proves that its script runs. It needs neither a frame nor the
//! answer of a command, so it goes on while the window shows nothing new, or
//! while every pane waits for an answer that never comes. So the page measures
//! both (`src/hooks/ui-bridge-events/windowClock.ts`) and sends the two ages with
//! each pong.
//!
//! This only reports: on `/health`, in the heartbeats and in
//! `wedge-incidents.log`. It starts no recovery, and no other verdict reads it. A
//! loaded machine can have a true wait of more than 30 s that ends by itself.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Serialize;

/// A question that has been open for longer than this is reported.
const OPEN_TOO_LONG_MS: u64 = crate::ui_error::UI_STALE_AFTER_MS;

/// A report older than this says nothing about now. The page sends one every 3 s.
const REPORT_TOO_OLD: Duration = Duration::from_secs(15);

/// A command without work. The page times its answer, which takes the way of
/// every command of the page: its channel, the command thread and the async
/// runtime.
#[tauri::command]
pub async fn window_answer_probe() {}

crate::ipc_group!(window_answer_probe);

/// What the page's two clocks read when it sent its pong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowClock {
    /// How long the page has been waiting for a frame; 0 = it is not waiting.
    pub frame_wait_ms: u64,
    /// How long it has been waiting for the answer of [`window_answer_probe`].
    pub answer_wait_ms: u64,
    /// The page is not on screen, so it gets no frames and waits for none.
    pub hidden: bool,
}

impl WindowClock {
    /// `None` unless all three are there and readable: a page that leaves one out
    /// must not read as one that waits for nothing.
    pub fn parse(
        frame_wait_ms: Option<&str>,
        answer_wait_ms: Option<&str>,
        hidden: Option<&str>,
    ) -> Option<Self> {
        Some(Self {
            frame_wait_ms: frame_wait_ms?.parse().ok()?,
            answer_wait_ms: answer_wait_ms?.parse().ok()?,
            hidden: hidden?.parse().ok()?,
        })
    }

    /// The same out of the payload of a pong that came as an event.
    pub fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        Some(Self {
            frame_wait_ms: payload.get("frameWaitMs")?.as_u64()?,
            answer_wait_ms: payload.get("answerWaitMs")?.as_u64()?,
            hidden: payload.get("hidden")?.as_bool()?,
        })
    }
}

/// The main window's last report and when it came.
static MAIN_REPORT: Mutex<Option<(WindowClock, Instant)>> = Mutex::new(None);

/// Keep what a pong of the window `label` reported.
///
/// For pongs only. The answer of a UI-Bridge request also proves that the page is
/// alive, but it carries no clocks.
pub fn record(label: Option<&str>, clock: Option<WindowClock>) {
    record_into(
        &MAIN_REPORT,
        label,
        qontinui_runner_lib::get_main_window_label(),
        clock.map(|clock| WindowClock {
            hidden: clock.hidden || main_window_minimised(),
            ..clock
        }),
        Instant::now(),
    );
}

fn record_into(
    report: &Mutex<Option<(WindowClock, Instant)>>,
    label: Option<&str>,
    main_label: &str,
    clock: Option<WindowClock>,
    at: Instant,
) {
    let Some(clock) = clock else { return };
    if crate::ui_error::is_main_window_pong(label, main_label) {
        *report.lock().unwrap_or_else(PoisonError::into_inner) = Some((clock, at));
    }
}

/// WebView2 does not tell the page that its window is minimised. This reads the
/// window table and waits for nobody.
#[cfg(windows)]
fn main_window_minimised() -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::IsIconic;

    // SAFETY: a read-only query; for a handle that is gone it answers FALSE.
    crate::ui_thread_probe::main_hwnd().is_some_and(|hwnd| unsafe { IsIconic(hwnd as HWND) } != 0)
}

/// Elsewhere the page is told, and reports `hidden` itself.
#[cfg(not(windows))]
fn main_window_minimised() -> bool {
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowPaint {
    /// The page has reported nothing, or not lately.
    Unknown,
    /// On screen, and a frame it asked for has not come.
    NotPainting,
    /// A command it sent has not been answered.
    NoAnswers,
    /// Not on screen, so nothing is known about frames.
    Hidden,
    Ok,
}

/// The rule; the first that applies wins. `report` is the last one and its age.
pub fn classify_window_paint(report: Option<(WindowClock, Duration)>) -> WindowPaint {
    match report {
        None => WindowPaint::Unknown,
        Some((_, age)) if age > REPORT_TOO_OLD => WindowPaint::Unknown,
        Some((clock, _)) if !clock.hidden && clock.frame_wait_ms > OPEN_TOO_LONG_MS => {
            WindowPaint::NotPainting
        }
        Some((clock, _)) if clock.answer_wait_ms > OPEN_TOO_LONG_MS => WindowPaint::NoAnswers,
        Some((clock, _)) if clock.hidden => WindowPaint::Hidden,
        Some(_) => WindowPaint::Ok,
    }
}

/// `windowPaint` on `/health`. The numbers are those of the last report, however
/// old it is; `null` = there was none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowPaintReport {
    pub state: WindowPaint,
    pub frame_wait_ms: Option<u64>,
    pub answer_wait_ms: Option<u64>,
    pub hidden: Option<bool>,
    pub report_age_ms: Option<u64>,
}

impl WindowPaintReport {
    fn of(report: Option<(WindowClock, Duration)>) -> Self {
        let clock = report.map(|(clock, _)| clock);
        Self {
            state: classify_window_paint(report),
            frame_wait_ms: clock.map(|clock| clock.frame_wait_ms),
            answer_wait_ms: clock.map(|clock| clock.answer_wait_ms),
            hidden: clock.map(|clock| clock.hidden),
            report_age_ms: report.map(|(_, age)| age.as_millis() as u64),
        }
    }
}

/// The main window's state now.
pub fn now() -> WindowPaintReport {
    let report = *MAIN_REPORT.lock().unwrap_or_else(PoisonError::into_inner);
    WindowPaintReport::of(report.map(|(clock, at)| (clock, at.elapsed())))
}

/// The same in a heartbeat's `ui_thread` block: flat, because the web backend
/// drops nested values there. No report age goes with the numbers, so they are
/// `null` while the state is `unknown`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct HeartbeatWindowPaint {
    window_paint_state: WindowPaint,
    window_frame_wait_ms: Option<u64>,
    window_answer_wait_ms: Option<u64>,
}

impl From<WindowPaintReport> for HeartbeatWindowPaint {
    fn from(report: WindowPaintReport) -> Self {
        let known = report.state != WindowPaint::Unknown;
        Self {
            window_paint_state: report.state,
            window_frame_wait_ms: report.frame_wait_ms.filter(|_| known),
            window_answer_wait_ms: report.answer_wait_ms.filter(|_| known),
        }
    }
}

/// The fault that the health monitor has seen begin and not yet end.
#[derive(Debug, Default)]
pub struct PaintWatch {
    open: Option<(WindowPaint, Instant)>,
}

impl PaintWatch {
    /// One look of the health monitor: writes a line when a fault begins and one
    /// when it is over.
    pub fn tick(&mut self, at: Instant) {
        if let Some((reason, detail)) = self.look(now(), at) {
            // The file first: the log can be held up by what is reported here.
            crate::health_monitor::append_wedge_incident(reason, &detail);
            tracing::warn!("{reason}: {detail}");
        }
    }

    /// `Unknown` begins nothing and ends nothing: a page that is silent has
    /// neither recovered nor shown a fault. A page that is not on screen needs no
    /// frame, which ends a wait for one without telling whether it paints again.
    fn look(&mut self, report: WindowPaintReport, at: Instant) -> Option<(&'static str, String)> {
        let reason = match report.state {
            WindowPaint::Unknown => return None,
            WindowPaint::Ok | WindowPaint::Hidden => {
                let (was, since) = self.open.take()?;
                let secs = at.saturating_duration_since(since).as_secs();
                let after = format!("{secs}s after it was first seen");
                return Some(match (was, report.state) {
                    (WindowPaint::NoAnswers, _) => {
                        ("window_answers_recovered", format!("over {after}"))
                    }
                    (_, WindowPaint::Hidden) => (
                        "window_paint_not_on_screen",
                        format!("the window went off screen {after}; whether it paints is unknown"),
                    ),
                    _ => ("window_paint_recovered", format!("over {after}")),
                });
            }
            WindowPaint::NotPainting => "window_not_painting",
            WindowPaint::NoAnswers => "window_no_answers",
        };
        if self.open.is_some_and(|(open, _)| open == report.state) {
            return None;
        }
        self.open = Some((report.state, at));
        Some((
            reason,
            format!(
                "the main window's page has waited {} ms for a frame and {} ms for the answer of a \
                 command",
                report.frame_wait_ms.unwrap_or(0),
                report.answer_wait_ms.unwrap_or(0)
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Duration = Duration::ZERO;

    fn clock(frame_wait_ms: u64, answer_wait_ms: u64, hidden: bool) -> WindowClock {
        WindowClock {
            frame_wait_ms,
            answer_wait_ms,
            hidden,
        }
    }

    #[test]
    fn the_first_rule_that_applies_names_the_state() {
        use WindowPaint::{Hidden, NoAnswers, NotPainting, Ok, Unknown};
        let secs = Duration::from_secs;
        for (report, state) in [
            (None, Unknown),
            (Some((clock(0, 0, false), NOW)), Ok),
            (Some((clock(0, 0, false), secs(15))), Ok),
            (Some((clock(0, 0, false), secs(16))), Unknown),
            (Some((clock(60_000, 60_000, false), secs(16))), Unknown),
            (Some((clock(29_999, 29_999, false), NOW)), Ok),
            (Some((clock(30_001, 0, false), NOW)), NotPainting),
            (Some((clock(30_001, 30_001, false), NOW)), NotPainting),
            (Some((clock(0, 30_001, false), NOW)), NoAnswers),
            (Some((clock(30_001, 0, true), NOW)), Hidden),
            (Some((clock(0, 30_001, true), NOW)), NoAnswers),
            (Some((clock(0, 0, true), NOW)), Hidden),
        ] {
            assert_eq!(classify_window_paint(report), state, "{report:?}");
        }
    }

    #[test]
    fn a_report_with_a_missing_or_unreadable_number_is_none() {
        let read = WindowClock::parse;
        let good = Some(clock(3_000, 0, true));
        assert_eq!(read(Some("3000"), Some("0"), Some("true")), good);
        assert_eq!(read(None, Some("0"), Some("true")), None);
        assert_eq!(read(Some("3000"), None, Some("true")), None);
        assert_eq!(read(Some("3000"), Some("0"), None), None);
        assert_eq!(read(Some("-1"), Some("0.5"), Some("1")), None);

        let payload = |json: &str| WindowClock::from_payload(&serde_json::from_str(json).unwrap());
        assert_eq!(
            payload(r#"{"frameWaitMs":3000,"answerWaitMs":0,"hidden":true}"#),
            good
        );
        assert_eq!(payload(r#"{"frameWaitMs":3000,"hidden":true}"#), None);
        assert_eq!(payload(r#"{"timestamp":1}"#), None);
    }

    #[test]
    fn only_the_main_windows_own_report_is_kept() {
        let report = Mutex::new(None);
        let kept = || report.lock().unwrap().map(|(clock, _)| clock);
        let pong = |label, clock| record_into(&report, label, "main", clock, Instant::now());
        let main = clock(31_000, 0, false);
        pong(Some("main"), Some(main));
        assert_eq!(kept(), Some(main));
        pong(Some("term-1"), Some(clock(0, 0, false)));
        assert_eq!(kept(), Some(main), "a pop-out speaks for itself only");
        pong(None, Some(clock(0, 0, false)));
        assert_eq!(kept(), Some(main), "and so does a sender without a name");
        pong(Some("main"), None);
        assert_eq!(kept(), Some(main), "a pong without clocks reports nothing");
        pong(Some("main"), Some(clock(0, 0, false)));
        assert_eq!(kept(), Some(clock(0, 0, false)));
    }

    /// The two places that take an answer of the page for a sign of life have no
    /// clocks to pass on, so they must not touch the report.
    #[test]
    fn the_two_pongs_report_and_the_answers_do_not() {
        let call = "crate::window_paint::record(";
        let http = include_str!("mcp/ui_bridge/capabilities.rs");
        let events = include_str!("mcp_api.rs");
        for source in [http, events] {
            assert_eq!(source.matches(call).count(), 1);
        }
        let handler = http.split("pub async fn ui_bridge_pong_handler(").nth(1);
        let handler = handler.and_then(|rest| rest.split("\n}\n").next());
        assert!(handler.is_some_and(|body| body.contains(call)));
        let listener = events.split(r#"handle.listen("ui-bridge-pong""#).nth(1);
        let listener = listener.and_then(|rest| rest.split("\n        });\n").next());
        assert!(listener.is_some_and(|body| body.contains(call)));
    }

    #[test]
    fn a_fault_is_written_down_when_it_begins_and_when_it_ends() {
        let started = Instant::now();
        let ok = Some((clock(0, 0, false), NOW));
        let blank = Some((clock(31_000, 0, false), NOW));
        let silent = Some((clock(0, 31_000, false), NOW));
        let hidden = Some((clock(0, 0, true), NOW));
        let mut watch = PaintWatch::default();
        let looks = [
            None, ok, blank, blank, None, blank, ok, ok, silent, None, hidden, None, blank, silent,
            ok, blank, hidden, ok, blank,
        ];
        let mut lines = Vec::new();
        for (nth, report) in (0..).zip(looks) {
            let at = started + Duration::from_secs(5 * nth);
            if let Some((reason, detail)) = watch.look(WindowPaintReport::of(report), at) {
                lines.push((nth, reason, detail));
            }
        }
        let written: Vec<_> = lines
            .iter()
            .map(|(nth, reason, _)| (*nth, *reason))
            .collect();
        assert_eq!(
            written,
            [
                (2, "window_not_painting"),
                (6, "window_paint_recovered"),
                (8, "window_no_answers"),
                (10, "window_answers_recovered"),
                (12, "window_not_painting"),
                (13, "window_no_answers"),
                (14, "window_answers_recovered"),
                (15, "window_not_painting"),
                (16, "window_paint_not_on_screen"),
                (18, "window_not_painting"),
            ]
        );
        assert!(
            lines[0].2.contains("31000 ms for a frame"),
            "{}",
            lines[0].2
        );
        assert!(lines[1].2.contains("20s"), "{}", lines[1].2);
    }

    #[test]
    fn the_health_monitor_looks_at_every_turn_of_its_loop() {
        let monitor = include_str!("health_monitor.rs");
        let turn = monitor.split("wedge.observe_at(prober.probe(), probe_started);");
        let turn = turn
            .last()
            .and_then(|rest| rest.split("\n        }\n").next());
        assert!(turn.is_some_and(|rest| rest.contains("window_paint.tick(probe_started);")));
    }

    #[test]
    fn health_and_the_heartbeat_show_the_state_and_the_numbers() {
        let report = WindowPaintReport::of(Some((clock(31_000, 7, false), NOW)));
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            serde_json::json!({
                "state": "not_painting",
                "frameWaitMs": 31_000,
                "answerWaitMs": 7,
                "hidden": false,
                "reportAgeMs": 0,
            })
        );
        let heartbeat = |report| serde_json::to_value(HeartbeatWindowPaint::from(report)).unwrap();
        assert_eq!(
            heartbeat(report),
            serde_json::json!({
                "window_paint_state": "not_painting",
                "window_frame_wait_ms": 31_000,
                "window_answer_wait_ms": 7,
            })
        );
        let old = (clock(31_000, 7, false), Duration::from_secs(16));
        assert_eq!(
            heartbeat(WindowPaintReport::of(Some(old))),
            serde_json::json!({
                "window_paint_state": "unknown",
                "window_frame_wait_ms": null,
                "window_answer_wait_ms": null,
            }),
            "numbers that say nothing about now are left out"
        );
        let health = crate::mcp_api::mcp_api_item_source("async fn health(");
        assert!(health.contains(r#"data["windowPaint"] ="#));
    }
}
