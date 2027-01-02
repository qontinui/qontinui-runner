use super::*;
use std::collections::HashMap;

fn drained() -> CoordDrainState {
    CoordDrainState::Drained {
        until: None,
        reason: Some("rebuild".to_string()),
    }
}

fn unknown() -> CoordDrainState {
    CoordDrainState::Unknown {
        since: DateTime::<Utc>::UNIX_EPOCH,
        cause: "three missed heartbeats".to_string(),
    }
}

/// Review S1: an undrain under a closing dispatch role would retry every
/// tick, because each steward restart it makes is deferred by the role. It
/// is held instead, and every other action passes through untouched.
#[test]
fn an_undrain_is_held_while_the_dispatch_role_closes_the_agent_lane() {
    use crate::coord_drain_state::{CoordDrainState, DispatchRole};
    let clear = CoordDrainState::Clear;
    for role in [DispatchRole::CiNode, DispatchRole::Bench] {
        assert_eq!(
            hold_undrain_for_role(TickAction::Undrain, &clear, Some(role)),
            TickAction::Nothing
        );
        // A role never stops a wind-down: that is the drain's alone.
        assert_eq!(
            hold_undrain_for_role(TickAction::WindDown, &clear, Some(role)),
            TickAction::WindDown
        );
    }
    for role in [None, Some(DispatchRole::Workhorse)] {
        assert_eq!(
            hold_undrain_for_role(TickAction::Undrain, &clear, role),
            TickAction::Undrain
        );
    }
    assert_eq!(
        hold_undrain_for_role(TickAction::Nothing, &clear, Some(DispatchRole::CiNode)),
        TickAction::Nothing
    );
    // An unknown role defers the steward restarts too, so it holds as well,
    // and still never stops a wind-down.
    use crate::coord_drain_state::RoleReading;
    assert_eq!(
        hold_undrain_for_role(TickAction::Undrain, &clear, RoleReading::Unknown),
        TickAction::Nothing
    );
    assert_eq!(
        hold_undrain_for_role(TickAction::WindDown, &clear, RoleReading::Unknown),
        TickAction::WindDown
    );
    // Not enrolled: the gate ignores every reading, so the undrain runs.
    let not_enrolled = CoordDrainState::NotEnrolled { why: "x" };
    for role in [
        RoleReading::Unknown,
        RoleReading::Known(Some(DispatchRole::CiNode)),
    ] {
        assert_eq!(
            hold_undrain_for_role(TickAction::Undrain, &not_enrolled, role),
            TickAction::Undrain,
            "{role:?}"
        );
    }
}

// ── What this module's own text may say ──────────────────────────────

/// A module's production half: everything before its column-0 test module,
/// without the comment lines, which name the forbidden calls. A test module that
/// is only declared (`mod testing;`) ends nothing.
fn production_half(src: &str) -> String {
    let end = src
        .match_indices("\n#[cfg(test)]\n")
        .map(|(i, m)| (i, i + m.len()))
        .find(|&(_, after)| {
            let next = src.get(after..).unwrap_or_default();
            let opens = next.lines().next().unwrap_or_default();
            opens.ends_with('{')
                && ["mod ", "pub mod ", "pub(crate) mod "]
                    .iter()
                    .any(|m| opens.starts_with(m))
        })
        .map_or(src.len(), |(i, _)| i);
    // `str::get` rather than indexing (`clippy::string_slice` is
    // denied): `match_indices` returns char boundaries.
    src.get(..end)
        .expect("`match_indices` returns a char boundary")
        .lines()
        .filter(|line| {
            let t = line.trim_start();
            !(t.starts_with("//") || t.starts_with("/*") || t.starts_with('*'))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn a_declared_test_module_does_not_end_the_production_half() {
    let body = production_half(
        "mod a;\n#[cfg(test)]\nmod testing;\nfn kept() {}\n\
         #[cfg(test)]\nmod tests {\n    fn gone() {}\n}\n",
    );
    assert!(body.contains("fn kept()"), "{body}");
    assert!(!body.contains("fn gone()"), "{body}");
}

/// Every module of the closer of finished sessions, as `(file, production
/// half)`, read from its folder and the folders in it, so that a new one is
/// looked at too. Files that hold tests alone are left out.
fn closing_modules() -> Vec<(String, String)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/session/closing");
    let mut folders = vec![root.clone()];
    let mut modules = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("a folder of the closer") {
            let path = entry.expect("a readable entry").path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let file = path.strip_prefix(&root).expect("a file below the root");
            let file = file.to_string_lossy().replace('\\', "/");
            let of_tests = ["tests.rs", "testing.rs"].iter().any(|t| file.ends_with(t));
            if of_tests || !file.ends_with(".rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).expect("a readable module");
            modules.push((file, production_half(&src)));
        }
    }
    assert!(modules.len() > 30, "only {} modules", modules.len());
    modules
}

fn closing_module(file: &str) -> String {
    closing_modules()
        .into_iter()
        .find_map(|(name, body)| (name == file).then_some(body))
        .unwrap_or_else(|| panic!("closing/{file} is gone"))
}

/// The text of the item that opens with `head`, up to the next line that
/// begins in column 0 with `}`.
fn item<'a>(body: &'a str, head: &str) -> &'a str {
    // `str::get` rather than indexing (`clippy::string_slice` is denied):
    // both offsets come from `find`, so they sit on char boundaries.
    let start = body
        .find(head)
        .unwrap_or_else(|| panic!("`{head}` is gone"));
    let rest = body.get(start..).expect("a char boundary");
    let end = rest.find("\n}\n").map_or(rest.len(), |i| i + 3);
    rest.get(..end).expect("a char boundary")
}

/// Where `what` stands in `body`, which must say it.
fn at(body: &str, what: &str) -> usize {
    body.find(what)
        .unwrap_or_else(|| panic!("`{what}` is gone from:\n{body}"))
}

/// The arguments of the first call of `callee` in `body`.
fn arguments(body: &str, callee: &str) -> Vec<String> {
    let call = format!("{callee}(");
    let from = at(body, &call) + call.len();
    let mut depth = 0usize;
    let mut arguments = vec![String::new()];
    for c in body.get(from..).expect("a char boundary").chars() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => break,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                arguments.push(String::new());
                continue;
            }
            _ => {}
        }
        arguments.last_mut().expect("one at least").push(c);
    }
    arguments
        .iter()
        .map(|argument| argument.trim().to_string())
        .filter(|argument| !argument.is_empty())
        .collect()
}

/// The calls that kill. `.close(` is forbidden on any receiver: under the
/// name of one binding a renamed one would pass.
const KILL_PATH: [&str; 6] = [
    ".kill(",
    "io.kill",
    "close_with_deadline",
    "TerminalManager::close",
    ".close(",
    "taskkill",
];

fn kills_in(body: &str) -> usize {
    KILL_PATH.iter().map(|k| body.matches(k).count()).sum()
}

/// What the runner ends by itself it ends through
/// `TerminalManager::graceful_exit`. Two places reach the kill path: the
/// closer's `remove_left_over_tab`, for a tab whose session has left before,
/// and `take_away`, for a tab that a person ordered away.
///
/// A TRIPWIRE, not a proof: it matches text, so a kill in a helper of
/// another module walks past it.
#[test]
fn the_executor_never_reaches_a_kill_path() {
    let executor = production_half(include_str!("../wind_down_executor.rs"));
    assert_eq!(kills_in(&executor), 0, "wind_down_executor reaches a kill");
    // Not vacuous: the strip kept the one call that is allowed.
    assert_eq!(executor.matches(".graceful_exit(").count(), 1);
    assert!(executor.contains("EXIT_DEADLINE"));

    for (file, body) in closing_modules() {
        let (exits, kills) = match file.as_str() {
            "closer.rs" => (0, kills_in(item(&body, "async fn remove_left_over_tab("))),
            "anyway.rs" => (1, kills_in(item(&body, "async fn take_away("))),
            _ => (0, 0),
        };
        assert_eq!(
            body.matches(".graceful_exit(").count(),
            exits,
            "closing/{file} reaches a pane past `wind_down_exit`"
        );
        assert_eq!(
            kills_in(&body),
            kills,
            "closing/{file} reaches a kill where none belongs"
        );
    }
    let closer = closing_module("closer.rs");
    let removal = item(&closer, "async fn remove_left_over_tab(");
    assert_eq!(kills_in(removal), 1, "the closer removes one tab at a time");
    let end = item(&closer, "async fn end(");
    assert!(
        at(end, "if facts.claude == Claude::Gone {") < at(end, "remove_left_over_tab("),
        "a tab is removed only when its session has left"
    );
}

