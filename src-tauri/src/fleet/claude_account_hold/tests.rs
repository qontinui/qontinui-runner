//! Tests of the account hold: the table ([`decide_hold_action`]) row by row, the
//! wire parsing, the memory's answer handling, and the tick driven against a fake
//! coord over HTTP. The arming test drives the loop itself,
//! [`run_account_hold_loop`] (boot-read wait, ticker, per-tick timeout); the
//! other over_http tests call its tick body [`account_hold_tick`] directly. The
//! `main.rs` spawn is not run here; it is pinned by `worker_supervisor`'s
//! source-text test. The fake coord does not check `Authorization`; the bearer
//! choice is covered in `coord_drain_state`'s tests instead (the pure
//! `heartbeat_bearer_scope_with` arms, and a source-text pin that the
//! `me/drain` read and the hold's writes both present it).

#![cfg(test)]

use super::*;
use crate::coord_drain_state::DispatchRole;
use chrono::TimeZone;

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap()
}

fn own_reason() -> String {
    format!("restart-hold:{PREPARE_ID}: {HOLD_REASON}")
}

fn own_lane(until: DateTime<Utc>) -> LaneView {
    LaneView::Drained {
        until: Some(until),
        reason: Some(own_reason()),
    }
}

fn other_lane(until: DateTime<Utc>) -> LaneView {
    LaneView::Drained {
        until: Some(until),
        reason: Some("operator: disk replacement".to_string()),
    }
}

const WORKHORSE: RoleReading = RoleReading::Known(Some(DispatchRole::Workhorse));

/// A runner whose autonomous work needs no Claude login is ready without one:
/// a provider the agentic loop drives, or an ACP agent that can be launched here
/// and is handed no Claude account.
#[test]
fn a_runner_needs_a_claude_account_only_when_nothing_else_can_run() {
    use crate::settings::{AcpAgentSettings, AiProvider, AiSettings};

    let claude_only = AiSettings::default();
    assert_eq!(claude_only.provider, AiProvider::ClaudeCli);
    assert!(!runs_agents_without_claude_account(&claude_only, |_| true));

    for provider in [
        AiProvider::ClaudeApi,
        AiProvider::GeminiCli,
        AiProvider::GeminiApi,
        AiProvider::PiCli,
        AiProvider::OpenAiCompatible,
    ] {
        let settings = AiSettings {
            provider: provider.clone(),
            ..AiSettings::default()
        };
        assert!(
            runs_agents_without_claude_account(&settings, |_| false),
            "{provider:?} work needs no Claude login"
        );
    }

    let ollama = AiSettings {
        provider: AiProvider::Ollama,
        ..AiSettings::default()
    };
    assert!(
        !runs_agents_without_claude_account(&ollama, |_| true),
        "the agentic loop cannot drive Ollama"
    );

    let mut with_acp = AiSettings::default();
    with_acp.acp_agents.insert(
        "gemini".to_string(),
        AcpAgentSettings {
            program: "gemini".to_string(),
            args: Vec::new(),
            env_account_var: None,
        },
    );
    assert!(runs_agents_without_claude_account(&with_acp, |p| p == "gemini"));
    assert!(
        !runs_agents_without_claude_account(&with_acp, |_| false),
        "an ACP entry that cannot be launched runs nothing"
    );
    let gemini = with_acp
        .acp_agents
        .get_mut("gemini")
        .expect("inserted above");
    gemini.env_account_var = Some("  ".to_string());
    assert!(
        runs_agents_without_claude_account(&with_acp, |_| true),
        "a blank variable name hands the agent nothing"
    );
    with_acp
        .acp_agents
        .get_mut("gemini")
        .expect("inserted above")
        .env_account_var = Some("CLAUDE_CONFIG_DIR".to_string());
    assert!(
        !runs_agents_without_claude_account(&with_acp, |_| true),
        "an ACP agent handed the Claude account needs a login"
    );
}

fn read_as(lane: LaneView, role: RoleReading) -> DrainView {
    DrainView::Read { lane, role }
}

fn read(lane: LaneView) -> DrainView {
    read_as(lane, WORKHORSE)
}

/// The drain observation [`lane_of`] turns into `lane`.
fn obs_of(lane: &LaneView) -> DrainObservation {
    match lane {
        LaneView::Clear => DrainObservation::Clear,
        LaneView::Drained { until, reason } => DrainObservation::Drained {
            until: *until,
            reason: reason.clone(),
        },
    }
}

/// Fold a `me/drain` read of `lane`, as the tick does.
fn note(mem: &mut HoldMemory, lane: &LaneView) {
    mem.note_read(&obs_of(lane), lane);
}

fn inputs(ready: bool, drain: DrainView) -> HoldInputs {
    HoldInputs {
        owns_shared_root_state: true,
        ready: Some(ready),
        drain,
        now: t0(),
    }
}

/// A memory that has seen `streak` not-ready readings in a row.
fn streak(n: u32) -> HoldMemory {
    HoldMemory {
        not_ready_streak: n,
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// The table, row by row
// ---------------------------------------------------------------------------

#[test]
fn a_secondary_never_holds() {
    let mut inp = inputs(false, read(LaneView::Clear));
    inp.owns_shared_root_state = false;
    assert_eq!(
        decide_hold_action(&streak(5), &inp),
        HoldAction::Nothing(Idle::Secondary)
    );
    // Not even its own hold is released by a secondary.
    let mut inp = inputs(true, read(own_lane(t0() + chrono::Duration::hours(3))));
    inp.owns_shared_root_state = false;
    assert_eq!(
        decide_hold_action(&HoldMemory::default(), &inp),
        HoldAction::Nothing(Idle::Secondary)
    );
}

#[test]
fn a_runner_that_is_not_enrolled_writes_nothing() {
    assert_eq!(
        decide_hold_action(&streak(5), &inputs(false, DrainView::NotEnrolled)),
        HoldAction::Nothing(Idle::NotEnrolled)
    );
}

#[test]
fn an_unknown_drain_or_an_absent_role_is_never_written() {
    assert_eq!(
        decide_hold_action(&streak(5), &inputs(false, DrainView::Unknown)),
        HoldAction::Nothing(Idle::DrainUnknown)
    );
    assert_eq!(
        decide_hold_action(
            &streak(5),
            &inputs(false, read_as(LaneView::Clear, RoleReading::Unknown))
        ),
        HoldAction::Nothing(Idle::RoleUnread)
    );
    // An own hold behind an unread role is not released either.
    assert_eq!(
        decide_hold_action(
            &HoldMemory::default(),
            &inputs(
                true,
                read_as(
                    own_lane(t0() + chrono::Duration::hours(3)),
                    RoleReading::Unknown
                )
            )
        ),
        HoldAction::Nothing(Idle::RoleUnread)
    );
}

#[test]
fn an_unread_account_predicate_decides_nothing() {
    let mut inp = inputs(false, read(LaneView::Clear));
    inp.ready = None;
    assert_eq!(
        decide_hold_action(&streak(5), &inp),
        HoldAction::Nothing(Idle::ReadinessUnread)
    );
}

#[test]
fn a_bench_or_ci_node_role_already_closes_the_lane() {
    for role in [DispatchRole::Bench, DispatchRole::CiNode] {
        let role = RoleReading::Known(Some(role));
        let short = own_lane(t0() + chrono::Duration::hours(1));
        for (ready, lane) in [
            (false, LaneView::Clear),
            // Not renewed, and not released: the role row precedes both.
            (false, short.clone()),
            (true, short),
        ] {
            assert_eq!(
                decide_hold_action(&streak(5), &inputs(ready, read_as(lane.clone(), role))),
                HoldAction::Nothing(Idle::RoleClosesLane),
                "{role:?} ready={ready} {lane:?}"
            );
        }
    }
}

/// A served role this build cannot spell (`Known(None)`) closes nothing, so every
/// row reads as it does for a workhorse.
#[test]
fn a_role_this_build_does_not_know_is_an_open_lane() {
    let unknown_spelling = RoleReading::Known(None);
    let until = t0() + HOLD_FOR;
    let short = own_lane(t0() + chrono::Duration::hours(1));
    for (ready, lane, want) in [
        (false, LaneView::Clear, HoldAction::Hold { until }),
        (false, short.clone(), HoldAction::Renew { until }),
        (true, short, HoldAction::Release { tenant: None }),
        (true, LaneView::Clear, HoldAction::Nothing(Idle::Ready)),
    ] {
        assert_eq!(
            decide_hold_action(
                &streak(5),
                &inputs(ready, read_as(lane.clone(), unknown_spelling))
            ),
            want,
            "ready={ready} {lane:?}"
        );
    }
}

#[test]
fn one_not_ready_reading_never_holds_and_the_second_does() {
    let mut mem = HoldMemory::default();
    mem.observe_readiness(false);
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::Debouncing)
    );
    mem.observe_readiness(false);
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Hold {
            until: t0() + HOLD_FOR
        }
    );
}

#[test]
fn a_ready_reading_restarts_the_debounce() {
    let mut mem = HoldMemory::default();
    mem.observe_readiness(false);
    mem.observe_readiness(true);
    mem.observe_readiness(false);
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::Debouncing)
    );
}

