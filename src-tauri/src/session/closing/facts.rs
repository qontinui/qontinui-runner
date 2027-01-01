//! Everything the decision about one tab looks at (D3), gathered in one place:
//! for the pass, once more right before `/exit` is typed, and for a person's
//! order to close.
//!
//! What all tabs share is read once, in a [`Round`]. A tab is then looked at
//! with [`Round::look`]. Whatever cannot be read says so; nothing here turns a
//! failed reading into "no".

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use qontinui_runner_lib::cli_profile::{claude, profile_for};
use qontinui_runner_lib::wedge_diagnostics::spawn_blocking_tracked;
use session_lifecycle::closing::{
    Claude, Elsewhere, ExitFailed, Facts, Finish, FirstResult, Ms, OwnWork, PausedBy, Prompt, Read,
    Status, Switch,
};

use super::activity::{self, look_up, Activity, Found};
use super::coord::{self, SessionRow};
use super::exempt::Exemptions;
use super::memory::{Awaited, Kept};
use super::switch::switch;
use super::tabs::Tab;
use super::view::Details;
use super::{ci, trees, Here};
use crate::terminal::graceful_exit::{
    idle_session_prompt, InTheWay, PaneHolds, PaneLook, ScreenText,
};

/// How long one transcript may take to read. The longest here (300 MB) takes
/// about a second.
const TRANSCRIPT_LIMIT: Duration = Duration::from_secs(10);

/// What the tabs of one pass share.
pub(super) struct Round {
    pub now: Ms,
    pub switch: Switch,
    /// Tabs the runner itself keeps running: its stewards and loops.
    kept_running: HashSet<String>,
    exemptions: Exemptions,
    rows: HashMap<String, SessionRow>,
    panes: BTreeMap<u32, Result<PaneHolds, String>>,
    transcripts: Found,
}

/// One tab, looked at.
pub(super) struct Look {
    pub facts: Facts,
    pub details: Details,
    /// What the finish waits for from here on (row 6), to be kept with it.
    pub waits_for: Option<Awaited>,
    /// The file its transcript was read from.
    pub transcript: Option<PathBuf>,
    /// When the `claude` in the tab began, where that is known.
    pub process_started: Option<Ms>,
}

/// What a session is doing in its tab, for its own finish report (D2).
pub(super) struct AtWork {
    /// Only while a session is in a turn can it act on an answer.
    pub in_a_turn: Read<bool>,
    pub activity: Result<Activity, String>,
}

impl Round {
    /// Read what `tabs` share. `rows`: what coord says about them. `fresh`: the
    /// list of processes must be read after this call, because a tab closes on
    /// what is not in it. Then `tabs` is one of those a pass has just looked at.
    ///
    /// `None` until the runner has started completely: before that nobody can
    /// say which tabs it keeps running itself.
    pub async fn take(
        here: &Here,
        tabs: &[Tab],
        rows: HashMap<String, SessionRow>,
        fresh: bool,
        paused: Option<PausedBy>,
    ) -> Option<Self> {
        let loops = crate::session::wind_down_observer::looping_terminal_ids(&here.app);
        let kept_running = kept_running(loops, crate::mcp::steward::steward_terminal_ids())?;

        let roots: Vec<u32> = tabs.iter().filter_map(Tab::root).collect();
        let wanted: HashSet<String> = tabs
            .iter()
            .map(|tab| tab.claude_session_id().to_string())
            .collect();
        let panes = async {
            let look = match fresh {
                true => PaneLook::take_fresh(&roots).await,
                false => PaneLook::take(&roots).await,
            };
            look.panes(&roots).await
        };
        let (panes, transcripts) = tokio::join!(panes, look_up(wanted, fresh));
        Some(Round {
            now: super::now(),
            switch: switch(paused),
            kept_running,
            exemptions: Exemptions::read(here).await,
            rows,
            panes,
            transcripts,
        })
    }

