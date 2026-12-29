//! The **verdict**: one answer to "what is the agent in this terminal doing
//! right now, and how do we know?", projected from the kernel's own fold plus
//! the evidence of lower-ranked sources.
//!
//! Plan
//! `2026-09-20-terminal-session-state-comes-from-events-not-screen-scraping`,
//! Phase 2 (D1, D4, D5). Like the rest of the crate it performs no I/O and
//! reads no clock: every `now` is an argument.
//!
//! ## Not a second fold
//!
//! A Claude Code hook event is translated ONCE ([`HookSignal`] to
//! [`EventKind`]) and folded by [`crate::state::fold`] into a
//! [`SessionState`]; the `Hook` level is a projection of that state. Three
//! facts the kernel has no axis for travel beside it as evidence: the failure
//! word of the last `StopFailure` (opaque: the runner classifies it), why the
//! session ended, and the CLI's "input box is idle" notice.
//!
//! ## The rules
//!
//! 1. **No observation gives [`AgentState::Unknown`], never idle.** Human
//!    input and grid evidence never produce a state by themselves.
//! 2. **Events are edges that set a level.** A level holds until its source
//!    reports again. [`Source::Transcript`] is a *pulse*: its "working" exists
//!    only while fresh.
//! 3. **Precedence**: `Hook > Sideband > Registry > Transcript >
//!    ScreenStability > Regex`. A lower source fills in only when its edge is
//!    newer than the higher source's last report AND the higher source is stale
//!    or cannot express that state ([`StateCapabilities`]). "No higher source
//!    ever reported" is the degenerate case. An agent that ENDED blocks no
//!    later sign of something else running in its pane.
//! 4. **A contradicting lower source is recorded** as
//!    [`Disagreement::Contradiction`]; it never overrides.
//! 5. **The human answered.** A `NeedsYou` followed by a submit reads
//!    `Working` / [`Confidence::Inferred`]: an answered dialog fires no event
//!    of its own. Typing into an idle prompt answers nothing.
//! 6. **Quiet is not idle.** `Working` over a grid idle for
//!    [`QUIET_WHILE_WORKING_AFTER`] is recorded, never overridden.
//! 7. **`PermissionRequest` alone is not an ask** (D5). The runner answers most
//!    of them itself. [`HookSignal::Ask`] is raised by the permission pad
//!    answering "none"; [`HookSignal::PermissionPrompt`] by the CLI's own
//!    notification that the dialog is still open.
//! 8. **A registry `busy` dated after an ask withdraws keystroke authority**,
//!    also when it was already `busy` before. It never grants it.
//!
//! Subagent events are never offered here: the verdict is the top-level
//! session's.

use crate::state::{
    fold, Activity, DialogKind, Dur, Event, EventKind, Input, Parked, SessionState, Timestamp, Unk,
};

/// How long a hook level blocks newer lower sources. Long, because a turn may
/// legitimately emit nothing between its prompt and its `Stop`.
pub const HOOK_TTL: Dur = Dur::hours(2);
/// OSC 9999 self-reports.
pub const SIDEBAND_TTL: Dur = Dur::mins(30);
/// Registry, transcript, screen and regex readings are re-offered by pollers.
pub const POLLED_TTL: Dur = Dur::mins(2);
/// Rule 6's window.
pub const QUIET_WHILE_WORKING_AFTER: Dur = Dur::mins(10);
/// A grid observation older than this is not used for rule 6.
pub const CONTEXT_TTL: Dur = Dur::mins(2);

// ---------------------------------------------------------------------------
// Sources, confidence, states
// ---------------------------------------------------------------------------

/// Where a level came from. Ordered by precedence: `Hook` is the greatest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    /// The text-pattern detector over rendered output.
    Regex,
    /// "Has the rendered grid changed".
    ScreenStability,
    /// Transcript activity (pulse).
    Transcript,
    /// Claude Code's own `sessions/<pid>.json` status.
    Registry,
    /// An OSC 9999 self-report on the PTY.
    Sideband,
    /// A hook event posted by the terminal's own `claude`.
    Hook,
}

impl Source {
    /// Every source, highest precedence first.
    pub const ALL: [Source; 6] = [
        Source::Hook,
        Source::Sideband,
        Source::Registry,
        Source::Transcript,
        Source::ScreenStability,
        Source::Regex,
    ];

