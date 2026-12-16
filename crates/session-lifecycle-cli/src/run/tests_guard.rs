//! The structural guard behind the gate cell "the run loop invokes no
//! actuator".
//!
//! The run loop is handed only [`super::RunReads`], a C3 `Posters`, a
//! `RecordSink` and a `Clock` (the type seam). These scans hold the rest:
//!
//! 1. the run module itself names no actuator and no write door;
//! 2. `RunReads`' methods are EXACTLY an allow-listed set of reads;
//! 3. every module the production reads delegate to (`HostRunReads` ->
//!    `verdict::{host,drain,assemble}`, `coord::{joins,credential}`, the
//!    witness, the `/proc` and file adapters, `build_id`, the run's own C2
//!    client) names no runner or coord write door and no non-GET coord
//!    method. Three of them are scanned with a stated carve-out, because they
//!    legitimately hold something the full list forbids:
//!    - `coord/http.rs` is the transport: its `Method` enum maps `Post` and
//!      `Delete` to verbs. It is scanned for every OTHER door, and its enum is
//!      pinned to exactly `Get | Post | Delete`, so a new verb fails here
//!      instead of slipping past the call-site scan (which forbids
//!      `Method::Post` / `Method::Delete` in every caller above);
//!    - `verdict/mod.rs` holds the at-stop `DraftRescuer`, a LOCAL owner-only
//!      file write through `act::remedy::rescue_draft`. It is scanned for every
//!      other door, its `act::` uses are pinned to that rescuer and
//!      `MAX_DRAFT_BYTES`, and the run module is forbidden `Rescuer` and
//!      `run_at_stop`, so the loop cannot reach the rescuer;
//!    - `coord/credential.rs` is scanned in full (it is clean); note that the
//!      staging itself runs qontinui-claude-config's credential library as a
//!      `bash` subprocess, whose own network calls are outside any Rust scan;
//! 4. each runner-client method those reads use issues a GET and nothing else.
//!
//! Why scans over a read-only handle type: the delegated modules (`HostReads`,
//! the witness, `coord::joins`) take `&Runner` / `&dyn CoordHttp` and are
//! shared with the at-stop verdict and the actuators' own pre-reads. A
//! read-only `Runner` handle would have to be threaded through all of them for
//! one caller; but the runner's write methods are already `pub(crate)` and
//! named, and coord's are one `Method` enum, so a name scan of exactly the
//! reachable modules is both narrower and checkable. Each scan was shown to
//! fail by planting a forbidden call (see the PR 4d review commit).