#[test]
fn an_own_hold_under_six_hours_left_is_renewed_and_never_shortened() {
    let lane = own_lane(t0() + chrono::Duration::hours(5));
    let action = decide_hold_action(&HoldMemory::default(), &inputs(false, read(lane)));
    assert_eq!(
        action,
        HoldAction::Renew {
            until: t0() + HOLD_FOR
        }
    );
    // Renewal does not wait on the debounce: the lane is already held.
    let HoldAction::Renew { until } = action else {
        unreachable!()
    };
    assert!(until > t0() + chrono::Duration::hours(5), "extends only");
}

#[test]
fn an_own_hold_with_more_than_six_hours_left_writes_nothing() {
    for left in [6, 12, 24] {
        let lane = own_lane(t0() + chrono::Duration::hours(left));
        assert_eq!(
            decide_hold_action(&streak(9), &inputs(false, read(lane))),
            HoldAction::Nothing(Idle::HeldWithMargin),
            "{left} h left"
        );
    }
}

#[test]
fn a_lane_drained_by_any_other_owner_is_left_alone() {
    let lane = other_lane(t0() + chrono::Duration::hours(1));
    assert_eq!(
        decide_hold_action(&streak(9), &inputs(false, read(lane.clone()))),
        HoldAction::Nothing(Idle::DrainedByOther)
    );
    // Nor is it "released" when an account comes back: it is not ours.
    assert_eq!(
        decide_hold_action(&streak(0), &inputs(true, read(lane))),
        HoldAction::Nothing(Idle::Ready)
    );
}

#[test]
fn an_operator_undrain_is_respected_until_the_recorded_until() {
    let recorded_until = t0() + chrono::Duration::hours(10);
    let mem = HoldMemory {
        not_ready_streak: 9,
        recorded: Some(RecordedHold {
            until: recorded_until,
            tenant_id: None,
        }),
        ..Default::default()
    };
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::OperatorUndrained {
            until: recorded_until
        })
    );
    // Once that until passes, the same reading holds again: the recorded hold
    // has expired, so the streak (9) decides.
    let mut later = inputs(false, read(LaneView::Clear));
    later.now = recorded_until + chrono::Duration::seconds(1);
    assert_eq!(
        decide_hold_action(&mem, &later),
        HoldAction::Hold {
            until: hold_deadline(later.now)
        }
    );
}

#[test]
fn a_lapsed_hold_is_followed_by_a_fresh_hold() {
    // The hold lapsed (a missed renewal, or a dead runner's until): the lane
    // reads clear and the recorded until is behind us.
    let mem = HoldMemory {
        not_ready_streak: 3,
        recorded: Some(RecordedHold {
            until: t0() - chrono::Duration::minutes(1),
            tenant_id: Some(Uuid::nil()),
        }),
        ..Default::default()
    };
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Hold {
            until: t0() + HOLD_FOR
        }
    );
}

#[test]
fn the_first_ready_reading_releases_an_own_hold_with_no_debounce() {
    let tenant = Uuid::now_v7();
    let mut mem = HoldMemory {
        not_ready_streak: 7,
        recorded: Some(RecordedHold {
            until: t0() + chrono::Duration::hours(20),
            tenant_id: Some(tenant),
        }),
        ..Default::default()
    };
    mem.observe_readiness(true);
    assert_eq!(
        decide_hold_action(
            &mem,
            &inputs(true, read(own_lane(t0() + chrono::Duration::hours(20))))
        ),
        HoldAction::Release {
            tenant: Some(tenant)
        }
    );
    // After a restart (no memory) the own reason alone is enough.
    assert_eq!(
        decide_hold_action(
            &HoldMemory::default(),
            &inputs(true, read(own_lane(t0() + chrono::Duration::hours(20))))
        ),
        HoldAction::Release { tenant: None }
    );
}

#[test]
fn ready_with_no_own_hold_writes_nothing() {
    assert_eq!(
        decide_hold_action(&streak(0), &inputs(true, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::Ready)
    );
}

#[test]
fn a_release_left_to_its_deadline_is_not_retried_every_tick() {
    let until = t0() + chrono::Duration::hours(20);
    let mem = HoldMemory {
        release_left_to: Some(Some(until)),
        ..Default::default()
    };
    assert_eq!(
        decide_hold_action(&mem, &inputs(true, read(own_lane(until)))),
        HoldAction::Nothing(Idle::ReleaseLeftToDeadline)
    );
}

fn conflict(code: &str, read_back: ReadBack) -> HoldReply {
    HoldReply::Conflict {
        code: code.to_string(),
        read_back,
    }
}

const SERVED: ServedRole = ServedRole::Served(Some(DispatchRole::Workhorse));

#[test]
fn a_409_waits_for_the_drain_to_change() {
    let other = other_lane(t0() + chrono::Duration::hours(1));
    let mut mem = streak(5);
    // Decided against a clear lane; coord answers that an operator holds it.
    let effect = mem.apply_hold_reply(
        &conflict("lane_held_by_other", Some((obs_of(&other), SERVED))),
        &DrainObservation::Clear,
        t0(),
    );
    assert_eq!(effect, HoldEffect::Conflict);
    // The next read shows that same drain: no change yet.
    note(&mut mem, &other);
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(other))),
        HoldAction::Nothing(Idle::WaitingOnConflict)
    );
    // It clears: that is the change.
    note(&mut mem, &LaneView::Clear);
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Hold {
            until: t0() + HOLD_FOR
        }
    );
}

/// No timer ends the wait over a drain: with nothing changed it holds for hours,
/// whichever of the two sources (the read-back, or this tick's own read) it is
/// keyed on.
#[test]
fn a_409_wait_has_no_timeout() {
    let operator = obs_of(&other_lane(t0() + chrono::Duration::hours(9)));
    for (read_back, tick_read) in [
        (None, operator.clone()),
        (Some((operator.clone(), SERVED)), DrainObservation::Clear),
    ] {
        let mut mem = streak(5);
        assert_eq!(
            mem.apply_hold_reply(
                &conflict("lane_held_by_other", read_back.clone()),
                &tick_read,
                t0()
            ),
            HoldEffect::Conflict
        );
        assert_eq!(mem.backoff_until, None);
        let same = other_lane(t0() + chrono::Duration::hours(9));
        note(&mut mem, &same);
        let mut later = inputs(false, read(same));
        later.now = t0() + chrono::Duration::hours(5);
        assert_eq!(
            decide_hold_action(&mem, &later),
            HoldAction::Nothing(Idle::WaitingOnConflict),
            "{read_back:?}"
        );
    }
}

/// A 409 with no drain to wait on is retried after the backoff: the lane already
/// reads clear (in the read-back, or in this tick's read when none was served),
/// or coord could not read it. A lane that goes on reading clear is held again.
#[test]
fn a_409_with_no_drain_to_wait_on_retries_after_the_backoff() {
    for (code, read_back) in [
        (
            "lane_held_by_other",
            Some((DrainObservation::Clear, SERVED)),
        ),
        ("lane_held_by_other", None),
        ("lane_unreadable", Some((DrainObservation::Clear, SERVED))),
        (
            "lane_unreadable",
            Some((DrainObservation::Unreadable, ServedRole::NotServed)),
        ),
        ("lane_unreadable", None),
    ] {
        let mut mem = streak(5);
        assert_eq!(
            mem.apply_hold_reply(
                &conflict(code, read_back.clone()),
                &DrainObservation::Clear,
                t0()
            ),
            HoldEffect::ConflictBackoff,
            "{code} {read_back:?}"
        );
        assert!(!mem.refusal_warned, "not a refusal of the credential");
        note(&mut mem, &LaneView::Clear);
        let mut later = inputs(false, read(LaneView::Clear));
        later.now = t0() + chrono::Duration::minutes(9);
        assert_eq!(
            decide_hold_action(&mem, &later),
            HoldAction::Nothing(Idle::WriteBackoff),
            "{code} {read_back:?}"
        );
        later.now = t0() + WRITE_BACKOFF;
        assert_eq!(
            decide_hold_action(&mem, &later),
            HoldAction::Hold {
                until: hold_deadline(later.now)
            },
            "{code} {read_back:?}"
        );
    }
}

/// A renewal answered `lane_unreadable` over the own hold is retried too: that
/// drain reads the same until it lapses.
#[test]
fn a_renewal_answered_lane_unreadable_is_retried_after_the_backoff() {
    let own = own_lane(t0() + chrono::Duration::hours(5));
    let mut mem = streak(5);
    mem.apply_hold_reply(
        &conflict("lane_unreadable", Some((obs_of(&own), SERVED))),
        &obs_of(&own),
        t0(),
    );
    note(&mut mem, &own);
    let mut later = inputs(false, read(own));
    later.now = t0() + WRITE_BACKOFF;
    assert_eq!(
        decide_hold_action(&mem, &later),
        HoldAction::Renew {
            until: hold_deadline(later.now)
        }
    );
}

/// `unreadable` turning readable is a change: a 409 whose read-back could not say
/// what the other owner's drain is ends when the drain reads clear.
#[test]
fn a_409_held_by_other_with_an_unreadable_read_back_ends_at_a_clear_read() {
    let mut mem = streak(5);
    assert_eq!(
        mem.apply_hold_reply(
            &conflict(
                "lane_held_by_other",
                Some((DrainObservation::Unreadable, ServedRole::NotServed)),
            ),
            &DrainObservation::Clear,
            t0(),
        ),
        HoldEffect::Conflict
    );
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::WaitingOnConflict)
    );
    note(&mut mem, &LaneView::Clear);
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Hold {
            until: t0() + HOLD_FOR
        }
    );
}

