//! The pull requests of a session: the first CI result of the heads it had
//! pushed when it finished (D3 row 6), and what it still has to do about them
//! when it reports finished (D2).
//!
//! At the first look after the finish the closer notes every head that has no
//! result yet, and every pull request whose head could not be read. The tab
//! waits for those, for two hours at most, and one that comes back red takes the
//! finish back. Coord may hear of a push a little after the session finished, so
//! more are added, also one that is red by then, until a reading that began late
//! enough. A red one whose repair a gate carries does not count, nor one the
//! session was told of: it finished knowing it.

use std::sync::LazyLock;
use std::time::Duration;

use serde_json::Value;
use session_lifecycle::closing::{FirstResult, Ms, FIRST_RESULT_WAIT, MINUTE, QUIET, SECOND};

use super::beside::Beside;
use super::memory::{Awaited, Head, Kept};
use crate::auth::TenantScope;

/// Coord builds this answer from many reads and gives itself 25 seconds.
const LIMIT: Duration = Duration::from_secs(30);
const AGAIN: Ms = 90 * SECOND;
/// So long after a finish, coord has heard of every push made before it.
const HEARD: Ms = 5 * MINUTE;

/// How a session is told that a check of this pull request is red. Names the
/// commit, so that a later one is not taken for known.
pub(super) fn failed(p: &PullRequest) -> String {
    let commit: String = p.head.chars().take(9).collect();
    format!("{} has failed a check at {commit}", p.name)
}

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
    /// That this very head is red.
    fn of(&self, p: &PullRequest) -> bool {
        let failed = failed(p);
        let is_it = |head: &Head| head.pull_request == p.name && head.sha == p.head;
        self.open.iter().any(|open| open.contains(&failed)) || self.red.iter().any(is_it)
    }
}

/// The first result as of now, for a finish of this time about which `kept` is
/// remembered. The second answer is what the finish waits for from here on, or
/// what came back red; `None` when the first look could not be made yet.
pub(super) fn first_result(
    claude_session_id: &str,
    tenant: TenantScope,
    finished_at: Ms,
    kept: &Kept,
    now: Ms,
) -> (FirstResult, Option<Awaited>) {
    let before = kept.waits_for.clone();
    let complete = before.as_ref().is_some_and(|b| b.complete);
    let none = complete && before.as_ref().is_some_and(|b| b.heads.is_empty());
    if none || now >= finished_at + FIRST_RESULT_WAIT {
        return (FirstResult::Nothing, before);
    }
    let id = claude_session_id.to_string();
    let ask = || async move { read(&id, tenant).await };
    let reading = READINGS.dated_answer(claude_session_id, finished_at, AGAIN, now, ask);
    match reading {
        Some((began, Ok(pull_requests))) => {
            let knew = Knew {
                open: &kept.open_at_finish,
                red: &kept.told_red,
            };
            let waits_for = before.as_ref().map(|b| b.heads.as_slice());
            let (result, heads) = judge(waits_for, &pull_requests, knew, complete);
            let complete = complete || began >= finished_at + HEARD;
            // From here on the tab could close.
            let too_early = !complete && now >= finished_at + QUIET;
            let result = match result {
                FirstResult::Nothing if too_early => FirstResult::Waiting,
                result => result,
            };
            (result, Some(Awaited { heads, complete }))
        }
        Some((_, Err(_))) | None => (FirstResult::Waiting, before),
    }
}

