//! Tests of the verdict's rules (numbers refer to the module docs).

use super::*;

const T0: u64 = 1_000_000;
const RATE_LIMITED: FailureWord = FailureWord("rate_limited");
const ASK: HookSignal = HookSignal::Ask(NeedsYouReason::Permission);

fn t(ms: u64) -> Timestamp {
    Timestamp(T0 + ms)
}

/// Every source expresses every class.
fn all() -> StateCapabilities {
    Source::ALL
        .into_iter()
        .fold(StateCapabilities::none(), |c, s| {
            c.with(s, &StateClass::ALL)
        })
}

fn slot(caps: StateCapabilities) -> VerdictSlot {
    VerdictSlot::new("s", caps, t(0))
}

fn claim(v: &mut VerdictSlot, source: Source, working: bool, at: Timestamp) {
    let state = if working {
        AgentState::Working
    } else {
        AgentState::TurnEnded
    };
    let reading = match source {
        Source::Hook => {
            let signal = if working {
                HookSignal::PromptSubmitted
            } else {
                HookSignal::TurnEnded
            };
            return v.observe_hook(signal, at);
        }
        Source::Sideband => Reading::Sideband(state),
        Source::Registry => Reading::Registry(state),
        Source::Transcript => Reading::Transcript,
        Source::ScreenStability => Reading::ScreenStability { busy: working },
        Source::Regex => Reading::Regex(state),
    };
    assert!(v.observe(reading, at, at));
}

/// Every (higher, lower) pair, with a claim for each that contradicts the
/// other (a pulse can only say "working").
fn pairs() -> Vec<(Source, Source, bool)> {
    let mut out = Vec::new();
    for (i, h) in Source::ALL.into_iter().enumerate() {
        for l in Source::ALL.into_iter().skip(i + 1) {
            out.push((h, l, !l.is_pulse()));
        }
    }
    assert_eq!(out.len(), 15);
    out
}

fn state_of(working: bool) -> AgentState {
    if working {
        AgentState::Working
    } else {
        AgentState::TurnEnded
    }
}

#[test]
fn verdict_source_order_is_total_with_the_hook_highest() {
    for w in Source::ALL.windows(2) {
        assert!(w[0] > w[1]);
        assert!(w[0].freshness() >= w[1].freshness());
    }
}

#[test]
fn verdict_precedence_table_fresh_higher_wins_and_the_lower_is_recorded() {
    for (h, l, h_working) in pairs() {
        let mut v = slot(all());
        claim(&mut v, h, h_working, t(0));
        claim(&mut v, l, !h_working, t(10));
        let got = v.verdict(t(20));
        assert_eq!(got.state, state_of(h_working), "{h:?} over {l:?}");
        assert_eq!(got.source, Some(h));
        assert_eq!(got.confidence, Some(h.confidence()));
        assert_eq!(
            got.disagreement,
            Some(Disagreement::Contradiction {
                higher: h,
                lower: l,
                lower_state: state_of(!h_working)
            })
        );
    }
}

#[test]
fn verdict_precedence_table_a_stale_higher_lets_a_newer_lower_fill() {
    for (h, l, h_working) in pairs() {
        let mut v = slot(all());
        claim(&mut v, h, h_working, t(0));
        let late = h.freshness().0 + 1;
        claim(&mut v, l, !h_working, t(late));
        let got = v.verdict(t(late));
        assert_eq!(got.source, Some(l), "stale {h:?} lets {l:?} fill");
        assert_eq!(got.state, state_of(!h_working));
        assert_eq!(got.since, Some(t(late)));
    }
}

#[test]
fn verdict_an_older_lower_edge_never_overrides_a_stale_higher() {
    let mut v = slot(all());
    claim(&mut v, Source::Regex, false, t(0));
    claim(&mut v, Source::Hook, true, t(5));
    let got = v.verdict(t(5 + HOOK_TTL.0 + 1));
    assert_eq!(
        (got.state, got.source),
        (AgentState::Working, Some(Source::Hook))
    );
    assert_eq!(
        got.disagreement, None,
        "stale history is not a disagreement"
    );
}

