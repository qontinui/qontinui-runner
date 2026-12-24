//! Claude Code's search helper, told apart from a real `claude`.
//!
//! Since 2.1.353 Claude Code on Windows starts a second `claude.exe` under
//! every session, about a second after the session itself, with the command
//! line `rg --ant-search-server`. It is part of the session's plumbing, not a
//! nested agent, but its image name says `claude`, so every image-based reading
//! took it for one: a session never read idle, and one session read as two
//! (plan `2026-12-21-claude-search-helper-and-new-cmd-wrapper-read-as-session-work`).
//!
//! This module PROVES which pids of one process table are that helper and
//! records them in [`ProcessSnapshot::search_helpers`]. The readers
//! ([`super::process_tree::is_countable_claude`] and
//! `tracking_health::child_signals_work_in`) stay pure and only look the pid
//! up, so they cannot disagree.
//!
//! A pid is proven only when all of this holds:
//!
//! - its image is a `claude`, its parent in the same table is a countable
//!   `claude`, and it has no children;
//! - its raw command line is exactly [`HELPER_COMMAND_LINE`] — a tool's search
//!   is also `claude.exe` run as `rg`, but with search arguments;
//! - its creation time, read through the SAME process handle as the command
//!   line, equals the table's. One handle names one process, so a reused pid
//!   cannot match.
//!
//! Anything unread leaves the pid out, so it still counts as a `claude` and
//! still signals work. Windows only: no Linux session has been seen to start
//! the helper, so nothing is proven there.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use super::process_tree::{is_countable_claude, ProcessSnapshot};

/// The helper's whole command line, as Claude Code starts it.
const HELPER_COMMAND_LINE: &str = "rg --ant-search-server";

/// One process: its pid and its exact creation time (a Windows FILETIME).
type Identity = (u32, u64);

/// Fill `snapshot.search_helpers` with every pid proven to be the search
/// helper. Blocking (one handle open per unproven candidate): call it on the
/// thread that walked the table.
///
/// Proofs are remembered per [`Identity`], so a poll does not repeat the read,
/// and a proven helper whose session exits first is still known for what it is.
pub(super) fn prove_in(snapshot: &mut ProcessSnapshot) {
    static PROVEN: OnceLock<Mutex<HashSet<Identity>>> = OnceLock::new();
    if cfg!(windows) {
        prove_with(snapshot, PROVEN.get_or_init(Mutex::default), read_process);
    }
}

/// [`prove_in`] over a given store and reader.
fn prove_with(
    snapshot: &mut ProcessSnapshot,
    store: &Mutex<HashSet<Identity>>,
    read: impl Fn(u32) -> Option<(u64, String)>,
) {
    let lock = || store.lock().unwrap_or_else(|e| e.into_inner());
    // Never held across the reads below: they enter the kernel.
    let remembered = lock().clone();
    let (helpers, newly) = prove(snapshot, &remembered, read);
    let mut proven = lock();
    proven.extend(newly);
    proven.retain(|&(pid, created)| {
        // A pid the table lists with an unread creation time is UNKNOWN, so its
        // proof is kept.
        match snapshot.creation_filetimes.get(&pid) {
            Some(&now) => now == created,
            None => snapshot.names.contains_key(&pid),
        }
    });
    drop(proven);
    snapshot.search_helpers = helpers;
}