    /// Look at one tab. `None` when `kept` holds no finish to decide about.
    pub async fn look(
        &self,
        tab: &Tab,
        kept: &Kept,
        exit_failed: Option<ExitFailed>,
    ) -> Option<Look> {
        let finish = kept.the_finish()?;
        let pane = tab.root().and_then(|root| self.panes.get(&root));
        let elsewhere = self.elsewhere(tab, pane);
        let mut look = Look {
            facts: self.unread(tab, kept, finish, elsewhere, exit_failed),
            details: Details::default(),
            waits_for: kept.waits_for.clone(),
            transcript: None,
            process_started: process_started(pane),
        };
        if elsewhere.is_some() {
            return Some(look);
        }
        let Look {
            facts,
            details,
            waits_for: kept_heads,
            transcript,
            process_started,
        } = &mut look;

        facts.claude = program_of(tab, pane, details);
        let is_claudes = facts.claude != Claude::NotItsSession;
        if is_claudes && facts.claude != Claude::Gone {
            facts.prompt = prompt_of(&tab.session.grid_screen(), details);
        }
        facts.coord_reads_finished = coord::reads_finished(self.row(tab));
        match coord::question(self.row(tab)) {
            Read::Known(question) => {
                details.question = question.map(str::to_string);
                facts.question_open = Read::Known(question.is_some());
            }
            Read::Unread => details
                .unread
                .push("the fleet service's word on this session".into()),
        }
        let finished = match finish {
            Finish::Standing { at } => Some(at),
            Finish::TakenBack { .. } => None,
        };
        let activity = match is_claudes {
            true => Some(self.activity(tab, finished, *process_started).await),
            false => None,
        };
        match activity {
            None => {}
            Some(Ok(activity)) => {
                details.running.extend(activity.in_words());
                details.wake_up = activity.transcript.schedule.wake_up;
                facts.transcript = Read::Known(activity.transcript);
                *transcript = Some(activity.path);
            }
            Some(Err(why)) => details.unread.push(why),
        }
        if let Finish::Standing { at } = finish {
            let (first_result, waits_for) =
                ci::first_result(tab.claude_session_id(), tab.home.scope, at, kept, self.now);
            facts.first_result = first_result;
            if first_result == FirstResult::Waiting {
                let heads = waits_for.iter().flat_map(|waits| &waits.heads);
                details.waits_for = heads.map(|head| head.pull_request.clone()).collect();
            }
            *kept_heads = waits_for;

            let last_work = match facts.transcript {
                Read::Known(t) => t.last_work.map_or(at, |worked| worked.max(at)),
                Read::Unread => at,
            };
            let own = trees::own_work(tab, last_work, self.now);
            facts.own_work = own.answer;
            details.trees = own.trees;
            details.only_here = own.only_here;
            details.unread.extend(own.unread);
        }
        Some(look)
    }

    /// Facts in which nothing was read yet.
    fn unread(
        &self,
        tab: &Tab,
        kept: &Kept,
        finish: Finish,
        elsewhere: Option<Elsewhere>,
        exit_failed: Option<ExitFailed>,
    ) -> Facts {
        // A finished session that somebody has just opened again has had no key
        // yet, and gets its quiet time all the same.
        let started = Ms::try_from(tab.session.info().created_at).ok();
        Facts {
            now: self.now,
            finish,
            elsewhere,
            exempt: self.exemptions.of(tab.claude_session_id()),
            opened_at: Some(tab.record.opened_at),
            question_open: Read::Unread,
            coord_reads_finished: Read::Unread,
            first_result: FirstResult::Waiting,
            claude: Claude::Unread,
            transcript: Read::Unread,
            prompt: Read::Unread,
            own_work: OwnWork::Unread,
            person: kept.person.is_some(),
            last_input: tab.session.last_input_at_ms().max(started),
            last_in_front: tab.session.persons_use().last_in_front(),
            switch: self.switch,
            exit_failed,
        }
    }