// ── An unread drain state does nothing ───────────────────────────────

#[test]
fn unknown_performs_no_action_in_either_direction() {
    let now = Utc::now();
    // Not a wind-down...
    assert_eq!(
        decide_tick(&unknown(), false, now),
        TickAction::Nothing,
        "an unreadable drain state must not wind anything down"
    );
    // ...and not an undrain either, even with a drain outstanding.
    assert_eq!(
        decide_tick(&unknown(), true, now),
        TickAction::Nothing,
        "an unreadable drain state must not restart anything"
    );
}

#[test]
fn a_drain_that_goes_unknown_and_then_clear_is_still_an_undrain() {
    let now = Utc::now();
    let mut was_drained = false;
    for (state, expected) in [
        (drained(), TickAction::WindDown),
        (unknown(), TickAction::Nothing),
        (CoordDrainState::Clear, TickAction::Undrain),
        (CoordDrainState::Clear, TickAction::Nothing),
    ] {
        let action = decide_tick(&state, was_drained, now);
        assert_eq!(
            action, expected,
            "{state:?} with owes_undrain={was_drained}"
        );
        match action {
            TickAction::WindDown => was_drained = true,
            TickAction::Undrain => was_drained = false,
            TickAction::Nothing => {}
        }
    }
}

#[test]
fn an_expired_drain_reads_as_allowing_exactly_as_the_spawn_gate_does() {
    let now = Utc::now();
    let expired = CoordDrainState::Drained {
        until: Some(now - chrono::Duration::seconds(1)),
        reason: None,
    };
    let live = CoordDrainState::Drained {
        until: Some(now + chrono::Duration::seconds(60)),
        reason: None,
    };
    assert_eq!(decide_tick(&expired, true, now), TickAction::Undrain);
    assert_eq!(decide_tick(&expired, false, now), TickAction::Nothing);
    assert_eq!(decide_tick(&live, false, now), TickAction::WindDown);
    // ...and the spawn gate agrees about the same two states.
    assert!(crate::coord_drain_state::gate_for_at(
        &expired,
        crate::coord_drain_state::SpawnOrigin::LoopingAgent,
        now
    )
    .allows());
    assert!(!crate::coord_drain_state::gate_for_at(
        &live,
        crate::coord_drain_state::SpawnOrigin::LoopingAgent,
        now
    )
    .allows());
}

#[test]
fn not_enrolled_is_an_undrain_not_a_wind_down() {
    let now = Utc::now();
    let not_enrolled = CoordDrainState::NotEnrolled {
        why: "no machine.json",
    };
    assert_eq!(decide_tick(&not_enrolled, true, now), TickAction::Undrain);
    assert_eq!(decide_tick(&not_enrolled, false, now), TickAction::Nothing);
}

// ── The wall-clock guard ─────────────────────────────────────────────

const TOL: Duration = CLOCK_SKEW_TOLERANCE;

#[test]
fn a_forward_wall_clock_step_quarantines_wind_down_for_a_grace_period() {
    let grace = Duration::from_secs(600);
    let mut guard = ClockJumpGuard::new();
    let t0 = Instant::now();
    // First tick establishes the reference.
    assert_eq!(
        guard.check(t0, 1_000_000, grace, TOL),
        ClockVerdict::Trustworthy
    );
    // A normal tick: both clocks advanced 30 s.
    assert_eq!(
        guard.check(t0 + TICK, 1_030_000, grace, TOL),
        ClockVerdict::Trustworthy
    );
    // An hour of wall clock across one 30 s tick — an NTP step or a resume.
    let jumped = guard.check(t0 + TICK * 2, 1_030_000 + 30_000 + 3_600_000, grace, TOL);
    assert_eq!(jumped, ClockVerdict::Jumped { skew_ms: 3_600_000 });
    // ...and the next ordinary tick is still refused.
    assert_eq!(
        guard.check(t0 + TICK * 3, 1_030_000 + 60_000 + 3_600_000, grace, TOL),
        ClockVerdict::Quarantined
    );
    // Past the quarantine it recovers.
    assert_eq!(
        guard.check(
            t0 + TICK * 2 + grace + TICK,
            1_030_000 + 30_000 + 3_600_000 + grace.as_millis() as i64 + 30_000,
            grace,
            TOL
        ),
        ClockVerdict::Trustworthy
    );
}

#[test]
fn a_backward_wall_clock_step_is_refused_too() {
    let grace = Duration::from_secs(600);
    let mut guard = ClockJumpGuard::new();
    let t0 = Instant::now();
    guard.check(t0, 1_000_000, grace, TOL);
    assert_eq!(
        guard.check(t0 + TICK, 1_000_000 + 30_000 - 600_000, grace, TOL),
        ClockVerdict::Jumped { skew_ms: -600_000 }
    );
}

#[test]
fn a_late_tick_is_not_a_clock_jump() {
    // Lateness moves BOTH clocks, so the skew stays ~0 however late the
    // tick is. Without this the executor would quarantine itself on any
    // loaded box.
    let grace = Duration::from_secs(600);
    let mut guard = ClockJumpGuard::new();
    let t0 = Instant::now();
    guard.check(t0, 1_000_000, grace, TOL);
    assert_eq!(
        guard.check(
            t0 + Duration::from_secs(900),
            1_000_000 + 900_000 + 200,
            grace,
            TOL
        ),
        ClockVerdict::Trustworthy
    );
}

/// The tolerance boundary is exclusive on `>`, so a skew EQUAL to it still
/// passes and one millisecond more does not. Exercised at a value other
/// than the shipped constant, which is only possible because the parameter
/// exists.
#[test]
fn the_skew_tolerance_boundary_is_exact() {
    let grace = Duration::from_secs(600);
    let tol = Duration::from_millis(1_000);
    let t0 = Instant::now();

    let mut at = ClockJumpGuard::new();
    at.check(t0, 0, grace, tol);
    assert_eq!(
        at.check(t0 + TICK, 30_000 + 1_000, grace, tol),
        ClockVerdict::Trustworthy
    );

    let mut over = ClockJumpGuard::new();
    over.check(t0, 0, grace, tol);
    assert_eq!(
        over.check(t0 + TICK, 30_000 + 1_001, grace, tol),
        ClockVerdict::Jumped { skew_ms: 1_001 }
    );
}

/// A live quarantine must survive a supervised respawn, which is exactly
/// what holding the guard in the loop's own state would have lost.
#[test]
fn the_clock_guard_is_process_lifetime_not_per_run() {
    // Two `check_clock` calls through the shared guard establish a
    // reference the second call can be judged against — an accessor over a
    // per-run value could not do that at all.
    let grace = Duration::from_secs(600);
    assert_eq!(check_clock(grace), ClockVerdict::Trustworthy);
    assert!(
        clock_guard().lock().unwrap().last.is_some(),
        "the shared guard did not retain its reference"
    );
    // The loop's own state must not carry one.
    let state = ExecutorState::default();
    assert!(!state.was_drained);
    assert!(!state.inherited_checked);
}

// ── The persisted stopped-by-drain set ───────────────────────────────

#[test]
fn the_stopped_by_drain_set_round_trips_and_an_unreadable_file_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wind-down-stopped-stewards.json");
    assert!(StoppedByDrain::load(&path).is_empty(), "absent file");

    let mut set = StoppedByDrain::load(&path);
    assert!(set.insert("merge-train"));
    assert!(!set.insert("merge-train"), "idempotent per kind");
    assert!(set.insert("cleanup"));
    set.save(&path);

    let reloaded = StoppedByDrain::load(&path);
    assert_eq!(
        reloaded.kinds().collect::<Vec<_>>(),
        vec!["cleanup", "merge-train"]
    );

    std::fs::write(&path, b"not json").unwrap();
    assert!(
        StoppedByDrain::load(&path).is_empty(),
        "an unparseable file is an empty set, never an error"
    );
}