#[test]
fn verdict_any_source_alone_sets_the_state() {
    for s in Source::ALL {
        let mut v = slot(all());
        claim(&mut v, s, true, t(0));
        let got = v.verdict(t(1));
        assert_eq!((got.state, got.source), (AgentState::Working, Some(s)));
    }
}

#[test]
fn verdict_a_stale_pulse_says_nothing() {
    let mut v = slot(all());
    claim(&mut v, Source::Transcript, true, t(0));
    assert_eq!(v.verdict(t(POLLED_TTL.0)).state, AgentState::Working);
    assert_eq!(v.verdict(t(POLLED_TTL.0 + 1)), Verdict::UNKNOWN);
}

#[test]
fn verdict_a_missing_capability_lets_the_screen_answer_labelled_fallback() {
    let ask = Reading::Regex(AgentState::NeedsYou {
        reason: NeedsYouReason::Permission,
    });
    let no_waiting = StateCapabilities::fallback_only()
        .with(Source::Hook, &[StateClass::Working, StateClass::TurnEnded]);
    let mut v = slot(no_waiting);
    claim(&mut v, Source::Hook, true, t(0));
    v.observe(ask, t(10), t(10));
    let got = v.verdict(t(20));
    assert_eq!(got.source, Some(Source::Regex));
    assert_eq!(got.confidence, Some(Confidence::Fallback));
    assert!(!got.is_authoritative_permission_ask());

    let mut v = slot(all());
    claim(&mut v, Source::Hook, true, t(0));
    v.observe(ask, t(10), t(10));
    assert_eq!(v.verdict(t(20)).source, Some(Source::Hook));
}

#[test]
fn verdict_stop_failure_without_a_stop_ends_working() {
    let mut v = slot(all());
    v.observe_hook(HookSignal::PromptSubmitted, t(0));
    v.observe_hook(HookSignal::TurnFailed(RATE_LIMITED), t(100));
    let got = v.verdict(t(200));
    assert_eq!(got.state, AgentState::Failed { kind: RATE_LIMITED });
    assert_eq!(got.since, Some(t(100)));
    assert_eq!(got.confidence, Some(Confidence::Authoritative));
    // It never decays back, and an idle notice does not hide it.
    assert_ne!(v.verdict(t(HOOK_TTL.0 * 10)).state, AgentState::Working);
    v.observe_hook(HookSignal::IdlePrompt, t(300));
    assert_eq!(
        v.verdict(t(301)).state,
        AgentState::Failed { kind: RATE_LIMITED }
    );
    v.observe_hook(HookSignal::PromptSubmitted, t(400));
    assert_eq!(v.verdict(t(401)).state, AgentState::Working);
}

#[test]
fn verdict_the_pad_answering_none_is_an_ask_and_allow_is_not() {
    let mut v = slot(all());
    v.observe_hook(HookSignal::PromptSubmitted, t(0));
    v.observe_hook(HookSignal::AskAnswered, t(10));
    assert_eq!(v.verdict(t(11)).state, AgentState::Working);
    assert_eq!(v.verdict(t(11)).since, Some(t(0)), "the turn never paused");
    v.observe_hook(ASK, t(20));
    assert!(v.verdict(t(21)).is_authoritative_permission_ask());
}

#[test]
fn verdict_every_later_turn_event_clears_an_ask() {
    for signal in [
        HookSignal::AskAnswered,
        HookSignal::ToolActivity,
        HookSignal::PromptSubmitted,
        HookSignal::TurnEnded,
        HookSignal::TurnFailed(RATE_LIMITED),
        HookSignal::Started,
        HookSignal::Ended(EndReason::Other),
    ] {
        let mut v = slot(all());
        v.observe_hook(ASK, t(0));
        v.observe_hook(signal, t(10));
        let got = v.verdict(t(11));
        assert_ne!(got.state.class(), Some(StateClass::NeedsYou), "{signal:?}");
    }
}

#[test]
fn verdict_the_notification_alone_is_an_ask_and_repeats_are_the_same_one() {
    let mut v = slot(all());
    v.observe_hook(HookSignal::PermissionPrompt, t(0));
    assert!(v.verdict(t(1)).is_authoritative_permission_ask());

    let mut v = slot(all());
    v.observe_hook(ASK, t(0));
    v.observe_hook(HookSignal::PermissionPrompt, t(6_000));
    let got = v.verdict(t(6_001));
    assert!(got.is_authoritative_permission_ask());
    assert_eq!(got.since, Some(t(0)));
}