/// `complete`: every push made before the finish is in `waits_for`, or needs no
/// waiting.
fn judge(
    waits_for: Option<&[Head]>,
    now: &[PullRequest],
    knew: Knew,
    complete: bool,
) -> (FirstResult, Vec<Head>) {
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
            Checks::Red if is_news(p) => red.push(noted(p)),
            Checks::Red if may_be_news(p) => still.push(head.clone()),
            Checks::Red | Checks::Passed => {}
        }
    }
    if !complete {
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

fn outcome(still: Vec<Head>, red: Vec<Head>) -> (FirstResult, Vec<Head>) {
    if red.is_empty() {
        (waiting(&still), still)
    } else {
        (FirstResult::Red, red)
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
    fn judge(waits_for: Option<&[Head]>, now: &[PullRequest]) -> (FirstResult, Vec<Head>) {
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
            (FirstResult::Waiting, vec![head("o/a#1", "aa")])
        );
        assert_eq!(judge(None, &now[1..]), (FirstResult::Nothing, vec![]));
        assert_eq!(judge(None, &[]), (FirstResult::Nothing, vec![]));
    }

    #[test]
    fn an_old_picture_keeps_nobody_from_looking_at_the_others() {
        let mut now = [
            pr("o/a#1", "aa", Checks::Running),
            pr("o/a#2", "old", Checks::Unread),
        ];
        let first = vec![head("o/a#1", "aa"), head("o/a#2", "")];
        assert_eq!(judge(None, &now), (FirstResult::Waiting, first.clone()));
        // The first one fails while the other is still unread.
        now[0] = to_repair("o/a#1", "aa");
        let red = (FirstResult::Red, vec![head("o/a#1", "aa")]);
        assert_eq!(judge(Some(&first), &now), red);
        // The other gets its head with the first recent picture of it.
        now[0].checks = Checks::Passed;
        now[1] = pr("o/a#2", "bb", Checks::Running);
        let later = vec![head("o/a#2", "bb")];
        assert_eq!(judge(Some(&first), &now), (FirstResult::Waiting, later));
        // One that is over does not matter.
        now[1].open = false;
        assert_eq!(judge(Some(&first), &now).0, FirstResult::Nothing);
    }

    #[test]
    fn red_at_the_first_look_is_compared_with_what_was_open() {
        let nothing = (FirstResult::Nothing, vec![]);
        let red = (FirstResult::Red, vec![head("o/a#1", "aa")]);
        let now = [to_repair("o/a#1", "aa")];
        let first = |open: &[&str]| {
            let open: Vec<String> = open.iter().map(|o| o.to_string()).collect();
            let open = Knew {
                open: &open,
                red: &[],
            };
            // The look after the first one says it.
            let (_, noted) = super::judge(None, &now, open, false);
            super::judge(Some(&noted), &now, open, false)
        };
        let said = "your pull request o/a#1 has failed a check at aa";
        let of_another = "your pull request o/a#12 has failed a check at aa";
        let of_an_earlier_one = "your pull request o/a#1 has failed a check at bb";
        assert_eq!(first(&[]), red);
        assert_eq!(judge(None, &now).0, FirstResult::Waiting);
        assert_eq!(first(&[of_another]), red);
        assert_eq!(first(&[of_an_earlier_one]), red);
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
        assert_eq!(judge(None, &carried), nothing);
        // The same for one that was unread at the first look.
        let unread = [head("o/a#1", "")];
        assert_eq!(judge(Some(&unread), &now), red);
        assert_eq!(judge(Some(&unread), &carried), nothing);
    }

    #[test]
    fn a_noted_head_that_comes_back_red_counts_unless_it_is_carried_or_was_told() {
        let noted = [head("o/a#1", "aa")];
        let after = |now: PullRequest, open: &[String], red: &[Head]| {
            super::judge(Some(&noted), &[now], Knew { open, red }, true)
        };
        let nothing = (FirstResult::Nothing, vec![]);
        let is_red = (FirstResult::Red, noted.to_vec());
        let failed = || to_repair("o/a#1", "aa");
        assert_eq!(after(failed(), &[], &[]), is_red);
        // A gate carries the repair.
        assert_eq!(after(pr("o/a#1", "aa", Checks::Red), &[], &[]), nothing);
        // Told of it, and the check only ran once more.
        assert_eq!(after(failed(), &[], &noted), nothing);
        let said = |commit| {
            [format!(
                "your pull request o/a#1 has failed a check at {commit}"
            )]
        };
        assert_eq!(after(failed(), &said("aa"), &[]), nothing);
        // That was the failure before the last push.
        assert_eq!(after(failed(), &said("bb"), &[]), is_red);
        // Whether a gate carries it was not read.
        let unread = PullRequest {
            known: false,
            ..pr("o/a#1", "aa", Checks::Red)
        };
        let waits = (FirstResult::Waiting, noted.to_vec());
        assert_eq!(after(unread, &[], &[]), waits);
    }

    #[test]
    fn a_noted_head_is_waited_for_until_its_result() {
        let noted = [head("o/a#1", "aa"), head("o/a#2", "bb")];
        let after = |one, two| {
            let owed = vec![Owed::Repair];
            let two = PullRequest {
                owed: if two == Checks::Red { owed } else { vec![] },
                ..pr("o/a#2", "bb", two)
            };
            judge(Some(&noted), &[pr("o/a#1", "aa", one), two])
        };
        assert_eq!(
            after(Checks::Passed, Checks::Unread),
            (FirstResult::Waiting, vec![noted[1].clone()])
        );
        assert_eq!(
            after(Checks::Passed, Checks::Passed),
            (FirstResult::Nothing, vec![])
        );
        // Only what came back red is named.
        assert_eq!(
            after(Checks::Running, Checks::Red),
            (FirstResult::Red, vec![noted[1].clone()])
        );
    }

    #[test]
    fn what_coord_hears_of_a_little_late_is_waited_for_as_well() {
        let new = [pr("o/a#1", "bb", Checks::Running)];
        let noted = vec![head("o/a#1", "bb")];
        let waits = (FirstResult::Waiting, noted.clone());
        assert_eq!(judge(Some(&[]), &new), waits);
        // Coord knew only the head before the last push.
        assert_eq!(judge(Some(&[head("o/a#1", "aa")]), &new), waits);
        // It is not noted twice.
        assert_eq!(judge(Some(&noted), &new), waits);
        let late = |waits_for: &[Head]| super::judge(Some(waits_for), &new, Knew::default(), true);
        assert_eq!(late(&[]), (FirstResult::Nothing, vec![]));
        assert_eq!(late(&noted), waits);
    }

    #[test]
    fn what_coord_first_shows_red_a_little_late_counts_as_well() {
        let new = [to_repair("o/a#1", "bb")];
        let red = (FirstResult::Red, vec![head("o/a#1", "bb")]);
        assert_eq!(judge(Some(&[]), &new), red);
        // Coord knew only the head before the last push.
        assert_eq!(judge(Some(&[head("o/a#1", "aa")]), &new), red);
        // It is not named twice.
        assert_eq!(judge(Some(&[head("o/a#1", "bb")]), &new), red);
        // One the session finished knowing does not count, nor a later one.
        let nothing = (FirstResult::Nothing, vec![]);
        let said = ["your pull request o/a#1 has failed a check at bb".to_string()];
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
        let nothing = (FirstResult::Nothing, vec![]);
        let first = |now| super::judge(None, &[now], knew, false);
        let next = |now| super::judge(Some(&[]), &[now], knew, false);
        assert_eq!(first(to_repair("o/a#1", "aa")), nothing);
        assert_eq!(next(to_repair("o/a#1", "aa")), nothing);
        // Pushed again since: that is another result.
        let again = (FirstResult::Red, vec![head("o/a#1", "bb")]);
        assert_eq!(first(to_repair("o/a#1", "bb")).0, FirstResult::Waiting);
        assert_eq!(next(to_repair("o/a#1", "bb")), again);
    }

    #[test]
    fn red_with_its_repair_unread_is_looked_at_again() {
        let unread = PullRequest {
            known: false,
            ..pr("o/a#1", "aa", Checks::Red)
        };
        let undecided = [head("o/a#1", "")];
        let waits = (FirstResult::Waiting, undecided.to_vec());
        let now = [unread];
        assert_eq!(judge(None, &now), waits);
        assert_eq!(judge(Some(&[]), &now), waits);
        assert_eq!(judge(Some(&undecided), &now), waits);
        let red = (FirstResult::Red, vec![head("o/a#1", "aa")]);
        assert_eq!(judge(Some(&undecided), &[to_repair("o/a#1", "aa")]), red);
        // The session knows it already.
        let told = [head("o/a#1", "aa")];
        let knew = Knew {
            open: &[],
            red: &told,
        };
        let nothing = (FirstResult::Nothing, vec![]);
        assert_eq!(super::judge(None, &now, knew, false), nothing);
        assert_eq!(super::judge(Some(&undecided), &now, knew, false), nothing);
    }

    #[test]
    fn a_head_that_is_no_longer_there_is_not_waited_for() {
        let noted = [head("o/a#1", "aa")];
        let gone = (FirstResult::Nothing, vec![]);
        assert_eq!(judge(Some(&noted), &[]), gone);
        // Pushed again: whoever pushed answers for the new head.
        let again = pr("o/a#1", "bb", Checks::Red);
        assert_eq!(judge(Some(&noted), &[again]), gone);
        let mut landed = pr("o/a#1", "aa", Checks::Red);
        landed.open = false;
        assert_eq!(judge(Some(&noted), &[landed]), gone);
    }

    fn waiting_for(heads: &[Head], complete: bool) -> Kept {
        let heads = heads.to_vec();
        Kept {
            waits_for: Some(Awaited { heads, complete }),
            ..Kept::default()
        }
    }

    #[test]
    fn after_two_hours_nothing_is_waited_for() {
        let at = |kept: &Kept, now| first_result("s", TenantScope::Device, 0, kept, now);
        let noted = waiting_for(&[head("o/a#1", "aa")], false);
        let late = at(&noted, FIRST_RESULT_WAIT);
        assert_eq!(late, (FirstResult::Nothing, noted.waits_for));
        // Nobody is asked once the list is complete and empty.
        let none = waiting_for(&[], true);
        let after = at(&none, HEARD + 1);
        assert_eq!(after, (FirstResult::Nothing, none.waits_for));
    }

    /// What a look ten seconds after `began` makes of the reading that began then,
    /// for a finish at 0.
    async fn reads(id: &str, began: Ms, now: PullRequest, kept: &mut Kept) -> FirstResult {
        let answer = async { Ok(vec![now]) };
        let limit = Duration::from_secs(5);
        let read = READINGS.ask_now(id, began, limit, answer).await;
        assert!(matches!(read, Some(Ok(_))));
        let look = began + 10 * SECOND;
        let (result, waits_for) = first_result(id, TenantScope::Device, 0, kept, look);
        kept.waits_for = waits_for;
        result
    }

    #[tokio::test]
    async fn only_a_reading_that_began_late_enough_completes_the_list() {
        let id = "ci-completes-the-list";
        let passed = || pr("o/a#1", "aa", Checks::Passed);
        let mut kept = Kept::default();
        let first = reads(id, MINUTE, passed(), &mut kept).await;
        assert_eq!(first, FirstResult::Nothing);
        assert_eq!(kept.waits_for, waiting_for(&[], false).waits_for);
        // The look comes after the five minutes, the reading began before.
        let next = reads(id, HEARD - SECOND, passed(), &mut kept).await;
        assert_eq!(next, FirstResult::Nothing);
        assert_eq!(kept.waits_for, waiting_for(&[], false).waits_for);
        // Coord did not answer for half an hour. Then it knows of one more.
        let pushed = pr("o/a#2", "bb", Checks::Running);
        let then = reads(id, 30 * MINUTE, pushed, &mut kept).await;
        assert_eq!(then, FirstResult::Waiting);
        let noted = [head("o/a#2", "bb")];
        assert_eq!(kept.waits_for, waiting_for(&noted, true).waits_for);
        // From here on nothing is added.
        let later = pr("o/a#3", "cc", Checks::Running);
        let last = reads(id, 32 * MINUTE, later, &mut kept).await;
        assert_eq!(last, FirstResult::Nothing);
    }

    #[tokio::test]
    async fn no_tab_closes_on_a_reading_that_began_too_early() {
        let id = "ci-too-early";
        let mut kept = waiting_for(&[], false);
        let passed = pr("o/a#1", "aa", Checks::Passed);
        let early = reads(id, HEARD - SECOND, passed, &mut kept).await;
        assert_eq!(early, FirstResult::Nothing);
        // No look came in between, and this one starts the next reading.
        let late = first_result(id, TenantScope::Device, 0, &kept, QUIET);
        assert_eq!(late, (FirstResult::Waiting, kept.waits_for));
    }

    #[tokio::test]
    async fn what_the_session_was_told_is_looked_up_in_its_memory() {
        let id = "ci-told-in-the-memory";
        let failed = || to_repair("o/a#1", "aa");
        let mut kept = waiting_for(&[], false);
        let result = reads(id, MINUTE, failed(), &mut kept).await;
        assert_eq!(result, FirstResult::Red);
        let mut kept = waiting_for(&[], false);
        kept.told_red = vec![head("o/a#1", "aa")];
        let result = reads(id, 2 * MINUTE, failed(), &mut kept).await;
        assert_eq!(result, FirstResult::Nothing);
        let mut kept = waiting_for(&[], false);
        kept.open_at_finish = vec!["your pull request o/a#1 has failed a check at aa".into()];
        let result = reads(id, 3 * MINUTE, failed(), &mut kept).await;
        assert_eq!(result, FirstResult::Nothing);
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
