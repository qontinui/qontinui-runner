//! What a `--resume` must re-apply, read off the transcript it will load.
//!
//! `claude --resume <id>` restores the conversation, not the model or the
//! reasoning effort the session ran at: both fall back to the account's
//! defaults. Every resume into a terminal pane therefore reads both here, once,
//! and renders `--model` / `--effort` from the answer (plan
//! `2026-10-26-layout-boot-restore-resumes-a-claude-session-without-its-effort-level`).
//! The chat lane's headless resume (`claude_session/runner.rs`) is not a pane
//! and does not read them.
//!
//! [`effort_for_resume`] is the only home of the effort rule, and
//! [`resume_facts_in`] the runner's only `/effort` parser. The fleet's reader
//! of the same facts is `profile_from_lines` in
//! `qontinui-claude-config/scripts/resume-unfinished-select.py`; the two match
//! the same record shapes and templates.

use std::path::{Path, PathBuf};

use once_cell::sync::Lazy;
use regex::Regex;

use crate::agent_runtime::launch_frame::{canonical, EFFORT_LEVELS};

/// The effort a transcript says its session last ran at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum TranscriptEffort {
    /// No assistant entry carries an effort and no `/effort` record exists.
    #[default]
    NoRecord,
    /// One of [`EFFORT_LEVELS`].
    Level(&'static str),
    /// The latest assistant entry names something else, such as a level a newer
    /// CLI adds. UNKNOWN: never replaced by an older level.
    Unrecognised(String),
}

impl TranscriptEffort {
    fn from_raw(raw: &str) -> Self {
        match canonical(raw, &EFFORT_LEVELS) {
            Some(level) => Self::Level(level),
            None => Self::Unrecognised(raw.to_string()),
        }
    }

    pub(crate) fn level(&self) -> Option<&'static str> {
        match self {
            Self::Level(level) => Some(level),
            Self::NoRecord | Self::Unrecognised(_) => None,
        }
    }
}

/// What a resume re-applies. The default is "nothing known", which renders no
/// flag at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResumeFacts {
    /// The model of the last real assistant entry. `None` omits `--model`, and
    /// the CLI default applies.
    pub model: Option<String>,
    /// A `/model` switch follows that entry. It saved its choice as the
    /// account's default, so `model` is stale and the default is the switched
    /// one. The record names a display name, never an id `--model` takes.
    ///
    /// Only the typed resume acts on this. `spawn_resumed_pane` renders `model`
    /// regardless: it also serves a migration to another account and a resume on
    /// another machine, whose defaults the switch did not touch.
    pub model_since_saved_as_default: bool,
    pub effort: TranscriptEffort,
}

/// The level a resume renders as `--effort`, or `None` for no flag.
///
/// A canonical level the caller passed wins; otherwise the level the
/// transcript last recorded. A passed value outside [`EFFORT_LEVELS`] is
/// dropped, and an unrecognised or absent reading renders nothing.
pub(crate) fn effort_for_resume(
    passed: Option<&str>,
    reading: &TranscriptEffort,
) -> Option<String> {
    passed
        .and_then(|p| canonical(p, &EFFORT_LEVELS))
        .or_else(|| reading.level())
        .map(str::to_string)
}

/// The tag Claude Code wraps a slash command's output in.
const LOCAL_STDOUT: &str = "<local-command-stdout>";

/// The `/effort` messages that name the level now in force, copied from the
/// fleet reader's `EFFORT_NAMED_RE`: `Set effort level to max (this session
/// only): …`, `Ultracode off. Effort stays medium.`, `Effort 'max' exceeds the
/// cap for <model> …; set to 'xhigh' instead.`
static EFFORT_NAMED: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"(?:Set effort level to|Effort level set to|Effort stays|; set to) '?({})\b",
        EFFORT_LEVELS.join("|")
    ))
    .expect("static pattern")
});

/// How a `/model` switch reports itself: ``Set model to `Opus 5.6` and saved as
/// your default for new sessions``.
const MODEL_SWITCHED: &str = "Set model to ";
const MODEL_SAVED: &str = " and saved as your default";

/// A record naming this variable says the variable, not the level the message
/// names, is what the session runs at.
const EFFORT_ENV_OVERRIDE: &str = "CLAUDE_CODE_EFFORT_LEVEL=";