#[test]
fn verdict_a_human_submit_answers_the_ask_and_a_new_ask_is_new() {
    let mut v = slot(all());
    v.observe_hook(ASK, t(0));
    v.observe_submit(Timestamp(T0 - 1), t(1));
    assert!(v.verdict(t(2)).is_authoritative_permission_ask());
    v.observe_submit(t(5_500), t(5_510));
    let got = v.verdict(t(5_520));
    assert_eq!(got.state, AgentState::Working);
    assert_eq!(got.confidence, Some(Confidence::Inferred));
    assert_eq!(got.since, Some(t(5_500)));

    // The CLI's late repeat of the answered ask is not a new one...
    v.observe_hook(HookSignal::PermissionPrompt, t(6_000));
    assert_eq!(v.verdict(t(6_001)).state, AgentState::Working);
    // ...but a second notification with no ask before it is.
    v.observe_hook(HookSignal::PermissionPrompt, t(9_000));
    assert!(v.verdict(t(9_001)).is_authoritative_permission_ask());

    v.observe_submit(t(9_500), t(9_500));
    v.observe_hook(ASK, t(9_600));
    let got = v.verdict(t(9_601));
    assert!(got.is_authoritative_permission_ask());
    assert_eq!(got.since, Some(t(9_600)));
}

/// A key that did not close the dialog: the CLI's notice six seconds on says
/// it is still open.
#[test]
fn verdict_a_stray_key_does_not_hide_an_open_dialog() {
    let mut v = slot(all());
    v.observe_hook(ASK, t(0));
    v.observe_submit(t(50), t(50));
    v.observe_hook(HookSignal::PermissionPrompt, t(6_000));
    let got = v.verdict(t(6_001));
    assert!(got.is_authoritative_permission_ask());
    assert_eq!(got.since, Some(t(6_000)));
}

/// An answered dialog has no closing event, so what happens BESIDE a turn must
/// not bring it back as a new ask a keystroke writer would answer.
#[test]
fn verdict_an_answered_ask_is_not_revived() {
    let idle = AgentState::NeedsYou {
        reason: NeedsYouReason::IdlePrompt,
    };
    for (signal, then) in [
        (HookSignal::CompactStarted, AgentState::Working),
        (HookSignal::CompactEnded, AgentState::Working),
        (HookSignal::IdlePrompt, idle),
    ] {
        let mut v = slot(all());
        v.observe_hook(ASK, t(0));
        v.observe_submit(t(50), t(50));
        v.observe_hook(signal, t(10_000));
        assert_eq!(v.verdict(t(10_001)).state, then, "{signal:?}");

        // Partner: an UNANSWERED one stays open beside the same signal.
        let mut v = slot(all());
        v.observe_hook(ASK, t(0));
        v.observe_hook(signal, t(10_000));
        let got = v.verdict(t(10_001));
        assert!(got.is_authoritative_permission_ask(), "{signal:?}");
        assert_eq!(got.since, Some(t(0)), "{signal:?}");
    }
}

/// Should an interrupt send no `Stop`, the idle notice ends the turn.
#[test]
fn verdict_the_idle_notice_ends_an_interrupted_turn() {
    let mut v = slot(all());
    v.observe_hook(HookSignal::PromptSubmitted, t(0));
    v.observe_hook(HookSignal::IdlePrompt, t(60_000));
    let reason = NeedsYouReason::IdlePrompt;
    assert_eq!(v.verdict(t(60_001)).state, AgentState::NeedsYou { reason });
}

#[test]
fn verdict_a_question_is_never_turned_into_a_permission_ask() {
    let question = NeedsYouReason::Question;
    let mut v = slot(all());
    v.observe_hook(HookSignal::Ask(question), t(0));
    for at in [6_000, 7_000] {
        v.observe_hook(HookSignal::PermissionPrompt, t(at));
        let got = v.verdict(t(at + 1));
        assert_eq!(got.state, AgentState::NeedsYou { reason: question });
        assert_eq!(got.since, Some(t(0)));
        assert!(!got.is_authoritative_permission_ask());
    }
    // A parallel call's tool event closes it on the record, not on screen.
    v.observe_hook(HookSignal::ToolActivity, t(8_000));
    v.observe_hook(HookSignal::PermissionPrompt, t(9_000));
    let got = v.verdict(t(9_001)).state;
    assert_eq!(got, AgentState::NeedsYou { reason: question });
    // A sideband ask says nothing about permission either.
    let mut v = slot(all());
    let reason = NeedsYouReason::Permission;
    v.observe(
        Reading::Sideband(AgentState::NeedsYou { reason }),
        t(0),
        t(0),
    );
    assert!(!v.verdict(t(1)).is_authoritative_permission_ask());
}

