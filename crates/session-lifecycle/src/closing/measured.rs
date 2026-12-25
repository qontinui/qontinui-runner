//! The rule against what sessions really did: the measured wake-up cases of
//! `fixtures/conformance`, and what 1,889 finished sessions of one computer did
//! after they finished.

use std::path::Path;

use serde_json::Value;

use super::schedule::{ahead, Seen};
use super::tests::finished;
use super::*;

/// How often the replay looks. The runner's pass runs every 30 seconds.
const PASS_EVERY: Ms = 30 * SECOND;

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path).expect(name);
    serde_json::from_str(&text).expect(name)
}

/// Their times are minutes.
fn ms(minutes: &Value) -> Ms {
    (minutes.as_f64().expect("minutes") * MINUTE as f64) as Ms
}

/// The records of a case up to `now`.
fn seen(case: &Value, now: Ms) -> Vec<Seen> {
    let records = case["readers"]["transcript"]["records"].as_array();
    let mut seen = Vec::new();
    for r in records.expect("records") {
        let at = ms(&r["at"]);
        if at > now {
            break;
        }
        let id = || r["id"].as_str().expect("id").to_string();
        match r["r"].as_str().expect("kind") {
            "wakeup" if r["stop"] == true => seen.push(Seen::NoWakeUp),
            "wakeup" => seen.push(Seen::WakeUp {
                at,
                due: ms(&r["target"]),
            }),
            "cron_create" => seen.push(Seen::Job {
                at,
                id: id(),
                repeating: r["recurring"] == true,
                durable: r["durable"] == true,
                due: Some(ms(&r["next"])),
            }),
            "cron_delete" => seen.push(Seen::JobGone { id: id() }),
            _ => {}
        }
    }
    seen
}

#[test]
fn what_is_scheduled_reads_as_the_measured_cases_say() {
    let mut armed = 0;
    let mut free = 0;
    for cell in [
        "cron", "keep", "keep2", "keep4", "loopi", "mix", "mix2", "mix3", "stop2", "wake",
    ] {
        let case = fixture(&format!("conformance/E-CR1-{cell}.json"));
        for step in case["steps"].as_array().expect("steps") {
            let now = ms(&step["now"]);
            let ahead = ahead(&seen(&case, now), None);
            if step["expect"]["detection"] == "FinishedYetArmed" {
                armed += 1;
                assert!(ahead.repeating || ahead.wakes(now), "{cell} at {now}");
            } else {
                // A wake-up counts for ten minutes after its time.
                free += 1;
                let later = now + AFTER_A_WAKE_UP;
                assert!(!ahead.repeating && !ahead.wakes(later), "{cell} at {now}");
            }
        }
    }
    assert_eq!((armed, free), (15, 9));
}

/// What one session did, in milliseconds after its first finish report.
struct Did {
    how_many: usize,
    finishes: Vec<Ms>,
    turns: Vec<Ms>,
    work: Vec<(Ms, Ms)>,
    person_before: bool,
    keys: Vec<(Ms, Ms)>,
    /// `None`: it never ended.
    tasks: Vec<(Ms, Option<Ms>)>,
}

impl Did {
    fn read(row: &Value) -> Self {
        let time = |v: &Value| v.as_i64().map(|s| s * SECOND);
        let times = |v: &Value| -> Vec<Ms> {
            v.as_array()
                .expect("times")
                .iter()
                .filter_map(time)
                .collect()
        };
        let spans = |v: &Value| -> Vec<(Ms, Option<Ms>)> {
            let list = v.as_array().expect("spans").iter();
            list.map(|s| (time(&s[0]).expect("from"), time(&s[1])))
                .collect()
        };
        let closed = |v: &Value| -> Vec<(Ms, Ms)> {
            let list = spans(v).into_iter();
            list.map(|(from, to)| (from, to.expect("to"))).collect()
        };
        Did {
            how_many: row[0].as_u64().expect("count") as usize,
            finishes: times(&row[1]),
            turns: times(&row[2]),
            work: closed(&row[3]),
            person_before: row[4] == true,
            keys: closed(&row[5]),
            tasks: spans(&row[6]),
        }
    }

    /// Did it go on by itself, or was it spoken to, within ten minutes after
    /// `closed`?
    fn went_on_after(&self, closed: Ms) -> bool {
        let soon = |at: &Ms| closed < *at && *at <= closed + 10 * MINUTE;
        self.turns.iter().any(soon)
    }

    /// The last sign of anybody up to `now`.
    fn last_sign(&self, now: Ms) -> Ms {
        let spans = self.work.iter().chain(&self.keys);
        let spans = spans.filter(|(from, _)| *from <= now);
        let spans = spans.map(|(_, to)| (*to).min(now));
        let turns = self.turns.iter().copied().filter(|at| *at <= now);
        spans.chain(turns).max().unwrap_or(0).max(0)
    }

