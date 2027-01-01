//! The sessions that were closed, for the Session Manager's Recently closed
//! list: what closed each of them, the last thing it said, and how to open it
//! again. One line per session, for fourteen days.
//!
//! The list has a file of its own beside the organization store
//! ([`super::session_org_store`]). That store is written, and sent to every
//! window, each time somebody looks at another tab; with two thousand closed
//! sessions in it that was 2 MB on the disk and 1.8 MB to the window every time.
//! Its file and its messages carry the newest of them only.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use tracing::warn;

use super::set_aside::{drop_old, set_aside};

/// Its file, in the folder of the organization store.
pub const FILE_NAME: &str = "closed-sessions.json";

const DAY: i64 = 24 * 60 * 60 * 1000;
/// How long a closed session stands in the list.
const KEPT_FOR: i64 = 14 * DAY;
/// How many stand in it at most.
const AT_MOST: usize = 2_000;
/// How long its last message may get, in characters.
const LAST_MESSAGE: usize = 500;
/// Two reports whose times are this close are about one close: the window says
/// that it closed a tab, and the runner finds it gone.
const SAME_CLOSE: i64 = 2 * 60 * 1000;

/// What ended a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClosedBy {
    /// The runner: it had finished and nothing was left in it.
    Runner,
    /// A person or a command.
    Person,
    /// Its tab did not survive a restart of the runner.
    Restart,
    /// Claude Code left by itself.
    Exited,
}

/// One closed session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosedSession {
    pub session_key: String,
    pub title: String,
    /// Unix millis.
    pub closed_at: i64,
    pub resume_cmd: Option<String>,
    /// The group the session was in when it closed, so a reopen can restore
    /// membership.
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default, deserialize_with = "known_word")]
    pub closed_by: Option<ClosedBy>,
    /// The last thing it said, shortened.
    #[serde(default)]
    pub last_message: Option<String>,
    /// Where it ran, and under which account. A folder whose name does not go into
    /// a command line has no `resume_cmd`, and the session can be opened from here.
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub config_dir: Option<String>,
}

/// A word of a newer build costs its own line that word, and not the whole list.
fn known_word<'de, D: Deserializer<'de>>(word: D) -> Result<Option<ClosedBy>, D::Error> {
    let word = serde_json::Value::deserialize(word)?;
    Ok(ClosedBy::deserialize(word).ok())
}

impl ClosedSession {
    /// What `before` knew about the same close and this report does not.
    fn completed_by(self, before: &ClosedSession) -> Self {
        let or = |new: Option<String>, old: &Option<String>| new.or_else(|| old.clone());
        ClosedSession {
            title: Some(self.title)
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| before.title.clone()),
            closed_at: self.closed_at.max(before.closed_at),
            resume_cmd: or(self.resume_cmd, &before.resume_cmd),
            group_id: or(self.group_id, &before.group_id),
            closed_by: self.closed_by.or(before.closed_by),
            last_message: or(self.last_message, &before.last_message),
            working_dir: or(self.working_dir, &before.working_dir),
            config_dir: or(self.config_dir, &before.config_dir),
            session_key: self.session_key,
        }
    }
}

/// The list. A copy of it is cheap: the lines are shared until one changes.
#[derive(Debug, Clone)]
pub struct ClosedSessions {
    path: PathBuf,
    /// The newest first.
    lines: Arc<Vec<ClosedSession>>,
    /// The file does not hold these lines yet.
    unsaved: bool,
    /// The file holds lines that could not be read, and is still in its place.
    unread: bool,
}

impl PartialEq for ClosedSessions {
    fn eq(&self, other: &Self) -> bool {
        self.lines == other.lines
    }
}

#[derive(Serialize, Deserialize)]
struct File<Lines> {
    sessions: Lines,
}

impl ClosedSessions {
    /// The list in the file at `path`, and what `beside` still carries: the
    /// lines a build without this file wrote into the organization store's.
    pub fn open(path: PathBuf, beside: Vec<ClosedSession>, now: i64) -> Self {
        drop_old(&path, now);
        let lines = read(&path, now);
        let mut list = ClosedSessions {
            path,
            unsaved: false,
            unread: lines.is_none(),
            lines: Arc::new(lines.unwrap_or_default()),
        };
        for closed in beside.into_iter().rev() {
            list.record(closed, now);
        }
        // The other file keeps only the newest of them from its next writing on.
        if let Err(e) = list.save(now) {
            warn!(path = %list.path.display(), error = %e, "closed sessions: not written yet");
        }
        list
    }