#[test]
fn verdict_a_newer_registry_busy_withdraws_authority_and_never_grants_it() {
    let busy = Reading::Registry(AgentState::Working);
    let mut v = slot(all());
    v.observe(busy, t(0), t(0));
    v.observe_hook(ASK, t(10));
    // The poller re-reads the same status, still dated before the ask.
    v.observe(busy, t(0), t(20));
    assert!(v.verdict(t(21)).is_authoritative_permission_ask());

    let mut v = slot(all());
    v.observe(Reading::Registry(AgentState::TurnEnded), t(0), t(0));
    v.observe_hook(ASK, t(10));
    v.observe(busy, t(30), t(35));
    let got = v.verdict(t(36));
    assert_eq!(got.state.class(), Some(StateClass::NeedsYou));
    assert_eq!(got.confidence, Some(Confidence::Inferred));
    assert!(!got.is_authoritative_permission_ask());
    assert_eq!(
        got.disagreement,
        Some(Disagreement::Contradiction {
            higher: Source::Hook,
            lower: Source::Registry,
            lower_state: AgentState::Working
        })
    );
}

#[test]
fn verdict_compaction_inside_a_turn_resumes_it_and_outside_it_does_not() {
    let mut v = slot(all());
    v.observe_hook(HookSignal::PromptSubmitted, t(0));
    v.observe_hook(HookSignal::CompactStarted, t(10));
    v.observe_hook(HookSignal::CompactEnded, t(20));
    let got = v.verdict(t(21));
    assert_eq!((got.state, got.since), (AgentState::Working, Some(t(0))));

    v.observe_hook(HookSignal::TurnEnded, t(30));
    v.observe_hook(HookSignal::CompactStarted, t(40));
    assert_eq!(v.verdict(t(41)).state, AgentState::Working);
    v.observe_hook(HookSignal::CompactEnded, t(50));
    assert_eq!(v.verdict(t(51)).state, AgentState::TurnEnded);
}

#[test]
fn verdict_the_session_edges() {
    let mut v = slot(all());
    v.observe_hook(HookSignal::Started, t(0));
    assert_eq!(v.verdict(t(1)).state, AgentState::Starting);
    v.observe_hook(HookSignal::TurnEnded, t(10));
    v.observe_hook(HookSignal::IdlePrompt, t(20));
    let reason = NeedsYouReason::IdlePrompt;
    assert_eq!(v.verdict(t(21)).state, AgentState::NeedsYou { reason });
    // A draft typed into an idle prompt starts no turn.
    v.observe_submit(t(25), t(25));
    assert_eq!(v.verdict(t(26)).state, AgentState::NeedsYou { reason });
    let why = EndReason::from_wire("clear");
    v.observe_hook(HookSignal::Ended(why), t(30));
    assert_eq!(v.verdict(t(31)).state, AgentState::Ended { why });
    v.observe_hook(HookSignal::Started, t(40));
    assert_eq!(v.verdict(t(41)).state, AgentState::Starting);
}

#[test]
fn verdict_quiet_while_working_is_recorded_and_never_overrides() {
    let now = t(QUIET_WHILE_WORKING_AFTER.0 + 1_001);
    let idle = GridIdle::Idle { since: t(1_000) };
    let base = |grid| {
        let mut v = slot(all());
        v.observe_hook(HookSignal::PromptSubmitted, t(0));
        v.observe_grid(grid, now);
        v
    };
    let v = base(idle);
    let got = v.verdict(now);
    assert_eq!(got.state, AgentState::Working);
    let quiet = Disagreement::QuietWhileWorking {
        grid_idle_since: t(1_000),
    };
    assert_eq!(got.disagreement, Some(quiet));
    assert_eq!(v.verdict(now.minus(Dur::ms(1))).disagreement, None);
    let later = now.plus(CONTEXT_TTL).plus(Dur::ms(1));
    assert_eq!(v.verdict(later).disagreement, None, "stale grid");
    for grid in [GridIdle::Busy, GridIdle::Unknown] {
        assert_eq!(base(grid).verdict(now).disagreement, None);
    }
}

