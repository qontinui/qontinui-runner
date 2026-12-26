//! Which CLI a saved session id belongs to, as this runner RECORDED it.
//!
//! A zone profile or layout can hold a session id with no provider beside it.
//! The registry knows it while the row is retained, and the snapshot history
//! for two weeks after that. This answers that one question for a list of ids,
//! with no enrichment, and it never turns a failed read into "no record": a
//! caller types a CLI's resume on the strength of it.
//!
//! What could not be read can stay so for good (a registry marked degraded, a
//! history line that never parses), so for those ids alone the disk is asked
//! for a Claude Code transcript. One found is evidence of Claude Code; none
//! found is evidence of nothing.
//!
//! It says nothing about which sessions existed, where they sat or whether to
//! restore them, so the snapshot history stays out of every restore decision
//! (the invariant in [`crate::session::snapshot_history`]).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::session::session_lifecycle_store::SessionLifecycleStore;
use crate::session::snapshot_history::read_snapshot_providers;

/// A saved session whose row does not say which CLI it belongs to.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedSession {
    pub claude_session_id: String,
    /// Where it is to be resumed — the project its transcript is looked for in.
    pub working_dir: Option<String>,
}

/// The recorded provider of one session id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RecordedProvider {
    /// A record names this CLI profile id.
    Recorded { provider: String },
    /// Every record was read, and none is for this id.
    NoRecord,
    /// Something that may hold this id's record could not be read, or its
    /// record names no provider, and no transcript settles it. Never to be
    /// taken for [`Self::NoRecord`].
    Unreadable,
}

/// The recorded provider of each of `sessions`: the registry's row, else the
/// newest entry in the snapshot history at `snapshot_path`, else — only for an
/// id those left [`RecordedProvider::Unreadable`] — Claude Code when its
/// transcript is on disk. The history is read only when the registry leaves an
/// id open.
///
/// A registry row written before the runner recorded providers loads as
/// `"claude"` (`TerminalSessionRecord::provider`'s serde default), which is
/// what it was: only Claude Code sessions were recorded then.
pub fn recorded_providers(
    store: &SessionLifecycleStore,
    snapshot_path: &Path,
    sessions: &[SavedSession],
) -> HashMap<String, RecordedProvider> {
    let mut answers = read_records(store, snapshot_path, sessions);
    for session in sessions {
        let id = &session.claude_session_id;
        if answers.get(id) == Some(&RecordedProvider::Unreadable)
            && store.probe_transcript_exists(id, session.working_dir.as_deref()) == Some(true)
        {
            // Claude Code by name: the probe reads only its transcripts.
            let provider = qontinui_runner_lib::cli_profile::claude::ID.to_string();
            answers.insert(id.clone(), RecordedProvider::Recorded { provider });
        }
    }
    answers
}