/// A runner restarted mid-drain has `was_drained: false` in memory, but the
/// persisted set still names what it owes — and that is what
/// [`tick_once`] folds into `owes_undrain`, so the stewards come back.
#[test]
fn a_non_empty_persisted_set_is_itself_an_owed_undrain() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wind-down-stopped-stewards.json");
    let mut set = StoppedByDrain::default();
    set.insert("merge-train");
    set.save(&path);

    // What a freshly started process sees: nothing in memory...
    let in_memory = false;
    // ...and the durable half.
    let owes = in_memory || !StoppedByDrain::load(&path).is_empty();
    assert!(owes);
    assert_eq!(
        decide_tick(&CoordDrainState::Clear, owes, Utc::now()),
        TickAction::Undrain
    );
}

/// S-2: a kind leaves the set ONE AT A TIME, after its own restart settled.
/// The all-or-nothing `drain_all` this replaced lost every kind to a crash
/// between the save and the restarts, and lost a deferred one permanently.
#[test]
fn a_kind_leaves_the_set_one_at_a_time() {
    let mut set = StoppedByDrain::default();
    set.insert("dev-ops");
    set.insert("merge-train");
    assert!(set.remove("dev-ops"));
    assert!(!set.remove("dev-ops"), "removing twice is a no-op");
    assert_eq!(set.kinds().collect::<Vec<_>>(), vec!["merge-train"]);
    assert!(!set.is_empty(), "the undeferred kind is still owed");
    assert!(set.remove("merge-train"));
    assert!(set.is_empty());
}

// ── A tick's one budget ──────────────────────────────────────────────

/// The drain arm gets what the closer of finished sessions left of the
/// tick's one budget, and skips every session that one tried to close.
#[test]
fn a_drained_tick_spends_one_budget_and_skips_what_was_tried() {
    let none = drain_share_after(Vec::new());
    assert_eq!(none.budget, MAX_CLOSES_PER_TICK);
    assert!(none.skip.is_empty());

    let tried = |n: usize| (0..n).map(|i| format!("s{i}")).collect::<Vec<_>>();
    let share = drain_share_after(tried(3));
    assert_eq!(share.budget, MAX_CLOSES_PER_TICK - 3);
    assert_eq!(share.skip, tried(3).into_iter().collect());
    assert_eq!(drain_share_after(tried(MAX_CLOSES_PER_TICK + 1)).budget, 0);
}

/// Finished sessions are looked after on every tick, before anything that
/// the drain state or this executor's own switch decides. The drain arm
/// then gets its share of the budget, and only under a clock it can trust.
#[test]
fn a_tick_looks_after_finished_sessions_first_and_then_shares_the_budget() {
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let executor = production_half(include_str!("../wind_down_executor.rs"));
    let tick = one_line(item(&executor, "async fn tick_once("));
    let steps = [
        "let tried = crate::session::closing::pass(&app, clock_ok).await;",
        "if !enabled() { return; }",
        "TickAction::WindDown => {",
        "ClockVerdict::Trustworthy => { \
         wind_down_once(&app, grace, drain_share_after(tried)).await }",
    ];
    for pair in steps.windows(2) {
        assert!(at(&tick, pair[0]) < at(&tick, pair[1]), "{pair:?}");
    }
    assert_eq!(executor.matches("wind_down_once(").count(), 2, "one caller");
    // Both halves of the share are applied before anything is closed.
    let arm = one_line(item(&executor, "async fn wind_down_once("));
    let steps = [
        "candidates.retain(|(session_id, _)| !share.skip.contains(session_id));",
        "candidates.truncate(share.budget);",
        "close_batch(candidates, &effects).await;",
    ];
    for pair in steps.windows(2) {
        assert!(at(&arm, pair[0]) < at(&arm, pair[1]), "{pair:?}");
    }
}

// ── The one pass lock ────────────────────────────────────────────────

/// A request never waits on another pass for long: while the lock is held
/// it gets no turn, and takes the lock once it is free.
#[tokio::test(start_paused = true)]
async fn the_door_waits_for_a_running_pass_and_then_answers_busy() {
    let patience = Duration::from_secs(30);
    let held = close_pass().lock().await;
    assert!(acquire_close_pass(patience).await.is_none());
    drop(held);
    assert!(acquire_close_pass(patience).await.is_some());
}

/// Both passes take the ONE pass lock and HOLD it: the tick for its whole
/// body, a request before it looks at anything. An edit that drops either
/// lock, or binds it to `_` (which gives it back at once), fails here.
#[test]
fn the_tick_and_the_door_take_the_one_pass_lock() {
    let executor = production_half(include_str!("../wind_down_executor.rs"));
    let tick = item(&executor, "async fn tick_once(");
    assert!(
        at(tick, "let _pass = close_pass().lock().await;")
            < at(tick, "crate::session::closing::pass("),
        "{tick}"
    );
    let on_request = closing_module("on_request.rs");
    let door = item(&on_request, "async fn close_now(");
    assert!(door.contains("judge_and_close(app, terminal_id).await"));
    let judge = item(&on_request, "async fn judge_and_close(");
    assert!(
        at(
            judge,
            "let Some(_pass) = acquire_close_pass(WAIT_FOR_THE_PASS).await else {"
        ) < at(judge, "seen(&here)"),
        "{judge}"
    );
}

// ── Which sessions a pass may close ──────────────────────────────────

fn view(eligibility: &'static str) -> wind_down::WindDownView {
    wind_down::WindDownView {
        eligibility,
        since: Some(1),
        until: None,
        reason: None,
        idle_evidence: None,
        screen_vetoes_exit: false,
        kind: SessionKind::Terminal,
        custody: None,
    }
}

fn candidate_proc(
    pid: u32,
    session_id: Option<&str>,
    verdict: Option<&'static str>,
    nested: bool,
) -> LiveClaudeProcess {
    LiveClaudeProcess {
        pid,
        parent_pid: None,
        image: Some("claude".to_string()),
        age_s: Some(60),
        cwd: None,
        has_live_children: Some(false),
        nested_under_claude: nested,
        session_id: session_id.map(str::to_string),
        session_status: Some("finished".to_string()),
        session_status_since: None,
        blocks_restart: false,
        wind_down: verdict.map(view),
        stray_wait_shells: 0,
    }
}

fn observed_with(pairs: &[(&str, &str)]) -> wind_down_observer::ObservedInputs {
    wind_down_observer::ObservedInputs {
        terminal_by_session: pairs
            .iter()
            .map(|(s, t)| (s.to_string(), t.to_string()))
            .collect(),
        looping_registry_resolved: true,
        ..Default::default()
    }
}

/// Only an `Eligible` verdict is a candidate — the mutation that deletes
/// the filter, and the one that weakens it to "has a verdict at all", both
/// close sessions the grace period is still protecting.
#[test]
fn only_an_eligible_verdict_is_a_candidate() {
    let observed = observed_with(&[
        ("s-ok", "t1"),
        ("s-not-yet", "t2"),
        ("s-inel", "t3"),
        ("s-unk", "t4"),
    ]);
    let processes = vec![
        candidate_proc(1, Some("s-ok"), Some("eligible"), false),
        candidate_proc(2, Some("s-not-yet"), Some("not_yet"), false),
        candidate_proc(3, Some("s-inel"), Some("ineligible"), false),
        candidate_proc(4, Some("s-unk"), Some("unknown"), false),
    ];
    assert_eq!(
        select_candidates(&processes, &observed),
        vec![("s-ok".to_string(), "t1".to_string())]
    );
}

/// Panes whose screen vetoes idle can never be exited, so they must not
/// take the close slots of the ones behind them.
#[test]
fn panes_whose_screen_vetoes_the_exit_take_no_close_slot() {
    let names: Vec<(String, String)> = (0..=MAX_CLOSES_PER_TICK)
        .map(|i| (format!("s{i}"), format!("t{i}")))
        .collect();
    let pairs: Vec<(&str, &str)> = names
        .iter()
        .map(|(s, t)| (s.as_str(), t.as_str()))
        .collect();
    let observed = observed_with(&pairs);
    let processes: Vec<LiveClaudeProcess> = pairs
        .iter()
        .enumerate()
        .map(|(i, (s, _))| {
            let pid = u32::try_from(i).unwrap() + 1;
            let mut proc = candidate_proc(pid, Some(s), Some("eligible"), false);
            if let Some(view) = proc.wind_down.as_mut() {
                view.screen_vetoes_exit = i < MAX_CLOSES_PER_TICK;
            }
            proc
        })
        .collect();
    assert_eq!(
        select_candidates(&processes, &observed),
        vec![names[MAX_CLOSES_PER_TICK].clone()]
    );
}

