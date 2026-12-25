//! The pull requests of a session: the first CI result of the heads it had
//! pushed when it finished (D3 row 6), and what it still has to do about them
//! when it reports finished (D2).
//!
//! At the first look after the finish the closer notes every head that has no
//! result yet, and every pull request whose head could not be read. The tab
//! waits for those, for two hours at most, and one that comes back red takes the
//! finish back. Coord may hear of a push a little after the session finished, so
//! for some minutes more are added, also one that is red by then. A red one the
//! session was told of does not count: it finished knowing it.

use std::sync::LazyLock;
use std::time::Duration;

use serde_json::Value;
use session_lifecycle::closing::{FirstResult, Ms, FIRST_RESULT_WAIT, MINUTE, SECOND};

use super::beside::Beside;
use super::memory::Head;
use crate::auth::TenantScope;

/// Coord builds this answer from many reads and gives itself 25 seconds.
const LIMIT: Duration = Duration::from_secs(30);
const AGAIN: Ms = 90 * SECOND;
/// After this, coord has heard of every push made before the finish. It gets five
/// minutes for that, and what is looked at may be two minutes old. No tab closes
/// earlier than ten minutes after its finish.
const LATE: Ms = 7 * MINUTE;
/// How a session is told of a red pull request, after its name.
pub(super) const FAILED: &str = "has failed a check";

/// Coord's list of the pull requests of a session, or why there is none.
pub(super) type Reading = Result<Vec<PullRequest>, String>;

pub(super) static READINGS: LazyLock<Beside<Reading>> = LazyLock::new(Beside::default);

/// One pull request of a session, as coord sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PullRequest {
    /// `owner/name#12`
    pub name: String,
    pub open: bool,
    pub head: String,
    pub checks: Checks,
    /// Coord's picture of it is recent and complete.
    pub known: bool,
    /// What its author has to do, as far as that was positively read.
    pub owed: Vec<Owed>,
}

/// What nobody but the author, or a gate the author registers, will do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Owed {
    /// A check of its head failed, and no gate carries the repair.
    Repair,
    /// It conflicts with its base.
    Rebase,
    /// Nothing waits for its landing.
    Gate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Checks {
    /// At least one failed.
    Red,
    /// None failed, and all that are required have passed.
    Passed,
    /// No result yet.
    Running,
    /// Coord's own picture of it is old or incomplete.
    Unread,
}

/// What the session knew when it finished.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Knew<'a> {
    /// What was open at the finish, in words.
    pub open: &'a [String],
    /// The red heads the runner told it of when it took a finish back.
    pub red: &'a [Head],
}

impl Knew<'_> {
    fn of(&self, p: &PullRequest) -> bool {
        let failed = format!("{} {FAILED}", p.name);
        self.open.iter().any(|open| open.contains(&failed))
            || (self.red.iter()).any(|head| head.pull_request == p.name && head.sha == p.head)
    }
}

/// The first result as of now. The second answer is what the finish waits for
/// from here on, or what came back red; `None` when the first look could not be
/// made yet.
pub(super) fn first_result(
    claude_session_id: &str,
    tenant: TenantScope,
    finished_at: Ms,
    knew: Knew,
    waits_for: Option<&[Head]>,
    now: Ms,
) -> (FirstResult, Option<Vec<Head>>) {
    let before = waits_for.map(<[Head]>::to_vec);
    let late = now - finished_at > LATE;
    let none = late && before.as_ref().is_some_and(Vec::is_empty);
    if none || now >= finished_at + FIRST_RESULT_WAIT {
        return (FirstResult::Nothing, before);
    }
    let id = claude_session_id.to_string();
    let ask = || async move { read(&id, tenant).await };
    let reading = READINGS.answer(claude_session_id, finished_at, AGAIN, now, ask);
    match reading {
        Some(Ok(pull_requests)) => judge(waits_for, &pull_requests, knew, late),
        Some(Err(_)) | None => (FirstResult::Waiting, before),
    }
}

