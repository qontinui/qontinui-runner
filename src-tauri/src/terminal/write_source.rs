//! Who wrote through the Tauri `terminal_write` command.
//!
//! `terminal_write` is not one door. The pane's own xterm handlers, the
//! runner UI's approve / reject / send / insert controls, the frontend's
//! auto-approve rule, the launch and resume lines the frontend types into a
//! pane it just created or restored, and the UI Bridge custom actions agents
//! are taught to drive all reach the PTY through it. The operator-input
//! emitter classifies a write by its door ([`super::operator_input::classify`]),
//! so one tag for the whole command recorded the auto-approve rule and an
//! agent's UI Bridge write as a person at the keyboard.
//!
//! So every caller DECLARES its source — `source` in the invoke arguments,
//! which the frontend builds in one place (`terminalWriteArgs`,
//! `src/components/terminal/terminalWrite.ts`) — and [`TerminalWriteSource`]
//! maps the declaration onto a [`PtyWriteCaller`]. A write that declares
//! nothing, or a word this build does not know, is
//! [`PtyWriteCaller::TauriTerminalWriteUnspecified`]: `unknown`, never
//! `human`. A caller that does not say cannot claim a person.
//!
//! ## What the declaration can and cannot see
//!
//! Every caller is code in the runner's own embedded frontend. The HTTP
//! Tauri-invoke proxy answers `terminal_write` itself, under
//! [`PtyWriteCaller::TauriInvokeProxy`], and never reads a `source`, so no
//! client of that proxy can declare `keyboard`.
//!
//! A UI Bridge click on an approve button, or a key event it dispatches on
//! the xterm textarea, reaches the same handler a person's does. The frontend
//! asks the webview which it was: a human source stands only when the last
//! gesture, in any pane, was recent and a person's (`isTrusted`, and not
//! fired for a UI Bridge dispatch), read when the door is entered. After any
//! other gesture the write declares `ui_bridge_action`, and with no recent
//! gesture it declares nothing (`src/components/terminal/gestureTrust.ts`).
//! A write with no gesture of its own is therefore vouched for by a person's
//! gesture up to 10 s old.
//!
//! What it still cannot see is script that calls `invoke` itself. The UI
//! Bridge `page/evaluate` route runs script, its gate does not block
//! `invoke`, and such a script can declare any source. That residual belongs
//! to the evaluate route, not to this mapping: closing it is the route's
//! decision, never a heuristic here. Nor can the webview tell a person from
//! input injected at the OS level (`SendInput`, XTest), which it marks
//! trusted all the same; the UIA adapter's coordinate click is one
//! (`src/accessibility/adapters/uia/common.rs`).

use std::sync::atomic::{AtomicBool, Ordering};

use super::session::PtyWriteCaller;

/// The `source` a `terminal_write` caller declares. The wire words are the
/// frontend's `TerminalWriteSource` union, pinned against [`Self::WIRE`] by
/// `the_frontend_union_declares_exactly_these_words`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalWriteSource {
    /// The pane's own xterm key, binary and clipboard-paste handlers.
    Keyboard,
    /// A runner UI control the operator used.
    OperatorAction,
    /// The frontend's auto-approve rule.
    AutoApprove,
    /// A launch or resume line the frontend types into a pane it created or
    /// restored, or a launch's initial prompt.
    Launch,
    /// A UI Bridge custom action on a pane, or a human door's write that a
    /// script-made gesture caused.
    UiBridgeAction,
    /// Nothing declared, or a word this build does not know.
    Unspecified,
}

/// Set once the first unknown word has been logged, so a frontend that
/// declares a word this build lacks costs one warning, not one per keystroke.
static UNKNOWN_WORD_WARNED: AtomicBool = AtomicBool::new(false);