    const fn index(self) -> usize {
        self as usize
    }

    /// The confidence of a verdict taken from this source. `Registry` is the
    /// CLI's own record, but an internal file read by polling, so it is
    /// `Inferred`.
    pub const fn confidence(self) -> Confidence {
        match self {
            Source::Hook | Source::Sideband => Confidence::Authoritative,
            Source::Registry | Source::Transcript => Confidence::Inferred,
            Source::ScreenStability | Source::Regex => Confidence::Fallback,
        }
    }

    pub const fn freshness(self) -> Dur {
        match self {
            Source::Hook => HOOK_TTL,
            Source::Sideband => SIDEBAND_TTL,
            _ => POLLED_TTL,
        }
    }

    /// Rule 2: a pulse reports liveness, not an edge.
    pub const fn is_pulse(self) -> bool {
        matches!(self, Source::Transcript)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Source::Hook => "hook",
            Source::Sideband => "sideband",
            Source::Registry => "registry",
            Source::Transcript => "transcript",
            Source::ScreenStability => "screen_stability",
            Source::Regex => "regex",
        }
    }
}

/// How much a verdict may be acted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Confidence {
    /// The agent reported this about itself.
    Authoritative,
    /// Derived from a liveness signal, or reinterpreted.
    Inferred,
    /// Read off the rendered screen.
    Fallback,
}

impl Confidence {
    pub const fn as_str(self) -> &'static str {
        match self {
            Confidence::Authoritative => "authoritative",
            Confidence::Inferred => "inferred",
            Confidence::Fallback => "fallback",
        }
    }
}

/// Why the agent is waiting on a human.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NeedsYouReason {
    Permission,
    Question,
    Elicitation,
    /// The input box has been idle since the turn ended.
    IdlePrompt,
    /// The source said "waiting on a human" and not why. Never a permission ask.
    Unspecified,
}

impl NeedsYouReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            NeedsYouReason::Permission => "permission",
            NeedsYouReason::Question => "question",
            NeedsYouReason::Elicitation => "elicitation",
            NeedsYouReason::IdlePrompt => "idle_prompt",
            NeedsYouReason::Unspecified => "unspecified",
        }
    }

    const fn dialog(self) -> DialogKind {
        match self {
            NeedsYouReason::Permission => DialogKind::Permission,
            NeedsYouReason::Question => DialogKind::AskUserQuestion,
            NeedsYouReason::Elicitation => DialogKind::Elicitation,
            NeedsYouReason::IdlePrompt | NeedsYouReason::Unspecified => DialogKind::Other,
        }
    }

    const fn of_dialog(kind: &DialogKind) -> Self {
        match kind {
            DialogKind::Permission => NeedsYouReason::Permission,
            DialogKind::AskUserQuestion => NeedsYouReason::Question,
            DialogKind::Elicitation => NeedsYouReason::Elicitation,
            DialogKind::LimitMenu
            | DialogKind::CredentialPrompt { .. }
            | DialogKind::Sandbox
            | DialogKind::Security
            | DialogKind::Other => NeedsYouReason::Unspecified,
        }
    }
}

/// Why a session ended (`SessionEnd.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EndReason {
    Clear,
    /// `/resume` moved the process to another session.
    Resume,
    Logout,
    PromptInputExit,
    BypassPermissionsDisabled,
    /// `other`, or a reason this build does not know.
    Other,
}

impl EndReason {
    pub fn from_wire(reason: &str) -> Self {
        match reason {
            "clear" => EndReason::Clear,
            "resume" => EndReason::Resume,
            "logout" => EndReason::Logout,
            "prompt_input_exit" => EndReason::PromptInputExit,
            "bypass_permissions_disabled" => EndReason::BypassPermissionsDisabled,
            _ => EndReason::Other,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            EndReason::Clear => "clear",
            EndReason::Resume => "resume",
            EndReason::Logout => "logout",
            EndReason::PromptInputExit => "prompt_input_exit",
            EndReason::BypassPermissionsDisabled => "bypass_permissions_disabled",
            EndReason::Other => "other",
        }
    }
}

/// A failure kind as the runner's one classifier spelled it. Opaque here: this
/// crate defines no failure vocabulary and no mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FailureWord(pub &'static str);

