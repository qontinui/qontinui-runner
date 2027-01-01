//! Errors of the runner's own window. `src/lib/runner-errors.ts` hears them and
//! sends each to [`report_window_error`].

use std::sync::atomic::Ordering;

use chrono::{DateTime, Utc};
use once_cell::sync::Lazy;
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use regex::Regex;
use serde::Deserialize;

use super::capture::{sendable, Recorder};
use super::kind::{shortened, About, Kind, Os};
use super::ledger::{Build, Sighting, Source};

/// The module every one of them is signed with.
pub const TARGET: &str = "window";
/// As many places as a report holds.
const FRAMES_MAX: usize = 10;

/// A place as a report may name it: a script of the built window.
static FRAME: Lazy<Regex> = Lazy::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"^(?:[\w@+-][\w.@+-]*/)*[\w@+-][\w.@+-]*\.(?:js|mjs|ts|tsx):\d{1,9}:\d{1,9}$")
        .expect("a literal")
});

#[derive(Debug, Deserialize)]
pub struct WindowError {
    /// What the console shows.
    text: String,
    /// The innermost first.
    frames: Vec<String>,
    /// It tells of something the runner ran for the user.
    relayed: bool,
}

impl WindowError {
    fn into_sighting(self, build: &Build, at: DateTime<Utc>) -> Sighting {
        let text = shortened(&self.text);
        let about = self.relayed.then_some(About::Child);
        let mut frames = self.frames;
        frames.retain(|frame| FRAME.is_match(frame));
        frames.truncate(FRAMES_MAX);
        Sighting {
            source: Source::Window,
            kind: Kind::of(TARGET, "", &text, about, Os::HERE),
            target: TARGET.to_owned(),
            file: String::new(),
            line: None,
            frames,
            text,
            about,
            build: build.clone(),
            at,
            sendable: sendable(build),
        }
    }
}

impl Recorder {
    /// Count an error of the window, and `lost` more that it kept back. Returns
    /// the signature of its entry.
    pub fn see_window(&mut self, error: WindowError, lost: u32, now: DateTime<Utc>) -> String {
        self.inbox.lost.fetch_add(lost, Ordering::Relaxed);
        let (sig, new) = self.list.see(error.into_sighting(&self.build, now), now);
        self.changed = true;
        self.urgent |= new;
        sig
    }
}

/// `None`: nothing records here.
#[tauri::command]
pub async fn report_window_error(error: WindowError, lost: u32) -> Option<String> {
    // The list can be busy writing its file.
    spawn_blocking_tracked(move || {
        let mut recorder = super::recorder();
        Some(recorder.as_mut()?.see_window(error, lost, Utc::now()))
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
#[path = "window_tests.rs"]
mod tests;
