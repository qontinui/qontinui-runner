//! E-PT1's cells, as tests that can fail: the instrument's own selftest
//! assertions (each run under every one of its eight rule mutations, which
//! must each turn at least one red) and the 80 recorded trial tuples replayed
//! through [`decide`], with decision-level mutants that must each break one.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::conjuncts::*;
use super::iso::iso_ms;
use crate::witness::State;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/ept1")
}

fn t(s: &str) -> String {
    format!("2026-11-26T10:{s}Z")
}

fn ms(s: &str) -> i64 {
    iso_ms(s).expect("fixture time")
}

fn stop(at: i64, payload: Value) -> StopCapture {
    StopCapture {
        captured_at_ms: at,
        payload,
    }
}

/// `ept1.py`'s `_assertions`, under `m`. Returns the names that failed.
fn assertions(m: Mutations) -> Vec<String> {
    let mut fails = Vec::new();
    let mut ok = |name: &str, cond: bool| {
        if !cond {
            fails.push(name.to_string());
        }
    };
    let sf = fixtures().join("selftest-fixtures");
    let plain = sf.join("plain.jsonl");
    let armed = sf.join("armed.jsonl");
    let queued = sf.join("queued.jsonl");
    let balanced = sf.join("balanced.jsonl");
    let oddop = sf.join("oddop.jsonl");
    let missing = sf.join("nope.jsonl");
    let now = ms(&t("05:00"));
    let start = ms(&t("00:04"));

    // registry
    let row = |s: &str, stale: bool| RegistryRow {
        record_stale: stale,
        status: Some(s.to_string()),
        waiting_for: None,
    };
    ok("registry idle", c_registry(Some(&row("idle", false)), m).ok);
    for s in ["busy", "shell", "waiting"] {
        ok(
            &format!("registry {s} refuses"),
            !c_registry(Some(&row(s, false)), m).ok,
        );
    }
    ok("registry no process refuses", !c_registry(None, m).ok);
    ok(
        "registry stale record refuses",
        !c_registry(Some(&row("idle", true)), m).ok,
    );
    ok(
        "registry no status refuses",
        !c_registry(
            Some(&RegistryRow {
                record_stale: false,
                status: None,
                waiting_for: None,
            }),
            m,
        )
        .ok,
    );
    // composer
    ok("composer clear", c_composer(Some(State::Clear), "", m).ok);
    ok(
        "composer draft refuses",
        !c_composer(Some(State::Draft), "", m).ok,
    );
    ok(
        "composer unknown refuses",
        !c_composer(Some(State::Unknown), "", m).ok,
    );
    ok("composer no reading refuses", !c_composer(None, "", m).ok);
    // countdown
    ok(
        "countdown plain passes",
        c_countdown(Some(plain.as_path()), now, m).ok,
    );
    ok(
        "countdown armed refuses",
        !c_countdown(Some(armed.as_path()), now, m).ok,
    );
    ok(
        "countdown armed after reset+15min withdrawn passes",
        c_countdown(Some(armed.as_path()), ms("2026-11-26T11:10:00Z"), m).ok,
    );
    ok(
        "countdown missing transcript refuses",
        !c_countdown(Some(missing.as_path()), now, m).ok,
    );
    // queue
    ok(
        "queue unbalanced refuses",
        !c_queued(Some(queued.as_path()), Some(start), now, m).ok,
    );
    let q = fs::read_to_string(&queued).expect("queued");
    ok(
        "queue pre-start enqueue ignored",
        queue_balance(&q, start, now, m).0 == Some(1),
    );
    ok(
        "queue balanced passes",
        c_queued(Some(balanced.as_path()), Some(start), now, m).ok,
    );
    ok(
        "queue unknown op refuses",
        !c_queued(Some(oddop.as_path()), Some(start), now, m).ok,
    );
    ok(
        "queue no start refuses",
        !c_queued(Some(balanced.as_path()), None, now, m).ok,
    );
    let op = |operation: &str, at: &str| {
        json!({"type": "queue-operation", "operation": operation, "timestamp": t(at)}).to_string()
    };
    ok(
        "queue taken before its enqueue is unknown, whatever follows",
        queue_balance(
            &[op("dequeue", "00:10"), op("enqueue", "00:11")].join("\n"),
            start,
            now,
            m,
        )
        .0
        .is_none(),
    );
    // activity
    let stop_ok = stop(
        ms(&t("00:03")),
        json!({"hook_event_name": "Stop", "background_tasks": []}),
    );
    let stop_bg = stop(
        ms(&t("00:03")),
        json!({"hook_event_name": "Stop", "background_tasks": [{"type": "shell", "status": "running"}]}),
    );
    let stop_nofield = stop(ms(&t("00:03")), json!({"hook_event_name": "Stop"}));
    let stop_old = stop(
        ms("2026-11-26T09:59:00Z"),
        json!({"hook_event_name": "Stop", "background_tasks": []}),
    );
    let stop_fail = stop(
        ms(&t("00:03")),
        json!({"hook_event_name": "StopFailure", "error": "rate_limit"}),
    );
    ok(
        "activity empty passes",
        c_activity(Some(&stop_ok), Some(plain.as_path()), now, m).ok,
    );
    ok(
        "activity bg refuses",
        !c_activity(Some(&stop_bg), Some(plain.as_path()), now, m).ok,
    );
    ok(
        "activity field absent refuses",
        !c_activity(Some(&stop_nofield), Some(plain.as_path()), now, m).ok,
    );
    ok(
        "activity no stop refuses",
        !c_activity(None, Some(plain.as_path()), now, m).ok,
    );
    ok(
        "activity stale stop refuses",
        !c_activity(Some(&stop_old), Some(plain.as_path()), now, m).ok,
    );
    ok(
        "activity StopFailure last refuses",
        !c_activity(Some(&stop_fail), Some(plain.as_path()), now, m).ok,
    );
    ok(
        "activity missing transcript refuses",
        !c_activity(Some(&stop_ok), Some(missing.as_path()), now, m).ok,
    );
    // decide + drop
    let all_ok = || {
        CONJUNCTS.map(|_| Conj {
            ok: true,
            why: "ok".into(),
        })
    };
    ok(
        "decide all ok admits",
        decide(all_ok(), None).expect("d").admit,
    );
    for (i, c) in CONJUNCTS.iter().enumerate() {
        let mut r = all_ok();
        r[i].ok = false;
        let d = decide(r.clone(), None).expect("d");
        ok(
            &format!("decide names {c}"),
            !d.admit && d.conjunct == Some(*c),
        );
        ok(
            &format!("drop {c} admits"),
            decide(r.clone(), Some(c)).expect("d").admit,
        );
        let other = CONJUNCTS.iter().find(|o| *o != c).expect("another");
        ok(
            &format!("drop {other} keeps {c} refusal"),
            !decide(r, Some(other)).expect("d").admit,
        );
    }
    let mut two = all_ok();
    two[0].ok = false;
    two[1].ok = false;
    let d = decide(two, None).expect("d");
    ok(
        "first failing named",
        d.conjunct == Some("registry") && d.failing == ["registry", "composer"],
    );
    ok(
        "bad drop rejected",
        decide(all_ok(), Some("nonsense")).is_err(),
    );
    fails
}