/// What the agent is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentState {
    Unknown,
    Starting,
    Working,
    NeedsYou {
        reason: NeedsYouReason,
    },
    /// The last turn ended normally; the agent is at its prompt.
    TurnEnded,
    Failed {
        kind: FailureWord,
    },
    Ended {
        why: EndReason,
    },
}

/// The granularity capabilities and disagreements are judged at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StateClass {
    Starting,
    Working,
    NeedsYou,
    TurnEnded,
    Failed,
    Ended,
}

impl StateClass {
    pub const ALL: [StateClass; 6] = [
        StateClass::Starting,
        StateClass::Working,
        StateClass::NeedsYou,
        StateClass::TurnEnded,
        StateClass::Failed,
        StateClass::Ended,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            StateClass::Starting => "starting",
            StateClass::Working => "working",
            StateClass::NeedsYou => "needs_you",
            StateClass::TurnEnded => "turn_ended",
            StateClass::Failed => "failed",
            StateClass::Ended => "ended",
        }
    }
}

impl AgentState {
    /// `None` only for [`AgentState::Unknown`].
    pub const fn class(self) -> Option<StateClass> {
        match self {
            AgentState::Unknown => None,
            AgentState::Starting => Some(StateClass::Starting),
            AgentState::Working => Some(StateClass::Working),
            AgentState::NeedsYou { .. } => Some(StateClass::NeedsYou),
            AgentState::TurnEnded => Some(StateClass::TurnEnded),
            AgentState::Failed { .. } => Some(StateClass::Failed),
            AgentState::Ended { .. } => Some(StateClass::Ended),
        }
    }

    /// Do two sources describe one situation? An idle notice and an ended turn
    /// are both "at its prompt".
    fn agrees_with(self, other: Self) -> bool {
        let at_prompt = |s: Self| {
            matches!(
                s,
                AgentState::TurnEnded
                    | AgentState::NeedsYou {
                        reason: NeedsYouReason::IdlePrompt
                    }
            )
        };
        self.class() == other.class() || (at_prompt(self) && at_prompt(other))
    }

    /// The state's wire name.
    pub const fn as_str(self) -> &'static str {
        match self.class() {
            None => "unknown",
            Some(c) => c.as_str(),
        }
    }
}

// ---------------------------------------------------------------------------
// Capabilities
// ---------------------------------------------------------------------------

/// Which [`StateClass`]es each [`Source`] can express for one CLI. Consulted
/// only by rule 3's fallthrough; it never rejects an observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StateCapabilities([u8; 6]);

impl StateCapabilities {
    pub const fn none() -> Self {
        Self([0; 6])
    }

    /// `self` plus `classes` for `source`.
    pub const fn with(mut self, source: Source, classes: &[StateClass]) -> Self {
        let mut i = 0;
        while i < classes.len() {
            self.0[source.index()] |= 1 << classes[i] as u8;
            i += 1;
        }
        self
    }

    pub const fn can_express(&self, source: Source, class: StateClass) -> bool {
        self.0[source.index()] & (1 << class as u8) != 0
    }

    /// What the runner's own observers give any CLI: the sideband vocabulary,
    /// screen stability and the regex detector.
    pub const fn fallback_only() -> Self {
        use StateClass as C;
        Self::none()
            .with(
                Source::Sideband,
                &[C::Working, C::NeedsYou, C::TurnEnded, C::Failed],
            )
            .with(Source::ScreenStability, &[C::Working, C::TurnEnded])
            .with(
                Source::Regex,
                &[C::Working, C::NeedsYou, C::TurnEnded, C::Failed],
            )
    }
}

// ---------------------------------------------------------------------------
// Observations
// ---------------------------------------------------------------------------