/// A drain past its `until` by this clock reads as a clear LANE while coord still
/// serves it, so the wait is keyed on what coord served: dropping it is a change.
#[test]
fn a_409_over_a_drain_only_this_clock_calls_expired_ends_when_coord_drops_it() {
    let expired = DrainObservation::Drained {
        until: Some(t0() - chrono::Duration::seconds(5)),
        reason: Some("operator: disk replacement".to_string()),
    };
    assert_eq!(lane_of(&expired, t0()), Some(LaneView::Clear));
    let mut mem = streak(5);
    mem.apply_hold_reply(&conflict("lane_held_by_other", None), &expired, t0());
    mem.note_read(&expired, &LaneView::Clear);
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::WaitingOnConflict)
    );
    note(&mut mem, &LaneView::Clear);
    assert!(matches!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Hold { .. }
    ));
}

/// An account coming back ends the wait too, and a 409 on a hold never stands in
/// the way of a release.
#[test]
fn a_409_wait_ends_with_the_no_account_spell_and_never_blocks_a_release() {
    let own = own_lane(t0() + chrono::Duration::hours(3));
    let mut mem = streak(5);
    mem.apply_hold_reply(&conflict("hold_expired", None), &obs_of(&own), t0());
    note(&mut mem, &own);
    assert!(mem.conflict_on.is_some());
    assert_eq!(
        decide_hold_action(&mem, &inputs(true, read(own))),
        HoldAction::Release { tenant: None }
    );
    mem.observe_readiness(true);
    assert_eq!(mem.conflict_on, None);
}

/// A hold this process never saw accepted (the previous run's, or one whose 200
/// was lost) is recorded from the lane read, so an operator undrain that follows
/// is respected rather than re-held on the next tick.
#[test]
fn an_own_hold_read_from_the_lane_marks_a_later_clear_as_an_operator_undrain() {
    let until = t0() + chrono::Duration::hours(20);
    let mut mem = streak(5);
    assert_eq!(mem.recorded, None);
    note(&mut mem, &own_lane(until));
    assert_eq!(
        mem.recorded,
        Some(RecordedHold {
            until,
            tenant_id: None
        })
    );
    note(&mut mem, &LaneView::Clear);
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::OperatorUndrained { until })
    );
    // A recorded tenant survives a read that names none, and the later until wins.
    let tenant = Uuid::from_u128(7);
    let mut mem = HoldMemory {
        recorded: Some(RecordedHold {
            until: t0() + chrono::Duration::hours(1),
            tenant_id: Some(tenant),
        }),
        ..Default::default()
    };
    note(&mut mem, &own_lane(until));
    assert_eq!(
        mem.recorded,
        Some(RecordedHold {
            until,
            tenant_id: Some(tenant)
        })
    );
    // A lane held by anyone else records nothing.
    let mut mem = HoldMemory::default();
    note(&mut mem, &other_lane(until));
    assert_eq!(mem.recorded, None);
}