#[test]
fn verdict_a_backward_clock_step_keeps_the_edge() {
    let mut v = slot(all());
    v.observe_hook(HookSignal::PromptSubmitted, t(10_000));
    v.observe_hook(HookSignal::TurnEnded, t(4_000));
    let got = v.verdict(t(10_001));
    assert_eq!(
        (got.state, got.since),
        (AgentState::TurnEnded, Some(t(10_000)))
    );

    let mut v = slot(all());
    claim(&mut v, Source::Regex, true, t(10_000));
    claim(&mut v, Source::Regex, false, t(4_000));
    assert_eq!(v.verdict(t(10_001)).state, AgentState::TurnEnded);
}

// ---------------------------------------------------------------------------
// Properties
// ---------------------------------------------------------------------------

/// Deterministic xorshift (the crate has no proptest).
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Context that is not an observation of the agent's state.
fn context(v: &mut VerdictSlot, r: &mut Rng, now: Timestamp) {
    let past = Timestamp(r.below(now.0 + 1_000));
    match r.below(3) {
        0 => v.observe_submit(past, now),
        1 => v.observe_grid(GridIdle::Idle { since: past }, now),
        _ => {
            let nothing = AgentState::Unknown;
            assert!(!v.observe(Reading::Regex(nothing), past, now));
            assert!(!v.observe(Reading::Registry(nothing), past, now));
        }
    }
}

fn observation(v: &mut VerdictSlot, r: &mut Rng, now: Timestamp) {
    let reasons = [
        NeedsYouReason::Permission,
        NeedsYouReason::Question,
        NeedsYouReason::Unspecified,
    ];
    let reason = reasons[r.below(3) as usize];
    let signals = [
        HookSignal::Started,
        HookSignal::PromptSubmitted,
        HookSignal::ToolActivity,
        HookSignal::Ask(reason),
        HookSignal::PermissionPrompt,
        HookSignal::AskAnswered,
        HookSignal::IdlePrompt,
        HookSignal::TurnEnded,
        HookSignal::TurnFailed(RATE_LIMITED),
        HookSignal::CompactStarted,
        HookSignal::CompactEnded,
        HookSignal::Ended(EndReason::Clear),
    ];
    let states = [
        AgentState::Working,
        AgentState::TurnEnded,
        AgentState::NeedsYou { reason },
    ];
    let state = states[r.below(3) as usize];
    let at = Timestamp(now.0 + r.below(2_000) - 1_000);
    let reading = match r.below(6) {
        0 | 1 => return v.observe_hook(signals[r.below(12) as usize], at),
        2 => Reading::Sideband(state),
        3 => Reading::Registry(state),
        4 => Reading::Transcript,
        _ => Reading::Regex(state),
    };
    assert!(v.observe(reading, at, now));
}

#[test]
fn verdict_property_no_observation_is_unknown() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..500 {
        let mut v = slot(all());
        let mut now = T0;
        for _ in 0..r.below(40) {
            now += r.below(HOOK_TTL.0);
            context(&mut v, &mut r, Timestamp(now));
            assert_eq!(v.verdict(Timestamp(now)), Verdict::UNKNOWN);
        }
    }
}