/// One top-level hook event (or permission-pad outcome), already projected and
/// validated by the runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookSignal {
    /// A session began (not a compaction restart, which can be mid-turn).
    Started,
    PromptSubmitted,
    /// A tool event: the turn is running. It closes an open ask, which hides
    /// one a parallel call left open; the other way round, an ask answered
    /// where the runner cannot see would invite a keystroke nobody asked for.
    ToolActivity,
    /// A dialog the runner will not answer is on screen: the permission pad
    /// answered "none", or an elicitation / agent question was notified.
    Ask(NeedsYouReason),
    /// `Notification{permission_prompt}`: the CLI saying a dialog is still
    /// open, six seconds after it appeared (Phase 1). It repeats the pad's ask
    /// when there was one, whatever that ask was for.
    PermissionPrompt,
    /// The pad answered the ask itself.
    AskAnswered,
    /// `Notification{idle_prompt}`.
    IdlePrompt,
    /// `Stop`.
    TurnEnded,
    /// `StopFailure`, which replaces `Stop`.
    TurnFailed(FailureWord),
    CompactStarted,
    CompactEnded,
    /// `SessionEnd`.
    Ended(EndReason),
}

/// An observation from a source below the hooks: the state it asserts.
/// [`Source::Hook`] is not expressible here, so nothing can claim it without
/// going through [`VerdictSlot::observe_hook`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reading {
    Sideband(AgentState),
    Registry(AgentState),
    /// A new record appeared in the transcript.
    Transcript,
    ScreenStability {
        busy: bool,
    },
    Regex(AgentState),
}

impl Reading {
    pub const fn source(self) -> Source {
        match self {
            Reading::Sideband(_) => Source::Sideband,
            Reading::Registry(_) => Source::Registry,
            Reading::Transcript => Source::Transcript,
            Reading::ScreenStability { .. } => Source::ScreenStability,
            Reading::Regex(_) => Source::Regex,
        }
    }

    const fn state(self) -> AgentState {
        match self {
            Reading::Sideband(s) | Reading::Registry(s) | Reading::Regex(s) => s,
            Reading::Transcript | Reading::ScreenStability { busy: true } => AgentState::Working,
            Reading::ScreenStability { busy: false } => AgentState::TurnEnded,
        }
    }
}

/// The rendered grid, for rule 6 only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GridIdle {
    Idle { since: Timestamp },
    Busy,
    Unknown,
}

// ---------------------------------------------------------------------------
// The verdict
// ---------------------------------------------------------------------------

/// A lower source disagreeing with the verdict: recorded, never obeyed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Disagreement {
    Contradiction {
        higher: Source,
        lower: Source,
        lower_state: AgentState,
    },
    QuietWhileWorking {
        grid_idle_since: Timestamp,
    },
}

/// The merged answer for one terminal. `source`, `since` and `confidence` are
/// `None` exactly when `state` is [`AgentState::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Verdict {
    pub state: AgentState,
    pub source: Option<Source>,
    pub since: Option<Timestamp>,
    pub confidence: Option<Confidence>,
    pub disagreement: Option<Disagreement>,
}

impl Verdict {
    pub const UNKNOWN: Verdict = Verdict {
        state: AgentState::Unknown,
        source: None,
        since: None,
        confidence: None,
        disagreement: None,
    };

    /// The one question a keystroke writer may ask: a permission ask the agent
    /// reported about itself and nothing has withdrawn.
    pub fn is_authoritative_permission_ask(&self) -> bool {
        self.state
            == AgentState::NeedsYou {
                reason: NeedsYouReason::Permission,
            }
            && self.confidence == Some(Confidence::Authoritative)
            && self.source == Some(Source::Hook)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Level {
    state: AgentState,
    /// When the level began, on the source's own clock.
    since: Timestamp,
    /// The latest moment the source spoke FOR (its own clock).
    reported: Timestamp,
    /// When the runner last heard it (freshness).
    seen: Timestamp,
}

impl Level {
    fn fresh(&self, source: Source, now: Timestamp) -> bool {
        now.since(self.seen) <= source.freshness()
    }
}

/// What the hooks said that the kernel state has no axis for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct HookEvidence {
    started: bool,
    failed: Option<FailureWord>,
    ended: Option<EndReason>,
    idle_prompt: bool,
    /// A compaction that began inside a turn: its end resumes the turn.
    compacting_turn: bool,
    /// The open ask came from the pad and the CLI has not repeated it yet.
    repeat_due: bool,
    /// What the pad last asked for, kept while tool events run beside the
    /// dialog: they may belong to a parallel call and leave it open.
    asked: Option<NeedsYouReason>,
}

/// How soon after a human's answer the CLI's notice of that same dialog can
/// still arrive.
const REPEAT_GRACE: Dur = Dur(1_000);

/// One terminal's verdict slot. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerdictSlot {
    caps: StateCapabilities,
    state: SessionState,
    hook: HookEvidence,
    levels: [Option<Level>; 6],
    last_submit: Option<Timestamp>,
    grid: Option<(GridIdle, Timestamp)>,
}