    fn last_event(&self) -> Ms {
        let ends = self.work.iter().chain(&self.keys).map(|(_, to)| *to);
        let tasks = self.tasks.iter().map(|(from, to)| to.unwrap_or(*from));
        let points = self.finishes.iter().chain(&self.turns).copied();
        ends.chain(tasks).chain(points).max().unwrap_or(0).max(0)
    }

    fn facts(&self, now: Ms, finish: Finish) -> Facts {
        let last = |spans: &[(Ms, Ms)]| {
            let begun = spans.iter().filter(|(from, _)| *from <= now);
            begun.map(|(_, to)| (*to).min(now)).max()
        };
        let in_a_turn = self.work.iter().any(|(a, b)| *a <= now && now < *b);
        let running = |t: &(Ms, Option<Ms>)| t.0 <= now && t.1.is_none_or(|end| end > now);
        let background_open = self.tasks.iter().any(running);
        Facts {
            now,
            finish,
            opened_at: None,
            claude: Claude::Says(match (in_a_turn, background_open) {
                (true, _) => Status::Busy,
                (false, true) => Status::Shell,
                (false, false) => Status::Idle,
            }),
            transcript: Read::Known(Transcript {
                last_turn_opened: self.turns.iter().copied().filter(|t| *t <= now).max(),
                last_work: last(&self.work),
                turn_ended: !in_a_turn,
                background_open,
                ..Transcript::default()
            }),
            person: self.person_before || self.keys.iter().any(|(from, _)| *from <= now),
            last_input: last(&self.keys),
            ..finished()
        }
    }

    /// Passes over the session until it closes: `Ok` with the time, else `Err`
    /// with the step it is left in three hours after its last event.
    fn replay(&self) -> Result<Ms, Step> {
        let end = self.last_event() + 3 * HOUR;
        let mut finish = Finish::Standing { at: 0 };
        let mut holds = Holds::default();
        let mut before = 0;
        let mut now = 0;
        loop {
            let reported = self.finishes.iter().filter(|f| before < **f && **f <= now);
            if let Some(at) = reported.max() {
                finish = Finish::Standing { at: *at };
                holds = Holds::default();
            }
            let decision = decide(&self.facts(now, finish), &holds);
            if decision.take_back.is_some() {
                finish = Finish::TakenBack { at: now };
            }
            if decision.step == Step::Close {
                return Ok(now);
            }
            if now >= end {
                return Err(decision.step);
            }
            holds = decision.holds;
            before = now;
            // Coarser later on, so that the sessions that stay for days do not
            // make this test slow.
            now += if now < 3 * HOUR {
                PASS_EVERY
            } else {
                5 * MINUTE
            };
        }
    }
}

#[test]
fn nineteen_of_twenty_finished_sessions_close_by_themselves_and_the_rest_are_listed() {
    let corpus = fixture("closing/finished-sessions.json");
    let (mut all, mut listed) = (0, 0);
    let mut closed_after: Vec<Ms> = Vec::new();
    let (mut too_early, mut went_on) = (0, 0);
    for row in corpus["sessions"].as_array().expect("sessions") {
        let session = Did::read(row);
        all += session.how_many;
        match session.replay() {
            Ok(after) => {
                closed_after.extend(vec![after; session.how_many]);
                if after - session.last_sign(after) < 10 * MINUTE {
                    too_early += session.how_many;
                }
                if session.went_on_after(after) {
                    went_on += session.how_many;
                }
            }
            Err(Step::List) => listed += session.how_many,
            Err(step) => panic!("left in {step:?}: {row}"),
        }
    }
    closed_after.sort_unstable();
    let closed = closed_after.len();
    let within = closed_after.iter().filter(|t| **t <= LEFT_OPEN).count();
    let median = closed_after[closed / 2] / MINUTE;
    let slow = closed_after[closed * 9 / 10] / MINUTE;
    println!("{closed} of {all} closed, {within} within three hours, {listed} listed; median {median} min, 90% within {slow} min; {went_on} had a turn within ten minutes after the close");
    assert_eq!((all, closed + listed), (1889, 1889));
    assert!(closed * 100 >= all * 95);
    assert!(within * 100 >= all * 90);
    assert!((10..=11).contains(&median) && slow <= 60);
    assert_eq!(too_early, 0);
    // They were quiet for ten minutes, and then somebody spoke to them after
    // all. More of them would mean that the quiet time is too short.
    assert!(went_on <= 3, "{went_on}");
}