/// PURE over `read` (`pid` → its creation time and raw command line, from one
/// handle): the helpers of `snapshot`, and the ones not in `remembered`.
fn prove(
    snapshot: &ProcessSnapshot,
    remembered: &HashSet<Identity>,
    read: impl Fn(u32) -> Option<(u64, String)>,
) -> (HashSet<u32>, Vec<Identity>) {
    let childless = |pid: u32| snapshot.parent_map.get(&pid).is_none_or(Vec::is_empty);
    let mut helpers = HashSet::new();
    let mut newly = Vec::new();
    let mut parent_of: HashMap<u32, u32> = HashMap::new();
    for (&parent, kids) in &snapshot.parent_map {
        for &kid in kids {
            parent_of.insert(kid, parent);
        }
    }
    for (&pid, &created) in &snapshot.creation_filetimes {
        if !is_countable_claude(pid, snapshot) || !childless(pid) {
            continue;
        }
        if remembered.contains(&(pid, created)) {
            helpers.insert(pid);
            continue;
        }
        let under_claude = parent_of
            .get(&pid)
            .is_some_and(|&parent| parent != pid && is_countable_claude(parent, snapshot));
        if !under_claude {
            continue;
        }
        if read(pid).is_some_and(|(at, line)| at == created && line == HELPER_COMMAND_LINE) {
            helpers.insert(pid);
            newly.push((pid, created));
        }
    }
    (helpers, newly)
}

#[cfg(windows)]
fn read_process(pid: u32) -> Option<(u64, String)> {
    super::process_table::creation_and_raw_line(pid)
}