impl VerdictSlot {
    pub fn new(session_id: impl Into<String>, caps: StateCapabilities, now: Timestamp) -> Self {
        Self {
            caps,
            state: SessionState::unread(session_id, now),
            hook: HookEvidence::default(),
            levels: [None; 6],
            last_submit: None,
            grid: None,
        }
    }

    /// When the runner last heard `source`, if ever.
    pub fn last_seen(&self, source: Source) -> Option<Timestamp> {
        self.levels[source.index()].map(|l| l.seen)
    }

    /// The state `source` last asserted and when it last spoke for it: one
    /// source's own history, NOT the verdict.
    pub fn last_reported(&self, source: Source) -> Option<(AgentState, Timestamp)> {
        self.levels[source.index()].map(|l| (l.state, l.reported))
    }

    /// Fold one hook signal, in the order the caller offers them; `now` never
    /// moves a level backwards.
    pub fn observe_hook(&mut self, signal: HookSignal, now: Timestamp) {
        let prev = self.levels[Source::Hook.index()];
        let at = prev.map_or(now, |p| now.max(p.reported));
        // The CLI's notice of a dialog the human just answered is late news of
        // the same ask. A longer-answered one is still open: the keystroke
        // that looked like an answer was not.
        let repeat = signal == HookSignal::PermissionPrompt
            && self.hook.repeat_due
            && prev
                .and_then(|p| self.answered(&p))
                .is_none_or(|submit| at.since(submit) <= REPEAT_GRACE);
        for kind in self.translate(signal, at) {
            // One event per fold, so `seq` has nothing to order.
            self.state = fold(self.state.clone(), &[Event { at, seq: 0, kind }]);
        }
        let state = project_hook(&self.state, self.hook);
        let same = prev
            .filter(|p| p.state == state)
            .filter(|p| repeat || self.answered(p).is_none());
        self.levels[Source::Hook.index()] = Some(Level {
            state,
            since: same.map_or(at, |p| p.since),
            reported: at,
            seen: now,
        });
    }

    /// The one translation of a hook signal into kernel events.
    fn translate(&mut self, signal: HookSignal, at: Timestamp) -> Vec<EventKind> {
        let clear = EventKind::InputRead(Input::Clear);
        let was = self.hook;
        // An answered dialog has no closing event of its own.
        let answered = self.levels[Source::Hook.index()]
            .is_some_and(|l| self.answered(&l).is_some())
            && matches!(self.state.input.value, Input::Dialog { .. });
        // Every signal supersedes the last failure, end and idle notice, except
        // a compaction and an idle notice, which happen beside them.
        if !matches!(
            signal,
            HookSignal::CompactStarted | HookSignal::CompactEnded | HookSignal::IdlePrompt
        ) {
            self.hook = HookEvidence::default();
        }
        self.hook.started = true;
        match signal {
            HookSignal::Started => {
                let unread = Unk::new("activity", "the session has not been prompted");
                vec![EventKind::ActivityRead(Activity::Unknown(unread)), clear]
            }
            HookSignal::PromptSubmitted => vec![EventKind::TurnStart, clear],
            HookSignal::ToolActivity | HookSignal::AskAnswered => {
                // Either may belong to a parallel call beside an open dialog.
                self.hook.asked = was.asked;
                vec![EventKind::ActivityRead(Activity::Turn), clear]
            }
            HookSignal::Ask(reason) => {
                self.hook.repeat_due = true;
                self.hook.asked = Some(reason);
                vec![self.ask(reason.dialog(), at)]
            }
            HookSignal::PermissionPrompt => {
                // A repeat of an open question must not turn it into a
                // permission ask, which a keystroke writer would answer.
                let open = self.levels[Source::Hook.index()]
                    .is_some_and(|l| was.repeat_due || self.answered(&l).is_none());
                let kind = match &self.state.input.value {
                    Input::Dialog { kind, .. } if open => kind.clone(),
                    _ => was.asked.unwrap_or(NeedsYouReason::Permission).dialog(),
                };
                self.hook.asked = Some(NeedsYouReason::of_dialog(&kind));
                vec![self.ask(kind, at)]
            }
            HookSignal::IdlePrompt => {
                self.hook.idle_prompt = true;
                // The CLI is at its prompt, so the turn is over even when no
                // `Stop` said so (an interrupt is not known to send one). An open dialog it
                // is still showing stays.
                let dialog = matches!(self.state.input.value, Input::Dialog { .. });
                if dialog && !answered {
                    Vec::new()
                } else {
                    vec![EventKind::TurnEnd, clear]
                }
            }
            HookSignal::TurnEnded => vec![EventKind::TurnEnd, clear],
            HookSignal::TurnFailed(word) => {
                self.hook.failed = Some(word);
                // The hook names an error and neither a reset nor an account,
                // so this state's P axis stays unread.
                let unread = Unk::new("stop_failure", word.0);
                vec![EventKind::StopFailure(Parked::Unknown(unread)), clear]
            }
            HookSignal::CompactStarted => {
                self.hook.compacting_turn = answered || self.state.activity.value == Activity::Turn;
                let settled = answered.then_some(clear);
                settled
                    .into_iter()
                    .chain([EventKind::CompactStart])
                    .collect()
            }
            HookSignal::CompactEnded => {
                self.hook.compacting_turn = false;
                let resumed = (was.compacting_turn || answered)
                    .then_some(EventKind::ActivityRead(Activity::Turn));
                let settled = answered.then_some(clear);
                [EventKind::CompactEnd]
                    .into_iter()
                    .chain(resumed)
                    .chain(settled)
                    .collect()
            }
            HookSignal::Ended(why) => {
                self.hook.ended = Some(why);
                vec![clear]
            }
        }
    }