fn judge(
    waits_for: Option<&[Head]>,
    now: &[PullRequest],
    knew: Knew,
    late: bool,
) -> (FirstResult, Option<Vec<Head>>) {
    let open = now.iter().filter(|p| p.open);
    // Red, nobody carries the repair, and the session does not know it.
    let is_news = |p: &PullRequest| p.owed.contains(&Owed::Repair) && !knew.of(p);
    // The same, but whether somebody carries the repair was not read.
    let may_be_news = |p: &PullRequest| !p.known && !knew.of(p);
    let (mut still, mut red) = (Vec::new(), Vec::new());
    let Some(waits_for) = waits_for else {
        for p in open {
            match p.checks {
                Checks::Running | Checks::Unread => still.push(noted(p)),
                Checks::Red if late && is_news(p) => red.push(noted(p)),
                // What was open when somebody else marked it finished may not
                // be known yet. The next look decides.
                Checks::Red if is_news(p) || may_be_news(p) => still.push(undecided(p)),
                Checks::Red | Checks::Passed => {}
            }
        }
        return outcome(still, red);
    };
    for head in waits_for {
        // Gone, closed or landed: there is nothing to wait for.
        let Some(p) = open.clone().find(|p| p.name == head.pull_request) else {
            continue;
        };
        match p.checks {
            Checks::Unread => still.push(head.clone()),
            // Pushed again: that is not this result.
            _ if !head.sha.is_empty() && head.sha != p.head => {}
            Checks::Running => still.push(noted(p)),
            Checks::Red if !head.sha.is_empty() || is_news(p) => red.push(noted(p)),
            Checks::Red if may_be_news(p) => still.push(head.clone()),
            Checks::Red | Checks::Passed => {}
        }
    }
    if !late {
        let is_in =
            |heads: &[Head], p: &PullRequest| heads.iter().any(|h| h.pull_request == p.name);
        for p in open {
            match p.checks {
                Checks::Running | Checks::Unread if !is_in(&still, p) => still.push(noted(p)),
                Checks::Red if is_news(p) && !is_in(&red, p) => red.push(noted(p)),
                Checks::Red if may_be_news(p) && !is_in(&still, p) && !is_in(&red, p) => {
                    still.push(undecided(p));
                }
                _ => {}
            }
        }
    }
    outcome(still, red)
}

/// The head of an old picture may be the one before the last push, so it is not
/// written down.
fn noted(p: &PullRequest) -> Head {
    Head {
        pull_request: p.name.clone(),
        sha: match p.checks {
            Checks::Unread => String::new(),
            _ => p.head.clone(),
        },
    }
}

/// Red, and a later look says whether that counts.
fn undecided(p: &PullRequest) -> Head {
    Head {
        pull_request: p.name.clone(),
        sha: String::new(),
    }
}

fn outcome(still: Vec<Head>, red: Vec<Head>) -> (FirstResult, Option<Vec<Head>>) {
    if red.is_empty() {
        (waiting(&still), Some(still))
    } else {
        (FirstResult::Red, Some(red))
    }
}

fn waiting(heads: &[Head]) -> FirstResult {
    if heads.is_empty() {
        FirstResult::Nothing
    } else {
        FirstResult::Waiting
    }
}

/// Ask coord which pull requests are this session's.
pub(super) async fn read(claude_session_id: &str, tenant: TenantScope) -> Reading {
    let list = format!("/coord/overlord/session-obligations/{claude_session_id}?sources=prs");
    pull_requests(&super::coord::get(&list, tenant, LIMIT).await?)
}

/// Absent is never "none": the list counts only when coord says that it could
/// place the session and read all of it.
fn pull_requests(answer: &Value) -> Reading {
    if answer["session_proven_in_tenant"] != true {
        return Err("coord does not know this session under this credential".into());
    }
    let list = &answer["prs"];
    let items = list["items"].as_array();
    match items {
        Some(items) if list["coverage"] == "read" && list["truncated"] == false => {
            Ok(items.iter().filter_map(pull_request).collect())
        }
        _ => Err("coord could not read all pull requests of this session".into()),
    }
}