    /// Put a closed session on the list. A session has one line: the one of its
    /// newest close. A second report of the same close completes the line.
    pub fn record(&mut self, closed: ClosedSession, now: i64) {
        let closed = ClosedSession {
            last_message: closed.last_message.as_deref().and_then(shortened),
            ..closed
        };
        let of_it = |line: &ClosedSession| line.session_key == closed.session_key;
        let known = self.lines.iter().position(of_it);
        let before = known.and_then(|at| self.lines.get(at));
        let closed = match before {
            Some(before) if closed.closed_at > before.closed_at + SAME_CLOSE => closed,
            Some(before) if closed.closed_at >= before.closed_at - SAME_CLOSE => {
                closed.completed_by(before)
            }
            Some(_) => return,
            None => closed,
        };
        if before == Some(&closed) {
            return;
        }
        let lines = Arc::make_mut(&mut self.lines);
        if let Some(at) = known {
            lines.remove(at);
        }
        let place = lines.partition_point(|line| line.closed_at > closed.closed_at);
        lines.insert(place, closed);
        lines.retain(|line| still_kept(line, now));
        lines.truncate(AT_MOST);
        self.unsaved = true;
    }

    /// Would a session that closed at `closed_at` get a line that is not there?
    pub fn lacks(&self, session_key: &str, closed_at: i64, now: i64) -> bool {
        let has_it = |line: &ClosedSession| {
            line.session_key == session_key && line.closed_at + SAME_CLOSE >= closed_at
        };
        let last_place = self.lines.get(AT_MOST - 1);
        now - closed_at < KEPT_FOR
            && last_place.is_none_or(|oldest| oldest.closed_at < closed_at)
            && !self.lines.iter().any(has_it)
    }

    /// The line of a session, while it is kept.
    pub fn line(&self, session_key: &str, now: i64) -> Option<&ClosedSession> {
        let mut kept = self.lines.iter().filter(|line| still_kept(line, now));
        kept.find(|line| line.session_key == session_key)
    }

    /// The lines that do not say where to open the session again, or what it said
    /// last: by session, with the time of its close. The window does not know that
    /// of every session it closes.
    pub fn incomplete(&self) -> HashMap<&str, i64> {
        let lines = self.lines.iter();
        let lines = lines.filter(|line| line.working_dir.is_none() || line.last_message.is_none());
        lines
            .map(|line| (line.session_key.as_str(), line.closed_at))
            .collect()
    }

    /// The newest `most` of them, and how many there are.
    pub fn newest(&self, most: usize, now: i64) -> (Vec<ClosedSession>, u64) {
        let kept = || self.lines.iter().filter(|line| still_kept(line, now));
        (kept().take(most).cloned().collect(), kept().count() as u64)
    }

    /// Write the file when it does not hold the list yet. One that could not be
    /// read is tried again first, and nothing is written over it until it can be:
    /// the newest lines are in the organization store's file meanwhile. Blocks.
    pub fn save(&mut self, now: i64) -> std::io::Result<()> {
        if self.unread {
            let Some(lines) = read(&self.path, now) else {
                return Ok(());
            };
            let newer = std::mem::replace(&mut self.lines, Arc::new(lines));
            for closed in newer.iter().rev() {
                self.record(closed.clone(), now);
            }
            self.unread = false;
        }
        if self.unsaved {
            let sessions: &Vec<ClosedSession> = &self.lines;
            let body = serde_json::to_vec(&File { sessions })?;
            crate::fs_atomic::atomic_write(&self.path, &body)?;
            self.unsaved = false;
        }
        Ok(())
    }
}

fn still_kept(line: &ClosedSession, now: i64) -> bool {
    now - line.closed_at < KEPT_FOR
}