    /// An open dialog, keeping the start of the same one already open.
    fn ask(&self, kind: DialogKind, at: Timestamp) -> EventKind {
        let since = match &self.state.input.value {
            Input::Dialog { kind: open, since } if *open == kind => *since,
            _ => at,
        };
        EventKind::InputRead(Input::Dialog { kind, since })
    }

    /// Offer a lower source's reading. `at` is when the source says it became
    /// true. An `Unknown` reading asserts nothing and is dropped (`false`).
    pub fn observe(&mut self, reading: Reading, at: Timestamp, now: Timestamp) -> bool {
        let state = reading.state();
        if state == AgentState::Unknown {
            return false;
        }
        let source = reading.source();
        let prev = self.levels[source.index()];
        // Monotonic per source: a report stamped before the last one (a clock
        // step) is clamped forward, never dropped, so no edge is lost.
        let at = prev.map_or(at.min(now), |p| at.min(now).max(p.reported));
        let same = prev
            .filter(|p| p.state == state)
            .filter(|p| self.continues(source, p, at, now));
        self.levels[source.index()] = Some(Level {
            state,
            since: same.map_or(at, |p| p.since),
            reported: at,
            seen: now,
        });
        true
    }

    fn continues(&self, source: Source, prev: &Level, at: Timestamp, now: Timestamp) -> bool {
        if source.is_pulse() {
            return prev.fresh(source, now);
        }
        // A re-offered reading of an ask the human answered is the same ask
        // unless the source dates it after the answer.
        self.answered(prev).is_none_or(|submit| at <= submit)
    }

    /// The submit that answered `level`'s ask, if one did.
    fn answered(&self, level: &Level) -> Option<Timestamp> {
        let AgentState::NeedsYou { reason } = level.state else {
            return None;
        };
        self.last_submit
            .filter(|s| *s > level.since && reason != NeedsYouReason::IdlePrompt)
    }

    /// The human submitted input at `at`. Never moves backwards.
    pub fn observe_submit(&mut self, at: Timestamp, now: Timestamp) {
        self.last_submit = self.last_submit.max(Some(at.min(now)));
    }

    pub fn observe_grid(&mut self, grid: GridIdle, now: Timestamp) {
        self.grid = Some((grid, now));
    }