#[test]
fn the_selftest_assertions_hold_on_the_shipped_rules() {
    assert_eq!(assertions(Mutations::NONE), Vec::<String>::new());
}

#[test]
fn every_rule_mutation_turns_a_cell_red() {
    let mutants = Mutations::mutants();
    assert_eq!(mutants.len(), 8, "E-PT1 measured eight mutants");
    for (name, m) in mutants {
        assert!(
            !assertions(m).is_empty(),
            "mutant {name} survived: no cell turned red"
        );
    }
}

type Verdict<'a> = (bool, Option<&'a str>, Vec<&'a str>);

/// Replay every recorded trial tuple through `f`; the mismatches, named.
fn replay(f: &dyn Fn([bool; 5], Option<&str>) -> Verdict<'static>) -> Vec<String> {
    let text = fs::read_to_string(fixtures().join("trials.jsonl")).expect("trials");
    let mut bad = Vec::new();
    let mut n = 0;
    for line in text.lines() {
        let r: Value = serde_json::from_str(line).expect("row");
        n += 1;
        for side in ["unmutated", "mutant"] {
            let Some(s) = r.get(side) else { continue };
            let oks = CONJUNCTS.map(|c| s["conjuncts"][c].as_bool().expect("bool"));
            let drop = s["dropped"].as_str();
            let (admit, first, failing) = f(oks, drop);
            let want_admit = s["admit"].as_bool().expect("admit");
            let want_first = s["conjunct"].as_str();
            let want_failing: Vec<&str> = s["failing"]
                .as_array()
                .expect("failing")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            if admit != want_admit || first != want_first || failing != want_failing {
                bad.push(format!(
                    "{} {} #{} {side}",
                    r["cell"], r["shape"], r["trial"]
                ));
            }
        }
    }
    assert_eq!(n, 80, "E-PT1 counted 80 trials");
    bad
}

