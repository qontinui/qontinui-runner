//! The words for what holds a finished tab open. They leave this computer: the
//! page, the commands and coord read them, so a word is never renamed.

/// What holds a finished tab open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Reason {
    /// Its user keeps the session from the product ("Hands off").
    Exempt,
    /// Whether its user does could not be read.
    ExemptionUnread,
    /// The session is another program's than Claude Code's. Nothing that can be
    /// read tells when such a program is idle, so its tab is never closed.
    NotClaudeCode,
    /// A command, an agent or a monitor is still running.
    BackgroundWork,
    /// A dialog is open.
    DialogOpen,
    /// Text stands at the prompt and was not sent.
    UnsentText,
    /// A wake-up is ahead.
    WakeUpPending,
    /// The tab is a person's, and less than an hour ago somebody was at it or
    /// its session worked.
    PersonPresent,
    /// A repeating job is armed.
    RepeatingSchedule,
    /// A pushed head has no first CI result yet.
    FirstCiResult,
    /// Its own worktree holds work that exists only here.
    OwnUnsavedWork,
    /// Its own worktree could not be read. Same word as [`Self::OwnUnsavedWork`],
    /// but it ends after two hours, so the two are counted apart.
    OwnWorkUnread,
    /// It worked on after its finish and did not finish again.
    FinishTakenBack,
    /// Neither the status record nor the transcript can be read, or the screen
    /// cannot.
    ActivityUnreadable,
    /// `/exit` could not be typed.
    ExitRefused,
    /// `/exit` was typed and Claude Code stayed.
    ExitStuck,
    /// Coord cannot be read, or is too old to say what the closer must know.
    CoordUnreadable,
    /// Coord's row of the session does not read `finished`: coord refused the
    /// finish, or has not heard of it.
    CoordNotFinished,
    /// Closing is switched off on this computer.
    ClosingOff(OffBy),
    /// Closing is paused on this computer.
    ClosingPaused(PausedBy),
}

/// What paused closing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PausedBy {
    /// A close with work left (D8).
    FalseClose,
    /// What the runner knew of its finished sessions could not be read, so
    /// whether closing was paused is not known.
    MemoryUnreadable,
}

impl PausedBy {
    pub fn word(self) -> &'static str {
        match self {
            PausedBy::FalseClose => "false_close",
            PausedBy::MemoryUnreadable => "memory_unreadable",
        }
    }
}

/// Who switched closing off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum OffBy {
    /// The saved setting.
    Setting,
    /// The computer's own switch, an environment variable.
    MachineSwitch,
    /// The settings file cannot be read, so whether closing is wanted is not
    /// known.
    SettingsUnreadable,
}

impl OffBy {
    pub fn word(self) -> &'static str {
        match self {
            OffBy::Setting => "setting",
            OffBy::MachineSwitch => "machine_switch",
            OffBy::SettingsUnreadable => "settings_unreadable",
        }
    }
}

impl Reason {
    pub fn word(self) -> &'static str {
        match self {
            // The words the button's own plan uses for `windDown.reason`.
            Reason::Exempt => "overlord_exempt",
            Reason::ExemptionUnread => "overlord_exemption_unreadable",
            Reason::NotClaudeCode => "not_claude_code",
            Reason::BackgroundWork => "background_work",
            Reason::DialogOpen => "dialog_open",
            Reason::UnsentText => "unsent_text",
            Reason::WakeUpPending => "wake_up_pending",
            Reason::PersonPresent => "person_present",
            Reason::RepeatingSchedule => "repeating_schedule",
            Reason::FirstCiResult => "first_ci_result",
            Reason::OwnUnsavedWork | Reason::OwnWorkUnread => "own_unsaved_work",
            Reason::FinishTakenBack => "finish_taken_back",
            Reason::ActivityUnreadable => "activity_unreadable",
            Reason::ExitRefused => "exit_refused",
            Reason::ExitStuck => "exit_stuck",
            Reason::CoordUnreadable => "coord_unreadable",
            Reason::CoordNotFinished => "coord_not_finished",
            Reason::ClosingOff(OffBy::Setting) => "closing_off:setting",
            Reason::ClosingOff(OffBy::MachineSwitch) => "closing_off:machine_switch",
            Reason::ClosingOff(OffBy::SettingsUnreadable) => "closing_off:settings_unreadable",
            Reason::ClosingPaused(PausedBy::FalseClose) => "closing_paused:false_close",
            Reason::ClosingPaused(PausedBy::MemoryUnreadable) => "closing_paused:memory_unreadable",
        }
    }

    /// The reason a word stands for. `None` for a word of another build.
    pub fn from_word(word: &str) -> Option<Self> {
        ALL.into_iter().find(|r| r.word() == word)
    }

    /// What a hold is stored under: its word, except that two reasons which
    /// share one are told apart. One of them ends by itself, and read back as
    /// the other it would never end.
    pub fn key(self) -> &'static str {
        match self {
            Reason::OwnWorkUnread => "own_work_unread",
            _ => self.word(),
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        ALL.into_iter().find(|r| r.key() == key)
    }
}

/// Every reason. `OwnWorkUnread` comes after the reason whose word it shares, so
/// `own_unsaved_work` reads as work that is really there.
const ALL: [Reason; 23] = [
    Reason::Exempt,
    Reason::ExemptionUnread,
    Reason::NotClaudeCode,
    Reason::BackgroundWork,
    Reason::DialogOpen,
    Reason::UnsentText,
    Reason::WakeUpPending,
    Reason::PersonPresent,
    Reason::RepeatingSchedule,
    Reason::FirstCiResult,
    Reason::OwnUnsavedWork,
    Reason::OwnWorkUnread,
    Reason::FinishTakenBack,
    Reason::ActivityUnreadable,
    Reason::ExitRefused,
    Reason::ExitStuck,
    Reason::CoordUnreadable,
    Reason::CoordNotFinished,
    Reason::ClosingOff(OffBy::Setting),
    Reason::ClosingOff(OffBy::MachineSwitch),
    Reason::ClosingOff(OffBy::SettingsUnreadable),
    Reason::ClosingPaused(PausedBy::FalseClose),
    Reason::ClosingPaused(PausedBy::MemoryUnreadable),
];

/// The words of `reasons`, each once, in their order.
pub fn words(reasons: &[Reason]) -> Vec<&'static str> {
    let mut words = Vec::with_capacity(reasons.len());
    for word in reasons.iter().map(|r| r.word()) {
        if !words.contains(&word) {
            words.push(word);
        }
    }
    words
}