    /// What the session is doing now, whether or not it has finished. `since`: the
    /// reading has to show whether another turn was opened after that time.
    pub async fn at_work(&self, tab: &Tab, since: Option<Ms>) -> AtWork {
        let pane = tab.root().and_then(|root| self.panes.get(&root));
        let activity = self.activity(tab, since, process_started(pane)).await;
        let turn_ended = activity.as_ref().ok().map(|a| a.transcript.turn_ended);
        let exited = tab.session.has_really_exited();
        AtWork {
            in_a_turn: in_a_turn(exited, pane, tab.claude_session_id(), turn_ended),
            activity,
        }
    }

    /// What coord says about the session of the tab.
    pub fn row(&self, tab: &Tab) -> &SessionRow {
        self.rows
            .get(tab.claude_session_id())
            .unwrap_or(&Read::Unread)
    }

    /// Row 1: somebody else decides about this tab.
    fn elsewhere(&self, tab: &Tab, pane: Option<&Result<PaneHolds, String>>) -> Option<Elsewhere> {
        if tab.mirror {
            return Some(Elsewhere::Mirror);
        }
        if crate::session::in_flight::is_in_flight(tab.claude_session_id()) {
            return Some(Elsewhere::AccountMoving);
        }
        if self.kept_running.contains(&tab.id) {
            return Some(Elsewhere::KeptRunning);
        }
        let runs = match pane {
            Some(Ok(PaneHolds::Claude(claude))) => claude.record.as_ref().ok()?.session_id.as_ref(),
            _ => None,
        };
        runs.is_some_and(|id| !id.eq_ignore_ascii_case(tab.claude_session_id()))
            .then_some(Elsewhere::OtherSession)
    }

    async fn activity(
        &self,
        tab: &Tab,
        finished: Option<Ms>,
        started: Option<Ms>,
    ) -> Result<Activity, String> {
        let copies = self.transcripts.of(tab.claude_session_id())?;
        let now = self.now;
        let read = spawn_blocking_tracked(move || activity::read(copies, finished, started, now));
        match tokio::time::timeout(TRANSCRIPT_LIMIT, read).await {
            Ok(Ok(read)) => read,
            Ok(Err(e)) => Err(format!("its transcript: {e}")),
            Err(_) => Err("its transcript: reading it took too long".into()),
        }
    }
}

/// Is the session one of a program the runner knows that is not Claude Code? A
/// record without a provider is read as Claude Code's, and a provider the runner
/// does not know says nothing: then the tab itself is looked at.
fn is_another_program(provider: &str) -> bool {
    profile_for(provider).is_some_and(|profile| profile.id != claude::ID)
}

/// Whose the session is, and then what Claude Code does in the tab. In this order:
/// in the pane another program looks like a command that Claude Code left running.
fn program_of(
    tab: &Tab,
    pane: Option<&Result<PaneHolds, String>>,
    details: &mut Details,
) -> Claude {
    if is_another_program(&tab.record.provider) {
        return Claude::NotItsSession;
    }
    claude_in(tab.session.has_really_exited(), pane, details)
}

/// When the `claude` in the tab began. One whose start is not known counts as
/// older than anything the transcript shows.
fn process_started(pane: Option<&Result<PaneHolds, String>>) -> Option<Ms> {
    match pane {
        Some(Ok(PaneHolds::Claude(claude))) => {
            Some(claude.own.started_at * 1000).filter(|at| *at > 0)
        }
        _ => None,
    }
}