/// What the records alone say: the registry, then the snapshot history.
fn read_records(
    store: &SessionLifecycleStore,
    snapshot_path: &Path,
    sessions: &[SavedSession],
) -> HashMap<String, RecordedProvider> {
    let mut answers = HashMap::new();
    let mut open: HashSet<&str> = HashSet::new();
    // Ids whose registry row may exist but could not be read.
    let mut registry_unread: HashSet<&str> = HashSet::new();
    for id in sessions.iter().map(|s| &s.claude_session_id) {
        match store.get_checked(id) {
            Ok(Some(rec)) => {
                let answer = if rec.provider.trim().is_empty() {
                    RecordedProvider::Unreadable
                } else {
                    RecordedProvider::Recorded {
                        provider: rec.provider,
                    }
                };
                answers.insert(id.clone(), answer);
            }
            Ok(None) => {
                open.insert(id);
            }
            Err(_) => {
                open.insert(id);
                registry_unread.insert(id);
            }
        }
    }
    if open.is_empty() {
        return answers;
    }
    let history = read_snapshot_providers(snapshot_path, &open)
        .inspect_err(|e| {
            warn!(
                path = %snapshot_path.display(),
                error = %e,
                "recorded_provider: snapshot history could not be read"
            );
        })
        .ok();
    for id in open {
        let named = history.as_ref().and_then(|h| h.providers.get(id));
        let answer = match named {
            Some(Some(provider)) => RecordedProvider::Recorded {
                provider: provider.clone(),
            },
            Some(None) => RecordedProvider::Unreadable,
            None if history.as_ref().is_some_and(|h| h.complete)
                && !registry_unread.contains(id) =>
            {
                RecordedProvider::NoRecord
            }
            None => RecordedProvider::Unreadable,
        };
        answers.insert(id.to_string(), answer);
    }
    answers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::snapshot_history::TranscriptProbe;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use tempfile::{tempdir, TempDir};

    struct Fixture {
        dir: TempDir,
        store: SessionLifecycleStore,
        history: PathBuf,
    }

    /// A registry holding `rows` (id, provider) and a history path nothing has
    /// written yet.
    fn fixture(rows: &[(&str, &str)]) -> Fixture {
        let dir = tempdir().unwrap();
        let registry = dir.path().join("terminal-sessions.json");
        let map: serde_json::Map<String, serde_json::Value> = rows
            .iter()
            .map(|(id, provider)| (id.to_string(), registry_row(id, Some(provider))))
            .collect();
        std::fs::write(&registry, serde_json::to_vec(&map).unwrap()).unwrap();
        let store = SessionLifecycleStore::open(&registry).unwrap();
        assert!(!store.is_load_degraded(), "the fixture rows must load");
        let history = dir.path().join("session-snapshots.jsonl");
        Fixture {
            dir,
            store,
            history,
        }
    }

    fn registry_row(id: &str, provider: Option<&str>) -> serde_json::Value {
        let now = chrono::Utc::now().timestamp_millis();
        let mut row = serde_json::json!({
            "claudeSessionId": id,
            "pageId": "p",
            "zoneIndex": 0,
            "terminalId": format!("t-{id}"),
            "openedAt": now,
            "lastSeenAt": now,
            "state": "open",
        });
        if let Some(provider) = provider {
            row["provider"] = provider.into();
        }
        row
    }

    fn snapshot(ts: i64, sessions: &[(&str, Option<&str>)]) -> String {
        let sessions: Vec<_> = sessions
            .iter()
            .map(|(id, provider)| {
                let mut s = serde_json::json!({ "claudeSessionId": id });
                if let Some(provider) = provider {
                    s["provider"] = (*provider).into();
                }
                s
            })
            .collect();
        serde_json::json!({ "ts": ts, "at": "", "reason": "change", "sessions": sessions })
            .to_string()
    }

    fn ask(f: &Fixture, id: &str) -> RecordedProvider {
        let saved = SavedSession {
            claude_session_id: id.to_string(),
            working_dir: Some("/repo".to_string()),
        };
        recorded_providers(&f.store, &f.history, &[saved])
            .remove(id)
            .expect("every id asked is answered")
    }

    /// A probe that finds a transcript for exactly the ids it holds, and
    /// records every id it was asked about.
    #[derive(Debug)]
    struct Transcripts {
        on_disk: &'static [&'static str],
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl TranscriptProbe for Transcripts {
        fn transcript_exists(&self, id: &str, working_dir: Option<&str>) -> bool {
            self.asked.lock().unwrap().push(id.to_string());
            working_dir == Some("/repo") && self.on_disk.contains(&id)
        }
    }

    fn attach(f: &Fixture, on_disk: &'static [&'static str]) -> Arc<Mutex<Vec<String>>> {
        let asked = Arc::new(Mutex::new(Vec::new()));
        f.store.attach_transcript_probe(Arc::new(Transcripts {
            on_disk,
            asked: asked.clone(),
        }));
        asked
    }

    /// A registry file that does not load, which marks the store degraded.
    fn degraded_fixture() -> Fixture {
        let dir = tempdir().unwrap();
        let registry = dir.path().join("terminal-sessions.json");
        std::fs::write(&registry, b"[]").unwrap();
        let store = SessionLifecycleStore::open(&registry).unwrap();
        assert!(store.is_load_degraded());
        let history = dir.path().join("session-snapshots.jsonl");
        Fixture {
            dir,
            store,
            history,
        }
    }

    fn recorded(provider: &str) -> RecordedProvider {
        RecordedProvider::Recorded {
            provider: provider.to_string(),
        }
    }

    #[test]
    fn a_missing_snapshot_file_is_no_record() {
        let f = fixture(&[]);
        assert!(!f.history.exists());
        assert_eq!(ask(&f, "gone"), RecordedProvider::NoRecord);
    }

    /// A directory at the path: it exists, and reading it is an error on every
    /// OS and for every user, root included.
    #[test]
    fn an_unreadable_snapshot_file_is_never_no_record() {
        let f = fixture(&[("held", "codex")]);
        std::fs::create_dir(&f.history).unwrap();
        assert_eq!(ask(&f, "gone"), RecordedProvider::Unreadable);
        assert_eq!(
            ask(&f, "held"),
            recorded("codex"),
            "an id the registry holds does not need the file"
        );
    }

    #[test]
    fn a_corrupt_line_makes_an_unfound_id_unreadable_and_leaves_a_found_one() {
        let f = fixture(&[]);
        let good = snapshot(1, &[("found", Some("codex"))]);
        std::fs::write(&f.history, format!("{good}\n{{ not json\n")).unwrap();
        assert_eq!(ask(&f, "found"), recorded("codex"));
        assert_eq!(ask(&f, "gone"), RecordedProvider::Unreadable);

        std::fs::write(&f.history, format!("{good}\n\n")).unwrap();
        assert_eq!(ask(&f, "gone"), RecordedProvider::NoRecord);
    }

    #[test]
    fn a_line_that_is_not_utf8_is_corrupt_not_fatal() {
        let f = fixture(&[]);
        let mut raw = b"\xff\xfe\n".to_vec();
        raw.extend(snapshot(1, &[("found", Some("codex"))]).bytes());
        std::fs::write(&f.history, raw).unwrap();
        assert_eq!(ask(&f, "found"), recorded("codex"));
        assert_eq!(ask(&f, "gone"), RecordedProvider::Unreadable);
    }

    #[test]
    fn the_registry_wins_over_the_snapshot_and_the_newest_snapshot_over_older_ones() {
        let f = fixture(&[("both", "codex")]);
        let lines = [
            snapshot(2, &[("both", Some("claude")), ("old", Some("codex"))]),
            snapshot(1, &[("old", Some("claude"))]),
        ];
        std::fs::write(&f.history, lines.join("\n")).unwrap();
        assert_eq!(ask(&f, "both"), recorded("codex"));
        assert_eq!(ask(&f, "old"), recorded("codex"));
    }

    #[test]
    fn a_snapshot_entry_naming_no_provider_is_unreadable() {
        let f = fixture(&[]);
        std::fs::write(&f.history, snapshot(1, &[("a", None), ("b", Some(" "))])).unwrap();
        assert_eq!(ask(&f, "a"), RecordedProvider::Unreadable);
        assert_eq!(ask(&f, "b"), RecordedProvider::Unreadable);
    }

    /// A registry that lost rows on load cannot say an id is absent; the
    /// history still can say whose it is.
    #[test]
    fn a_degraded_registry_answers_from_the_history_or_not_at_all() {
        let f = degraded_fixture();
        std::fs::write(&f.history, snapshot(1, &[("found", Some("codex"))])).unwrap();
        assert!(f.dir.path().exists());
        assert_eq!(ask(&f, "found"), recorded("codex"));
        assert_eq!(ask(&f, "gone"), RecordedProvider::Unreadable);
    }

    #[test]
    fn past_a_corrupt_line_a_transcript_says_claude_and_its_absence_says_nothing() {
        let f = fixture(&[]);
        attach(&f, &["claudes"]);
        std::fs::write(&f.history, "{ not json\n").unwrap();
        assert_eq!(ask(&f, "claudes"), recorded("claude"));
        assert_eq!(ask(&f, "gone"), RecordedProvider::Unreadable);
    }

    #[test]
    fn past_a_degraded_registry_a_transcript_says_claude() {
        let f = degraded_fixture();
        attach(&f, &["claudes"]);
        assert_eq!(ask(&f, "claudes"), recorded("claude"));
        assert_eq!(ask(&f, "gone"), RecordedProvider::Unreadable);
    }

    /// A stray transcript never outranks a record, and an id the records
    /// settle, "no record" included, costs no disk probe.
    #[test]
    fn a_transcript_is_asked_for_only_when_the_records_could_not_be_read() {
        let f = fixture(&[("held", "codex")]);
        let asked = attach(&f, &["held", "past", "absent"]);
        std::fs::write(&f.history, snapshot(1, &[("past", Some("codex"))])).unwrap();
        assert_eq!(ask(&f, "held"), recorded("codex"));
        assert_eq!(ask(&f, "past"), recorded("codex"));
        assert_eq!(ask(&f, "absent"), RecordedProvider::NoRecord);
        assert_eq!(*asked.lock().unwrap(), Vec::<String>::new());

        // Still so beside a line that does not parse.
        let history = format!("{{ not json\n{}", snapshot(1, &[("past", Some("codex"))]));
        std::fs::write(&f.history, history).unwrap();
        assert_eq!(ask(&f, "past"), recorded("codex"));
        assert_eq!(*asked.lock().unwrap(), Vec::<String>::new());
    }

    /// A row from a build that recorded no provider predates every CLI but
    /// Claude Code, and loads as such.
    #[test]
    fn a_registry_row_without_a_provider_is_claude() {
        let dir = tempdir().unwrap();
        let registry = dir.path().join("terminal-sessions.json");
        let map = serde_json::json!({ "old": registry_row("old", None) });
        std::fs::write(&registry, map.to_string()).unwrap();
        let f = Fixture {
            store: SessionLifecycleStore::open(&registry).unwrap(),
            history: dir.path().join("session-snapshots.jsonl"),
            dir,
        };
        assert!(f.dir.path().exists());
        assert_eq!(ask(&f, "old"), recorded("claude"));
    }

    #[test]
    fn the_wire_shape_is_a_state_tag() {
        assert_eq!(
            serde_json::to_value(recorded("codex")).unwrap(),
            serde_json::json!({ "state": "recorded", "provider": "codex" })
        );
        assert_eq!(
            serde_json::to_value(RecordedProvider::NoRecord).unwrap(),
            serde_json::json!({ "state": "no_record" })
        );
        assert_eq!(
            serde_json::to_value(RecordedProvider::Unreadable).unwrap(),
            serde_json::json!({ "state": "unreadable" })
        );
    }
}
