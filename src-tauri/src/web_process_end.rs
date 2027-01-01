//! WebKit draws a window in a process of its own. When that process ends, the
//! window is dead, and WebKit is the only one who knows why: the runner's
//! heartbeat notices only that nobody answers. This logs one error with the
//! reason; the recovery stays with [`crate::webview_recovery`].

use tauri::WebviewWindow;
use tracing::error;
use webkit2gtk::{WebProcessTerminationReason as Reason, WebViewExt};

/// `None`: the runner ended it itself.
fn why(reason: Reason) -> Option<&'static str> {
    match reason {
        Reason::Crashed => Some("it crashed"),
        Reason::ExceededMemoryLimit => Some("it used more memory than it may"),
        Reason::TerminatedByApi => None,
        _ => Some("WebKit gave a reason this runner does not know"),
    }
}

/// Log the end of `window`'s web process, for as long as the window lives.
pub fn log_end_of(window: &WebviewWindow) {
    let label = window.label().to_owned();
    let listen = window.with_webview(move |webview| {
        webview
            .inner()
            .connect_web_process_terminated(move |_, reason| {
                if let Some(why) = why(reason) {
                    error!(window = %label, "The web process of a window ended: {why}");
                }
            });
    });
    if let Err(e) = listen {
        error!("The end of a window's web process will not be noticed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_end_the_runner_did_not_ask_for_is_an_error() {
        assert_eq!(why(Reason::TerminatedByApi), None);
        assert_eq!(why(Reason::Crashed), Some("it crashed"));
        assert!(why(Reason::ExceededMemoryLimit).unwrap().contains("memory"));
        assert!(why(Reason::__Unknown(9)).is_some());
    }
}