/// Claude Code in the tab. The word of its own record decides; a program that
/// was left in the tab after Claude Code, and a second session in it, count as
/// a command that is still running.
fn claude_in(
    exited: bool,
    pane: Option<&Result<PaneHolds, String>>,
    details: &mut Details,
) -> Claude {
    if exited {
        return Claude::Gone;
    }
    let claude = match pane {
        Some(Ok(PaneHolds::NoClaude { program: None })) => return Claude::Gone,
        Some(Ok(PaneHolds::NoClaude {
            program: Some(program),
        })) => {
            details.running.push(program.clone());
            return Claude::Says(Status::Shell);
        }
        Some(Ok(PaneHolds::Claude(claude))) => claude,
        Some(Err(why)) => {
            details.unread.push(why.clone());
            return Claude::Unread;
        }
        None => {
            details.unread.push("the process of its tab".into());
            return Claude::Unread;
        }
    };
    if !claude.further.is_empty() {
        details
            .running
            .push("another Claude Code session in the same tab".into());
        return Claude::Says(Status::Shell);
    }
    let word = claude.record.as_ref().map(|record| record.status.as_str());
    let status = match word {
        Ok("idle") => Status::Idle,
        Ok("busy") => Status::Busy,
        Ok("shell") => Status::Shell,
        Ok("waiting") => Status::Waiting,
        Ok(other) => {
            details
                .unread
                .push(format!("its status record reads `{other}`"));
            return Claude::Unread;
        }
        Err(why) => {
            details.unread.push(why.clone());
            return Claude::Unread;
        }
    };
    Claude::Says(status)
}

/// Is the session `id` in a turn? Its status record says so, or else its
/// transcript (`turn_ended`).
fn in_a_turn(
    exited: bool,
    pane: Option<&Result<PaneHolds, String>>,
    id: &str,
    turn_ended: Option<bool>,
) -> Read<bool> {
    let record = match pane {
        _ if exited => return Read::Known(false),
        Some(Ok(PaneHolds::NoClaude { .. })) => return Read::Known(false),
        Some(Ok(PaneHolds::Claude(claude))) => claude.record.as_ref().ok(),
        Some(Err(_)) | None => None,
    };
    if let Some(record) = record {
        let runs = record.session_id.as_ref();
        if runs.is_some_and(|runs| !runs.eq_ignore_ascii_case(id)) {
            return Read::Known(false);
        }
        match record.status.as_str() {
            "busy" | "waiting" => return Read::Known(true),
            "idle" | "shell" => return Read::Known(false),
            _ => {}
        }
    }
    turn_ended.map_or(Read::Unread, |ended| Read::Known(!ended))
}

/// The tabs of the runner's own stewards and loops. `None`: it cannot say yet
/// which its loops are.
fn kept_running(
    loops: Option<HashSet<String>>,
    stewards: HashSet<String>,
) -> Option<HashSet<String>> {
    let mut kept = loops?;
    kept.extend(stewards);
    Some(kept)
}