/// Read [`ResumeFacts`] off a transcript's text, in one pass from the end.
///
/// - `model`: the last assistant entry whose `message.model` starts with
///   `claude-`, which skips `<synthetic>` error turns.
/// - `effort`: whichever comes LATER by position of (a) the `effort` field of
///   such an entry, unless it is a sidechain's or absent, and (b) a `/effort`
///   command's output that names a level. One that names none (`auto`) is no
///   source.
pub(crate) fn resume_facts_in(text: &str) -> ResumeFacts {
    let mut model: Option<String> = None;
    let mut model_since_saved_as_default = false;
    let mut effort: Option<TranscriptEffort> = None;
    for line in text.lines().rev() {
        if model.is_some() && effort.is_some() {
            break;
        }
        // Cheap pre-filter before parsing multi-KB JSONL lines.
        let maybe_assistant = line.contains("\"assistant\"")
            && line.contains("\"model\"")
            && (model.is_none() || line.contains("\"effort\""));
        let maybe_record = line.contains(LOCAL_STDOUT);
        if !maybe_assistant && !maybe_record {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let sidechain = v.get("isSidechain").and_then(|s| s.as_bool()) == Some(true);
        if v.get("type").and_then(|t| t.as_str()) == Some("assistant") {
            let Some(m) = v
                .pointer("/message/model")
                .and_then(|m| m.as_str())
                .filter(|m| m.starts_with("claude-"))
            else {
                continue;
            };
            if model.is_none() {
                model = Some(m.to_string());
            }
            if effort.is_none() && !sidechain {
                effort = match v.get("effort") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(raw)) => Some(TranscriptEffort::from_raw(raw)),
                    Some(other) => Some(TranscriptEffort::Unrecognised(other.to_string())),
                };
            }
        } else if let Some(output) = command_output(&v).filter(|_| !sidechain) {
            if effort.is_none() {
                effort = named_effort(output);
            }
            if model.is_none() && output.contains(MODEL_SWITCHED) && output.contains(MODEL_SAVED) {
                model_since_saved_as_default = true;
            }
        }
    }
    ResumeFacts {
        model,
        model_since_saved_as_default,
        effort: effort.unwrap_or_default(),
    }
}

/// A slash command's output, or `None` when `v` is not such a record. It is a `type:"user"` line's `message.content` from
/// an interactive CLI, and a `type:"system"` `subtype:"local_command"` line's
/// `content` in print mode. It must START with the tag: a prompt that quotes
/// the output is not the command's.
fn command_output(v: &serde_json::Value) -> Option<&str> {
    let field = |name: &str| v.get(name).and_then(|f| f.as_str());
    let body = match (field("type")?, field("subtype")) {
        ("user", _) => v.pointer("/message/content")?.as_str()?,
        ("system", Some("local_command")) => field("content")?,
        _ => return None,
    };
    body.trim_start().strip_prefix(LOCAL_STDOUT)
}

/// The level a `/effort` command's output names, or `None` for any other
/// output.
fn named_effort(output: &str) -> Option<TranscriptEffort> {
    if output.contains(EFFORT_ENV_OVERRIDE) {
        return None;
    }
    let level = EFFORT_NAMED.captures(output)?.get(1)?.as_str();
    canonical(level, &EFFORT_LEVELS).map(TranscriptEffort::Level)
}

/// [`resume_facts_in`] over the file at `path`. A missing or unreadable file
/// knows nothing.
pub(crate) fn resume_facts(path: &Path) -> ResumeFacts {
    std::fs::read_to_string(path)
        .map(|text| resume_facts_in(&text))
        .unwrap_or_default()
}

/// The transcript `claude --resume <session_id>` will load: the copy the config
/// dir itself holds when it is known and holds one, else the one by-id
/// resolver's. That resolver sweeps every account, so it must not answer while
/// the account being resumed has a copy of its own.
///
/// With no config dir the account is the shell's ambient one, which nothing
/// here can name, so the resolver's newest copy answers.
fn resume_transcript(
    config_dir: Option<&Path>,
    working_dir: Option<&str>,
    session_id: &str,
) -> Option<PathBuf> {
    config_dir
        .map(|dir| {
            super::transcript::session_transcript_in(
                dir,
                working_dir.unwrap_or_default(),
                session_id,
            )
        })
        .filter(|path| path.is_file())
        .or_else(|| super::transcript::find_transcript_by_session_id(config_dir, session_id))
}