    /// The merged verdict at `now`. Pure.
    pub fn verdict(&self, now: Timestamp) -> Verdict {
        let mut best: Option<(Source, Level)> = None;
        for source in Source::ALL {
            let Some(level) = self.live(source, now) else {
                continue;
            };
            let blocked = best.is_some_and(|(higher, hl)| {
                let expressible = level
                    .state
                    .class()
                    .is_some_and(|c| self.caps.can_express(higher, c));
                // Whatever runs in a pane after its agent ended is news the
                // ended agent cannot report. A transcript's last write is not.
                let successor = matches!(hl.state, AgentState::Ended { .. })
                    && matches!(
                        level.state,
                        AgentState::Working | AgentState::NeedsYou { .. }
                    )
                    && source != Source::Transcript;
                if successor {
                    // Its screen going quiet ends it: a shell printed and
                    // is back at its prompt.
                    let quiet = self.live(Source::ScreenStability, now).is_some_and(|s| {
                        s.state == AgentState::TurnEnded && s.reported >= level.reported
                    });
                    level.reported <= hl.reported || quiet
                } else {
                    level.since <= hl.reported || (hl.fresh(higher, now) && expressible)
                }
            });
            if !blocked {
                best = Some((source, level));
            }
        }
        let Some((source, level)) = best else {
            return Verdict::UNKNOWN;
        };

        let (state, since, mut confidence) = match self.answered(&level) {
            Some(submit) => (AgentState::Working, submit, Confidence::Inferred),
            None => (level.state, level.since, source.confidence()),
        };

        // Rule 8.
        let registry_busy = self.levels[Source::Registry.index()].filter(|r| {
            source > Source::Registry
                && matches!(state, AgentState::NeedsYou { .. })
                && r.state == AgentState::Working
                && r.reported > level.since
                && r.fresh(Source::Registry, now)
        });
        if registry_busy.is_some() {
            confidence = Confidence::Inferred;
        }
        let contradiction = registry_busy
            .map(|r| (Source::Registry, r))
            .or_else(|| {
                Source::ALL
                    .into_iter()
                    .filter(|s| *s < source)
                    .filter_map(|s| Some((s, self.live(s, now)?)))
                    .find(|(s, l)| l.fresh(*s, now) && !l.state.agrees_with(state))
            })
            .map(|(lower, l)| Disagreement::Contradiction {
                higher: source,
                lower,
                lower_state: l.state,
            });
        let quiet = (state == AgentState::Working && confidence == Confidence::Authoritative)
            .then(|| self.quiet_since(since, now))
            .flatten()
            .map(|grid_idle_since| Disagreement::QuietWhileWorking { grid_idle_since });

        Verdict {
            state,
            source: Some(source),
            since: Some(since),
            confidence: Some(confidence),
            disagreement: contradiction.or(quiet),
        }
    }

    fn live(&self, source: Source, now: Timestamp) -> Option<Level> {
        self.levels[source.index()].filter(|l| !source.is_pulse() || l.fresh(source, now))
    }

    fn quiet_since(&self, working_since: Timestamp, now: Timestamp) -> Option<Timestamp> {
        let (GridIdle::Idle { since }, grid_at) = self.grid? else {
            return None;
        };
        let fresh = now.since(grid_at) <= CONTEXT_TTL;
        let quiet = now.since(since.max(working_since)) > QUIET_WHILE_WORKING_AFTER;
        (fresh && quiet).then_some(since)
    }
}

/// The hook level: a projection of the folded state and its evidence.
fn project_hook(s: &SessionState, e: HookEvidence) -> AgentState {
    if let Some(why) = e.ended {
        return AgentState::Ended { why };
    }
    if let Input::Dialog { kind, .. } = &s.input.value {
        return AgentState::NeedsYou {
            reason: NeedsYouReason::of_dialog(kind),
        };
    }
    if let Some(kind) = e.failed {
        return AgentState::Failed { kind };
    }
    match &s.activity.value {
        Activity::Turn | Activity::Compacting { .. } | Activity::Delegated { .. } => {
            AgentState::Working
        }
        _ if e.idle_prompt => AgentState::NeedsYou {
            reason: NeedsYouReason::IdlePrompt,
        },
        Activity::Idle { .. } | Activity::ShellPinned { .. } => AgentState::TurnEnded,
        Activity::Unknown(_) => AgentState::Starting,
    }
}

#[cfg(test)]
mod tests;
