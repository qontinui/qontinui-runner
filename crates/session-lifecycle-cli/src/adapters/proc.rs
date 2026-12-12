//! The Linux `/proc` adapter: process-table reads for the pane and
//! `own-tasks` paths. Linux only: on any other OS [`Proc::linux`] reads an
//! absent `/proc` and every answer is UNKNOWN.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use session_lifecycle::{Argv, Platform, ProcRow, ProcTable};

use crate::build_id::{Hosting, Launch};

/// `USER_HZ`: `/proc/<pid>/stat` field 22 counts in these ticks. 100 on every
/// Linux the fleet runs; it only converts a start time to milliseconds for the
/// queued-notice conjunct, whose tolerance is far wider than a tick's error.
const CLK_TCK: u64 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stat {
    pub comm: String,
    pub ppid: u32,
    /// Field 22: start time in clock ticks since boot.
    pub start_ticks: u64,
}

/// Parse `/proc/<pid>/stat`. `comm` is parenthesised and may itself contain
/// spaces and parentheses, so the fields after it start at the LAST `)`.
pub fn parse_stat(raw: &str) -> Option<Stat> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    if close < open {
        return None;
    }
    let comm = raw.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = raw.get(close + 1..)?.split_whitespace().collect();
    // rest[0] = state (field 3), rest[1] = ppid (4), rest[19] = starttime (22)
    Some(Stat {
        comm,
        ppid: rest.get(1)?.parse().ok()?,
        start_ticks: rest.get(19)?.parse().ok()?,
    })
}

pub struct Proc {
    root: PathBuf,
}

impl Proc {
    pub fn linux() -> Proc {
        Proc {
            root: PathBuf::from("/proc"),
        }
    }

    pub fn at(root: impl Into<PathBuf>) -> Proc {
        Proc { root: root.into() }
    }

    /// The platform whose process model this adapter reads: always Linux,
    /// whatever host compiled it. The kernel classifier must judge `/proc`
    /// data (NUL-split [`Argv::Elements`], `comm` images) by Linux's measured
    /// chains; judging it as the compile target's (`Platform::current()`)
    /// made a Windows build read every Linux command line as unreadable.
    pub fn platform(&self) -> Platform {
        Platform::Linux
    }

    fn read(&self, pid: u32, name: &str) -> Option<Vec<u8>> {
        fs::read(self.root.join(pid.to_string()).join(name)).ok()
    }

    pub fn stat(&self, pid: u32) -> Option<Stat> {
        parse_stat(&String::from_utf8_lossy(&self.read(pid, "stat")?))
    }

    pub fn comm(&self, pid: u32) -> Option<String> {
        self.stat(pid).map(|s| s.comm)
    }

    /// Every pid listed under the root.
    pub fn pids(&self) -> Vec<u32> {
        let Ok(rd) = fs::read_dir(&self.root) else {
            return Vec::new();
        };
        let mut v: Vec<u32> = rd
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        v.sort_unstable();
        v
    }

    /// A fresh whole-table read. A pid that vanishes mid-read is simply
    /// absent; the kernel classifier re-confirms membership against a second
    /// read.
    pub fn table(&self) -> ProcTable {
        let mut t = ProcTable::new(true);
        for pid in self.pids() {
            if let Some(s) = self.stat(pid) {
                t.insert(
                    pid,
                    ProcRow {
                        ppid: s.ppid,
                        image: Some(s.comm),
                        start: Some(s.start_ticks),
                    },
                );
            }
        }
        t
    }

    /// `/proc/<pid>/cmdline` split on NUL, one element per argument, every
    /// element kept (the form [`Argv::Elements`] requires). A single trailing
    /// NUL terminates the last argument; it is not an empty one.
    pub fn argv(&self, pid: u32) -> Option<Argv> {
        let raw = self.read(pid, "cmdline")?;
        if raw.is_empty() {
            return None;
        }
        let body = raw.strip_suffix(&[0]).unwrap_or(&raw);
        Some(Argv::Elements(
            body.split(|b| *b == 0)
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect(),
        ))
    }

    /// The command lines of `root_pid` and everything under it in `table`.
    pub fn argv_map(&self, table: &ProcTable, root_pid: u32) -> HashMap<u32, Argv> {
        descendants(table, root_pid)
            .into_iter()
            .filter_map(|p| Some((p, self.argv(p)?)))
            .collect()
    }