/// The facts for resuming `session_id`. A blank dir is an unknown one.
fn session_resume_facts(
    config_dir: Option<&str>,
    working_dir: Option<&str>,
    session_id: &str,
) -> ResumeFacts {
    let known = |dir: Option<&'_ str>| {
        dir.map(str::trim)
            .filter(|d| !d.is_empty())
            .map(String::from)
    };
    let config_dir = known(config_dir).map(PathBuf::from);
    resume_transcript(
        config_dir.as_deref(),
        known(working_dir).as_deref(),
        session_id,
    )
    .map(|path| resume_facts(&path))
    .unwrap_or_default()
}

/// The facts for resuming `session_id`, read off the async worker: finding the
/// transcript can sweep every account dir, and reading it is a blocking read of
/// a file that runs to tens of megabytes. Only the read goes to the blocking
/// pool, never the PTY spawn: a read orphaned by a cancelled caller creates
/// nothing, while a spawn orphaned the same way would create a pane the
/// respawn's close hold never learns about. A join failure knows nothing,
/// exactly as an unreadable transcript does.
pub(crate) async fn sniff_resume_facts(
    config_dir: Option<&str>,
    working_dir: Option<&str>,
    session_id: &str,
) -> ResumeFacts {
    let config_dir = config_dir.map(str::to_string);
    let working_dir = working_dir.map(str::to_string);
    let session_id = session_id.to_string();
    tokio::task::spawn_blocking(move || {
        session_resume_facts(config_dir.as_deref(), working_dir.as_deref(), &session_id)
    })
    .await
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SID: &str = "3f5e9ecb-2dd7-42d7-92bc-6d36c1883089";
    /// `/effort` stdout copied from real transcripts (2.1.310 and 2.1.311), the
    /// fixtures of the fleet reader's own test.
    const SET_MAX: &str = "Set effort level to max (this session only): Maximum capability with \
                           deepest reasoning. Use sparingly for the hardest tasks.";
    const STAYS_MEDIUM: &str = "Ultracode off. Effort stays medium.";

    fn text(lines: &[serde_json::Value]) -> String {
        lines.iter().map(|l| format!("{l}\n")).collect()
    }
    fn assistant(effort: &str) -> serde_json::Value {
        json!({"type": "assistant", "effort": effort, "perTurnEffort": null,
               "message": {"model": "claude-opus-5-5", "content": []}})
    }
    fn out(s: &str) -> String {
        format!("<local-command-stdout>{s}</local-command-stdout>")
    }
    fn user_record(s: &str) -> serde_json::Value {
        json!({"type": "user", "message": {"role": "user", "content": out(s)}})
    }
    fn system_record(s: &str) -> serde_json::Value {
        json!({"type": "system", "subtype": "local_command", "content": out(s)})
    }
    fn effort_of(lines: &[serde_json::Value]) -> TranscriptEffort {
        resume_facts_in(&text(lines)).effort
    }
    use TranscriptEffort::{Level, NoRecord, Unrecognised};

    #[test]
    fn the_last_assistant_entry_names_the_effort() {
        assert_eq!(effort_of(&[]), NoRecord);
        assert_eq!(
            effort_of(&[json!({"type": "user", "message": {"content": "hi"}})]),
            NoRecord
        );
        assert_eq!(effort_of(&[assistant("max")]), Level("max"));
        assert_eq!(
            effort_of(&[assistant("low"), assistant("max")]),
            Level("max"),
            "last wins"
        );
    }

    #[test]
    fn the_later_of_entry_and_record_wins() {
        assert_eq!(
            effort_of(&[
                assistant("max"),
                user_record("Set effort level to low (saved as your default for new sessions)")
            ]),
            Level("low")
        );
        assert_eq!(
            effort_of(&[user_record(SET_MAX), assistant("high")]),
            Level("high")
        );
    }

    #[test]
    fn entries_that_are_not_the_sessions_own_turn_are_skipped() {
        let mut side = assistant("low");
        side["isSidechain"] = json!(true);
        assert_eq!(effort_of(&[assistant("max"), side]), Level("max"));

        let limit = json!({"type": "assistant", "message":
            {"model": "<synthetic>", "content": [{"type": "text", "text": "limit"}]}});
        assert_eq!(
            effort_of(&[assistant("max"), limit]),
            Level("max"),
            "a usage-limit tail carries no effort"
        );
        // Even one that did carry an effort is not a real turn.
        let synthetic = json!({"type": "assistant", "effort": "low",
            "message": {"model": "<synthetic>", "content": []}});
        assert_eq!(effort_of(&[assistant("max"), synthetic]), Level("max"));

        let bare = json!({"type": "assistant", "message": {"model": "claude-opus-5-5"}});
        let mut null = assistant("low");
        null["effort"] = serde_json::Value::Null;
        assert_eq!(effort_of(&[assistant("max"), bare, null]), Level("max"));
    }

    #[test]
    fn an_unrecognised_later_value_is_unknown_never_the_older_level() {
        for raw in ["MAX", "ultracode", " max", ""] {
            assert_eq!(
                effort_of(&[assistant("high"), assistant(raw)]),
                Unrecognised(raw.to_string())
            );
        }
        let mut number = assistant("x");
        number["effort"] = json!(3);
        assert_eq!(
            effort_of(&[assistant("high"), number]),
            Unrecognised("3".to_string())
        );
    }

    #[test]
    fn every_effort_message_template_is_read_in_both_record_shapes() {
        for (message, level) in [
            (SET_MAX, "max"),
            (
                "Set effort level to xhigh (saved as your default for new sessions)",
                "xhigh",
            ),
            ("Effort level set to low", "low"),
            (STAYS_MEDIUM, "medium"),
            (
                "Effort 'max' exceeds the cap for claude-opus-5-5 set by your settings or \
                 organization; set to 'xhigh' instead.",
                "xhigh",
            ),
        ] {
            let before = assistant("high");
            assert_eq!(
                effort_of(&[before.clone(), user_record(message)]),
                Level(level),
                "interactive shape: {message}"
            );
            assert_eq!(
                effort_of(&[before, system_record(message)]),
                Level(level),
                "print-mode shape: {message}"
            );
        }
    }

    #[test]
    fn text_that_only_quotes_the_command_is_no_record() {
        let mut quoted = assistant("high");
        quoted["message"]["content"] = json!([{"type": "text", "text": out(SET_MAX)}]);
        assert_eq!(effort_of(&[quoted]), Level("high"));
        let prompt = json!({"type": "user", "message":
            {"content": format!("it printed {}", out(SET_MAX))}});
        assert_eq!(effort_of(&[assistant("high"), prompt]), Level("high"));
        let other = json!({"type": "system", "subtype": "informational", "content": out(SET_MAX)});
        assert_eq!(effort_of(&[assistant("high"), other]), Level("high"));
        assert_eq!(
            effort_of(&[
                assistant("max"),
                system_record("Theme set to high contrast")
            ]),
            Level("max"),
            "another command's output"
        );
        for no_level in [
            "Theme is not set; set to dark instead",
            "Effort level set to auto",
            "Effort level set to MAX",
            "Effort level set to maximum",
        ] {
            assert_eq!(
                effort_of(&[assistant("high"), system_record(no_level)]),
                Level("high"),
                "names no level: {no_level}"
            );
        }
        let mut side = user_record(SET_MAX);
        side["isSidechain"] = json!(true);
        assert_eq!(effort_of(&[assistant("high"), side]), Level("high"));
    }

    #[test]
    fn a_record_overridden_by_the_environment_is_skipped() {
        assert_eq!(
            effort_of(&[
                assistant("high"),
                system_record(
                    "Effort level set to max, but CLAUDE_CODE_EFFORT_LEVEL=high still controls \
                     this session"
                )
            ]),
            Level("high")
        );
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let t = format!(
            "{}{{\"type\":\"assistant\",\"effort\":\"low\",\"message\":{{\"model\":\"claude-",
            text(&[assistant("max")])
        );
        assert_eq!(resume_facts_in(&t).effort, Level("max"), "a torn last line");
    }

    #[test]
    fn the_model_is_found_past_a_later_effort_record_and_the_other_way_round() {
        let facts = resume_facts_in(&text(&[assistant("high"), user_record(SET_MAX)]));
        assert_eq!(facts.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(facts.effort, Level("max"));

        // An older CLI's entry names a model and no effort.
        let bare = json!({"type": "assistant", "message": {"model": "claude-fable-5"}});
        let facts = resume_facts_in(&text(&[assistant("high"), bare]));
        assert_eq!(facts.model.as_deref(), Some("claude-fable-5"));
        assert_eq!(facts.effort, Level("high"));
    }

    /// `/model` saves its choice as the account default, so a switch no turn has
    /// followed yet makes the last entry's model stale. One a turn followed does
    /// not: that turn's entry names the switched model.
    #[test]
    fn a_model_switch_after_the_last_turn_is_reported() {
        let switch =
            || user_record("Set model to `Opus 5.6` and saved as your default for new sessions");
        let stale = |entries: &[serde_json::Value]| {
            resume_facts_in(&text(entries)).model_since_saved_as_default
        };
        assert!(stale(&[assistant("high"), switch()]));
        assert!(!stale(&[assistant("high"), switch(), assistant("high")]));
        assert!(!stale(&[assistant("high"), user_record(SET_MAX)]));
        let unsaved = user_record(
            "Set model to `Opus 5.6` but couldn't confirm it was saved as your default",
        );
        assert!(!stale(&[assistant("high"), unsaved]));
        let mut quoted = switch();
        quoted["message"]["content"] = json!(
            "why did <local-command-stdout>Set model to `Opus 5.6` and saved as your default?"
        );
        assert!(!stale(&[assistant("high"), quoted]));
    }

    #[test]
    fn transcript_last_model_prefers_latest_real_model() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("t.jsonl");
        std::fs::write(
            &path,
            concat!(
                "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n",
                "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-opus-4-8\",\"content\":[]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-fable-5\",\"content\":[]}}\n",
                "{\"type\":\"assistant\",\"message\":{\"model\":\"<synthetic>\",\"content\":[]}}\n",
                "{\"type\":\"user\",\"message\":{\"content\":\"quoted \\\"assistant\\\" \\\"model\\\" text\"}}\n",
            ),
        )
        .unwrap();
        assert_eq!(
            resume_facts(&path).model.as_deref(),
            Some("claude-fable-5"),
            "synthetic error turns and quoting user turns must be skipped"
        );
    }

    #[test]
    fn a_missing_transcript_knows_nothing() {
        assert_eq!(
            resume_facts(Path::new("Z:/nope/never.jsonl")),
            ResumeFacts::default()
        );
    }

    #[test]
    fn the_effort_rule() {
        let rule = |passed, reading| effort_for_resume(passed, &reading);
        assert_eq!(rule(Some("low"), Level("max")).as_deref(), Some("low"));
        assert_eq!(rule(Some("low"), NoRecord).as_deref(), Some("low"));
        assert_eq!(rule(None, Level("max")).as_deref(), Some("max"));
        assert_eq!(rule(None, NoRecord), None);
        assert_eq!(rule(None, Unrecognised("auto".into())), None);
        for bad in ["auto", "MAX", "", "--dangerously-skip-permissions"] {
            assert_eq!(rule(Some(bad), NoRecord), None, "{bad:?}");
            assert_eq!(
                rule(Some(bad), Level("high")).as_deref(),
                Some("high"),
                "{bad:?} is dropped, and the transcript answers"
            );
        }
    }

    fn write_transcript(config_dir: &Path, cwd: &str, effort: &str) {
        let path = crate::terminal::transcript::session_transcript_path(config_dir, cwd, SID);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text(&[assistant(effort)])).unwrap();
    }

    /// The exact path is the file `--resume` loads; without it the same
    /// account's own copy answers.
    #[test]
    fn the_transcript_is_the_accounts_own_copy() {
        let _amb = crate::test_env::isolated_ambient();
        let account = tempfile::tempdir().unwrap();
        let known = account.path().to_str();
        let level = |working_dir: Option<&str>, config_dir: Option<&str>| {
            session_resume_facts(config_dir, working_dir, SID).effort
        };
        assert_eq!(level(Some("/work/a"), known), NoRecord);

        write_transcript(account.path(), "/work/a", "max");
        write_transcript(account.path(), "/work/b", "low");
        assert_eq!(level(Some("/work/a"), known), Level("max"));
        assert_eq!(level(Some("/work/b"), known), Level("low"));

        // One copy, under another project dir of the same account.
        let moved = tempfile::tempdir().unwrap();
        write_transcript(moved.path(), "/work/a", "xhigh");
        for cwd in [Some("/elsewhere"), Some("  "), None] {
            assert_eq!(level(cwd, moved.path().to_str()), Level("xhigh"), "{cwd:?}");
        }
    }

    /// Another account's copy answers only when the resuming account holds
    /// none, or no account is known.
    #[test]
    fn another_accounts_copy_answers_only_without_an_own_one() {
        let amb = crate::test_env::isolated_ambient();
        // The ambient default account of the fixture's home.
        let ambient = amb.dir().join(".claude");
        write_transcript(&ambient, "/work/a", "low");
        let own = tempfile::tempdir().unwrap();
        let level = |config_dir| session_resume_facts(config_dir, Some("/work/a"), SID).effort;
        assert_eq!(level(None), Level("low"));
        assert_eq!(level(own.path().to_str()), Level("low"));
        write_transcript(own.path(), "/work/other", "max");
        assert_eq!(level(own.path().to_str()), Level("max"));
    }
}