impl TerminalWriteSource {
    /// Every declarable word with its source: the one table the parser and
    /// the frontend's union must agree on.
    pub const WIRE: [(&'static str, Self); 5] = [
        ("keyboard", Self::Keyboard),
        ("operator_action", Self::OperatorAction),
        ("auto_approve", Self::AutoApprove),
        ("launch", Self::Launch),
        ("ui_bridge_action", Self::UiBridgeAction),
    ];

    /// Parse the declared word. Absent, or a word this build does not know, is
    /// [`Self::Unspecified`] and never an error: refusing the write would drop
    /// a keystroke, while a mis-declared write costs only its classification,
    /// and that classification is `unknown`.
    pub fn from_wire(word: Option<&str>) -> Self {
        let Some(word) = word else {
            return Self::Unspecified;
        };
        if let Some((_, source)) = Self::WIRE.iter().find(|(w, _)| *w == word) {
            return *source;
        }
        if !UNKNOWN_WORD_WARNED.swap(true, Ordering::Relaxed) {
            let shown: String = word.chars().take(40).collect();
            tracing::warn!(
                source = %shown,
                "terminal_write: a source word this build does not know — classed unspecified \
                 (actor unknown); logged once per process"
            );
        }
        Self::Unspecified
    }

    /// The caller tag the write carries into
    /// [`super::session::TerminalSession::write`].
    pub fn caller(self) -> PtyWriteCaller {
        match self {
            Self::Keyboard => PtyWriteCaller::TauriTerminalWrite,
            Self::OperatorAction => PtyWriteCaller::TauriOperatorAction,
            Self::AutoApprove => PtyWriteCaller::TauriAutoApprove,
            Self::Launch => PtyWriteCaller::TauriLaunch,
            Self::UiBridgeAction => PtyWriteCaller::TauriUiBridgeAction,
            Self::Unspecified => PtyWriteCaller::TauriTerminalWriteUnspecified,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::input_funnel::{InputKind, InputWriter};
    use crate::terminal::operator_input::{classify, ActorClass, Channel, Door};

    fn door(source: TerminalWriteSource) -> Option<Door> {
        classify(&source.caller())
    }

    fn human_local() -> Option<Door> {
        Some(Door {
            actor_class: ActorClass::Human,
            channel: Channel::LocalTerminal,
        })
    }

    // ---- one test per producer --------------------------------------------

    /// xterm's own handlers: the one declaration that is a keystroke.
    #[test]
    fn keyboard_is_a_human_at_the_local_terminal() {
        assert_eq!(door(TerminalWriteSource::Keyboard), human_local());
    }

    /// Approve / reject / send / insert controls of the runner UI.
    #[test]
    fn an_operator_action_is_a_human_at_the_local_terminal() {
        assert_eq!(door(TerminalWriteSource::OperatorAction), human_local());
    }

    /// The auto-approve rule answers prompts with no one watching: no row.
    #[test]
    fn auto_approve_emits_no_operator_input() {
        assert_eq!(door(TerminalWriteSource::AutoApprove), None);
    }

    /// A launch or resume line the frontend types itself: no row, like the
    /// HTTP create route's and the steward's initial command lines.
    #[test]
    fn a_launch_line_emits_no_operator_input() {
        assert_eq!(door(TerminalWriteSource::Launch), None);
    }

    /// UI Bridge custom actions: an agent and a person can both drive them,
    /// and they arrive through the runner's HTTP control route, so the door
    /// reports `runner_http` beside the other doors of that kind and never
    /// shares the local terminal's latch with the keyboard.
    #[test]
    fn a_ui_bridge_action_is_unknown_over_runner_http() {
        assert_eq!(
            door(TerminalWriteSource::UiBridgeAction),
            Some(Door {
                actor_class: ActorClass::Unknown,
                channel: Channel::RunnerHttp,
            })
        );
    }

    /// A caller that does not say cannot claim a person.
    #[test]
    fn an_undeclared_write_is_unknown_never_human() {
        assert_eq!(
            door(TerminalWriteSource::Unspecified),
            Some(Door {
                actor_class: ActorClass::Unknown,
                channel: Channel::LocalTerminal,
            })
        );
    }

    // ---- the wire ---------------------------------------------------------

    #[test]
    fn every_declared_word_parses_to_its_own_source_and_caller() {
        let mut tags = std::collections::BTreeSet::new();
        for (word, source) in TerminalWriteSource::WIRE {
            assert_eq!(TerminalWriteSource::from_wire(Some(word)), source, "{word}");
            assert!(tags.insert(source.caller().tag().into_owned()), "{word}");
        }
        assert!(tags.insert(TerminalWriteSource::Unspecified.caller().tag().into_owned()));
        assert_eq!(tags.len(), 6, "six sources, six distinct caller tags");
    }

    #[test]
    fn an_absent_or_unknown_word_is_unspecified() {
        for word in [
            None,
            Some(""),
            Some("human"),
            Some("Keyboard"),
            Some("keyboard "),
        ] {
            assert_eq!(
                TerminalWriteSource::from_wire(word),
                TerminalWriteSource::Unspecified,
                "{word:?}"
            );
        }
    }

    /// The cross-language contract: the frontend's union carries exactly the
    /// words [`TerminalWriteSource::WIRE`] parses, so a word added on one side
    /// alone cannot silently fall to `unspecified`.
    #[test]
    fn the_frontend_union_declares_exactly_these_words() {
        const TS: &str = include_str!("../../../src/components/terminal/terminalWrite.ts");
        let union = TS
            .split_once("export type TerminalWriteSource =")
            .expect("the union declaration")
            .1
            .split_once(';')
            .expect("the union's end")
            .0;
        let mut declared: Vec<&str> = union
            .split('"')
            .enumerate()
            .filter(|(i, _)| i % 2 == 1)
            .map(|(_, w)| w)
            .collect();
        declared.sort_unstable();
        let mut parsed: Vec<&str> = TerminalWriteSource::WIRE.iter().map(|(w, _)| *w).collect();
        parsed.sort_unstable();
        assert_eq!(declared, parsed);
    }

    /// The pane's input funnel reads these doors too, for `closed_by_creator`.
    /// No `terminal_write` declaration may read as the pane's CREATOR or as no
    /// one's input — a launch line stays the conservative non-creator write it
    /// was before sources existed.
    #[test]
    fn no_declaration_reads_as_the_creator_or_as_no_ones_input() {
        for (_, source) in TerminalWriteSource::WIRE {
            let writer = InputWriter::of(&source.caller(), InputKind::Write);
            assert!(
                !matches!(writer, InputWriter::Creator | InputWriter::NoOne),
                "{source:?} reads {writer:?}"
            );
        }
        let writer = InputWriter::of(&TerminalWriteSource::Unspecified.caller(), InputKind::Write);
        assert_eq!(writer, InputWriter::PaneKeystroke);
    }
}