/// N-4: the nested check is the function's own, not a collaborator's.
#[test]
fn a_nested_subagent_is_not_a_candidate_even_with_an_eligible_verdict() {
    let observed = observed_with(&[("s-nested", "t1")]);
    // An eligible verdict AND nested — the observer would not produce this,
    // which is exactly why the function must refuse it itself.
    let processes = vec![candidate_proc(1, Some("s-nested"), Some("eligible"), true)];
    assert!(select_candidates(&processes, &observed).is_empty());
}

/// A process with NO verdict is not a candidate either — that is how a
/// nested subagent (and anything the observer could not judge) is excluded.
/// `.is_some()` in place of `.is_eligible()` fails here.
#[test]
fn a_process_with_no_verdict_is_never_a_candidate() {
    let observed = observed_with(&[("s-nested", "t1")]);
    let processes = vec![candidate_proc(1, Some("s-nested"), None, true)];
    assert!(select_candidates(&processes, &observed).is_empty());
}

/// An eligible process the pass cannot resolve to a pane is skipped rather
/// than closed against a guessed terminal.
#[test]
fn an_eligible_process_with_no_pane_is_skipped() {
    let processes = vec![
        candidate_proc(1, Some("s-unmapped"), Some("eligible"), false),
        candidate_proc(2, None, Some("eligible"), false),
    ];
    assert!(select_candidates(&processes, &observed_with(&[])).is_empty());
}

/// ONE candidate per PANE: two top-level `claude` processes attributed to
/// the same terminal must not spend two of the tick's budget slots on one
/// close, the second of which lands on a pane that is already gone.
#[test]
fn two_processes_on_one_pane_yield_one_candidate() {
    let observed = observed_with(&[("s-a", "t1"), ("s-b", "t1"), ("s-c", "t2")]);
    let processes = vec![
        candidate_proc(1, Some("s-a"), Some("eligible"), false),
        candidate_proc(2, Some("s-b"), Some("eligible"), false),
        candidate_proc(3, Some("s-c"), Some("eligible"), false),
    ];
    let got = select_candidates(&processes, &observed);
    assert_eq!(
        got,
        vec![
            ("s-a".to_string(), "t1".to_string()),
            ("s-c".to_string(), "t2".to_string())
        ],
        "the first process on a pane wins and the second is dropped"
    );
}

// ── The close batch, at its call site ────────────────────────────────
//
// These drive [`close_batch`] with a double whose seam is BELOW
// `graceful_exit`, so what is asserted is the wiring: the order, the skips,
// and the two records.

/// A [`CloseEffects`] that records every call and answers from a script.
struct RecordingEffects {
    /// What `still_drained` answers, call by call; the last answer stays.
    drained: Vec<bool>,
    drained_calls: std::sync::atomic::AtomicUsize,
    /// What `recheck` answers, by terminal id. Absent = `None` (gone).
    verdicts: HashMap<String, wind_down::WindDownView>,
    /// What `wind_down_one` answers, by terminal id. Absent = `Exited`
    /// with one pid — the ordinary case.
    outcomes: HashMap<String, Result<GracefulExitOutcome, String>>,
    /// Which terminals hold a steward, and of which kind.
    stewards: HashMap<String, String>,
    calls: std::sync::Mutex<Vec<String>>,
}

impl RecordingEffects {
    fn new() -> Self {
        Self {
            drained: vec![true],
            drained_calls: std::sync::atomic::AtomicUsize::new(0),
            verdicts: HashMap::new(),
            outcomes: HashMap::new(),
            stewards: HashMap::new(),
            calls: std::sync::Mutex::new(Vec::new()),
        }
    }
    fn eligible(mut self, terminal_id: &str) -> Self {
        self.verdicts
            .insert(terminal_id.to_string(), view("eligible"));
        self
    }
    fn not_yet(mut self, terminal_id: &str) -> Self {
        self.verdicts
            .insert(terminal_id.to_string(), view("not_yet"));
        self
    }
    fn drained(mut self, script: &[bool]) -> Self {
        self.drained = script.to_vec();
        self
    }
    fn steward(mut self, terminal_id: &str, kind: &str) -> Self {
        self.stewards
            .insert(terminal_id.to_string(), kind.to_string());
        self
    }
    fn outcome(mut self, terminal_id: &str, outcome: GracefulExitOutcome) -> Self {
        self.outcomes.insert(terminal_id.to_string(), Ok(outcome));
        self
    }
    fn exit_fails(mut self, terminal_id: &str) -> Self {
        self.outcomes
            .insert(terminal_id.to_string(), Err("no such pane".to_string()));
        self
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn log(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

fn exited() -> GracefulExitOutcome {
    GracefulExitOutcome::Exited {
        waited_ms: 10,
        claude_pids: vec![42],
    }
}

#[async_trait::async_trait]
impl CloseEffects for RecordingEffects {
    fn still_drained(&self) -> bool {
        self.log("drained?".to_string());
        let n = self
            .drained_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self
            .drained
            .get(n)
            .unwrap_or(self.drained.last().expect("one answer at least"))
    }
    async fn recheck(
        &self,
        _session_id: &str,
        terminal_id: &str,
    ) -> Option<wind_down::WindDownView> {
        self.log(format!("recheck:{terminal_id}"));
        self.verdicts.get(terminal_id).cloned()
    }
    async fn wind_down_one(
        &self,
        _session_id: &str,
        terminal_id: &str,
    ) -> Result<GracefulExitOutcome, String> {
        self.log(format!("exit:{terminal_id}"));
        self.outcomes
            .get(terminal_id)
            .cloned()
            .unwrap_or_else(|| Ok(exited()))
    }
    fn session_kind(&self, terminal_id: &str) -> SessionKind {
        if self.stewards.contains_key(terminal_id) {
            SessionKind::Steward
        } else {
            SessionKind::Terminal
        }
    }
    fn steward_kind(&self, terminal_id: &str) -> Option<String> {
        self.stewards.get(terminal_id).cloned()
    }
    fn record_outcome(&self, session_id: &str, outcome: &GracefulExitOutcome) {
        let word = outcome_word(outcome).unwrap_or("-");
        self.log(format!("record_outcome:{session_id}:{word}"));
    }
    fn record_claude_seen(&self, terminal_id: &str) {
        self.log(format!("claude_seen:{terminal_id}"));
    }
    async fn record_stopped_by_drain(&self, kind: &str) {
        self.log(format!("stopped_by_drain:{kind}"));
    }
}

fn batch(ids: &[&str]) -> Vec<(String, String)> {
    ids.iter()
        .map(|t| (format!("s-{t}"), (*t).to_string()))
        .collect()
}

/// The first candidate is closed on the pass's own verdict; every later one
/// is observed again FIRST, and closed only if that answer admits it.
#[tokio::test]
async fn the_first_candidate_is_closed_unrechecked_and_the_rest_are_rechecked_first() {
    let effects = RecordingEffects::new().eligible("t2").eligible("t3");
    let outcomes = close_batch(batch(&["t1", "t2", "t3"]), &effects).await;

    let order: Vec<String> = effects
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("recheck:") || c.starts_with("exit:"))
        .collect();
    assert_eq!(
        order,
        vec![
            // No `recheck:t1` — the first one is exempt, and only that.
            "exit:t1",
            "recheck:t2",
            "exit:t2",
            "recheck:t3",
            "exit:t3",
        ],
        "every candidate after the first must be re-observed BEFORE it is closed"
    );
    assert_eq!(outcomes, vec![CandidateOutcome::Attempted; 3]);
}

/// The operator came back to t2 while t1 was being closed. A re-check that
/// answers `NotYet` skips that close and keeps going: it neither closes t2
/// nor abandons the batch.
#[tokio::test]
async fn a_candidate_whose_grace_clock_restarted_is_skipped_not_closed() {
    let effects = RecordingEffects::new().not_yet("t2").eligible("t3");
    let outcomes = close_batch(batch(&["t1", "t2", "t3"]), &effects).await;

    assert!(
        !effects.calls().contains(&"exit:t2".to_string()),
        "t2 was re-observed and must NOT have been closed"
    );
    assert_eq!(
        outcomes,
        vec![
            CandidateOutcome::Attempted,
            CandidateOutcome::NoLongerEligible,
            CandidateOutcome::Attempted
        ]
    );
}

/// A re-check that cannot find the session answers `None`, and that must
/// never be read as "nothing changed".
#[tokio::test]
async fn a_candidate_the_recheck_cannot_find_is_not_closed() {
    let effects = RecordingEffects::new();
    let outcomes = close_batch(batch(&["t1", "t2"]), &effects).await;

    assert!(!effects.calls().contains(&"exit:t2".to_string()));
    assert_eq!(
        outcomes,
        vec![
            CandidateOutcome::Attempted,
            CandidateOutcome::NoLongerEligible
        ]
    );
}

/// "Only while drained" holds for each CLOSE, not only for the tick: a batch
/// can run for minutes. The drain lifting mid-batch leaves every remaining
/// candidate alone.
#[tokio::test]
async fn the_drain_lifting_mid_batch_stops_the_pass() {
    let effects = RecordingEffects::new()
        .drained(&[true, false])
        .eligible("t2")
        .eligible("t3");
    let outcomes = close_batch(batch(&["t1", "t2", "t3"]), &effects).await;

    assert!(
        !effects.calls().iter().any(|c| c.ends_with(":t2")),
        "t2 must not even be re-observed once the drain has lifted"
    );
    assert_eq!(
        outcomes,
        vec![CandidateOutcome::Attempted, CandidateOutcome::DrainLifted]
    );
}

/// A census with many eligible sessions closes [`MAX_CLOSES_PER_TICK`] and
/// leaves the rest to the next tick.
#[tokio::test]
async fn the_batch_never_exceeds_the_per_tick_budget() {
    let ids: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
    let mut effects = RecordingEffects::new();
    for id in &ids {
        effects = effects.eligible(id);
    }
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let outcomes = close_batch(batch(&refs), &effects).await;

    assert_eq!(outcomes.len(), MAX_CLOSES_PER_TICK);
    assert_eq!(
        effects
            .calls()
            .iter()
            .filter(|c| c.starts_with("exit:"))
            .count(),
        MAX_CLOSES_PER_TICK
    );
}

/// A steward whose `claude` left is recorded as owed a restart, and a plain
/// terminal session is NOT.
#[tokio::test]
async fn a_steward_whose_claude_left_is_recorded_as_owed_a_restart() {
    let effects = RecordingEffects::new()
        .steward("t1", "merge-train")
        .eligible("t2");
    close_batch(batch(&["t1", "t2"]), &effects).await;

    let calls = effects.calls();
    assert!(
        calls.contains(&"stopped_by_drain:merge-train".to_string()),
        "the steward kind must be owed a restart on undrain: {calls:?}"
    );
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("stopped_by_drain:"))
            .count(),
        1,
        "t2 is an ordinary terminal session and owes nothing: {calls:?}"
    );
}