/// `None` for an entry that names no pull request: a branch without one.
fn pull_request(item: &Value) -> Option<PullRequest> {
    let number = item["item"]["pr_number"].as_i64()?;
    let repository = item["item"]["repo"].as_str().unwrap_or_default();
    let facts = &item["facts"];
    let is =
        |value: &Value, word: &str| value.as_str().is_some_and(|v| v.eq_ignore_ascii_case(word));
    let state = &facts["pr_state"];
    let over = matches!(item["verdict"].as_str(), Some("landed" | "retired"))
        || is(state, "closed")
        || is(state, "merged");
    let head = facts["head_sha"].as_str().unwrap_or_default().trim();
    let recent = is(&facts["confidence"], "fresh") && !head.is_empty();
    let checks = match facts["checks"].as_array() {
        Some(checks) if recent => result_of(checks, facts["required_checks_satisfied"] == true),
        _ => Checks::Unread,
    };
    let carried = repair_is_carried(&facts["repair_lane"]);
    let conflicts = facts["mergeable"] == false || is(&facts["merge_state_status"], "dirty");
    let owed = [
        (
            Owed::Repair,
            checks == Checks::Red && carried == Some(false),
        ),
        (Owed::Rebase, conflicts),
        (Owed::Gate, item["owed_class"] == "no_land_watch"),
    ];
    let owed = owed
        .into_iter()
        .filter(|(_, owed)| *owed && recent && !over);
    Some(PullRequest {
        name: format!("{repository}#{number}"),
        open: !over,
        head: head.to_string(),
        checks,
        known: match checks {
            Checks::Unread => false,
            Checks::Red => carried.is_some(),
            Checks::Passed | Checks::Running => true,
        },
        owed: owed.map(|(owed, _)| owed).collect(),
    })
}

/// Does a gate carry the repair of a red pull request? A gate that would start
/// one is enough, whatever coord could prove about it. `None`: coord did not
/// read that.
fn repair_is_carried(lane: &Value) -> Option<bool> {
    if lane["gate_ids"]
        .as_array()
        .is_some_and(|ids| !ids.is_empty())
    {
        return Some(true);
    }
    match lane["state"].as_str()? {
        "proven" => Some(true),
        "no_watch" | "disproven" | "unproven" => Some(false),
        _ => None,
    }
}