/// The lines of the file, those of the last fourteen days. One with something else
/// in it is moved aside, because the next close writes the file anew: nothing of it
/// is lost, and the list goes on with the newest lines, which the organization
/// store holds as well. `None`: the file is there and could not be read, or not be
/// moved. It may be readable the next time.
fn read(path: &Path, now: i64) -> Option<Vec<ClosedSession>> {
    let body = match std::fs::read(path) {
        Ok(body) => body,
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(Vec::new()),
        Err(e) => {
            warn!(path = %path.display(), error = %e, "closed sessions: the list could not be read and is tried again");
            return None;
        }
    };
    match serde_json::from_slice::<File<Vec<ClosedSession>>>(&body) {
        Ok(file) => {
            let mut lines = file.sessions;
            lines.retain(|line| still_kept(line, now));
            Some(lines)
        }
        Err(why) => {
            let aside = set_aside(path, now);
            warn!(path = %path.display(), %why, ?aside, "closed sessions: the list could not be read and goes on with its newest lines");
            aside.ok().map(|_| Vec::new())
        }
    }
}

/// At most [`LAST_MESSAGE`] characters of a message, cut at a word.
fn shortened(text: &str) -> Option<String> {
    let text = text.trim();
    if text.chars().nth(LAST_MESSAGE).is_none() {
        return Some(text.to_string()).filter(|text| !text.is_empty());
    }
    let start: String = text.chars().take(LAST_MESSAGE).collect();
    let words = match start.rsplit_once(char::is_whitespace) {
        Some((words, _)) => words.trim_end().to_string(),
        // One word longer than all that is kept.
        None => start.chars().take(LAST_MESSAGE - 1).collect(),
    };
    Some(words + "…")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_106_520_000;
    const MINUTE: i64 = 60_000;

    fn closed(key: &str, at: i64) -> ClosedSession {
        ClosedSession {
            session_key: key.into(),
            title: format!("title of {key}"),
            closed_at: at,
            resume_cmd: None,
            group_id: None,
            closed_by: None,
            last_message: None,
            working_dir: None,
            config_dir: None,
        }
    }

    fn empty(folder: &Path) -> ClosedSessions {
        ClosedSessions::open(folder.join(FILE_NAME), Vec::new(), NOW)
    }

    fn keys(list: &ClosedSessions) -> Vec<String> {
        let (lines, _) = list.newest(usize::MAX, NOW);
        lines.into_iter().map(|line| line.session_key).collect()
    }

    #[test]
    fn a_session_closed_again_keeps_one_line_the_newer_one() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = empty(folder.path());
        list.record(closed("a", NOW - 60 * MINUTE), NOW);
        list.record(closed("b", NOW - 30 * MINUTE), NOW);
        let mut again = closed("a", NOW);
        again.closed_by = Some(ClosedBy::Runner);
        list.record(again.clone(), NOW);
        assert_eq!(keys(&list), ["a", "b"]);
        assert_eq!(list.newest(1, NOW), (vec![again.clone()], 2));
        // An older close that is reported late changes nothing.
        list.record(closed("a", NOW - 60 * MINUTE), NOW);
        assert_eq!(list.newest(1, NOW).0, [again]);
    }

    #[test]
    fn two_reports_of_one_close_make_one_complete_line() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = empty(folder.path());
        let by_the_window = ClosedSession {
            closed_by: Some(ClosedBy::Person),
            group_id: Some("g".into()),
            ..closed("a", NOW)
        };
        list.record(by_the_window, NOW);
        let by_the_runner = ClosedSession {
            title: String::new(),
            resume_cmd: Some("claude --resume a".into()),
            last_message: Some("done".into()),
            working_dir: Some("C:/50%".into()),
            config_dir: Some("C:/one".into()),
            ..closed("a", NOW - MINUTE)
        };
        list.record(by_the_runner.clone(), NOW);
        let whole = ClosedSession {
            closed_by: Some(ClosedBy::Person),
            group_id: Some("g".into()),
            title: "title of a".into(),
            closed_at: NOW,
            ..by_the_runner.clone()
        };
        assert_eq!(list.newest(9, NOW), (vec![whole], 1));

        // Told once more it is no news, so nothing is written for it.
        list.save(NOW).unwrap();
        list.record(by_the_runner, NOW);
        assert!(!list.unsaved);
        // Who knows less than the line does takes nothing from it.
        list.record(closed("a", NOW), NOW);
        assert_eq!(
            list.newest(9, NOW).0[0].working_dir.as_deref(),
            Some("C:/50%")
        );
        assert_eq!(
            list.newest(9, NOW).0[0].config_dir.as_deref(),
            Some("C:/one")
        );
    }

    #[test]
    fn the_list_knows_which_close_it_lacks() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = empty(folder.path());
        list.record(closed("a", NOW), NOW);
        assert!(!list.lacks("a", NOW + SAME_CLOSE, NOW));
        assert!(!list.lacks("a", NOW - 60 * MINUTE, NOW));
        assert!(list.lacks("a", NOW + SAME_CLOSE + 1, NOW));
        assert!(list.lacks("b", NOW, NOW));
        assert!(!list.lacks("b", NOW - KEPT_FOR, NOW));

        // On a full list one that is older than all others gets no line.
        for i in 0..AT_MOST as i64 {
            list.record(closed(&format!("s{i}"), NOW + i), NOW);
        }
        assert!(!list.lacks("b", NOW - 1, NOW));
        assert!(list.lacks("b", NOW + 60 * MINUTE, NOW));
    }

    #[test]
    fn the_list_knows_which_lines_are_incomplete() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = empty(folder.path());
        for (key, folder, said) in [
            // Nobody can ever write a command line for this one.
            ("whole", Some("C:/50%"), Some("done")),
            ("no_way_back", None, Some("done")),
            ("silent", Some("C:/work"), None),
        ] {
            let line = ClosedSession {
                working_dir: folder.map(str::to_string),
                last_message: said.map(str::to_string),
                ..closed(key, NOW)
            };
            list.record(line, NOW);
        }
        let incomplete = HashMap::from([("no_way_back", NOW), ("silent", NOW)]);
        assert_eq!(list.incomplete(), incomplete);
    }

    #[test]
    fn a_line_stands_for_fourteen_days() {
        let two_weeks_ago = NOW - 14 * 24 * 60 * MINUTE;
        let folder = tempfile::tempdir().unwrap();
        let mut list = empty(folder.path());
        list.record(closed("old", two_weeks_ago + 1), NOW);
        list.record(closed("too_old", two_weeks_ago), NOW);
        assert_eq!(keys(&list), ["old"]);
        // Also when nothing is added any more.
        assert_eq!(list.newest(9, NOW + 1), (vec![], 0));
        list.record(closed("new", NOW + 1), NOW + 1);
        assert_eq!(list.lines.len(), 1);
    }

    #[test]
    fn at_most_two_thousand_the_newest_first() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = empty(folder.path());
        for i in 0..AT_MOST as i64 + 5 {
            // Out of order: the second half first.
            let at = (i + 1_000) % (AT_MOST as i64 + 5);
            list.record(closed(&format!("s{at}"), NOW + at), NOW);
        }
        let (newest, all) = list.newest(3, NOW);
        assert_eq!(all, 2_000);
        let newest: Vec<_> = newest.into_iter().map(|line| line.session_key).collect();
        assert_eq!(newest, ["s2004", "s2003", "s2002"]);
        assert_eq!(list.lines.last().unwrap().session_key, "s5");
    }

    #[test]
    fn a_long_message_is_cut_at_a_word() {
        assert_eq!(shortened("  done \n").as_deref(), Some("done"));
        assert_eq!(shortened(" \n "), None);
        let exact = "é".repeat(LAST_MESSAGE);
        assert_eq!(shortened(&exact), Some(exact.clone()));

        let long = format!("{}end", "word ".repeat(100));
        let cut = shortened(&long).unwrap();
        assert!(cut.ends_with("word…"), "{cut}");
        assert_eq!(cut.chars().count(), LAST_MESSAGE);

        let no_blank = shortened(&format!("{exact}é")).unwrap();
        assert_eq!(no_blank.chars().count(), LAST_MESSAGE);
        assert!(no_blank.ends_with("é…"));
    }

    #[test]
    fn the_file_holds_the_whole_list() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = empty(folder.path());
        assert!(!folder.path().join(FILE_NAME).exists());
        let mut line = closed("a", NOW);
        line.closed_by = Some(ClosedBy::Exited);
        line.last_message = Some("done".into());
        list.record(line, NOW);
        list.record(closed("b", NOW - 1), NOW);
        list.save(NOW).unwrap();
        assert_eq!(empty(folder.path()), list);
        // A line that got too old since is gone when the next runner starts.
        let path = folder.path().join(FILE_NAME);
        let next = ClosedSessions::open(path, Vec::new(), NOW - 1 + KEPT_FOR);
        assert_eq!(next.lines.len(), 1);
        let text = std::fs::read_to_string(folder.path().join(FILE_NAME)).unwrap();
        assert!(
            text.contains(r#""closedBy":"exited","lastMessage":"done""#),
            "{text}"
        );
    }

    #[test]
    fn lines_from_the_other_file_are_taken_over_at_once() {
        let folder = tempfile::tempdir().unwrap();
        let mut list = empty(folder.path());
        list.record(closed("a", NOW - 60 * MINUTE), NOW);
        list.save(NOW).unwrap();
        // An older build closed `a` again, and `b`.
        let beside = vec![closed("a", NOW), closed("b", NOW - MINUTE)];
        let path = folder.path().join(FILE_NAME);
        let list = ClosedSessions::open(path.clone(), beside, NOW);
        assert_eq!(keys(&list), ["a", "b"]);
        assert_eq!(ClosedSessions::open(path, Vec::new(), NOW), list);
    }

    #[test]
    fn a_file_that_cannot_be_read_is_kept_aside() {
        let folder = tempfile::tempdir().unwrap();
        std::fs::write(folder.path().join(FILE_NAME), "{ half").unwrap();
        let beside = vec![closed("a", NOW)];
        let list = ClosedSessions::open(folder.path().join(FILE_NAME), beside, NOW);
        assert_eq!(keys(&list), ["a"]);
        let aside = folder
            .path()
            .join(format!("closed-sessions.unread-{NOW}.json"));
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), "{ half");
        // For as long as its lines would have stood in the list.
        let path = folder.path().join(FILE_NAME);
        ClosedSessions::open(path, Vec::new(), NOW + KEPT_FOR);
        assert!(!aside.exists());
    }

    #[test]
    fn a_word_of_a_newer_build_costs_no_line() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(FILE_NAME);
        let line = |key: &str, by: &str| {
            serde_json::json!({
                "sessionKey": key, "title": "t", "closedAt": NOW, "resumeCmd": null,
                "closedBy": by, "lastMessage": "done",
            })
        };
        let file = serde_json::json!({"sessions": [line("a", "moved"), line("b", "runner")]});
        std::fs::write(&path, file.to_string()).unwrap();
        let (lines, _) = ClosedSessions::open(path, Vec::new(), NOW).newest(9, NOW);
        let by: Vec<_> = lines.iter().map(|line| line.closed_by).collect();
        assert_eq!(by, [None, Some(ClosedBy::Runner)]);
        assert_eq!(lines[0].last_message.as_deref(), Some("done"));
    }

    /// Another program holds the file. (Here a folder is in its place.)
    #[test]
    fn a_file_that_cannot_be_read_now_is_not_written_over() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join(FILE_NAME);
        let held = folder.path().join("held.json");
        let mut before = ClosedSessions::open(held.clone(), Vec::new(), NOW);
        before.record(closed("old", NOW - 60 * MINUTE), NOW);
        before.save(NOW).unwrap();

        std::fs::create_dir(&path).unwrap();
        let mut list = ClosedSessions::open(path.clone(), vec![closed("a", NOW - 1)], NOW);
        list.record(closed("b", NOW), NOW);
        // The organization is written all the same, so this is no error.
        list.save(NOW).unwrap();
        assert!(path.is_dir());
        assert_eq!(keys(&list), ["b", "a"]);

        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&held, &path).unwrap();
        list.save(NOW).unwrap();
        assert_eq!(keys(&list), ["b", "a", "old"]);
        assert_eq!(ClosedSessions::open(path, Vec::new(), NOW), list);
    }
}