/// The question is whether `claude` left, not whether the tab closed. A
/// refused close is reached only AFTER `claude` is gone, so it owes the
/// restart too.
#[tokio::test]
async fn a_steward_whose_close_was_refused_still_owes_a_restart() {
    let effects = RecordingEffects::new().steward("t1", "dev-ops").outcome(
        "t1",
        GracefulExitOutcome::CloseRefused {
            waited_ms: 10,
            claude_pids: vec![7],
            reason: "pane not provably clear".to_string(),
        },
    );
    close_batch(batch(&["t1"]), &effects).await;

    assert!(effects
        .calls()
        .contains(&"stopped_by_drain:dev-ops".to_string()));
}

/// The latch that the steward registry depends on is written by THIS
/// executor, from what the exit already saw, and not by an HTTP probe that
/// nobody sends to an unattended runner.
#[tokio::test]
async fn an_exit_that_saw_a_claude_latches_it_on_the_steward_registry() {
    let effects = RecordingEffects::new().steward("t1", "merge-train");
    close_batch(batch(&["t1"]), &effects).await;

    assert!(
        effects.calls().contains(&"claude_seen:t1".to_string()),
        "a graceful exit carrying claude_pids is proof the pane was occupied"
    );
}

/// An exit that saw NOTHING must not latch it. `NoLiveClaude` is "looked,
/// found none"; latching on it would mark a pane occupied that never was,
/// which is how a pane that is only starting gets reaped.
#[tokio::test]
async fn an_exit_that_saw_no_claude_latches_nothing() {
    let effects = RecordingEffects::new()
        .steward("t1", "merge-train")
        .outcome("t1", GracefulExitOutcome::NoLiveClaude);
    close_batch(batch(&["t1"]), &effects).await;

    let calls = effects.calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("claude_seen:")),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("stopped_by_drain:")),
        "and nothing left, so nothing is owed: {calls:?}"
    );
}

/// An exit that could not START is not an attempt at anything, and the batch
/// goes on after it.
#[tokio::test]
async fn an_exit_that_could_not_start_is_not_reported_as_attempted() {
    let effects = RecordingEffects::new().exit_fails("t1").eligible("t2");
    let outcomes = close_batch(batch(&["t1", "t2"]), &effects).await;

    assert_eq!(
        outcomes,
        vec![
            CandidateOutcome::ExitNotStarted,
            CandidateOutcome::Attempted
        ]
    );
    let calls = effects.calls();
    assert!(
        !calls.iter().any(|c| c.starts_with("record_outcome:s-t1")),
        "nothing happened to that session, so nothing is stamped on it: {calls:?}"
    );
    assert!(
        !calls.contains(&"claude_seen:t1".to_string()),
        "an exit that never started gathered no evidence to latch: {calls:?}"
    );
    for expected in ["record_outcome:s-t2:closed", "claude_seen:t2"] {
        assert!(calls.contains(&expected.to_string()), "{calls:?}");
    }
}

// ── The close authority ──────────────────────────────────────────────

/// This module's ONE `graceful_exit(` call hands over the authority made
/// from the caller's proof, made once and at that call. The drain arm has no
/// proof to hand over, neither in its batch nor at its exit.
#[test]
fn the_one_graceful_exit_call_passes_the_authority_made_from_the_proof() {
    let executor = production_half(include_str!("../wind_down_executor.rs"));
    assert_eq!(executor.matches(".graceful_exit(").count(), 1);
    assert_eq!(
        arguments(&executor, ".graceful_exit"),
        [
            "terminal_id",
            "EXIT_DEADLINE",
            "guard.map(CloseAuthority::for_finished_close)",
            "exempt"
        ]
    );
    assert_eq!(executor.matches("CloseAuthority::").count(), 1);

    let drain = item(&executor, "impl CloseEffects for LiveCloseEffects<'_> {");
    for body in [
        item(&executor, "async fn close_batch<"),
        item(&executor, "trait CloseEffects {"),
        drain,
    ] {
        assert!(!body.contains("CloseAuthority"), "{body}");
        assert!(!body.contains("GuardClose"), "{body}");
    }
    assert_eq!(
        arguments(drain, "wind_down_exit"),
        [
            "&self.manager",
            "CloseArm::Drain",
            "session_id",
            "terminal_id",
            "kind",
            "ChildExemptions::none()",
            "None"
        ]
    );
}

/// The closer's one typed `/exit` carries the proof of a decided close, made
/// for the very session and tab that it names.
#[test]
fn the_closer_presents_the_proof_of_the_session_and_tab_it_decided() {
    let closer = closing_module("closer.rs");
    assert_eq!(closer.matches("wind_down_exit(").count(), 1);
    assert_eq!(closer.matches("GuardClose::decided(").count(), 1);
    let end = item(&closer, "async fn end(");
    let decided = arguments(end, "let Some(token) = GuardClose::decided");
    assert_eq!(decided, ["decision", "tab.claude_session_id()", "&tab.id"]);
    assert_eq!(
        arguments(end, "wind_down_exit"),
        [
            "&here.manager",
            "CloseArm::FinishedClose",
            decided[1].as_str(),
            decided[2].as_str(),
            "SessionKind::Terminal",
            "ChildExemptions::of_an_idle_session(nothing_open)",
            "Some(token)"
        ]
    );
}