/// Coord's own gates stand in the same list and are no CI result. `all_required`:
/// coord says that every required check has passed. While one of them is not even
/// in the list, the others say nothing about it.
fn result_of(checks: &[Value], all_required: bool) -> Checks {
    let word = |value: &Value| value.as_str().map(str::to_ascii_lowercase);
    let mut all_ended = true;
    let mut any = false;
    let mut unread = false;
    for check in checks.iter().filter(|c| c["coord_gate"] != true) {
        any = true;
        // The status of a check may lag behind its conclusion.
        match word(&check["conclusion"]).as_deref() {
            Some("success" | "skipped" | "neutral") => {}
            Some(conclusion) if !conclusion.is_empty() => return Checks::Red,
            _ if word(&check["status"]).as_deref() == Some("completed") => unread = true,
            _ => all_ended = false,
        }
    }
    match (unread, any && all_ended && all_required) {
        (true, _) => Checks::Unread,
        (false, true) => Checks::Passed,
        (false, false) => Checks::Running,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pr(name: &str, head: &str, checks: Checks) -> PullRequest {
        PullRequest {
            name: name.into(),
            open: true,
            head: head.into(),
            checks,
            known: checks != Checks::Unread,
            owed: Vec::new(),
        }
    }

    fn head(name: &str, sha: &str) -> Head {
        Head {
            pull_request: name.into(),
            sha: sha.into(),
        }
    }

    /// A look in time, at a session that finished with nothing open.
    fn judge(waits_for: Option<&[Head]>, now: &[PullRequest]) -> (FirstResult, Option<Vec<Head>>) {
        super::judge(waits_for, now, Knew::default(), false)
    }

    fn to_repair(name: &str, head: &str) -> PullRequest {
        PullRequest {
            owed: vec![Owed::Repair],
            ..pr(name, head, Checks::Red)
        }
    }

    #[test]
    fn the_first_look_notes_what_has_no_result_yet() {
        let now = [
            pr("o/a#1", "aa", Checks::Running),
            pr("o/a#2", "bb", Checks::Red),
            pr("o/a#3", "cc", Checks::Passed),
        ];
        assert_eq!(
            judge(None, &now),
            (FirstResult::Waiting, Some(vec![head("o/a#1", "aa")]))
        );
        assert_eq!(judge(None, &now[1..]), (FirstResult::Nothing, Some(vec![])));
        assert_eq!(judge(None, &[]), (FirstResult::Nothing, Some(vec![])));
    }

    #[test]
    fn an_old_picture_keeps_nobody_from_looking_at_the_others() {
        let mut now = [
            pr("o/a#1", "aa", Checks::Running),
            pr("o/a#2", "old", Checks::Unread),
        ];
        let first = vec![head("o/a#1", "aa"), head("o/a#2", "")];
        assert_eq!(
            judge(None, &now),
            (FirstResult::Waiting, Some(first.clone()))
        );
        // The first one fails while the other is still unread.
        now[0] = pr("o/a#1", "aa", Checks::Red);
        let red = (FirstResult::Red, Some(vec![head("o/a#1", "aa")]));
        assert_eq!(judge(Some(&first), &now), red);
        // The other gets its head with the first recent picture of it.
        now[0].checks = Checks::Passed;
        now[1] = pr("o/a#2", "bb", Checks::Running);
        let later = vec![head("o/a#2", "bb")];
        assert_eq!(
            judge(Some(&first), &now),
            (FirstResult::Waiting, Some(later))
        );
        // One that is over does not matter.
        now[1].open = false;
        assert_eq!(judge(Some(&first), &now).0, FirstResult::Nothing);
    }

    #[test]
    fn red_at_the_first_look_is_compared_with_what_was_open() {
        let nothing = (FirstResult::Nothing, Some(vec![]));
        let red = (FirstResult::Red, Some(vec![head("o/a#1", "aa")]));
        let now = [to_repair("o/a#1", "aa")];
        let first = |open: &[&str]| {
            let open: Vec<String> = open.iter().map(|o| o.to_string()).collect();
            let open = Knew {
                open: &open,
                red: &[],
            };
            // In time, the look after the first one says it.
            let (_, noted) = super::judge(None, &now, open, false);
            let in_time = super::judge(noted.as_deref(), &now, open, false);
            assert_eq!(in_time, super::judge(None, &now, open, true));
            in_time
        };
        let said = "your pull request o/a#1 has failed a check";
        let of_another = "your pull request o/a#12 has failed a check";
        assert_eq!(first(&[]), red);
        assert_eq!(judge(None, &now).0, FirstResult::Waiting);
        assert_eq!(first(&[of_another]), red);
        // Named for another reason.
        assert_eq!(
            first(&["coord's picture of o/a#1 is old or incomplete"]),
            red
        );
        assert_eq!(
            first(&["your pull request o/a#1 has no gate on its landing"]),
            red
        );
        // The session finished knowing it. So a red result that took a finish
        // back does not do so again after the next one.
        assert_eq!(first(&[said]), nothing);
        // A gate carries the repair.
        let carried = [pr("o/a#1", "aa", Checks::Red)];
        assert_eq!(super::judge(None, &carried, Knew::default(), true), nothing);
        // The same for one that was unread at the first look.
        let unread = [head("o/a#1", "")];
        assert_eq!(judge(Some(&unread), &now), red);
        assert_eq!(judge(Some(&unread), &carried), nothing);
    }

    #[test]
    fn a_noted_head_is_waited_for_until_its_result() {
        let noted = [head("o/a#1", "aa"), head("o/a#2", "bb")];
        let after = |one, two| {
            let now = [pr("o/a#1", "aa", one), pr("o/a#2", "bb", two)];
            judge(Some(&noted), &now)
        };
        assert_eq!(
            after(Checks::Passed, Checks::Unread),
            (FirstResult::Waiting, Some(vec![noted[1].clone()]))
        );
        assert_eq!(
            after(Checks::Passed, Checks::Passed),
            (FirstResult::Nothing, Some(vec![]))
        );
        // Only what came back red is named.
        assert_eq!(
            after(Checks::Running, Checks::Red),
            (FirstResult::Red, Some(vec![noted[1].clone()]))
        );
    }

    #[test]
    fn what_coord_hears_of_a_little_late_is_waited_for_as_well() {
        let new = [pr("o/a#1", "bb", Checks::Running)];
        let noted = vec![head("o/a#1", "bb")];
        let waits = (FirstResult::Waiting, Some(noted.clone()));
        assert_eq!(judge(Some(&[]), &new), waits);
        // Coord knew only the head before the last push.
        assert_eq!(judge(Some(&[head("o/a#1", "aa")]), &new), waits);
        // It is not noted twice.
        assert_eq!(judge(Some(&noted), &new), waits);
        let late = |waits_for: &[Head]| super::judge(Some(waits_for), &new, Knew::default(), true);
        assert_eq!(late(&[]), (FirstResult::Nothing, Some(vec![])));
        assert_eq!(late(&noted), waits);
    }

    #[test]
    fn what_coord_first_shows_red_a_little_late_counts_as_well() {
        let new = [to_repair("o/a#1", "bb")];
        let red = (FirstResult::Red, Some(vec![head("o/a#1", "bb")]));
        assert_eq!(judge(Some(&[]), &new), red);
        // Coord knew only the head before the last push.
        assert_eq!(judge(Some(&[head("o/a#1", "aa")]), &new), red);
        // It is not named twice.
        assert_eq!(judge(Some(&[head("o/a#1", "bb")]), &new), red);
        // One the session finished knowing does not count, nor a later one.
        let nothing = (FirstResult::Nothing, Some(vec![]));
        let said = ["your pull request o/a#1 has failed a check".to_string()];
        let knew = Knew {
            open: &said,
            red: &[],
        };
        assert_eq!(super::judge(Some(&[]), &new, knew, false), nothing);
        assert_eq!(
            super::judge(Some(&[]), &new, Knew::default(), true),
            nothing
        );
    }

    #[test]
    fn a_red_head_the_runner_told_of_does_not_count_twice() {
        let red = [head("o/a#1", "aa")];
        let knew = Knew {
            open: &[],
            red: &red,
        };
        let nothing = (FirstResult::Nothing, Some(vec![]));
        let first = |now: PullRequest, late| super::judge(None, &[now], knew, late);
        let next = |now| super::judge(Some(&[]), &[now], knew, false);
        for late in [false, true] {
            assert_eq!(first(to_repair("o/a#1", "aa"), late), nothing);
        }
        assert_eq!(next(to_repair("o/a#1", "aa")), nothing);
        // Pushed again since: that is another result.
        let again = (FirstResult::Red, Some(vec![head("o/a#1", "bb")]));
        assert_eq!(first(to_repair("o/a#1", "bb"), true), again);
        assert_eq!(next(to_repair("o/a#1", "bb")), again);
    }

    #[test]
    fn red_with_its_repair_unread_is_looked_at_again() {
        let unread = PullRequest {
            known: false,
            ..pr("o/a#1", "aa", Checks::Red)
        };
        let undecided = [head("o/a#1", "")];
        let waits = (FirstResult::Waiting, Some(undecided.to_vec()));
        let now = [unread];
        assert_eq!(judge(None, &now), waits);
        assert_eq!(super::judge(None, &now, Knew::default(), true), waits);
        assert_eq!(judge(Some(&[]), &now), waits);
        assert_eq!(judge(Some(&undecided), &now), waits);
        let red = (FirstResult::Red, Some(vec![head("o/a#1", "aa")]));
        assert_eq!(judge(Some(&undecided), &[to_repair("o/a#1", "aa")]), red);
        // The session knows it already.
        let told = [head("o/a#1", "aa")];
        let knew = Knew {
            open: &[],
            red: &told,
        };
        let nothing = (FirstResult::Nothing, Some(vec![]));
        assert_eq!(super::judge(None, &now, knew, false), nothing);
        assert_eq!(super::judge(Some(&undecided), &now, knew, false), nothing);
    }

    #[test]
    fn a_head_that_is_no_longer_there_is_not_waited_for() {
        let noted = [head("o/a#1", "aa")];
        let gone = (FirstResult::Nothing, Some(vec![]));
        assert_eq!(judge(Some(&noted), &[]), gone);
        // Pushed again: whoever pushed answers for the new head.
        let again = pr("o/a#1", "bb", Checks::Red);
        assert_eq!(judge(Some(&noted), &[again]), gone);
        let mut landed = pr("o/a#1", "aa", Checks::Red);
        landed.open = false;
        assert_eq!(judge(Some(&noted), &[landed]), gone);
    }

    #[test]
    fn after_two_hours_nothing_is_waited_for() {
        let noted = [head("o/a#1", "aa")];
        let at = |waits_for, now| {
            let knew = Knew::default();
            first_result("s", TenantScope::Device, 0, knew, waits_for, now)
        };
        let late = at(Some(&noted), FIRST_RESULT_WAIT);
        assert_eq!(late, (FirstResult::Nothing, Some(noted.to_vec())));
        let none = at(Some(&[]), LATE + 1);
        assert_eq!(none, (FirstResult::Nothing, Some(vec![])));
    }

    fn answer(item: Value) -> Value {
        json!({
            "session_proven_in_tenant": true,
            "prs": { "coverage": "read", "truncated": false, "count": 1, "items": [item] }
        })
    }

    fn check(status: &str, conclusion: Value, gate: bool) -> Value {
        json!({ "name": "c", "status": status, "conclusion": conclusion, "coord_gate": gate })
    }

    fn item(checks: Value) -> Value {
        json!({
            "item": { "pr_number": 12, "repo": "o/a" },
            "verdict": "watched",
            "facts": {
                "pr_state": "open", "head_sha": "aa", "confidence": "fresh", "checks": checks,
                "required_checks_satisfied": true
            }
        })
    }

    #[test]
    fn coord_s_list_is_read() {
        let checks = |list: Value| pull_requests(&answer(item(list))).unwrap()[0].checks;
        let passed = check("completed", json!("success"), false);
        let queued = check("queued", Value::Null, false);
        assert_eq!(checks(json!([])), Checks::Running);
        assert_eq!(checks(json!([passed, queued])), Checks::Running);
        assert_eq!(checks(json!([passed])), Checks::Passed);
        let failed = check("COMPLETED", json!("FAILURE"), false);
        assert_eq!(checks(json!([queued, failed])), Checks::Red);
        let of_coord = check("completed", json!("failure"), true);
        assert_eq!(checks(json!([passed, of_coord])), Checks::Passed);
        let unknown = check("completed", Value::Null, false);
        assert_eq!(checks(json!([passed, unknown])), Checks::Unread);
        // Its status lags behind.
        let ended = |conclusion: &str| check("in_progress", json!(conclusion), false);
        assert_eq!(checks(json!([ended("failure")])), Checks::Red);
        assert_eq!(checks(json!([ended("success")])), Checks::Passed);

        // Lint has passed, and the tests are not registered yet.
        for required in [json!(false), Value::Null] {
            let mut waits = item(json!([passed]));
            waits["facts"]["required_checks_satisfied"] = required;
            let read = pull_requests(&answer(waits)).unwrap();
            assert_eq!(read[0].checks, Checks::Running);
        }

        let read = pull_requests(&answer(item(json!([passed])))).unwrap();
        assert_eq!(read, [pr("o/a#12", "aa", Checks::Passed)]);
    }

    #[test]
    fn what_an_author_still_owes_is_read() {
        let owed = |change: fn(&mut Value)| {
            let failed = check("completed", json!("failure"), false);
            let mut item = item(json!([failed]));
            item["facts"]["repair_lane"] = json!({ "state": "no_watch", "gate_ids": [] });
            change(&mut item);
            let read = pull_requests(&answer(item)).unwrap().remove(0);
            (read.owed, read.known)
        };
        assert_eq!(owed(|_| ()), (vec![Owed::Repair], true));
        // A gate carries the repair, whether or not coord could prove it.
        let carried = |i: &mut Value| {
            i["facts"]["repair_lane"] = json!({ "state": "unproven", "gate_ids": ["g"] });
        };
        assert_eq!(owed(carried), (vec![], true));
        let not_read = |i: &mut Value| i["facts"]["repair_lane"]["state"] = json!("not_read");
        assert_eq!(owed(not_read), (vec![], false));
        // One whose checks still run owes nothing.
        let running = |i: &mut Value| i["facts"]["checks"] = json!([]);
        assert_eq!(owed(running), (vec![], true));
        let conflicts = |i: &mut Value| {
            i["facts"]["checks"] = json!([]);
            i["facts"]["mergeable"] = json!(false);
        };
        assert_eq!(owed(conflicts), (vec![Owed::Rebase], true));
        let dirty = |i: &mut Value| i["facts"]["merge_state_status"] = json!("DIRTY");
        assert_eq!(owed(dirty).0, [Owed::Repair, Owed::Rebase]);
        let no_gate = |i: &mut Value| i["owed_class"] = json!("no_land_watch");
        assert_eq!(owed(no_gate).0, [Owed::Repair, Owed::Gate]);
        // An old picture refuses nothing, and neither does one that has landed.
        let old = |i: &mut Value| {
            i["owed_class"] = json!("no_land_watch");
            i["facts"]["confidence"] = json!("stale");
        };
        assert_eq!(owed(old), (vec![], false));
        assert_eq!(owed(|i| i["verdict"] = json!("landed")).0, []);
    }

    #[test]
    fn what_coord_did_not_read_is_not_nothing() {
        let mut old = item(json!([]));
        old["facts"]["confidence"] = json!("stale");
        let read = pull_requests(&answer(old)).unwrap();
        assert_eq!(read[0].checks, Checks::Unread);

        let mut landed = item(json!([]));
        landed["verdict"] = json!("landed");
        landed["facts"] = Value::Null;
        assert!(!pull_requests(&answer(landed)).unwrap()[0].open);

        // One of another organisation: coord names it and says no more.
        let mut foreign = item(json!([]));
        foreign["facts"] = json!({ "repo_scope": "outside_caller_tenant" });
        let read = pull_requests(&answer(foreign)).unwrap();
        assert_eq!((read[0].open, read[0].checks), (true, Checks::Unread));

        let branch = json!({ "item": { "pr_number": null, "repo": "o/a", "branch": "b" } });
        assert_eq!(pull_requests(&answer(branch)), Ok(vec![]));

        for (key, value) in [("coverage", json!("degraded")), ("truncated", json!(true))] {
            let mut partly = answer(item(json!([])));
            partly["prs"][key] = value;
            assert!(pull_requests(&partly).is_err());
        }
        let mut foreign = answer(item(json!([])));
        foreign["session_proven_in_tenant"] = json!(false);
        assert!(pull_requests(&foreign).is_err());
        assert!(pull_requests(&json!({})).is_err());
    }
}