/// Comment lines dropped (a comment calls nothing), and any inline
/// `#[cfg(test)] mod tests { .. }` tail cut off.
fn code(src: &str) -> String {
    let src = src.split("#[cfg(test)]\nmod tests {").next().unwrap_or(src);
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The run module's own (non-test) sources.
const RUN_SOURCES: [(&str, &str); 4] = [
    ("run/mod.rs", include_str!("mod.rs")),
    ("run/pane.rs", include_str!("pane.rs")),
    ("run/c2.rs", include_str!("c2.rs")),
    ("run/host.rs", include_str!("host.rs")),
];

#[test]
fn the_run_loop_names_no_actuator_and_no_write_door() {
    for door in [
        // The pane doors and the grant they need.
        "PaneDoors",
        "HostDoors",
        "Grant",
        ".write(",
        ".delete(",
        "write_terminal",
        "delete_terminal",
        // The lease (take, renew, release) and the per-pane lock.
        "Lease",
        "acquire",
        "release_session_lease",
        "restart_lease",
        "PaneLock",
        // The typed exit, the residue clear, paste, the remedies.
        "act::exit",
        "admit_exit",
        "typed_exit",
        "ExitRun",
        "act::residue",
        "ResidueRun",
        "recover(",
        "act::paste",
        "submit(",
        "act::remedy",
        "revive",
        "rescue_draft",
        // The finish and resume doors, and raw runner/coord writes.
        "set_finished",
        "resume_sessions",
        "post_json",
        "Method::Post",
        "Method::Delete",
        "Method::Put",
        "Method::Patch",
        // No census is ever posted.
        "census",
        // The at-stop draft rescuer (a local write) is not the loop's.
        "Rescuer",
        "run_at_stop",
    ] {
        for (name, src) in RUN_SOURCES {
            assert!(!code(src).contains(door), "{name} names {door}");
        }
    }
}

#[test]
fn the_read_seam_is_exactly_the_allow_listed_reads() {
    let src = code(include_str!("mod.rs"));
    let body = src
        .split("pub trait RunReads")
        .nth(1)
        .and_then(|rest| rest.split("\n}").next())
        .unwrap();
    let mut names: Vec<&str> = body
        .lines()
        .filter_map(|l| l.trim_start().strip_prefix("fn "))
        .map(|rest| rest.split(['(', '<']).next().unwrap_or(rest).trim())
        .collect();
    names.sort_unstable();
    let mut allowed = vec![
        "begin_tick",
        "drain",
        "live_panes",
        "obligations",
        "open_sessions",
        "owner",
        "session",
        "session_row",
    ];
    allowed.sort_unstable();
    assert_eq!(names, allowed, "RunReads' methods changed");
}

/// Every module `HostRunReads` delegates to.
const DELEGATED: [(&str, &str); 13] = [
    (
        "coord/credential.rs",
        include_str!("../coord/credential.rs"),
    ),
    ("verdict/host.rs", include_str!("../verdict/host.rs")),
    ("verdict/drain.rs", include_str!("../verdict/drain.rs")),
    (
        "verdict/assemble.rs",
        include_str!("../verdict/assemble.rs"),
    ),
    ("coord/joins.rs", include_str!("../coord/joins.rs")),
    ("witness/mod.rs", include_str!("../witness/mod.rs")),
    (
        "witness/classify.rs",
        include_str!("../witness/classify.rs"),
    ),
    ("witness/screen.rs", include_str!("../witness/screen.rs")),
    ("witness/echo.rs", include_str!("../witness/echo.rs")),
    ("adapters/files.rs", include_str!("../adapters/files.rs")),
    ("adapters/proc.rs", include_str!("../adapters/proc.rs")),
    ("build_id.rs", include_str!("../build_id.rs")),
    ("run/c2.rs", include_str!("c2.rs")),
];

/// The runner's write doors (all `pub(crate)` on `Runner`), coord's non-GET
/// methods, the raw request verbs, and the lease and draft writers.
const WRITE_DOORS: [&str; 15] = [
    "write_terminal",
    "delete_terminal",
    "set_finished",
    "resume_sessions",
    "post_json",
    "Method::Post",
    "Method::Delete",
    ".post(",
    ".put(",
    ".patch(",
    ".delete(",
    "acquire_session_lease",
    "release_session_lease",
    "rescue_draft",
    "act::",
];

#[test]
fn the_modules_the_reads_delegate_to_reach_no_write_door() {
    for (name, src) in DELEGATED {
        let c = code(src);
        for door in WRITE_DOORS {
            assert!(!c.contains(door), "{name} names write door {door}");
        }
    }
}

#[test]
fn the_carved_out_modules_reach_no_other_write_door() {
    // coord/http.rs: the transport's own verb map is its job; nothing else.
    let http = code(include_str!("../coord/http.rs"));
    for door in WRITE_DOORS
        .iter()
        .filter(|d| !matches!(**d, "Method::Post" | "Method::Delete"))
    {
        assert!(
            !http.contains(door),
            "coord/http.rs names write door {door}"
        );
    }
    let variants: Vec<&str> = http
        .split("pub enum Method {")
        .nth(1)
        .and_then(|r| r.split('}').next())
        .unwrap()
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    assert_eq!(variants, ["Get", "Post", "Delete"], "a new coord verb");

    // verdict/mod.rs: only the at-stop draft rescuer, a local file write.
    let verdict = code(include_str!("../verdict/mod.rs"));
    for door in WRITE_DOORS
        .iter()
        .filter(|d| !matches!(**d, "rescue_draft" | "act::"))
    {
        assert!(
            !verdict.contains(door),
            "verdict/mod.rs names write door {door}"
        );
    }
    for (i, _) in verdict.match_indices("act::") {
        let at = verdict.get(i..).unwrap_or_default();
        assert!(
            at.starts_with("act::remedy::rescue_draft(")
                || at.starts_with("act::remedy::MAX_DRAFT_BYTES"),
            "verdict/mod.rs reaches act:: beyond the draft rescuer: {}",
            at.lines().next().unwrap_or_default()
        );
    }
}

/// One `Runner` method's body (from `fn <name>(` to its closing brace at
/// method indentation).
fn runner_method<'a>(src: &'a str, name: &str) -> &'a str {
    let at = format!("pub fn {name}(");
    let rest = src
        .split(at.as_str())
        .nth(1)
        .unwrap_or_else(|| panic!("runner.rs has no {at}"));
    rest.split("\n    }\n").next().unwrap_or(rest)
}

#[test]
fn every_runner_read_the_run_loop_uses_is_a_get() {
    let src = code(include_str!("../runner.rs"));
    // The private transport the reads share: a GET, nothing else.
    let get = src
        .split("fn get_json(")
        .nth(1)
        .and_then(|r| r.split("\n    }\n").next())
        .unwrap();
    assert!(get.contains(".get(&url)"), "get_json is not a GET: {get}");
    for name in [
        "health",
        "terminals",
        "buffer",
        "open_sessions",
        "session_row",
        "coord_session_id",
        "host_os",
        "device_id",
    ] {
        let body = runner_method(&src, name);
        assert!(body.contains("get_json("), "Runner::{name} does not GET");
        for door in WRITE_DOORS {
            assert!(!body.contains(door), "Runner::{name} names {door}");
        }
    }
}