/// An undrain is respected through an account that comes and goes, until the
/// recorded `until`; only a release of this module's own explains the clear lane
/// away.
#[test]
fn an_undrain_outlives_a_ready_spell_and_a_sent_release_explains_it() {
    let until = t0() + chrono::Duration::hours(20);
    let held = HoldMemory {
        not_ready_streak: 5,
        recorded: Some(RecordedHold {
            until,
            tenant_id: None,
        }),
        ..Default::default()
    };

    let mut undrained = held.clone();
    undrained.observe_readiness(true);
    note(&mut undrained, &LaneView::Clear);
    assert!(undrained.recorded_off_lane, "nothing left to look for");
    undrained.observe_readiness(false);
    undrained.observe_readiness(false);
    assert_eq!(
        decide_hold_action(&undrained, &inputs(false, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::OperatorUndrained { until })
    );

    let mut released = held.clone();
    released.release_sent = true;
    note(&mut released, &LaneView::Clear);
    assert_eq!(released.recorded, None, "the release landed");
    assert_eq!(
        decide_hold_action(&released, &inputs(false, read(LaneView::Clear))),
        HoldAction::Hold {
            until: t0() + HOLD_FOR
        }
    );

    // A release that did NOT land explains nothing: the own hold was read back
    // after it, and the clear that follows is an operator's.
    let mut kept = held;
    kept.release_sent = true;
    note(&mut kept, &own_lane(until));
    note(&mut kept, &LaneView::Clear);
    assert_eq!(
        decide_hold_action(&kept, &inputs(false, read(LaneView::Clear))),
        HoldAction::Nothing(Idle::OperatorUndrained { until })
    );
}

/// The timing constants as literals: a test written against the constants
/// themselves would pass whatever they were changed to.
#[test]
fn the_timing_constants_are_what_the_plan_states() {
    assert_eq!(HOLD_FOR, chrono::Duration::hours(24));
    assert_eq!(RENEW_UNDER, chrono::Duration::hours(6));
    assert_eq!(WRITE_BACKOFF, chrono::Duration::minutes(10));
    assert_eq!(NOT_READY_TICKS_TO_HOLD, 2);
}

#[test]
fn a_403_warns_once_and_retries_every_ten_minutes() {
    let mut mem = streak(5);
    let forbidden = HoldReply::Forbidden { status: 403 };
    assert_eq!(
        mem.apply_hold_reply(&forbidden, &DrainObservation::Clear, t0()),
        HoldEffect::Refused { warn: true }
    );
    let mut inp = inputs(false, read(LaneView::Clear));
    inp.now = t0() + chrono::Duration::minutes(9);
    assert_eq!(
        decide_hold_action(&mem, &inp),
        HoldAction::Nothing(Idle::WriteBackoff)
    );
    inp.now = t0() + WRITE_BACKOFF;
    assert_eq!(
        decide_hold_action(&mem, &inp),
        HoldAction::Hold {
            until: hold_deadline(inp.now)
        }
    );
    // A second 403 keeps the cadence but does not warn again.
    assert_eq!(
        mem.apply_hold_reply(&forbidden, &DrainObservation::Clear, inp.now),
        HoldEffect::Refused { warn: false }
    );
    // A success re-arms the warning.
    let held = HoldReply::Held {
        tenant_id: None,
        until: inp.now + HOLD_FOR,
        changed: true,
    };
    assert_eq!(
        mem.apply_hold_reply(&held, &DrainObservation::Clear, inp.now),
        HoldEffect::Held
    );
    assert!(!mem.refusal_warned);
    assert_eq!(mem.backoff_until, None);
}

/// A refused RENEWAL must not delay the release: the first ready reading after a
/// no-account spell drops the backoff. A refused release keeps its own.
#[test]
fn a_refused_renewal_does_not_delay_the_first_ready_release() {
    let own = own_lane(t0() + chrono::Duration::hours(1));
    let forbidden = HoldReply::Forbidden { status: 403 };
    let mut mem = streak(5);
    mem.apply_hold_reply(&forbidden, &obs_of(&own), t0());
    mem.observe_readiness(true);
    assert_eq!(
        decide_hold_action(&mem, &inputs(true, read(own.clone()))),
        HoldAction::Release { tenant: None }
    );
    // That release is refused too: the next ready tick waits.
    mem.refused(t0());
    mem.observe_readiness(true);
    assert_eq!(
        decide_hold_action(&mem, &inputs(true, read(own))),
        HoldAction::Nothing(Idle::WriteBackoff)
    );
}

#[test]
fn a_5xx_retries_next_tick_with_no_backoff() {
    let mut mem = streak(5);
    assert_eq!(
        mem.apply_hold_reply(
            &HoldReply::ServerError { status: 503 },
            &DrainObservation::Clear,
            t0()
        ),
        HoldEffect::RetryNextTick
    );
    assert_eq!(
        decide_hold_action(&mem, &inputs(false, read(LaneView::Clear))),
        HoldAction::Hold {
            until: t0() + HOLD_FOR
        }
    );
}

#[test]
fn a_200_records_the_until_and_tenant() {
    let mut mem = streak(5);
    let tenant = Uuid::now_v7();
    let until = t0() + HOLD_FOR;
    mem.apply_hold_reply(
        &HoldReply::Held {
            tenant_id: Some(tenant),
            until,
            changed: true,
        },
        &DrainObservation::Clear,
        t0(),
    );
    assert_eq!(
        mem.recorded,
        Some(RecordedHold {
            until,
            tenant_id: Some(tenant)
        })
    );
}

// ---------------------------------------------------------------------------
// The account read
// ---------------------------------------------------------------------------

/// A hung account read costs one blocking thread, not one per tick: while it
/// runs, a tick has no reading and starts nothing. Once it has finished, its old
/// answer is dropped and the predicate is read afresh.
#[tokio::test]
async fn a_hung_account_read_is_not_started_again() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    static READS: AtomicU32 = AtomicU32::new(0);
    static UNHUNG: AtomicBool = AtomicBool::new(false);
    /// Hangs until released; bounded, so a failed assertion cannot hang the
    /// runtime's shutdown. Only the hung read answers `true`.
    fn hangs_once() -> bool {
        let first = READS.fetch_add(1, Ordering::SeqCst) == 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !UNHUNG.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        first
    }

    let mut account = AccountRead::default();
    let cut_off = tokio::time::timeout(Duration::from_millis(500), account.ready(hangs_once)).await;
    assert!(cut_off.is_err(), "the read hangs past its tick");
    for _ in 0..3 {
        assert_eq!(account.ready(hangs_once).await, None, "no reading");
    }

    UNHUNG.store(true, Ordering::SeqCst);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while account
        .in_flight
        .as_ref()
        .is_some_and(|r| !r.handle.is_finished())
    {
        assert!(tokio::time::Instant::now() < deadline, "never finished");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(READS.load(Ordering::SeqCst), 1, "one thread for the hang");
    assert_eq!(
        account.ready(hangs_once).await,
        Some(false),
        "a fresh read, not the hung one's answer"
    );
    assert_eq!(READS.load(Ordering::SeqCst), 2);
    assert!(account.in_flight.is_none());
}

/// A stuck account check is warned about at 5 minutes, then hourly, not per tick.
#[test]
fn a_hung_account_read_is_warned_about_once_then_hourly() {
    let min = |m: u64| Duration::from_secs(m * 60);
    assert!(!hung_read_warning_due(min(4), None));
    assert!(hung_read_warning_due(min(5), None));
    assert!(!hung_read_warning_due(min(6), Some(min(5))));
    assert!(!hung_read_warning_due(min(64), Some(min(5))));
    assert!(hung_read_warning_due(min(65), Some(min(5))));
}

// ---------------------------------------------------------------------------
// Release outcomes
// ---------------------------------------------------------------------------

fn answered(outcome: ReleaseOutcome, read_back: Option<DrainObservation>) -> ReleaseReply {
    ReleaseReply::Answered {
        outcome,
        tenant_id: None,
        read_back: read_back.map(|obs| (obs, SERVED)),
    }
}

#[test]
fn each_release_outcome_has_its_row() {
    let own_back = Some(DrainObservation::Drained {
        until: Some(t0() + chrono::Duration::hours(3)),
        reason: Some(own_reason()),
    });
    assert_eq!(
        after_release(&answered(ReleaseOutcome::Released, None)),
        ReleaseNext::Done
    );
    assert_eq!(
        after_release(&answered(ReleaseOutcome::NotOwner, None)),
        ReleaseNext::Done
    );
    // The own hold is still served: it is in another tenant's drain map.
    for outcome in [ReleaseOutcome::NotOwner, ReleaseOutcome::Absent] {
        assert_eq!(
            after_release(&answered(outcome.clone(), own_back.clone())),
            ReleaseNext::RetryUnderOtherTenants,
            "{outcome:?}"
        );
    }
    assert_eq!(
        after_release(&answered(
            ReleaseOutcome::Absent,
            Some(DrainObservation::Clear)
        )),
        ReleaseNext::Done
    );
    let other_back = obs_of(&other_lane(t0() + chrono::Duration::hours(3)));
    assert_eq!(
        after_release(&answered(ReleaseOutcome::Absent, Some(other_back.clone()))),
        ReleaseNext::Done
    );
    assert_eq!(
        after_release(&answered(ReleaseOutcome::NotOwner, Some(other_back))),
        ReleaseNext::Done
    );
    // `absent` with no readable drain beside it proves nothing about the hold.
    for unread in [None, Some(DrainObservation::Unreadable)] {
        assert_eq!(
            after_release(&answered(ReleaseOutcome::Absent, unread)),
            ReleaseNext::RetryNextTick
        );
    }
    assert_eq!(
        after_release(&answered(ReleaseOutcome::Unreadable, own_back)),
        ReleaseNext::RetryNextTick
    );
    assert_eq!(
        after_release(&answered(ReleaseOutcome::Other("later".into()), None)),
        ReleaseNext::RetryNextTick
    );
    assert_eq!(
        after_release(&ReleaseReply::Forbidden { status: 403 }),
        ReleaseNext::Backoff
    );
    assert_eq!(
        after_release(&ReleaseReply::ServerError { status: 502 }),
        ReleaseNext::RetryNextTick
    );
}

// ---------------------------------------------------------------------------
// Wire parsing
// ---------------------------------------------------------------------------

#[test]
fn a_hold_200_parses_its_record() {
    let tenant = Uuid::now_v7();
    let body = serde_json::json!({
        "device_id": Uuid::now_v7(),
        "tenant_id": tenant,
        "prepare_id": PREPARE_ID,
        "lane": "agent",
        "outcome": "restored",
        "changed": false,
        "drained_by": "device:x:restart-hold:no-claude-account",
        "drained_at": "2026-11-04T11:00:00Z",
        "until": "2026-11-05T12:00:00Z",
        "reason": own_reason(),
        "version": 7,
    })
    .to_string();
    assert_eq!(
        parse_hold_reply(200, &body),
        HoldReply::Held {
            tenant_id: Some(tenant),
            until: Utc.with_ymd_and_hms(2026, 11, 5, 12, 0, 0).unwrap(),
            changed: false,
        }
    );
    assert!(matches!(
        parse_hold_reply(200, "{\"oops\":1}"),
        HoldReply::Unparseable { status: 200, .. }
    ));
}

#[test]
fn a_hold_409_403_and_5xx_parse_to_their_arms() {
    let body = serde_json::json!({
        "error": "lane_held_by_other",
        "detail": "…",
        "lane": "agent",
        "lane_outcome": "not_owner",
        "read_back": {"state": "drained", "until": "2026-11-05T00:00:00Z"},
    })
    .to_string();
    assert_eq!(
        parse_hold_reply(409, &body),
        HoldReply::Conflict {
            code: "lane_held_by_other".to_string(),
            read_back: Some((
                DrainObservation::Drained {
                    until: Some(Utc.with_ymd_and_hms(2026, 11, 5, 0, 0, 0).unwrap()),
                    reason: None,
                },
                ServedRole::NotServed,
            )),
        }
    );
    assert_eq!(
        parse_hold_reply(409, "not json"),
        HoldReply::Conflict {
            code: "unknown".to_string(),
            read_back: None,
        }
    );
    assert_eq!(
        parse_hold_reply(403, "{}"),
        HoldReply::Forbidden { status: 403 }
    );
    assert_eq!(
        parse_hold_reply(401, ""),
        HoldReply::Forbidden { status: 401 }
    );
    assert_eq!(
        parse_hold_reply(503, "upstream"),
        HoldReply::ServerError { status: 503 }
    );
    assert!(matches!(
        parse_hold_reply(422, "deny_unknown_fields"),
        HoldReply::Rejected { status: 422, .. }
    ));
}

#[test]
fn a_release_answer_parses_its_outcome_and_read_back() {
    let tenant = Uuid::now_v7();
    for (wire, want) in [
        ("released", ReleaseOutcome::Released),
        ("not_owner", ReleaseOutcome::NotOwner),
        ("absent", ReleaseOutcome::Absent),
        ("unreadable", ReleaseOutcome::Unreadable),
        ("restored", ReleaseOutcome::Other("restored".into())),
    ] {
        let body = serde_json::json!({
            "device_id": Uuid::now_v7(),
            "tenant_id": tenant,
            "prepare_id": PREPARE_ID,
            "lane": "agent",
            "outcome": wire,
            "changed": true,
            "version": 3,
            "read_back": {
                "state": "drained",
                "until": "2026-11-05T00:00:00Z",
                "reason": own_reason(),
                "dispatch_role": "workhorse",
            },
        })
        .to_string();
        assert_eq!(
            parse_release_reply(200, &body),
            ReleaseReply::Answered {
                outcome: want,
                tenant_id: Some(tenant),
                read_back: Some((
                    DrainObservation::Drained {
                        until: Some(Utc.with_ymd_and_hms(2026, 11, 5, 0, 0, 0).unwrap()),
                        reason: Some(own_reason()),
                    },
                    SERVED,
                )),
            },
            "{wire}"
        );
    }
    assert_eq!(
        parse_release_reply(403, ""),
        ReleaseReply::Forbidden { status: 403 }
    );
    assert_eq!(
        parse_release_reply(500, ""),
        ReleaseReply::ServerError { status: 500 }
    );
}

#[test]
fn the_wire_constants_match_coords_door() {
    // coord stores `restart-hold:<prepare_id>: <reason>`; the prefix this
    // module recognises must be exactly that, up to the reason.
    assert!(own_reason().starts_with(OWN_REASON_PREFIX));
    assert!(is_own_reason(Some(&own_reason())));
    assert!(!is_own_reason(Some("restart-hold:prep-1234: rebuilding")));
    assert!(!is_own_reason(None));
    // coord refuses a prepare_id outside [A-Za-z0-9_-] and over 64 chars.
    assert!(PREPARE_ID.len() <= 64);
    assert!(PREPARE_ID
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    assert_eq!(
        hold_body(t0() + HOLD_FOR),
        serde_json::json!({
            "reason": HOLD_REASON,
            "until": "2026-11-05T12:00:00Z",
            "prepare_id": "no-claude-account",
        })
    );
    assert_eq!(
        release_body(),
        serde_json::json!({ "prepare_id": "no-claude-account" })
    );
}

// ---------------------------------------------------------------------------
// The tick against a fake coord
// ---------------------------------------------------------------------------

mod over_http {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    /// coord's self-hold door and drain read, as far as the tick can see them.
    #[derive(Debug, Default)]
    struct FakeCoord {
        /// The agent lane's record: `(stored reason, until)`. An operator drain
        /// may carry no reason, which coord then omits from the wire.
        lane: Option<(Option<String>, DateTime<Utc>)>,
        holds: Vec<serde_json::Value>,
        releases: Vec<serde_json::Value>,
        drain_reads: usize,
        /// `me/drain` reads to answer 503 before serving the lane (each still
        /// counts in `drain_reads`).
        drain_read_failures: usize,
        /// Scripted `(status, body)` hold answers, served before the door's own
        /// logic. They write nothing.
        hold_script: VecDeque<(u16, serde_json::Value)>,
        /// Scripted `(status, body)` release answers, served before the door's
        /// own logic.
        release_script: VecDeque<(u16, serde_json::Value)>,
        /// The `dispatch_role` served beside every drain; `None` omits the key.
        role: Option<&'static str>,
        tenant: Uuid,
    }

    type Shared = Arc<Mutex<FakeCoord>>;

    fn lock(c: &Shared) -> std::sync::MutexGuard<'_, FakeCoord> {
        c.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn drain_wire(c: &FakeCoord) -> serde_json::Value {
        let mut wire = match &c.lane {
            Some((reason, until)) => {
                let mut wire = serde_json::json!({"state": "drained", "until": until});
                if let Some(reason) = reason {
                    wire["reason"] = serde_json::json!(reason);
                }
                wire
            }
            None => serde_json::json!({"state": "clear"}),
        };
        if let Some(role) = c.role {
            wire["dispatch_role"] = serde_json::json!(role);
        }
        wire
    }

    fn scripted(answer: (u16, serde_json::Value)) -> axum::response::Response {
        use axum::response::IntoResponse;
        let status = axum::http::StatusCode::from_u16(answer.0).expect("a status");
        (status, axum::Json(answer.1)).into_response()
    }

    async fn route(
        axum::extract::State(shared): axum::extract::State<Shared>,
        method: axum::http::Method,
        uri: axum::http::Uri,
        body: bytes::Bytes,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let body: serde_json::Value =
            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
        let mut c = lock(&shared);
        match (method.as_str(), uri.path()) {
            ("GET", "/coord/devices/me/drain") => {
                c.drain_reads += 1;
                if c.drain_read_failures > 0 {
                    c.drain_read_failures -= 1;
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let mut wire = drain_wire(&c);
                wire["device_id"] = serde_json::json!(Uuid::nil());
                axum::Json(wire).into_response()
            }
            ("POST", "/coord/devices/me/hold") => {
                c.holds.push(body.clone());
                if let Some(answer) = c.hold_script.pop_front() {
                    return scripted(answer);
                }
                let prepare = body["prepare_id"].as_str().unwrap_or_default().to_string();
                let until: DateTime<Utc> =
                    serde_json::from_value(body["until"].clone()).expect("an until");
                let stored = format!(
                    "restart-hold:{prepare}: {}",
                    body["reason"].as_str().unwrap_or_default()
                );
                let changed = match &c.lane {
                    // The door's repeat rule: keep the reason, move the until
                    // only past its 60 s tolerance.
                    Some((Some(reason), old))
                        if reason.starts_with(&format!("restart-hold:{prepare}:")) =>
                    {
                        if (until - *old).num_seconds().abs() > 60 {
                            c.lane = Some((Some(reason.clone()), until));
                            true
                        } else {
                            false
                        }
                    }
                    Some(_) => {
                        return (
                            axum::http::StatusCode::CONFLICT,
                            axum::Json(serde_json::json!({
                                "error": "lane_held_by_other",
                                "read_back": drain_wire(&c),
                            })),
                        )
                            .into_response()
                    }
                    None => {
                        c.lane = Some((Some(stored), until));
                        true
                    }
                };
                let (reason, until) = c.lane.clone().expect("held");
                axum::Json(serde_json::json!({
                    "device_id": Uuid::nil(), "tenant_id": c.tenant,
                    "prepare_id": prepare, "lane": "agent", "outcome": "restored",
                    "changed": changed, "drained_by": "device:x", "drained_at": until,
                    "until": until, "reason": reason, "version": 1,
                }))
                .into_response()
            }
            ("POST", "/coord/devices/me/release") => {
                c.releases.push(body.clone());
                if let Some(answer) = c.release_script.pop_front() {
                    // A scripted `released` removed the record, as the door does.
                    if answer.1["outcome"] == "released" {
                        c.lane = None;
                    }
                    return scripted(answer);
                }
                let outcome = if c.lane.is_some() {
                    c.lane = None;
                    "released"
                } else {
                    "absent"
                };
                let read_back = drain_wire(&c);
                axum::Json(serde_json::json!({
                    "device_id": Uuid::nil(), "tenant_id": c.tenant,
                    "prepare_id": body["prepare_id"], "lane": "agent",
                    "outcome": outcome, "changed": true, "version": 2,
                    "read_back": read_back,
                }))
                .into_response()
            }
            _ => axum::Json(serde_json::json!({})).into_response(),
        }
    }

    async fn start_fake_coord() -> (String, Shared) {
        let shared = Shared::default();
        {
            let mut c = lock(&shared);
            c.tenant = Uuid::now_v7();
            c.role = Some("workhorse");
        }
        let app = axum::Router::new()
            .fallback(route)
            .with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the fake coord");
        let base = format!("http://{}", listener.local_addr().expect("its address"));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (base, shared)
    }

    fn write_creds(dir: &std::path::Path, live: bool) {
        let expires_at = if live {
            Utc::now().timestamp_millis() + 86_400_000
        } else {
            1_000
        };
        std::fs::write(
            dir.join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {
                    "accessToken": "sk-oauth-test",
                    "refreshToken": "",
                    "expiresAt": expires_at,
                    "scopes": ["user:inference"],
                }
            })
            .to_string(),
        )
        .expect("write the credentials");
    }

    /// Puts the process-global drain cache back to its boot state.
    struct ResetDrainCache;

    impl Drop for ResetDrainCache {
        fn drop(&mut self) {
            crate::coord_drain_state::reset_global_for_test();
        }
    }

    /// An enrolled runner with no credential-valid account, pointed at a fake
    /// coord. Fields drop in order: the process globals first, then the temp dir,
    /// then the drain cache's lock, then the env lock (taken first, released
    /// last).
    struct NoAccountRunner {
        _pick: crate::ai_provider::ResolvedConfigDirRestore,
        _cache: ResetDrainCache,
        default_location: tempfile::TempDir,
        _serial: tokio::sync::MutexGuard<'static, ()>,
        _guards: (
            crate::mcp::fleet_policy_poller::AccountSelectionPin,
            qontinui_runner_lib::ambient::test_support::IsolatedAmbient,
        ),
    }

    impl NoAccountRunner {
        async fn arrange(coord_base: &str) -> Self {
            // The annotation names `IsolatedAmbient`, which is how
            // `env_write_lock_guard` sees that this body holds the env lock.
            let guards: (
                crate::mcp::fleet_policy_poller::AccountSelectionPin,
                qontinui_runner_lib::ambient::test_support::IsolatedAmbient,
            ) = crate::mcp::fleet_policy_poller::isolated_ambient_with_fleet_pin();
            // The env hierarchy above FIRST: no holder of this lock waits on it.
            let serial = crate::coord_drain_state::GLOBAL_TEST_LOCK.lock().await;
            // `dirs` answers the REAL profile on Windows whatever HOME and
            // USERPROFILE say, so without these two the box's own roster and
            // `~/.claude` decide the test. An instance root moves the roster
            // into the fixture, and an existing `$CLAUDE_CONFIG_DIR` file is the
            // default location's first hit, so an expired one reads as no login.
            std::env::set_var("QONTINUI_INSTANCE_ROOT", guards.1.dir().join("subject"));
            let default_location = tempfile::tempdir().expect("tempdir");
            write_creds(default_location.path(), false);
            std::env::set_var("CLAUDE_CONFIG_DIR", default_location.path());
            std::env::set_var("COORD_HTTP_URL", coord_base);
            guards
                .1
                .write_machine_json(&format!("{{\"device_id\":\"{}\"}}", Uuid::now_v7()));

            let pick = crate::ai_provider::ResolvedConfigDirRestore::capture();
            crate::ai_provider::set_resolved_config_dir(None);
            crate::coord_drain_state::reset_global_for_test();
            let cache = ResetDrainCache;
            // A test process boots `Unknown`; the heartbeat's read makes it clear.
            crate::coord_drain_state::note_heartbeat(
                crate::coord_drain_state::HeartbeatOutcome::Registered {
                    drain: DrainObservation::Clear,
                    dispatch_role: SERVED,
                },
            )
            .await;

            // The premises: if these do not hold, nothing below tests what it
            // claims to.
            assert!(
                !crate::ai_provider::spawn_account_ready(),
                "the fixture must hold no credential-valid account. On Windows, look for a \
                 CLAUDE_CODE_OAUTH_TOKEN in the real ~/.claude/settings.json"
            );
            assert_eq!(
                crate::coord_drain_state::enrolled_coord_base().as_deref(),
                Some(coord_base),
                "the fixture must be an enrolled coord device pointed at the fake"
            );
            Self {
                _pick: pick,
                _cache: cache,
                default_location,
                _serial: serial,
                _guards: guards,
            }
        }

        /// `/login`: the default location now holds a live login.
        fn log_in(&self) {
            write_creds(self.default_location.path(), true);
        }

        /// The login expires again.
        fn log_out(&self) {
            write_creds(self.default_location.path(), false);
        }
    }

    /// The production env with ONE substitution: `owns_shared_root_state`. The
    /// fixture needs an instance root to keep the box's real accounts out (see
    /// [`NoAccountRunner::arrange`]), and an instance root is exactly what makes
    /// a runner a secondary, so the real predicate would answer for the fixture
    /// and not for the primary this test stands in for. The account predicate
    /// and the coord calls are the production ones.
    fn primary_env() -> HoldEnv {
        HoldEnv {
            owns_shared_root_state: || true,
            ..HoldEnv::production()
        }
    }

    /// One tick with no account read left over from an earlier one.
    async fn tick(mem: &mut HoldMemory, env: &HoldEnv) -> HoldAction {
        account_hold_tick(mem, &mut AccountRead::default(), env).await
    }

    /// ARMING. A primary with no credential-valid account POSTs a hold whose
    /// reason starts `restart-hold:no-claude-account:` on its SECOND not-ready
    /// tick and not before, writes nothing on a repeat, and POSTs a release on
    /// its first ready tick — entered through [`account_hold_tick`], the tick
    /// body `run_account_hold_loop` runs on every interval, against coord over
    /// HTTP, one tick at a time. The loop around the tick is driven by
    /// `the_account_hold_loop_holds_a_lane_with_no_account_and_releases_it_on_login`.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_primary_with_no_account_holds_its_lane_on_the_second_tick_and_releases_on_login() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let env = primary_env();
        let mut mem = HoldMemory::default();

        // Tick 1: not ready once. Read, but nothing written.
        tick(&mut mem, &env).await;
        {
            let c = lock(&coord);
            assert!(c.drain_reads >= 1, "the tick read the drain: {c:?}");
            assert!(
                c.holds.is_empty(),
                "one not-ready reading must never hold: {c:?}"
            );
        }

        // Tick 2: not ready twice. Held.
        tick(&mut mem, &env).await;
        {
            let c = lock(&coord);
            assert_eq!(c.holds.len(), 1, "the second not-ready tick holds: {c:?}");
            assert_eq!(c.holds[0]["prepare_id"], PREPARE_ID);
            let (reason, until) = c.lane.clone().expect("coord holds the lane");
            let reason = reason.expect("the own hold carries a reason");
            assert!(
                reason.starts_with("restart-hold:no-claude-account:"),
                "{reason}"
            );
            let ahead = until - Utc::now();
            assert!(
                ahead > chrono::Duration::hours(23) && ahead <= HOLD_FOR,
                "until is about 24 h ahead: {until}"
            );
        }
        assert!(
            matches!(
                crate::coord_drain_state::current(),
                CoordDrainState::Drained { reason: Some(ref r), .. } if is_own_reason(Some(r.as_str()))
            ),
            "the write is folded into the cached drain at once: {:?}",
            crate::coord_drain_state::current()
        );

        // Tick 3: still not ready, hold has ~24 h left. A repeat writes nothing.
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 1, "a repeat writes nothing");

        // `/login`, then tick 4: released on the first ready reading.
        runner.log_in();
        tick(&mut mem, &env).await;
        {
            let c = lock(&coord);
            assert_eq!(c.releases.len(), 1, "the first ready tick releases: {c:?}");
            assert_eq!(c.releases[0]["prepare_id"], PREPARE_ID);
            assert!(c.lane.is_none(), "the lane is open again: {c:?}");
        }
        assert_eq!(
            crate::coord_drain_state::current(),
            CoordDrainState::Clear,
            "the release's read-back is folded"
        );
        assert_eq!(mem.recorded, None);
    }

    /// A runner set to another provider runs its scheduled work without a Claude
    /// login, so the production predicate must not hold its lane, and must give
    /// back a hold taken before the provider changed.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_runner_on_another_provider_gives_its_hold_back_and_takes_no_new_one() {
        let (base, coord) = start_fake_coord().await;
        let _runner = NoAccountRunner::arrange(&base).await;
        let env = primary_env();
        let mut mem = HoldMemory::default();
        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 1, "the premise: the lane is held");

        let mut settings = crate::settings::load_settings();
        settings.ai.provider = crate::settings::AiProvider::GeminiCli;
        crate::settings::save_settings(&settings).expect("write the fixture's settings");
        assert!(
            !crate::ai_provider::spawn_account_ready(),
            "the premise: there is still no Claude login"
        );

        for _ in 0..4 {
            tick(&mut mem, &env).await;
        }
        let c = lock(&coord);
        assert_eq!(c.releases.len(), 1, "the hold is given back: {c:?}");
        assert!(c.lane.is_none(), "the lane is open: {c:?}");
        assert_eq!(c.holds.len(), 1, "and never taken again: {c:?}");
    }

    /// ARMING, through the loop. The supervised loop body
    /// [`run_account_hold_loop`] — what [`spawn_claude_account_hold`] runs — with
    /// a short interval: it holds the lane only once two ticks have read no
    /// account, and releases it after `/login`.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn the_account_hold_loop_holds_a_lane_with_no_account_and_releases_it_on_login() {
        use std::sync::atomic::{AtomicU32, Ordering};
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let ticks = Arc::new(AtomicU32::new(0));
        let counted = ticks.clone();
        let looped = run_account_hold_loop(
            Duration::from_millis(100),
            Duration::from_millis(200),
            primary_env(),
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
            },
        );
        let watched = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
            while lock(&coord).holds.is_empty() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the loop never held"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                ticks.load(Ordering::SeqCst) >= NOT_READY_TICKS_TO_HOLD,
                "held before two not-ready ticks"
            );
            let reason = lock(&coord)
                .lane
                .clone()
                .expect("coord holds the lane")
                .0
                .expect("the own hold carries a reason");
            assert!(
                reason.starts_with("restart-hold:no-claude-account:"),
                "{reason}"
            );
            runner.log_in();
            while lock(&coord).releases.is_empty() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the loop never released"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            let c = lock(&coord);
            assert_eq!(c.holds.len(), 1, "one hold, no repeat writes: {c:?}");
            assert!(c.lane.is_none(), "the lane is open again: {c:?}");
        };
        tokio::select! {
            () = looped => unreachable!("the account-hold loop never returns"),
            () = watched => {}
        }
    }

    /// A release whose answer was lost landed anyway: the lane it cleared is not
    /// an operator undrain, so a later no-account spell holds again.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_release_whose_answer_was_lost_does_not_read_as_an_operator_undrain() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let env = primary_env();
        let mut mem = HoldMemory::default();
        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 1, "held");

        // The release is applied, but its answer is a 502.
        runner.log_in();
        lock(&coord)
            .release_script
            .push_back((502, serde_json::json!({})));
        tick(&mut mem, &env).await;
        lock(&coord).lane = None;
        tick(&mut mem, &env).await;
        assert_eq!(mem.recorded, None, "nothing is left to release");
        assert_eq!(lock(&coord).releases.len(), 1);

        runner.log_out();
        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 2, "a new spell holds again");
    }

    /// An operator undrain survives an account that comes and goes: the runner
    /// does not re-hold before the recorded `until`, and while the account is
    /// valid it looks at the lane once, not on every tick.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn an_operator_undrain_outlives_a_ready_spell() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let env = primary_env();
        let mut mem = HoldMemory::default();
        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 1, "held");

        {
            let mut c = lock(&coord);
            c.lane = None;
            c.drain_reads = 0;
        }
        runner.log_in();
        for _ in 0..3 {
            tick(&mut mem, &env).await;
        }
        {
            let c = lock(&coord);
            assert_eq!(c.drain_reads, 1, "one read settles the undrain: {c:?}");
            assert!(c.releases.is_empty(), "{c:?}");
        }

        runner.log_out();
        for _ in 0..3 {
            let action = tick(&mut mem, &env).await;
            assert!(
                matches!(action, HoldAction::Nothing(Idle::OperatorUndrained { .. })),
                "{action:?}"
            );
        }
        assert_eq!(lock(&coord).holds.len(), 1, "never re-held");
    }

    /// A 409 over an operator's drain stops the hold POSTs until the drain reads
    /// differently.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_409_stops_the_writes_until_the_drain_changes() {
        let (base, coord) = start_fake_coord().await;
        let _runner = NoAccountRunner::arrange(&base).await;
        // An operator drains between this tick's read and its hold.
        let until = Utc::now() + chrono::Duration::hours(1);
        lock(&coord).hold_script.push_back((
            409,
            serde_json::json!({
                "error": "lane_held_by_other",
                "read_back": {
                    "state": "drained", "until": until,
                    "reason": "operator: disk replacement",
                    "dispatch_role": "workhorse",
                },
            }),
        ));
        let env = primary_env();
        let mut mem = HoldMemory::default();
        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 1, "refused");
        assert_eq!(mem.backoff_until, None);

        lock(&coord).lane = Some((Some("operator: disk replacement".to_string()), until));
        for _ in 0..3 {
            assert_eq!(
                tick(&mut mem, &env).await,
                HoldAction::Nothing(Idle::WaitingOnConflict)
            );
        }
        assert_eq!(lock(&coord).holds.len(), 1, "one refused hold, no repeats");

        // The operator undrains.
        lock(&coord).lane = None;
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 2, "the drain changed");
    }

    /// A 409 beside a lane that reads clear, and goes on reading clear, is
    /// retried after the backoff instead of waiting for a change that never comes.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_409_on_a_lane_that_stays_clear_is_retried_after_the_backoff() {
        let (base, coord) = start_fake_coord().await;
        let _runner = NoAccountRunner::arrange(&base).await;
        lock(&coord).hold_script.push_back((
            409,
            serde_json::json!({
                "error": "lane_unreadable",
                "read_back": {"state": "clear", "dispatch_role": "workhorse"},
            }),
        ));
        let env = primary_env();
        let mut mem = HoldMemory::default();
        for _ in 0..5 {
            tick(&mut mem, &env).await;
        }
        assert_eq!(lock(&coord).holds.len(), 1, "not repeated every tick");
        assert!(mem.backoff_until.is_some_and(|b| b > Utc::now()));

        // The backoff passes; the lane never changed.
        mem.backoff_until = Some(Utc::now() - chrono::Duration::seconds(1));
        tick(&mut mem, &env).await;
        let c = lock(&coord);
        assert_eq!(c.holds.len(), 2, "{c:?}");
        assert!(c.lane.is_some(), "held: {c:?}");
    }

    /// The role is the one THIS read served: omitted, the lane is unread and
    /// never written, even with a workhorse cached; a closing role writes
    /// nothing; a spelling this build does not know is an open lane.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn the_served_role_decides_whether_the_lane_is_written() {
        let (base, coord) = start_fake_coord().await;
        let _runner = NoAccountRunner::arrange(&base).await;
        let env = primary_env();
        let mut mem = streak(5);
        for (role, idle) in [
            (None, Idle::RoleUnread),
            (Some("ci_node"), Idle::RoleClosesLane),
            (Some("bench"), Idle::RoleClosesLane),
        ] {
            lock(&coord).role = role;
            assert_eq!(
                tick(&mut mem, &env).await,
                HoldAction::Nothing(idle),
                "{role:?}"
            );
        }
        assert!(lock(&coord).holds.is_empty());
        lock(&coord).role = Some("a-role-this-build-does-not-know");
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 1);
    }

    /// An `unreadable` release is sent again on the very next tick: its
    /// unreadable read-back is not folded, which would turn the cached drain
    /// unknown and stop the tick before the release.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn an_unreadable_release_is_retried_on_the_next_tick() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let env = primary_env();
        let mut mem = HoldMemory::default();
        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        runner.log_in();
        lock(&coord).release_script.push_back((
            200,
            serde_json::json!({
                "outcome": "unreadable", "read_back": {"state": "unreadable"},
            }),
        ));
        tick(&mut mem, &env).await;
        assert!(lock(&coord).lane.is_some(), "not released yet");
        tick(&mut mem, &env).await;
        let c = lock(&coord);
        assert_eq!(c.releases.len(), 2, "{c:?}");
        assert!(c.lane.is_none(), "{c:?}");
    }

    /// The heartbeat's cached drain shows the own hold (its 200 was lost before
    /// this process recorded it) and the operator undrains before the tick's
    /// own lane read: the cached hold is recorded, so the clear lane is an
    /// undrain, not a lane to hold.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn an_own_hold_seen_only_in_the_cached_drain_is_recorded() {
        let (base, coord) = start_fake_coord().await;
        let _runner = NoAccountRunner::arrange(&base).await;
        let until = Utc::now() + chrono::Duration::hours(20);
        // The heartbeat sees the lane go drained and reads its reason from coord,
        // which holds the own hold.
        lock(&coord).lane = Some((Some(own_reason()), until));
        crate::coord_drain_state::note_heartbeat(
            crate::coord_drain_state::HeartbeatOutcome::Registered {
                drain: DrainObservation::Drained {
                    until: Some(until),
                    reason: None,
                },
                dispatch_role: SERVED,
            },
        )
        .await;
        assert!(
            matches!(
                crate::coord_drain_state::current(),
                CoordDrainState::Drained { reason: Some(ref r), .. } if is_own_reason(Some(r.as_str()))
            ),
            "the heartbeat cached the own reason: {:?}",
            crate::coord_drain_state::current()
        );
        // Then the operator undrains, before this process's own lane read.
        lock(&coord).lane = None;
        let mut mem = streak(5);
        let action = tick(&mut mem, &primary_env()).await;
        assert!(
            matches!(action, HoldAction::Nothing(Idle::OperatorUndrained { .. })),
            "{action:?}"
        );
        assert!(lock(&coord).holds.is_empty());
    }

    /// A release answered with no `read_back` re-reads the drain, so the cache
    /// does not keep the released hold: when the account expires again, the
    /// runner holds again instead of taking the clear lane for an undrain.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_release_with_no_read_back_lets_a_later_no_account_spell_hold_again() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let env = primary_env();
        let mut mem = HoldMemory::default();
        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).holds.len(), 1, "held");

        runner.log_in();
        lock(&coord)
            .release_script
            .push_back((200, serde_json::json!({ "outcome": "released" })));
        tick(&mut mem, &env).await;
        {
            let c = lock(&coord);
            assert_eq!(c.releases.len(), 1, "released: {c:?}");
            assert!(c.lane.is_none());
        }

        runner.log_out();
        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        assert_eq!(
            lock(&coord).holds.len(),
            2,
            "a new no-account spell holds again"
        );
    }

    /// A runner that boots into its own hold (left by the previous run) and is
    /// then undrained by an operator does not re-hold: the hold it read from the
    /// lane counts as recorded until its `until`.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn an_operator_undrain_of_a_hold_left_by_the_previous_run_is_respected() {
        let (base, coord) = start_fake_coord().await;
        let _runner = NoAccountRunner::arrange(&base).await;
        lock(&coord).lane = Some((Some(own_reason()), Utc::now() + chrono::Duration::hours(20)));
        let env = primary_env();
        let mut mem = HoldMemory::default();

        tick(&mut mem, &env).await;
        tick(&mut mem, &env).await;
        assert!(
            lock(&coord).holds.is_empty(),
            "a held lane with margin writes nothing"
        );
        assert!(
            mem.recorded.is_some(),
            "the own hold on the lane is recorded"
        );

        // The operator undrains.
        lock(&coord).lane = None;
        let action = tick(&mut mem, &env).await;
        assert!(
            matches!(action, HoldAction::Nothing(Idle::OperatorUndrained { .. })),
            "{action:?}"
        );
        tick(&mut mem, &env).await;
        assert!(
            lock(&coord).holds.is_empty(),
            "an operator undrain is never overridden before the recorded until"
        );
    }

    /// `absent` while the read-back still shows the own reason: the hold is in
    /// another tenant's drain map, so the release is retried under each bound
    /// tenant until one answers.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn an_absent_release_with_the_own_reason_still_served_retries_under_each_bound_tenant() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let until = Utc::now() + chrono::Duration::hours(20);
        let still_own = serde_json::json!({
            "state": "drained", "until": until, "reason": own_reason(),
            "dispatch_role": "workhorse",
        });
        {
            let mut c = lock(&coord);
            c.lane = Some((Some(own_reason()), until));
            let absent = serde_json::json!({
                "tenant_id": c.tenant, "outcome": "absent", "read_back": still_own,
            });
            c.release_script.push_back((200, absent.clone()));
            c.release_script.push_back((200, absent));
        }
        crate::coord_drain_state::observe_me_drain(
            DrainObservation::Drained {
                until: Some(until),
                reason: Some(own_reason()),
            },
            SERVED,
        );
        runner.log_in();
        let env = HoldEnv {
            owns_shared_root_state: || true,
            bound_tenants: || vec![Uuid::from_u128(1), Uuid::from_u128(2)],
            ..HoldEnv::production()
        };
        let mut mem = HoldMemory::default();

        tick(&mut mem, &env).await;
        {
            let c = lock(&coord);
            // Default binding (absent), tenant 1 (absent), tenant 2 (released).
            assert_eq!(c.releases.len(), 3, "{c:?}");
            assert!(c.lane.is_none(), "{c:?}");
        }

        // Every tenant answering absent leaves the hold to its until, and the
        // next tick does not retry.
        let until = Utc::now() + chrono::Duration::hours(20);
        {
            let mut c = lock(&coord);
            c.lane = Some((Some(own_reason()), until));
            c.releases.clear();
            let still_own = serde_json::json!({
                "state": "drained", "until": until, "reason": own_reason(),
                "dispatch_role": "workhorse",
            });
            for _ in 0..3 {
                let absent = serde_json::json!({
                    "tenant_id": c.tenant, "outcome": "absent", "read_back": still_own,
                });
                c.release_script.push_back((200, absent));
            }
        }
        crate::coord_drain_state::observe_me_drain(
            DrainObservation::Drained {
                until: Some(until),
                reason: Some(own_reason()),
            },
            SERVED,
        );
        tick(&mut mem, &env).await;
        assert_eq!(lock(&coord).releases.len(), 3);
        assert_eq!(
            tick(&mut mem, &env).await,
            HoldAction::Nothing(Idle::ReleaseLeftToDeadline)
        );
        assert_eq!(lock(&coord).releases.len(), 3, "not retried every tick");
    }

    /// An `absent` with no read-back is settled by a `me/drain` read: the own hold
    /// is still served, so the other tenants are asked. One tenant's refused
    /// credential does not stop the next from being asked.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn an_absent_release_with_no_read_back_reads_the_drain_and_a_403_does_not_end_the_sweep()
    {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let until = Utc::now() + chrono::Duration::hours(20);
        {
            let mut c = lock(&coord);
            c.lane = Some((Some(own_reason()), until));
            c.release_script
                .push_back((200, serde_json::json!({ "outcome": "absent" })));
            c.release_script.push_back((403, serde_json::json!({})));
        }
        crate::coord_drain_state::observe_me_drain(
            DrainObservation::Drained {
                until: Some(until),
                reason: Some(own_reason()),
            },
            SERVED,
        );
        runner.log_in();
        let env = HoldEnv {
            owns_shared_root_state: || true,
            bound_tenants: || vec![Uuid::from_u128(1), Uuid::from_u128(2)],
            ..HoldEnv::production()
        };
        let mut mem = HoldMemory::default();
        tick(&mut mem, &env).await;
        let c = lock(&coord);
        // Default binding (absent), tenant 1 (403), tenant 2 (released).
        assert_eq!(c.releases.len(), 3, "{c:?}");
        assert_eq!(c.drain_reads, 2, "the tick's read and the settling one");
        assert!(c.lane.is_none(), "{c:?}");
        assert_eq!(mem.recorded, None);
        assert_eq!(mem.backoff_until, None, "{mem:?}");
    }

    /// `not_owner` under the heartbeat's bearer while the own hold is still served:
    /// an operator drained that tenant, and the hold is in another one, so the
    /// bound tenants are asked.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_not_owner_release_with_the_own_reason_still_served_asks_the_bound_tenants() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let until = Utc::now() + chrono::Duration::hours(20);
        {
            let mut c = lock(&coord);
            c.lane = Some((Some(own_reason()), until));
            let still_own = drain_wire(&c);
            c.release_script.push_back((
                200,
                serde_json::json!({ "outcome": "not_owner", "read_back": still_own }),
            ));
        }
        crate::coord_drain_state::observe_me_drain(
            DrainObservation::Drained {
                until: Some(until),
                reason: Some(own_reason()),
            },
            SERVED,
        );
        runner.log_in();
        let env = HoldEnv {
            owns_shared_root_state: || true,
            bound_tenants: || vec![Uuid::from_u128(1)],
            ..HoldEnv::production()
        };
        let mut mem = HoldMemory::default();
        tick(&mut mem, &env).await;
        let c = lock(&coord);
        assert_eq!(c.releases.len(), 2, "{c:?}");
        assert!(c.lane.is_none(), "released in the other tenant: {c:?}");
        assert_eq!(mem.recorded, None);
    }

    /// A 403 under the recorded tenant's credential is followed by the heartbeat's
    /// bearer, then by each bound tenant, before it backs off.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_refused_release_tries_the_other_credentials_before_backing_off() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let env = HoldEnv {
            owns_shared_root_state: || true,
            bound_tenants: || vec![Uuid::from_u128(1), Uuid::from_u128(2)],
            ..HoldEnv::production()
        };
        // (403s before the door answers, release POSTs in all): the recorded
        // tenant, the heartbeat's bearer, tenant 1, tenant 2.
        for (refusals, posts) in [(1, 2), (2, 3), (4, 4)] {
            {
                let mut c = lock(&coord);
                c.lane = None;
                c.holds.clear();
                c.releases.clear();
            }
            runner.log_out();
            crate::coord_drain_state::observe_me_drain(DrainObservation::Clear, SERVED);
            let mut mem = HoldMemory::default();
            tick(&mut mem, &env).await;
            tick(&mut mem, &env).await;
            assert!(
                mem.recorded.is_some_and(|r| r.tenant_id.is_some()),
                "held under a recorded tenant: {mem:?}"
            );
            for _ in 0..refusals {
                lock(&coord)
                    .release_script
                    .push_back((403, serde_json::json!({})));
            }

            runner.log_in();
            tick(&mut mem, &env).await;
            assert_eq!(lock(&coord).releases.len(), posts, "{refusals} refusals");
            let released = refusals < 4;
            assert_eq!(lock(&coord).lane.is_none(), released, "{refusals} refusals");
            assert_eq!(mem.recorded.is_none(), released, "{refusals} refusals");
            assert_eq!(
                mem.backoff_until.is_some(),
                !released,
                "{refusals} refusals"
            );
            if !released {
                assert_eq!(
                    tick(&mut mem, &env).await,
                    HoldAction::Nothing(Idle::WriteBackoff)
                );
                assert_eq!(lock(&coord).releases.len(), posts, "backed off");
            }
        }
    }

    /// A reason-less operator drain costs ONE me/drain read for its life, not
    /// one per tick: the heartbeat cached it with its reason unread (its one
    /// refresh failed), so the first ready tick reads it — and that read, which
    /// found no reason, proves it is not the own hold, so later ticks skip.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_ready_runner_reads_a_reasonless_operator_drain_once() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        runner.log_in();
        let until = Utc::now() + chrono::Duration::hours(20);
        {
            let mut c = lock(&coord);
            c.lane = Some((None, until));
            // The heartbeat's reason refresh fails, so the reason stays unread.
            c.drain_read_failures = 1;
        }
        crate::coord_drain_state::note_heartbeat(
            crate::coord_drain_state::HeartbeatOutcome::Registered {
                drain: DrainObservation::Drained {
                    until: Some(until),
                    reason: None,
                },
                dispatch_role: SERVED,
            },
        )
        .await;
        assert_eq!(
            crate::coord_drain_state::current_with_reason_read(),
            (
                CoordDrainState::Drained {
                    until: Some(until),
                    reason: None
                },
                false
            ),
            "the premise: a cached drain whose reason was never read"
        );
        lock(&coord).drain_reads = 0;

        let env = primary_env();
        let mut mem = HoldMemory::default();
        for _ in 0..3 {
            tick(&mut mem, &env).await;
        }
        let c = lock(&coord);
        assert_eq!(
            c.drain_reads, 1,
            "one read settles a reason-less drain: {c:?}"
        );
        assert!(c.holds.is_empty() && c.releases.is_empty(), "{c:?}");
    }

    /// A release whose `read_back` is a drain with no reason (an operator drain
    /// left on the lane once the own hold is gone) settles that drain: the next
    /// ready tick makes no me/drain read.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_release_read_back_with_no_reason_settles_that_drain() {
        let (base, coord) = start_fake_coord().await;
        let runner = NoAccountRunner::arrange(&base).await;
        let own_until = Utc::now() + chrono::Duration::hours(20);
        let operator_until = Utc::now() + chrono::Duration::hours(30);
        {
            let mut c = lock(&coord);
            c.lane = Some((Some(own_reason()), own_until));
            let tenant = c.tenant;
            c.release_script.push_back((
                200,
                serde_json::json!({
                    "tenant_id": tenant, "outcome": "released",
                    "read_back": {
                        "state": "drained", "until": operator_until,
                        "dispatch_role": "workhorse",
                    },
                }),
            ));
        }
        crate::coord_drain_state::observe_me_drain(
            DrainObservation::Drained {
                until: Some(own_until),
                reason: Some(own_reason()),
            },
            SERVED,
        );
        runner.log_in();
        let env = primary_env();
        let mut mem = HoldMemory::default();

        tick(&mut mem, &env).await;
        let reads = {
            let mut c = lock(&coord);
            assert_eq!(c.releases.len(), 1, "released: {c:?}");
            // The operator's drain is what is left on the lane.
            c.lane = Some((None, operator_until));
            c.drain_reads
        };
        assert_eq!(
            crate::coord_drain_state::current_with_reason_read(),
            (
                CoordDrainState::Drained {
                    until: Some(operator_until),
                    reason: None
                },
                true
            ),
            "the read-back is folded as a read"
        );

        assert_eq!(tick(&mut mem, &env).await, HoldAction::Nothing(Idle::Ready));
        assert_eq!(
            lock(&coord).drain_reads,
            reads,
            "the read-back already settled the drain"
        );
    }

    /// A secondary reads nothing and writes nothing, whatever its accounts say.
    #[tokio::test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the default-location check reads the real login Keychain on macOS"
    )]
    async fn a_secondary_tick_reads_and_writes_nothing() {
        let (base, coord) = start_fake_coord().await;
        let _runner = NoAccountRunner::arrange(&base).await;
        // The fixture's instance root makes it a secondary, so the production
        // predicate is the one under test here.
        assert!(!crate::instance::owns_shared_root_state());
        let env = HoldEnv::production();
        let mut mem = HoldMemory::default();
        for _ in 0..3 {
            assert_eq!(
                tick(&mut mem, &env).await,
                HoldAction::Nothing(Idle::Secondary)
            );
        }
        let c = lock(&coord);
        assert_eq!(c.drain_reads, 0);
        assert!(c.holds.is_empty() && c.releases.is_empty());
    }
}
