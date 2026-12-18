//! The typed exit's echo read (architecture §4.3 step 2): after `/exit` is
//! written WITHOUT its CR, the composer must show exactly `/exit` before the
//! CR is sent. Confirmed only on a positive reading:
//!
//! - the witness reads `Draft` (a composer with non-dim text),
//! - exactly one composer is on screen, and
//! - that composer's NON-dim text is exactly `/exit`.
//!
//! Anything else is not confirmed — including Claude Code's slash-command menu
//! row `  ❯ /exit  Exit the CLI`, which is indented (so it is never a
//! composer) and sits outside the composer's rules: a composer holding `foo`
//! above that menu is not an echo of `/exit`.

use serde::Serialize;

use super::classify::{Reading, State};

/// The exact text the typed exit writes.
pub const EXIT_COMMAND: &str = "/exit";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Echo {
    pub confirmed: bool,
    pub reason: &'static str,
}

/// Whether `reading` confirms the `/exit` echo.
pub fn echo_confirmed(reading: &Reading) -> Echo {
    let (confirmed, reason) = if reading.state != State::Draft {
        (false, "composer_not_draft")
    } else if reading.detail.candidates.len() != 1 {
        (false, "not_exactly_one_composer")
    } else if reading.input_text != EXIT_COMMAND {
        (false, "composer_text_is_not_exit")
    } else {
        (true, "composer_reads_exit")
    };
    Echo { confirmed, reason }
}