fn prompt_of(screen: &ScreenText, details: &mut Details) -> Read<Prompt> {
    let Err(seen) = idle_session_prompt(screen) else {
        return Read::Known(Prompt::Clear);
    };
    match seen.because {
        InTheWay::UnsentText => Read::Known(Prompt::UnsentText),
        InTheWay::Dialog => Read::Known(Prompt::Dialog),
        InTheWay::RunningTurn => {
            details.unread.push(seen.why);
            Read::Unread
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::TenantScope;
    use crate::session::closing::coord::Home;
    use crate::session::in_flight::SessionInFlight;
    use crate::terminal::graceful_exit::{PaneSession, ProcIdentity, RegistryRecord};

    fn claude(record: Result<&str, &str>, further: &[u32]) -> Result<PaneHolds, String> {
        Ok(PaneHolds::Claude(PaneSession {
            own: ProcIdentity {
                pid: 7,
                started_at: 1,
            },
            record: record.map_err(String::from).map(|status| RegistryRecord {
                status: status.into(),
                session_id: Some("s".into()),
            }),
            further: further.to_vec(),
            helpers: vec![9],
        }))
    }

    fn reading(exited: bool, pane: Option<Result<PaneHolds, String>>) -> (Claude, Details) {
        let mut details = Details::default();
        let claude = claude_in(exited, pane.as_ref(), &mut details);
        (claude, details)
    }

    /// The tab `t` of the session `id`.
    fn tab(id: &str, mirror: bool) -> Tab {
        let record = serde_json::json!({
            "claudeSessionId": id, "configDir": "", "workingDir": "", "pageId": "p",
            "zoneIndex": 0, "terminalId": "t", "openedAt": 1, "lastSeenAt": 1, "state": "open",
        });
        Tab {
            id: "t".into(),
            session: crate::terminal::session::tests::bare_shell_pane()
                .session
                .clone(),
            record: serde_json::from_value(record).unwrap(),
            home: Home {
                subject: None,
                scope: TenantScope::Device,
            },
            mirror,
        }
    }

    fn round(kept_running: &[&str]) -> Round {
        Round {
            now: 0,
            switch: Switch::On,
            kept_running: kept_running.iter().map(|id| (*id).to_string()).collect(),
            exemptions: Exemptions,
            rows: HashMap::new(),
            panes: BTreeMap::new(),
            transcripts: Found::unread("not read".into()),
        }
    }

    /// Row 1: a tab of a steward or a loop, one that shows another computer's
    /// session, one whose session is being moved, and one that runs another
    /// session by now are never judged by what else is seen in them.
    #[test]
    fn tabs_somebody_else_decides_about_are_told_apart() {
        let runs_s = claude(Ok("idle"), &[]);
        let who = |kept: &[&str], tab: Tab| round(kept).elsewhere(&tab, Some(&runs_s));
        assert_eq!(who(&["another tab"], tab("s", false)), None);
        assert_eq!(who(&[], tab("S", false)), None);
        assert_eq!(who(&["t"], tab("s", false)), Some(Elsewhere::KeptRunning));
        assert_eq!(who(&[], tab("s", true)), Some(Elsewhere::Mirror));
        let other = tab("other", false);
        assert_eq!(who(&[], other), Some(Elsewhere::OtherSession));
        assert_eq!(round(&[]).elsewhere(&tab("other", false), None), None);

        let moving = SessionInFlight::claim("a session on the move", "test").unwrap();
        let moved = || tab("a session on the move", false);
        let gone = Ok(PaneHolds::NoClaude { program: None });
        let elsewhere = round(&[]).elsewhere(&moved(), Some(&gone));
        assert_eq!(elsewhere, Some(Elsewhere::AccountMoving));
        drop(moving);
        assert_eq!(round(&[]).elsewhere(&moved(), Some(&gone)), None);
    }

    /// A tab the runner keeps running is known before anything is judged: while
    /// nobody can say which its loops are, there is no round at all.
    #[test]
    fn the_runners_own_tabs_are_its_stewards_and_its_loops() {
        let ids = |ids: &[&str]| -> HashSet<String> { ids.iter().map(|i| (*i).into()).collect() };
        let both = kept_running(Some(ids(&["loop"])), ids(&["steward"]));
        assert_eq!(both, Some(ids(&["loop", "steward"])));
        assert_eq!(kept_running(None, ids(&["steward"])), None);
    }

    #[test]
    fn the_record_of_claude_code_decides() {
        for (word, status) in [
            ("idle", Status::Idle),
            ("busy", Status::Busy),
            ("shell", Status::Shell),
            ("waiting", Status::Waiting),
        ] {
            let (read, details) = reading(false, Some(claude(Ok(word), &[])));
            assert_eq!(read, Claude::Says(status), "{word}");
            assert!(details.unread.is_empty() && details.running.is_empty());
        }
    }

    #[test]
    fn what_cannot_be_read_is_never_idle() {
        for pane in [
            Some(claude(Ok("a new word"), &[])),
            Some(claude(Err("no record"), &[])),
            Some(Err("the process list was not read".into())),
            None,
        ] {
            let (read, details) = reading(false, pane);
            assert_eq!(read, Claude::Unread);
            assert_eq!(details.unread.len(), 1);
        }
    }

    #[test]
    fn a_program_or_a_second_session_in_the_tab_still_runs() {
        let program = |program: Option<&str>| {
            Some(Ok(PaneHolds::NoClaude {
                program: program.map(String::from),
            }))
        };
        let (read, details) = reading(false, program(Some("cargo.exe")));
        assert_eq!(read, Claude::Says(Status::Shell));
        assert_eq!(details.running, ["cargo.exe"]);
        assert_eq!(reading(false, program(None)).0, Claude::Gone);

        let (read, details) = reading(false, Some(claude(Ok("idle"), &[8])));
        assert_eq!(read, Claude::Says(Status::Shell));
        assert_eq!(details.running.len(), 1);
    }

    /// Only a provider that the runner knows makes it another program's session.
    #[test]
    fn whose_the_session_is_comes_before_the_look_at_the_pane() {
        let of = |provider: &str| {
            let mut tab = tab("s", false);
            tab.record.provider = provider.into();
            // `tab` lets go of the pane, which marks it as ended.
            tab.session.set_alive_for_test(true);
            let pane = Ok(PaneHolds::NoClaude {
                program: Some("codex".into()),
            });
            let mut details = Details::default();
            let claude = program_of(&tab, Some(&pane), &mut details);
            tab.session.set_alive_for_test(false);
            (claude, details.running)
        };
        assert_eq!(of("codex"), (Claude::NotItsSession, vec![]));
        let by_the_pane = (Claude::Says(Status::Shell), vec!["codex".to_string()]);
        for provider in ["claude", "", "a later program"] {
            assert_eq!(of(provider), by_the_pane, "{provider:?}");
        }
        // Without one the record reads as Claude Code's (`tab` names none).
        assert_eq!(tab("s", false).record.provider, claude::ID);
    }

    #[test]
    fn a_turn_is_told_by_the_record_and_else_by_the_transcript() {
        let turn = |pane: Option<Result<PaneHolds, String>>, id: &str, ended: Option<bool>| {
            in_a_turn(false, pane.as_ref(), id, ended)
        };
        for (word, busy) in [
            ("busy", true),
            ("waiting", true),
            ("idle", false),
            ("shell", false),
        ] {
            // The transcript is behind: its last line is written later.
            let read = turn(Some(claude(Ok(word), &[])), "S", Some(busy));
            assert_eq!(read, Read::Known(busy), "{word}");
        }
        // The tab runs another session by now.
        let other = turn(Some(claude(Ok("busy"), &[])), "other", Some(false));
        assert_eq!(other, Read::Known(false));
        for unread in [
            Some(claude(Ok("a new word"), &[])),
            Some(claude(Err("no record"), &[])),
            Some(Err("the process list was not read".into())),
            None,
        ] {
            assert_eq!(turn(unread.clone(), "s", Some(false)), Read::Known(true));
            assert_eq!(turn(unread.clone(), "s", Some(true)), Read::Known(false));
            assert_eq!(turn(unread, "s", None), Read::Unread);
        }
        let gone = Some(Ok(PaneHolds::NoClaude { program: None }));
        assert_eq!(turn(gone, "s", Some(false)), Read::Known(false));
        let exited = in_a_turn(true, None, "s", Some(false));
        assert_eq!(exited, Read::Known(false));
    }

    #[test]
    fn an_ended_tab_needs_no_other_reading() {
        let (read, details) = reading(true, None);
        assert_eq!(read, Claude::Gone);
        assert!(details.unread.is_empty());
    }

    #[test]
    fn the_input_line_says_what_is_in_the_way() {
        let screen = |line: &str, col: u16| ScreenText {
            lines: vec![line.into()],
            cursor_row: 0,
            cursor_col: col,
            cursor_row_dim: None,
        };
        let mut details = Details::default();
        for (line, col, prompt) in [
            ("❯ ", 2, Prompt::Clear),
            ("❯ and then", 10, Prompt::UnsentText),
            ("❯ 1. Yes", 2, Prompt::Dialog),
            ("no input line", 0, Prompt::Dialog),
        ] {
            let read = prompt_of(&screen(line, col), &mut details);
            assert_eq!(read, Read::Known(prompt), "{line}");
        }
        assert!(details.unread.is_empty());
    }
}