#[cfg(not(windows))]
fn read_process(_pid: u32) -> Option<(u64, String)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: u32 = 42;
    const HELPER: u32 = 43;
    const BORN: u64 = 9_000;

    /// `claude` 42 under a shell, with `claude` 43 as its only child.
    fn table() -> ProcessSnapshot {
        let mut snap = ProcessSnapshot {
            stale: false,
            ..ProcessSnapshot::default()
        };
        snap.parent_map.insert(1, vec![41]);
        snap.parent_map.insert(41, vec![SESSION]);
        snap.parent_map.insert(SESSION, vec![HELPER]);
        snap.names.insert(41, "powershell.exe".to_string());
        for (pid, born) in [(SESSION, 8_000), (HELPER, BORN)] {
            snap.names.insert(pid, "claude.exe".to_string());
            snap.creation_filetimes.insert(pid, born);
        }
        snap
    }

    fn reads(created: u64, line: &str) -> impl Fn(u32) -> Option<(u64, String)> + '_ {
        move |pid| (pid == HELPER).then(|| (created, line.to_string()))
    }

    fn proven(snap: &ProcessSnapshot, created: u64, line: &str) -> HashSet<u32> {
        prove(snap, &HashSet::new(), reads(created, line)).0
    }

    #[test]
    fn the_measured_helper_is_proven_and_reported_as_new() {
        // The literal, so a typo in the constant cannot agree with itself.
        let line = "rg --ant-search-server";
        let (helpers, newly) = prove(&table(), &HashSet::new(), reads(BORN, line));
        assert_eq!(helpers, HashSet::from([HELPER]));
        assert_eq!(newly, vec![(HELPER, BORN)]);
    }

    #[test]
    fn any_other_command_line_is_still_a_claude() {
        for line in [
            "",
            "claude",
            "claude -p hello",
            "rg needle src",
            "rg",
            "rg --ant-search-server --extra",
            "rg --ant-search-server ",
            "rg.exe --ant-search-server",
        ] {
            assert!(proven(&table(), BORN, line).is_empty(), "{line:?}");
        }
    }

    #[test]
    fn an_unreadable_or_reused_pid_is_not_proven() {
        let unread = prove(&table(), &HashSet::new(), |_| None).0;
        assert!(unread.is_empty());
        assert!(proven(&table(), BORN + 1, HELPER_COMMAND_LINE).is_empty());
        let mut no_time = table();
        no_time.creation_filetimes.remove(&HELPER);
        assert!(proven(&no_time, BORN, HELPER_COMMAND_LINE).is_empty());
    }

    #[test]
    fn the_tree_shape_is_part_of_the_proof() {
        // With a child of its own.
        let mut parent = table();
        parent.parent_map.insert(HELPER, vec![44]);
        assert!(proven(&parent, BORN, HELPER_COMMAND_LINE).is_empty());
        // Under a shell, not a `claude`.
        let mut shell = table();
        shell.names.insert(SESSION, "bash.exe".to_string());
        assert!(proven(&shell, BORN, HELPER_COMMAND_LINE).is_empty());
        // `rg.exe` itself.
        let mut rg = table();
        rg.names.insert(HELPER, "rg.exe".to_string());
        assert!(proven(&rg, BORN, HELPER_COMMAND_LINE).is_empty());
    }

    #[test]
    fn a_remembered_helper_outlives_its_session_but_not_its_own_identity() {
        let remembered = HashSet::from([(HELPER, BORN)]);
        let never =
            |_: u32| -> Option<(u64, String)> { panic!("a remembered proof is not re-read") };
        let mut orphan = table();
        orphan.parent_map.insert(41, vec![]);
        orphan.names.remove(&SESSION);
        orphan.creation_filetimes.remove(&SESSION);
        assert_eq!(
            prove(&orphan, &remembered, never).0,
            HashSet::from([HELPER])
        );
        // The same pid, another process.
        let mut reused = orphan;
        reused.creation_filetimes.insert(HELPER, BORN + 7);
        assert!(prove(&reused, &remembered, |_| None).0.is_empty());
        // Now holding a child: judged again, and refused.
        let mut busy = table();
        busy.parent_map.insert(HELPER, vec![44]);
        assert!(prove(&busy, &remembered, |_| None).0.is_empty());
    }

    #[test]
    fn the_store_remembers_a_proof_until_the_process_is_gone() {
        let store = Mutex::new(HashSet::new());
        let held = |store: &Mutex<HashSet<Identity>>| store.lock().unwrap().clone();
        let mut snap = table();
        prove_with(&mut snap, &store, reads(BORN, HELPER_COMMAND_LINE));
        assert_eq!(snap.search_helpers, HashSet::from([HELPER]));
        assert_eq!(held(&store), HashSet::from([(HELPER, BORN)]));
        // Listed with an unread time: not a helper in THIS table, proof kept.
        let mut unread = table();
        unread.creation_filetimes.remove(&HELPER);
        prove_with(&mut unread, &store, |_| None);
        assert!(unread.search_helpers.is_empty());
        assert_eq!(held(&store), HashSet::from([(HELPER, BORN)]));
        // The next table is answered from the store.
        let mut again = table();
        prove_with(&mut again, &store, |_| None);
        assert_eq!(again.search_helpers, HashSet::from([HELPER]));
        // The pid names another process now: the proof is dropped.
        let mut reused = table();
        reused.creation_filetimes.insert(HELPER, BORN + 7);
        prove_with(&mut reused, &store, |_| None);
        assert!(reused.search_helpers.is_empty());
        assert!(held(&store).is_empty());
        // And so is one whose pid is gone.
        store.lock().unwrap().insert((HELPER, BORN));
        prove_with(&mut ProcessSnapshot::default(), &store, |_| None);
        assert!(held(&store).is_empty());
    }

    /// The provider's three shared reads walk AND prove; the observer's private
    /// read runs the bare walk, and no other code proves a table (so the
    /// PowerShell fallback's proves nothing).
    #[test]
    fn only_the_shared_reads_prove() {
        let src = include_str!("process_table.rs").replace("\r\n", "\n");
        let prod = src.split("#[cfg(test)]\nmod tests").next().unwrap();
        assert!(prod.len() < src.len(), "the tests were not split off");
        let count = |needle: &str| prod.matches(needle).count();
        assert_eq!(
            count("        walk_and_prove,\n"),
            2,
            "snapshot and snapshot_fresh"
        );
        assert_eq!(count("lead_or_join(MEMO_TTL, walk_and_prove)"), 1);
        assert_eq!(count("read_unshared(walk_in_process, "), 1);
        assert_eq!(count("search_helper::prove_in("), 1);
    }

    /// The one-handle read against a live process: this test's own.
    #[cfg(windows)]
    #[test]
    fn the_live_read_answers_this_process() {
        let (created, line) = read_process(std::process::id()).expect("our own process");
        assert!(created > 0);
        assert!(!line.trim().is_empty());
        assert_ne!(line, HELPER_COMMAND_LINE);
    }
}
