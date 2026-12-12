//! Claude Code's files: the per-process registry record, the transcript and
//! the Stop-hook capture. Reads only.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::paste::conjuncts::{RegistryRow, StopCapture};

/// The config dir a `claude` process runs with: its own `CLAUDE_CONFIG_DIR`,
/// else `$HOME/.claude`. `None` when neither is known.
pub fn config_dir(env_config_dir: Option<String>, home: Option<&str>) -> Option<PathBuf> {
    match env_config_dir.filter(|d| !d.is_empty()) {
        Some(d) => Some(PathBuf::from(d)),
        None => home
            .filter(|h| !h.is_empty())
            .map(|h| Path::new(h).join(".claude")),
    }
}

/// `<config>/sessions/<pid>.json`, joined to the process by its `procStart`
/// (the roster's join): a record whose `procStart` is not this process's start
/// ticks belongs to a dead process whose pid was reused and is stale. A record
/// with no `procStart` cannot be checked and is kept (an older Claude Code).
#[derive(Debug, Clone, PartialEq)]
pub struct Registry {
    pub row: RegistryRow,
    pub session_id: Option<String>,
    pub version: Option<String>,
}

pub fn read_registry(config: &Path, pid: u32, start_ticks: Option<u64>) -> Option<Registry> {
    let raw = fs::read(config.join("sessions").join(format!("{pid}.json"))).ok()?;
    let rec: Value = serde_json::from_slice(&raw).ok()?;
    let s = |k: &str| rec.get(k).and_then(Value::as_str).map(str::to_string);
    let stale = match rec.get("procStart") {
        None | Some(Value::Null) => false,
        Some(Value::String(p)) => Some(p.as_str()) != start_ticks.map(|t| t.to_string()).as_deref(),
        Some(Value::Number(n)) => Some(n.to_string()) != start_ticks.map(|t| t.to_string()),
        Some(_) => true,
    };
    Some(Registry {
        row: RegistryRow {
            record_stale: stale,
            status: if stale { None } else { s("status") },
            waiting_for: if stale { None } else { s("waitingFor") },
        },
        session_id: if stale { None } else { s("sessionId") },
        version: if stale { None } else { s("version") },
    })
}

/// `<config>/projects/*/<session>.jsonl`, the newest by mtime. The session id
/// goes into a path: only a plain id is accepted.
pub fn transcript_of(config: &Path, session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let name = format!("{session_id}.jsonl");
    fs::read_dir(config.join("projects"))
        .ok()?
        .filter_map(|e| {
            let p = e.ok()?.path().join(&name);
            let m = fs::metadata(&p).ok()?.modified().ok()?;
            Some((m, p))
        })
        .max_by_key(|(m, _)| *m)
        .map(|(_, p)| p)
}

/// The last readable line of `<dir>/<session>.jsonl`, the Stop-capture hook's
/// output: `{"captured_at_ms": ..., "payload": {...}}`.
pub fn last_stop(dir: &Path, session_id: &str) -> Option<StopCapture> {
    if session_id.is_empty()
        || !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let text = String::from_utf8_lossy(&fs::read(dir.join(format!("{session_id}.jsonl"))).ok()?)
        .into_owned();
    let mut last = None;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        // A line that does not parse is not skipped: falling back to an
        // older capture could report an old empty `background_tasks` over a
        // newer, half-written Stop. UNKNOWN until the next whole line.
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            last = None;
            continue;
        };
        let at = v.get("captured_at_ms").and_then(Value::as_i64);
        if let (Some(captured_at_ms), Some(payload)) = (at, v.get("payload")) {
            last = Some(StopCapture {
                captured_at_ms,
                payload: payload.clone(),
            });
        }
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::proc::fake::tmp;

    #[test]
    fn registry_joins_by_proc_start() {
        let cfg = tmp("reg");
        fs::create_dir_all(cfg.join("sessions")).expect("d");
        fs::write(
            cfg.join("sessions/7.json"),
            r#"{"sessionId":"abc","status":"idle","procStart":"123","version":"2.1.332"}"#,
        )
        .expect("w");
        let ok = read_registry(&cfg, 7, Some(123)).expect("read");
        assert!(!ok.row.record_stale);
        assert_eq!(ok.row.status.as_deref(), Some("idle"));
        assert_eq!(ok.version.as_deref(), Some("2.1.332"));
        // a reused pid: the record is stale and says nothing
        let stale = read_registry(&cfg, 7, Some(124)).expect("read");
        assert!(stale.row.record_stale);
        assert_eq!((stale.row.status, stale.session_id), (None, None));
        // an unknown start time cannot confirm a record that carries one
        assert!(read_registry(&cfg, 7, None).expect("read").row.record_stale);
        // no record at all
        assert!(read_registry(&cfg, 8, Some(1)).is_none());
    }

    #[test]
    fn ids_cannot_change_a_path() {
        let d = tmp("ids");
        // A real target one level up: only the id validation stands between
        // the id and it.
        fs::create_dir_all(d.join("sub")).expect("d");
        fs::write(
            d.join("secret.jsonl"),
            "{\"captured_at_ms\":1,\"payload\":{}}\n",
        )
        .expect("w");
        assert!(last_stop(&d.join("sub"), "../secret").is_none());
        fs::create_dir_all(d.join("projects/p")).expect("d");
        fs::write(d.join("projects/p/ok.jsonl"), "x").expect("w");
        assert!(transcript_of(&d, "ok").is_some());
        assert!(transcript_of(&d, "../projects/p/ok").is_none());
    }

    #[test]
    fn a_torn_last_line_is_unknown_not_an_older_capture() {
        let d = tmp("torn");
        let whole = "{\"captured_at_ms\":1,\"payload\":{\"hook_event_name\":\"Stop\",\"background_tasks\":[]}}";
        fs::write(
            d.join("s2.jsonl"),
            format!("{whole}\n{{\"captured_at_ms\":2,\"payl"),
        )
        .expect("w");
        assert!(last_stop(&d, "s2").is_none());
    }

    #[test]
    fn last_stop_takes_the_last_readable_line() {
        let d = tmp("stop");
        fs::write(
            d.join("s1.jsonl"),
            "{\"captured_at_ms\":1,\"payload\":{\"hook_event_name\":\"Stop\"}}\nnot json\n{\"captured_at_ms\":2,\"payload\":{\"hook_event_name\":\"StopFailure\"}}\n",
        )
        .expect("w");
        let s = last_stop(&d, "s1").expect("some");
        assert_eq!(s.captured_at_ms, 2);
        assert!(last_stop(&d, "missing").is_none());
    }

    #[test]
    fn config_dir_prefers_the_process_env() {
        assert_eq!(
            config_dir(Some("/c".into()), Some("/h")),
            Some(PathBuf::from("/c"))
        );
        assert_eq!(
            config_dir(None, Some("/h")),
            Some(PathBuf::from("/h/.claude"))
        );
        assert_eq!(config_dir(Some(String::new()), None), None);
    }
}