/// A [`CloseEffects`] whose EXIT is the production [`wind_down_exit`], as
/// [`LiveCloseEffects`] calls it, against a real `TerminalManager`.
struct ManagerEffects {
    manager: Arc<TerminalManager>,
    outcomes: std::sync::Mutex<Vec<(String, GracefulExitOutcome)>>,
    claude_seen: std::sync::Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl CloseEffects for ManagerEffects {
    fn still_drained(&self) -> bool {
        true
    }
    async fn recheck(
        &self,
        _session_id: &str,
        _terminal_id: &str,
    ) -> Option<wind_down::WindDownView> {
        Some(view("eligible"))
    }
    async fn wind_down_one(
        &self,
        session_id: &str,
        terminal_id: &str,
    ) -> Result<GracefulExitOutcome, String> {
        wind_down_exit(
            &self.manager,
            CloseArm::Drain,
            session_id,
            terminal_id,
            SessionKind::Terminal,
            ChildExemptions::none(),
            None,
        )
        .await
    }
    fn session_kind(&self, _terminal_id: &str) -> SessionKind {
        SessionKind::Terminal
    }
    fn steward_kind(&self, _terminal_id: &str) -> Option<String> {
        None
    }
    fn record_outcome(&self, session_id: &str, outcome: &GracefulExitOutcome) {
        self.outcomes
            .lock()
            .unwrap()
            .push((session_id.to_string(), outcome.clone()));
    }
    fn record_claude_seen(&self, terminal_id: &str) {
        self.claude_seen
            .lock()
            .unwrap()
            .push(terminal_id.to_string());
    }
    async fn record_stopped_by_drain(&self, kind: &str) {
        panic!("a terminal session owes no steward restart: {kind}");
    }
}

/// The pane holds ONE live `claude` with ZERO children at an empty prompt
/// that would accept `/exit`, and its session is finished and idle past its
/// grace period. The drain arm still does not close it: it is REFUSED
/// `no_close_authority`. Nothing is typed, nothing killed, the pane stays
/// registered, the refusal is recorded, and the pids it saw still latch
/// `claude_seen`.
#[tokio::test(start_paused = true)]
async fn the_drain_arm_is_refused_no_close_authority_on_a_finished_session_with_zero_children() {
    let pane = crate::terminal::session::tests::live_claude_pane();
    let manager = Arc::new(TerminalManager::new());
    manager.insert_for_test("t-finished", pane.session.clone());
    let effects = ManagerEffects {
        manager: manager.clone(),
        outcomes: std::sync::Mutex::default(),
        claude_seen: std::sync::Mutex::default(),
    };

    let batch = vec![("s-finished".to_string(), "t-finished".to_string())];
    let came = close_batch(batch, &effects).await;

    assert_eq!(came, vec![CandidateOutcome::Attempted]);
    let refused = GracefulExitOutcome::NoCloseAuthority {
        claude_pids: pane.claude_pids.clone(),
    };
    assert_eq!(outcome_word(&refused), Some(WIND_DOWN_NO_CLOSE_AUTHORITY));
    assert_eq!(
        *effects.outcomes.lock().unwrap(),
        vec![("s-finished".to_string(), refused)]
    );
    assert!(
        pane.typed().is_empty(),
        "a byte reached a live claude without a close authority"
    );
    assert_eq!(pane.kills(), 0);
    assert!(
        manager.get("t-finished").is_some(),
        "a refused close must leave the pane registered"
    );
    assert_eq!(
        *effects.claude_seen.lock().unwrap(),
        vec!["t-finished".to_string()],
        "the refusal's pids are positive evidence a claude was there"
    );
}

/// The scripted `claude` of `pane` leaves as soon as `/exit` has been typed
/// into it, which is what lets the real primitive run to `Exited`. Gives up
/// after ten virtual seconds without `/exit`, so a close that never types it
/// fails its test instead of hanging it.
async fn claude_leaves_once_exit_is_typed(pane: &crate::terminal::session::tests::ScriptedPane) {
    for _ in 0..1_000 {
        if pane.typed().ends_with(b"/exit\r") {
            pane.claude_leaves();
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// [`wind_down_exit`] makes an authority only for the close its proof is
/// about, and only for the closer of finished sessions. Each refusal is an
/// `Err` before the primitive is reached: nothing typed, nothing killed, the
/// pane registered. Without a proof the closer is refused
/// `no_close_authority` like every other caller, and with the right one the
/// session leaves.
#[tokio::test(start_paused = true)]
async fn wind_down_exit_refuses_a_token_for_another_close_or_under_the_drain_arm() {
    async fn exit(
        manager: &Arc<TerminalManager>,
        arm: CloseArm,
        guard: Option<GuardClose>,
    ) -> Result<GracefulExitOutcome, String> {
        wind_down_exit(
            manager,
            arm,
            "s-finished",
            "t-finished",
            SessionKind::Terminal,
            ChildExemptions::none(),
            guard,
        )
        .await
    }
    let cases: Vec<(&str, CloseArm, Option<GuardClose>)> = vec![
        (
            "a proof for another session",
            CloseArm::FinishedClose,
            Some(GuardClose::for_test("s-other", "t-finished")),
        ),
        (
            "a proof for another pane",
            CloseArm::FinishedClose,
            Some(GuardClose::for_test("s-finished", "t-other")),
        ),
        (
            "a proof presented by the drain arm",
            CloseArm::Drain,
            Some(GuardClose::for_test("s-finished", "t-finished")),
        ),
    ];
    for (name, arm, guard) in cases {
        let pane = crate::terminal::session::tests::live_claude_pane();
        let manager = Arc::new(TerminalManager::new());
        manager.insert_for_test("t-finished", pane.session.clone());
        let refused = exit(&manager, arm, guard).await;
        assert!(
            refused.as_ref().is_err_and(|e| e.starts_with("refused:")),
            "{name}: {refused:?}"
        );
        assert!(pane.typed().is_empty(), "{name}: typed into a live claude");
        assert_eq!(pane.kills(), 0, "{name}");
        assert!(manager.get("t-finished").is_some(), "{name}");
    }

    // No proof.
    let pane = crate::terminal::session::tests::live_claude_pane();
    let manager = Arc::new(TerminalManager::new());
    manager.insert_for_test("t-finished", pane.session.clone());
    let outcome = exit(&manager, CloseArm::FinishedClose, None)
        .await
        .expect("the pane is registered");
    assert_eq!(
        outcome,
        GracefulExitOutcome::NoCloseAuthority {
            claude_pids: pane.claude_pids.clone()
        }
    );
    assert!(pane.typed().is_empty());

    // The right one.
    let pane = crate::terminal::session::tests::live_claude_pane();
    let manager = Arc::new(TerminalManager::new());
    manager.insert_for_test("t-finished", pane.session.clone());
    let leaves = claude_leaves_once_exit_is_typed(&pane);
    let (admitted, ()) = tokio::join!(
        exit(
            &manager,
            CloseArm::FinishedClose,
            Some(GuardClose::for_test("s-finished", "t-finished")),
        ),
        leaves
    );
    assert!(
        matches!(admitted, Ok(GracefulExitOutcome::Exited { .. })),
        "{admitted:?}"
    );
}

/// `claude_was_observed` reads the pids the exit actually saw, so a variant
/// that carries an EMPTY list is not evidence either.
#[test]
fn only_an_outcome_carrying_pids_is_evidence_a_claude_was_there() {
    assert!(claude_was_observed(&exited()));
    assert!(!claude_was_observed(&GracefulExitOutcome::NoLiveClaude));
    assert!(
        !claude_was_observed(&GracefulExitOutcome::ProbeUnavailable {
            detail: "unreadable".to_string()
        }),
        "could not look is never evidence"
    );
    assert!(
        !claude_was_observed(&GracefulExitOutcome::Exited {
            waited_ms: 1,
            claude_pids: vec![],
        }),
        "an empty pid list proves nothing, whatever the variant"
    );
    // `ExitStuck` means claude is STILL there — the strongest evidence of
    // all, and one `claude_left` deliberately excludes.
    let stuck = GracefulExitOutcome::ExitStuck {
        waited_ms: 1,
        claude_pids: vec![9],
        last_probe_unreadable: false,
    };
    assert!(claude_was_observed(&stuck));
    assert!(!claude_left(&stuck));
    // The close-authority refusal (R0a) comes after the probe FOUND the
    // claude, so its pids are evidence too, and the claude never left.
    let refused = GracefulExitOutcome::NoCloseAuthority {
        claude_pids: vec![9],
    };
    assert!(claude_was_observed(&refused));
    assert!(!claude_left(&refused));
}

/// Every outcome maps to the word that is TRUE of it, and the two that
/// happen before anything is typed claim nothing at all.
#[test]
fn every_outcome_maps_to_the_word_that_is_true_of_it() {
    use crate::session::session_lifecycle_store::{
        WIND_DOWN_CLOSED, WIND_DOWN_CLOSE_REFUSED, WIND_DOWN_CLOSE_UNKNOWN, WIND_DOWN_EXIT_STUCK,
        WIND_DOWN_NOT_ATTEMPTED,
    };
    let pids = vec![42];
    let cases: Vec<(GracefulExitOutcome, Option<&str>, bool)> = vec![
        (
            GracefulExitOutcome::Exited {
                waited_ms: 1,
                claude_pids: pids.clone(),
            },
            Some(WIND_DOWN_CLOSED),
            true,
        ),
        (
            GracefulExitOutcome::ExitStuck {
                waited_ms: 1,
                claude_pids: pids.clone(),
                last_probe_unreadable: false,
            },
            Some(WIND_DOWN_EXIT_STUCK),
            // `claude` is STILL RUNNING: nothing was stopped, so nothing is
            // owed a restart.
            false,
        ),
        (
            GracefulExitOutcome::CloseRefused {
                waited_ms: 1,
                claude_pids: pids.clone(),
                reason: "r".into(),
            },
            Some(WIND_DOWN_CLOSE_REFUSED),
            true,
        ),
        (
            GracefulExitOutcome::CloseOutcomeUnknown {
                waited_ms: 1,
                claude_pids: pids.clone(),
                detail: "d".into(),
            },
            Some(WIND_DOWN_CLOSE_UNKNOWN),
            true,
        ),
        (
            GracefulExitOutcome::Refused {
                reason: "r".into(),
                claude_pids: pids.clone(),
            },
            Some(WIND_DOWN_NOT_ATTEMPTED),
            false,
        ),
        (
            GracefulExitOutcome::WriteFailed {
                error: "e".into(),
                claude_pids: pids.clone(),
            },
            Some(WIND_DOWN_NOT_ATTEMPTED),
            false,
        ),
        (
            GracefulExitOutcome::NoCloseAuthority {
                claude_pids: pids.clone(),
            },
            Some(WIND_DOWN_NO_CLOSE_AUTHORITY),
            false,
        ),
        (GracefulExitOutcome::NoLiveClaude, None, false),
        (
            GracefulExitOutcome::ProbeUnavailable { detail: "d".into() },
            None,
            false,
        ),
    ];
    for (outcome, word, left) in cases {
        assert_eq!(outcome_word(&outcome), word, "word for {outcome:?}");
        assert_eq!(claude_left(&outcome), left, "claude_left for {outcome:?}");
    }
}

/// S-1: the predicate a steward restart is owed on is "`claude` left", not
/// "the tab closed". `CloseRefused` and `CloseOutcomeUnknown` are reached
/// only AFTER the gone probes, so the steward really is stopped even though
/// its bare shell survives.
#[test]
fn a_refused_close_still_counts_as_the_steward_having_stopped() {
    assert!(claude_left(&GracefulExitOutcome::CloseRefused {
        waited_ms: 1,
        claude_pids: vec![42],
        reason: "a claude reappeared".into(),
    }));
    assert!(claude_left(&GracefulExitOutcome::CloseOutcomeUnknown {
        waited_ms: 1,
        claude_pids: vec![42],
        detail: "the close task died".into(),
    }));
    assert!(
        !claude_left(&GracefulExitOutcome::ExitStuck {
            waited_ms: 1,
            claude_pids: vec![42],
            last_probe_unreadable: false,
        }),
        "an exit-stuck steward is still running and is owed nothing"
    );
}

/// The lifecycle write this module makes. Absent record = no-op; present
/// record takes the word and the instant; a later write supersedes.
#[test]
fn the_wind_down_outcome_is_recorded_on_the_record_it_names() {
    use crate::session::session_lifecycle_store::SessionLifecycleStore;

    let dir = tempfile::tempdir().unwrap();
    let store = SessionLifecycleStore::open(dir.path().join("terminal-sessions.json")).unwrap();
    // An absent record is a no-op, not an error and not a new row.
    store.set_wind_down_outcome("missing", WIND_DOWN_CLOSED, WIND_DOWN_ARM_DRAIN, 10);
    assert!(store.get("missing").is_none());

    store.record_open(
        crate::session::session_lifecycle_store::TerminalSessionRecord {
            resume_flags: None,
            claude_session_id: "s1".to_string(),
            config_dir: None,
            working_dir: None,
            page_id: "default".to_string(),
            zone_index: 0,
            title: None,
            terminal_id: "t1".to_string(),
            opened_at: 1,
            last_seen_at: 2,
            state: "open".to_string(),
            closed_at: None,
            close_reason: None,
            provider: "claude".to_string(),
            lane: crate::session::session_lifecycle_store::SessionLane::Pty,
            origin: None,
            restore_pending_at: None,
            awaiting_account_since: None,
            confirmed_at: None,
            handle: None,
            account_label: None,
            account_wrapper: None,
            session_name: None,
            name_source: None,
            tenant_id: None,
            task_run_id: None,
            bypass_permissions: None,
            restored_from_boot_at: None,
            restore_tier: None,
            finished_at: None,
            wind_down_outcome: None,
            wind_down_at: None,
            wind_down_arm: None,
            finish_reason: None,
            finish_synced: false,
            finish_coord_session_id: None,
            finish_coord_readdressed: false,
            spawn_device_default: None,
            adopted_from: None,
            last_session_start_at: None,
            gate_id: None,
            gate_consuming_device_id: None,
            gate_bound_boot_ms: None,
            pane_native_terminal: None,
            spawn: None,
            run: Default::default(),
            gate_dispatched_at: None,
        },
    );
    assert!(store.get("s1").unwrap().wind_down_outcome.is_none());

    store.set_wind_down_outcome("s1", WIND_DOWN_EXIT_STUCK, WIND_DOWN_ARM_DRAIN, 111);
    let after = store.get("s1").unwrap();
    assert_eq!(
        after.wind_down_outcome.as_deref(),
        Some(WIND_DOWN_EXIT_STUCK)
    );
    assert_eq!(after.wind_down_at, Some(111));
    assert_eq!(after.wind_down_arm.as_deref(), Some(WIND_DOWN_ARM_DRAIN));
    // Orthogonal to `state`: an exit-stuck session is still open.
    assert_eq!(after.state, "open");

    store.set_wind_down_outcome("s1", WIND_DOWN_CLOSED, WIND_DOWN_ARM_FINISHED_CLOSE, 222);
    let later = store.get("s1").unwrap();
    assert_eq!(later.wind_down_outcome.as_deref(), Some(WIND_DOWN_CLOSED));
    assert_eq!(later.wind_down_at, Some(222));
    assert_eq!(
        later.wind_down_arm.as_deref(),
        Some(WIND_DOWN_ARM_FINISHED_CLOSE),
        "the arm is written with the outcome, so the two always describe the same act"
    );
}

// ── A closed session's transcript and custody record survive ─────────

/// The spellings of a deletion that no module on the way of a close may use:
/// a file removed, renamed or truncated, or a worktree removed or pruned. A
/// session's transcript lives under its account's config dir, and its custody
/// record in the git dir of its worktree.
const DELETIONS: [&str; 8] = [
    "remove_file",
    "remove_dir",
    "fs::rename",
    "set_len",
    "File::create",
    "worktree remove",
    "\"remove\"",
    "\"prune\"",
];

fn deletions_in(body: &str) -> Vec<&'static str> {
    DELETIONS
        .iter()
        .copied()
        .filter(|d| body.contains(d))
        .collect()
}

/// The scan reads each module's own text, not what the modules it calls do.
/// Writes are not scanned: the modules that write (this one its set of
/// stopped stewards, the closer its memory) replace a file of their own
/// whole through `crate::fs_atomic::atomic_write`. The close they end in
/// deletes one thing, the pane's own install-intercept shim dir; the test
/// below pins its reach.
#[test]
fn the_close_path_deletes_no_transcript_and_no_custody_record() {
    // Each module with an item late in its production half: it is there only
    // when the strip kept the whole half.
    for (name, src, late_item) in [
        (
            "wind_down_executor",
            include_str!("../wind_down_executor.rs"),
            "async fn undrain(",
        ),
        (
            "wind_down_observer",
            include_str!("../wind_down_observer.rs"),
            "fn looping_terminal_ids(",
        ),
        (
            "graceful_exit",
            include_str!("../../terminal/graceful_exit.rs"),
            "fn millis(",
        ),
        (
            "close_authority",
            include_str!("../../terminal/close_authority.rs"),
            "fn for_finished_close(",
        ),
        (
            "closing_door",
            include_str!("../../mcp/closing_door.rs"),
            "pub fn routes(",
        ),
    ] {
        let body = production_half(src);
        assert!(
            body.contains(late_item),
            "{name}: the strip lost `{late_item}`"
        );
        assert_eq!(deletions_in(&body), Vec::<&str>::new(), "{name}");
    }
    for (file, body) in closing_modules() {
        assert_eq!(deletions_in(&body), Vec::<&str>::new(), "closing/{file}");
    }
    // Of the closer, one module that lies deeper and one with a declared test
    // helper: the scan reads both, down to their last function.
    assert!(closing_module("trees/git.rs").contains("pub fn lines("));
    assert!(closing_module("trees.rs").contains("fn no_answer("));
    // The scan is not vacuous: each forbidden spelling, planted in a module
    // on the way of a close, is caught.
    let executor = production_half(include_str!("../wind_down_executor.rs"));
    for planted in [
        "let _ = std::fs::remove_file(&transcript);",
        "let _ = std::fs::remove_dir_all(&worktree);",
        "git(&[\"worktree\", \"remove\", path]);",
    ] {
        let mutated = format!("{executor}\n{planted}");
        assert!(!deletions_in(&mutated).is_empty(), "{planted}");
    }
}

/// The pane close removes only the pane's own install-intercept shim dir:
/// a sibling pane's shim dir, a transcript and a worktree's custody record
/// beside it are untouched.
#[test]
fn the_pane_close_removes_only_its_own_shim_dir() {
    use crate::install_effects_producer::intercept::shim_materializer;
    let root = tempfile::tempdir().expect("tempdir");
    let base = root.path();
    let own = base.join("qontinui-shim-t1");
    let sibling = base.join("qontinui-shim-t2");
    let transcript = base.join("projects").join("ws").join("s-1.jsonl");
    let custody = base
        .join("wt")
        .join(".git")
        .join("qontinui-wip-custody.json");
    for dir in [&own, &sibling] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("git"), b"shim").unwrap();
    }
    for (file, bytes) in [
        (&transcript, &b"{\"type\":\"user\"}\n"[..]),
        (&custody, b"{}"),
    ] {
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
    }

    shim_materializer::cleanup(base, "t1");

    assert!(!own.exists(), "the pane's own shim dir is removed");
    assert!(sibling.join("git").exists());
    assert_eq!(
        std::fs::read(&transcript).unwrap(),
        b"{\"type\":\"user\"}\n"
    );
    assert_eq!(std::fs::read(&custody).unwrap(), b"{}");
}

// ── The pure verdict the drain arm acts on ───────────────────────────
//
// It closes only what `wind_down::eligibility` calls `Eligible`, so these
// pin what a candidate must have proved before `graceful_exit` is called.

use qontinui_runner_lib::wind_down::{
    eligibility, Eligibility, EligibilityInputs, GridIdle, IneligibleReason, PromptScreen,
    RecordStatus, SessionRecord, Sideband, SidebandState, WorkStatus,
};

/// Claude Code's record says `idle`, last message at `at_ms`.
fn idle_record(at_ms: i64) -> SessionRecord {
    SessionRecord {
        status: RecordStatus::Idle,
        last_message_ms: Some(at_ms),
    }
}

const GRACE: Duration = Duration::from_secs(600);
const GRACE_MS: i64 = 600_000;

fn closable(inputs: &EligibilityInputs, now_ms: i64) -> bool {
    matches!(eligibility(inputs, now_ms), Eligibility::Eligible { .. })
}

/// A `working` sideband report restarts the grace clock, so a
/// session that reported `working` cannot be closed until a full grace
/// period has passed SINCE that report — not since it went idle.
#[test]
fn a_working_sideband_state_resets_the_grace_clock() {
    let idle_since = 1_000;
    let base = EligibilityInputs {
        kind: SessionKind::Terminal,
        work_status: WorkStatus::Finished,
        sideband: Sideband::NeverReported,
        grid: GridIdle::Idle {
            since_ms: idle_since,
        },
        prompt: PromptScreen::Ready,
        screen_quiet_since_ms: Some(idle_since),
        last_input_at_ms: None,
        record: idle_record(idle_since),
        has_live_children: Some(false),
        finished_at_ms: None,
        grace: GRACE,
    };
    // With no sideband report, grace runs from the idle window.
    assert!(closable(&base, idle_since + GRACE_MS));

    // A `working` report is an outright refusal while it stands...
    let working = EligibilityInputs {
        sideband: Sideband::Reported {
            state: SidebandState::Working,
            set_at_ms: idle_since + 1,
        },
        ..base
    };
    assert_eq!(
        eligibility(&working, i64::MAX),
        Eligibility::Ineligible {
            reason: IneligibleReason::SidebandWorking
        }
    );

    // ...and once it stops, the clock runs from the LAST report, not from
    // the old idle window: the moment that used to be eligible is not.
    let after_working = EligibilityInputs {
        sideband: Sideband::Reported {
            state: SidebandState::NotWorking,
            set_at_ms: idle_since + 300_000,
        },
        ..base
    };
    assert!(
        !closable(&after_working, idle_since + GRACE_MS),
        "the grace clock did not restart at the sideband report"
    );
    assert!(closable(&after_working, idle_since + 300_000 + GRACE_MS));
}

/// An idle terminal session that is not `finished` is never
/// closed — however long it has been idle, and whatever else holds.
#[test]
fn an_unfinished_idle_terminal_session_is_never_closed() {
    for work_status in [WorkStatus::NotFinished, WorkStatus::Unknown] {
        let inputs = EligibilityInputs {
            kind: SessionKind::Terminal,
            work_status,
            sideband: Sideband::NeverReported,
            grid: GridIdle::Idle { since_ms: 0 },
            prompt: PromptScreen::Ready,
            screen_quiet_since_ms: Some(0),
            last_input_at_ms: None,
            record: idle_record(0),
            has_live_children: Some(false),
            finished_at_ms: None,
            grace: GRACE,
        };
        assert!(
            !closable(&inputs, i64::MAX),
            "a terminal session with work_status={work_status:?} became closable"
        );
    }
    // And the exemption really is only for the two kinds D6 names.
    for kind in [SessionKind::Looping, SessionKind::Steward] {
        let inputs = EligibilityInputs {
            kind,
            work_status: WorkStatus::Unknown,
            sideband: Sideband::NeverReported,
            grid: GridIdle::Idle { since_ms: 0 },
            prompt: PromptScreen::Ready,
            screen_quiet_since_ms: Some(0),
            last_input_at_ms: None,
            record: idle_record(0),
            has_live_children: Some(false),
            finished_at_ms: None,
            grace: GRACE,
        };
        assert!(
            closable(&inputs, GRACE_MS),
            "{kind:?} never finishes by design and must still wind down"
        );
    }
}
