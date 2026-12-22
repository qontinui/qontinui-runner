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

/// Cap on any one file read here: a registry record, a Stop capture. A file
/// over it reads as absent (UNKNOWN), never truncated.
const MAX_READ_BYTES: u64 = 8 * 1024 * 1024;

/// Why [`open_regular`] gave no handle.
#[derive(Debug)]
pub enum OpenRefused {
    /// The open itself failed (absent, permission, ...).
    Io(std::io::Error),
    /// The path is a symlink, a reparse point, a FIFO, a directory or anything
    /// else that is not a regular file, or it was swapped between the open and
    /// the comparison.
    Unsafe(&'static str),
}

impl std::fmt::Display for OpenRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpenRefused::Io(e) => write!(f, "{e}"),
            OpenRefused::Unsafe(why) => f.write_str(why),
        }
    }
}

/// Open `path` with `opts` and prove the handle is the regular file the path
/// names. The one hardened open of this crate: [`read_regular`], the journal
/// and the per-pane lock all go through it.
///
/// On unix the file is OPENED FIRST, with `O_NOFOLLOW | O_NONBLOCK`, and only
/// the open handle is judged (`fstat`), then its device and inode are compared
/// with what the path names now (TOCTOU): a check on the name before the open
/// cannot stop a FIFO swapped in after the check from blocking the open for
/// ever, while a non-blocking open of a FIFO returns at once and its handle is
/// then refused as not a regular file. A symlink fails the open (`ELOOP`).
///
/// Elsewhere no FIFO can block an open, and a symlink or reparse point is
/// refused BY NAME before the open (the window that remains is an open of a
/// swapped regular file, which the handle's own `is_file` still bounds).
pub fn open_regular(path: &Path, opts: &mut fs::OpenOptions) -> Result<fs::File, OpenRefused> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    refuse_link_by_name(path)?;
    let f = match opts.open(path) {
        Ok(f) => f,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(OpenRefused::Unsafe("the path is a symlink"))
        }
        Err(e) => return Err(OpenRefused::Io(e)),
    };
    let handle = f.metadata().map_err(OpenRefused::Io)?;
    if !handle.is_file() {
        return Err(OpenRefused::Unsafe(
            "the opened handle is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let named = fs::symlink_metadata(path).map_err(OpenRefused::Io)?;
        if !named.file_type().is_file()
            || (named.dev(), named.ino()) != (handle.dev(), handle.ino())
        {
            return Err(OpenRefused::Unsafe(
                "the path no longer names the opened file",
            ));
        }
    }
    Ok(f)
}

/// A path that exists and is a symlink, a reparse point (Windows junctions
/// and mount points included) or not a regular file is refused by name. An
/// absent path passes: the open creates it or fails on its own.
#[cfg(not(unix))]
fn refuse_link_by_name(path: &Path) -> Result<(), OpenRefused> {
    let m = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(OpenRefused::Io(e)),
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(OpenRefused::Unsafe("the path is a reparse point"));
        }
    }
    if !m.file_type().is_file() {
        return Err(OpenRefused::Unsafe(
            "the path is a symlink or not a regular file",
        ));
    }
    Ok(())
}

/// Read a regular file the path still names once opened ([`open_regular`]).
/// A symlink, a directory or a FIFO, or a path swapped between the open and
/// the comparison, reads as `None`: these files live in user-writable
/// directories, and a planted link must not turn a read into a read of
/// something else, or into a block on a FIFO.
pub fn read_regular(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let f = open_regular(path, fs::OpenOptions::new().read(true)).ok()?;
    if f.metadata().ok()?.len() > MAX_READ_BYTES {
        return None;
    }
    let mut buf = Vec::new();
    f.take(MAX_READ_BYTES + 1).read_to_end(&mut buf).ok()?;
    (u64::try_from(buf.len()).ok()? <= MAX_READ_BYTES).then_some(buf)
}

pub fn read_registry(config: &Path, pid: u32, start_ticks: Option<u64>) -> Option<Registry> {
    let raw = read_regular(&config.join("sessions").join(format!("{pid}.json")))?;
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
    let text = String::from_utf8_lossy(&read_regular(&dir.join(format!("{session_id}.jsonl")))?)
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

    #[cfg(unix)]
    #[test]
    fn a_planted_link_or_fifo_reads_as_absent_never_as_its_target() {
        use std::os::unix::fs::symlink;
        let d = tmp("regular");
        fs::write(d.join("real.json"), "{}").expect("w");
        assert_eq!(read_regular(&d.join("real.json")), Some(b"{}".to_vec()));
        symlink(d.join("real.json"), d.join("link.json")).expect("link");
        assert_eq!(
            read_regular(&d.join("link.json")),
            None,
            "a symlink is refused"
        );
        assert_eq!(read_regular(&d), None, "a directory is refused");
        assert_eq!(read_regular(&d.join("absent.json")), None);
        // a session capture planted as a link to a secret is not read
        fs::write(d.join("secret"), "{\"captured_at_ms\":1,\"payload\":{}}").expect("w");
        symlink(d.join("secret"), d.join("s9.jsonl")).expect("link");
        assert!(last_stop(&d, "s9").is_none());
    }

    /// The open itself must not block on a FIFO: no name check stands before
    /// it, so a FIFO swapped in after any such check would otherwise hang
    /// the read for ever. Run on a thread so a regression fails, not hangs.
    #[cfg(unix)]
    #[test]
    fn opening_a_fifo_returns_at_once_and_reads_as_absent() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let d = tmp("fifo");
        let fifo = d.join("1234.json");
        let c = CString::new(fifo.as_os_str().as_bytes()).expect("cstr");
        // SAFETY: a valid NUL-terminated path; mkfifo touches nothing else.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo");
        let (tx, rx) = std::sync::mpsc::channel();
        let p = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_regular(&p));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("read_regular blocked on a FIFO (the open must be O_NONBLOCK)");
        assert_eq!(got, None, "a FIFO is not a regular file");
        assert!(read_registry(&d, 1234, Some(1)).is_none());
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