    /// One variable of `/proc/<pid>/environ`.
    pub fn env_var(&self, pid: u32, name: &str) -> Option<String> {
        let raw = self.read(pid, "environ")?;
        let prefix = format!("{name}=");
        raw.split(|b| *b == 0).find_map(|kv| {
            String::from_utf8_lossy(kv)
                .strip_prefix(&prefix)
                .map(str::to_string)
        })
    }

    /// The process's start as epoch milliseconds (`btime` + start ticks).
    pub fn start_ms(&self, pid: u32) -> Option<i64> {
        let ticks = self.stat(pid)?.start_ticks;
        let stat = fs::read_to_string(self.root.join("stat")).ok()?;
        let btime: u64 = stat
            .lines()
            .find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())?;
        i64::try_from((btime * 1000) + (ticks * 1000 / CLK_TCK)).ok()
    }

    /// The nearest ancestor of `pid` (itself excluded) whose image is
    /// `claude`, walking at most 64 parents.
    pub fn nearest_claude_ancestor(&self, pid: u32) -> Option<u32> {
        let mut cur = self.stat(pid)?.ppid;
        for _ in 0..64 {
            if cur <= 1 {
                return None;
            }
            let s = self.stat(cur)?;
            if s.comm == "claude" {
                return Some(cur);
            }
            cur = s.ppid;
        }
        None
    }

    /// The pane's `claude`: the PTY child itself, or its `claude` descendant.
    /// Exactly one outermost `claude`, or an UNKNOWN reason.
    pub fn pane_claude(&self, root_pid: u32) -> Result<PaneProc, String> {
        let table = self.table();
        if table.row(root_pid).is_none() {
            return Err(format!("unknown:pane_pid_{root_pid}_not_running"));
        }
        let mut found = Vec::new();
        for p in descendants(&table, root_pid) {
            if self.comm(p).as_deref() != Some("claude") {
                continue;
            }
            // Only the outermost: a claude's own children are not the pane's.
            let parent_is_claude = table
                .row(p)
                .and_then(|r| self.comm(r.ppid))
                .is_some_and(|c| c == "claude");
            if !parent_is_claude {
                found.push(p);
            }
        }
        let [claude_pid] = found[..] else {
            return Err(format!(
                "unknown:{}_claude_in_pane(root={root_pid})",
                found.len()
            ));
        };
        let launch = if claude_pid == root_pid {
            Some(Launch::Direct)
        } else if self
            .comm(root_pid)
            .is_some_and(|c| matches!(c.as_str(), "bash" | "sh" | "zsh"))
        {
            Some(Launch::Bash)
        } else {
            None
        };
        Ok(PaneProc {
            root_pid,
            claude_pid,
            launch,
            hosting: self.hosting_of(root_pid),
        })
    }

    /// Where the pane's PTY lives: a `qontinui-pty-holder` parent is a holder
    /// pane, a `qontinui-runner` parent is an in-process one, anything else
    /// is not proven (and matches no allow-list cell). `comm` is truncated to
    /// 15 bytes by the kernel, hence the prefixes.
    pub fn hosting_of(&self, root_pid: u32) -> Option<Hosting> {
        let parent = self.comm(self.stat(root_pid)?.ppid)?;
        if parent.starts_with("qontinui-pty-ho") {
            Some(Hosting::Holder)
        } else if parent == "qontinui-runner" {
            Some(Hosting::InProcess)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneProc {
    pub root_pid: u32,
    pub claude_pid: u32,
    pub launch: Option<Launch>,
    pub hosting: Option<Hosting>,
}

/// `root` and every process under it, breadth-first.
pub fn descendants(table: &ProcTable, root: u32) -> Vec<u32> {
    let mut out = vec![root];
    let mut i = 0;
    while let Some(&p) = out.get(i) {
        i += 1;
        for k in table.children_of(p) {
            if !out.contains(&k) {
                out.push(k);
            }
        }
    }
    out
}

/// Whether `path` is under `root` (a directory) — used by tests laying out a
/// fake `/proc`.
pub fn exists(root: &Path, pid: u32) -> bool {
    root.join(pid.to_string()).is_dir()
}

#[cfg(test)]
pub(crate) mod fake {
    //! A fake `/proc` laid out in a temp dir.
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    pub fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "sl-cli-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&d).expect("tmp dir");
        d
    }

    pub fn add(root: &std::path::Path, pid: u32, comm: &str, ppid: u32, start: u64, argv: &[&str]) {
        let d = root.join(pid.to_string());
        fs::create_dir_all(&d).expect("pid dir");
        // fields 3.. : state ppid pgrp session tty tpgid flags minflt cminflt
        // majflt cmajflt utime stime cutime cstime priority nice threads
        // itrealvalue starttime
        let stat =
            format!("{pid} ({comm}) S {ppid} 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0");
        fs::write(d.join("stat"), stat).expect("stat");
        let mut cmd = Vec::new();
        for a in argv {
            cmd.extend_from_slice(a.as_bytes());
            cmd.push(0);
        }
        fs::write(d.join("cmdline"), cmd).expect("cmdline");
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{add, tmp};
    use super::*;

    #[test]
    fn stat_with_spaces_and_parens_in_comm() {
        let s = parse_stat("42 (we ird) name) S 7 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 999 0 0")
            .expect("parses");
        assert_eq!(
            (s.comm.as_str(), s.ppid, s.start_ticks),
            ("we ird) name", 7, 999)
        );
        assert!(parse_stat("garbage").is_none());
        assert!(parse_stat("1 (x) S 2").is_none());
    }

    #[test]
    fn cmdline_keeps_empty_elements_and_drops_only_the_terminator() {
        let root = tmp("argv");
        add(&root, 5, "python3", 1, 1, &["/usr/bin/python3", "", "x y"]);
        let p = Proc::at(&root);
        assert_eq!(
            p.argv(5),
            Some(Argv::Elements(vec![
                "/usr/bin/python3".into(),
                String::new(),
                "x y".into()
            ]))
        );
        // No cmdline at all (a zombie, a kernel thread): UNKNOWN.
        fs::write(root.join("5").join("cmdline"), b"").expect("w");
        assert_eq!(p.argv(5), None);
    }

    #[test]
    fn pane_claude_direct_hosted_and_ambiguous() {
        let root = tmp("pane");
        // direct: PTY child is claude, parented by the runner
        add(&root, 10, "qontinui-runner", 1, 1, &["r"]);
        add(&root, 11, "claude", 10, 5, &["claude"]);
        add(&root, 12, "python3", 11, 6, &["python3"]);
        let p = Proc::at(&root);
        let got = p.pane_claude(11).expect("direct");
        assert_eq!(
            (got.claude_pid, got.launch, got.hosting),
            (11, Some(Launch::Direct), Some(Hosting::InProcess))
        );
        // bash-hosted under a holder; its claude has a nested claude child
        add(&root, 20, "qontinui-pty-ho", 1, 1, &["h"]); // the kernel serves comm cut to 15 bytes
        add(&root, 21, "bash", 20, 7, &["bash"]);
        add(&root, 22, "claude", 21, 8, &["claude"]);
        add(&root, 23, "claude", 22, 9, &["claude"]);
        let got = p.pane_claude(21).expect("hosted");
        assert_eq!(
            (got.claude_pid, got.launch, got.hosting),
            (22, Some(Launch::Bash), Some(Hosting::Holder))
        );
        // two sibling claudes under one pane root: ambiguous, never guessed
        add(&root, 30, "bash", 1, 1, &["bash"]);
        add(&root, 31, "claude", 30, 2, &["claude"]);
        add(&root, 32, "claude", 30, 3, &["claude"]);
        let err = p.pane_claude(30).expect_err("ambiguous");
        assert!(err.starts_with("unknown:2_claude"), "{err}");
        // an unproven parent proves no hosting
        add(&root, 40, "claude", 1, 4, &["claude"]);
        assert_eq!(p.pane_claude(40).expect("ok").hosting, None);
        // a pane that is not running
        assert!(p.pane_claude(999).is_err());
    }

    #[test]
    fn nearest_claude_ancestor_walks_up() {
        let root = tmp("anc");
        add(&root, 2, "claude", 1, 1, &["claude"]);
        add(&root, 3, "bash", 2, 2, &["bash"]);
        add(&root, 4, "qontinui-lifecycle", 3, 3, &["x"]);
        let p = Proc::at(&root);
        assert_eq!(p.nearest_claude_ancestor(4), Some(2));
        assert_eq!(p.nearest_claude_ancestor(2), None);
    }
}