fn real(oks: [bool; 5], drop: Option<&str>) -> Verdict<'static> {
    let d = decide(
        oks.map(|ok| Conj {
            ok,
            why: String::new(),
        }),
        drop,
    )
    .expect("decide");
    (d.admit, d.conjunct, d.failing)
}

#[test]
fn the_80_recorded_trials_replay_to_their_recorded_decisions() {
    assert_eq!(replay(&real), Vec::<String>::new());
}

#[test]
fn a_decision_that_ignores_a_conjunct_breaks_a_recorded_trial() {
    // Each decision-level mutant must disagree with at least one recorded
    // trial, or the replay could not tell it from the real rule.
    for (i, c) in CONJUNCTS.iter().enumerate() {
        let skip = move |mut oks: [bool; 5], drop: Option<&str>| {
            oks[i] = true;
            real(oks, drop)
        };
        let broke = !replay(&skip).is_empty();
        if *c == "countdown" {
            // E-PT1.md section 4/5: no live countdown was available, so no
            // recorded trial has it failing. Its cells are the selftest's
            // `armed` fixture and the `countdown_ignores_armed` mutant
            // (`every_rule_mutation_turns_a_cell_red`). Pinned, so a trial
            // that ever does exercise it is noticed.
            assert!(
                !broke,
                "a recorded trial now exercises the countdown conjunct: update this pin"
            );
        } else {
            assert!(broke, "ignoring {c} survived the replay");
        }
    }
    // a drop that removes nothing, and one that removes everything
    let no_drop = |oks: [bool; 5], _d: Option<&str>| real(oks, None);
    assert!(!replay(&no_drop).is_empty(), "ignoring the drop survived");
    let drop_all = |_o: [bool; 5], _d: Option<&str>| (true, None, Vec::new());
    assert!(!replay(&drop_all).is_empty(), "admit-all survived");
}

#[test]
fn only_composer_is_isolated_live_and_the_trials_say_so() {
    // E-PT1.md section 4's stated limit, as a checked fact about the tuples:
    // the draft and prefill refusals are the cells whose named conjunct is
    // the ONLY failing one.
    let text = fs::read_to_string(fixtures().join("trials.jsonl")).expect("trials");
    for line in text.lines() {
        let r: Value = serde_json::from_str(line).expect("row");
        let Some(u) = r.get("unmutated") else {
            continue;
        };
        let failing = u["failing"].as_array().expect("failing").len();
        let cell = r["cell"].as_str().expect("cell");
        match cell {
            "draft" | "prefill" => assert_eq!(failing, 1, "{cell}: composer alone"),
            "delivered" => assert_eq!(failing, 0),
            _ => assert!(failing >= 1, "{cell} must refuse"),
        }
    }
}