#[test]
fn verdict_property_is_pure_well_formed_and_authority_is_the_hooks() {
    let mut r = Rng(0xD1B5_4A32_D192_ED03);
    let mut authoritative = 0;
    for round in 0..500 {
        let caps = [all(), StateCapabilities::fallback_only()][round % 2];
        let mut v = slot(caps);
        let mut now = T0;
        for _ in 0..r.below(60) {
            now += r.below(20 * 60_000);
            let at = Timestamp(now);
            if r.below(2) == 0 {
                context(&mut v, &mut r, at);
            } else {
                observation(&mut v, &mut r, at);
            }
            let got = v.verdict(at);
            assert_eq!(got, v.clone().verdict(at));
            let unknown = got.state == AgentState::Unknown;
            assert_eq!(unknown, got.source.is_none());
            assert_eq!(unknown, got.since.is_none());
            assert_eq!(unknown, got.confidence.is_none());
            if got.is_authoritative_permission_ask() {
                authoritative += 1;
                // The hook's own level says so, and no submit followed it.
                let hook = v.levels[Source::Hook.index()].expect("a hook spoke");
                assert_eq!(hook.state, got.state);
                assert!(v.last_submit.is_none_or(|s| s <= hook.since));
            }
        }
    }
    assert!(authoritative > 0, "the property was exercised");
}

/// The pad settling a parallel call leaves the question's dialog a question.
#[test]
fn verdict_a_settled_parallel_call_does_not_make_a_question_a_permission_ask() {
    let question = NeedsYouReason::Question;
    let mut v = slot(all());
    v.observe_hook(HookSignal::Ask(question), t(0));
    v.observe_hook(HookSignal::AskAnswered, t(1_000));
    for at in [6_000, 7_000] {
        v.observe_hook(HookSignal::PermissionPrompt, t(at));
        v.observe_hook(HookSignal::ToolActivity, t(at + 100));
        v.observe_hook(HookSignal::PermissionPrompt, t(at + 200));
        let got = v.verdict(t(at + 201));
        assert_eq!(got.state, AgentState::NeedsYou { reason: question });
    }
}

/// `busy` before a first ask and still, freshly dated, `busy` after a second.
#[test]
fn verdict_a_repeated_busy_withdraws_authority_from_a_later_ask() {
    let busy = Reading::Registry(AgentState::Working);
    let mut v = slot(all());
    v.observe(busy, t(5), t(5));
    v.observe_hook(ASK, t(10));
    assert!(v.verdict(t(11)).is_authoritative_permission_ask());
    v.observe(busy, t(20), t(20));
    assert!(!v.verdict(t(21)).is_authoritative_permission_ask());
}

#[test]
fn verdict_an_ended_agent_does_not_mute_what_runs_there_next() {
    let why = EndReason::Other;
    let mut v = slot(all());
    v.observe(Reading::Regex(AgentState::Working), t(0), t(0));
    v.observe_hook(HookSignal::Ended(why), t(10));
    assert_eq!(v.verdict(t(11)).state, AgentState::Ended { why });
    for quiet in [
        Reading::Transcript,
        Reading::Regex(AgentState::TurnEnded),
        Reading::Registry(AgentState::TurnEnded),
    ] {
        let mut v = v.clone();
        v.observe(quiet, t(20), t(20));
        assert_eq!(v.verdict(t(21)).state, AgentState::Ended { why });
    }
    v.observe(Reading::Regex(AgentState::Working), t(20), t(20));
    let got = v.verdict(t(21));
    assert_eq!(
        (got.state, got.source),
        (AgentState::Working, Some(Source::Regex))
    );
}

#[test]
fn verdict_an_idle_notice_and_an_idle_registry_agree() {
    let mut v = slot(all());
    v.observe_hook(HookSignal::TurnEnded, t(0));
    v.observe_hook(HookSignal::IdlePrompt, t(60_000));
    v.observe(
        Reading::Registry(AgentState::TurnEnded),
        t(60_001),
        t(60_001),
    );
    assert_eq!(v.verdict(t(60_002)).disagreement, None);
}

/// What `/exit` leaves on the screen reads as work until the pane goes quiet.
#[test]
fn verdict_exit_text_does_not_keep_an_ended_agent_working() {
    let why = EndReason::Other;
    let state = |v: &VerdictSlot, at| v.verdict(t(at)).state;
    let quiet = Reading::ScreenStability { busy: false };
    let mut v = slot(all());
    v.observe_hook(HookSignal::Ended(why), t(10));
    v.observe(Reading::Regex(AgentState::Working), t(20), t(20));
    assert_eq!(state(&v, 21), AgentState::Working);
    v.observe(quiet, t(30), t(30));
    assert_eq!(state(&v, 31), AgentState::Ended { why });
    v.observe(Reading::Regex(AgentState::Working), t(40), t(40));
    assert_eq!(state(&v, 41), AgentState::Working);
}
