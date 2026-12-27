//! Runner spawn-site guard — `runner_spawn_sites.txt` (plan
//! `2026-09-13-drained-runner-never-reaches-idle`, Phase 3).
//!
//! Every non-test fn that reaches a session spawn — `TerminalManager::create`,
//! `create_tracked_terminal_session_backend`, `ClaudeSession::spawn`, or a
//! declared helper wrapping one of them — must be listed with its class. An
//! `autonomous` site must pass coord's device drain gate on the way in; an
//! `operator` site must be one of the runner UI's own Tauri commands. A new spawn
//! path is therefore red until it declares how the drain applies to it — the
//! mechanism coord's `spawn_admission_sites.txt` applies to coord's publish seam.
//!
//! Every `autonomous` row also declares its SPAWN KIND (`pty` / `headless` /
//! `n/a`, plan `2026-10-28-runner-spawn-bursts-overwhelm-the-box-beyond-the-continuation-cap`,
//! Phase 2). A `pty` site must call one of the unattended spawn gate's entry
//! points in its own body, before its first PTY primitive — the pacer-and-hold an
//! unattended PTY spawn passes immediately before the PTY opens — and a site whose
//! body reaches a PTY primitive must be classed `pty`, so the column cannot be
//! used to step around the gate. The rules are listed at
//! `autonomous_terminal_sites_bypassing_the_unattended_gate`.
//!
//! Test-only: the whole module is `#[cfg(test)]` in `main.rs`. Its source walk
//! (`load_sources`, `comment_mask`, `token_re`) is shared with the close-site
//! roster, `runner_close_sites.rs`.
//!
//! ## Known limits (a source scan, not a type check)
//!
//! * A `TerminalManager::create` is recognised by its RECEIVER's shape: any
//!   binding or field whose name contains `terminal_manager`, the conventional
//!   short names `tm` / `mgr` / `manager` / `create_manager`,
//!   `get_terminal_manager(..).create(`, and `state::<Arc<TerminalManager>>()`
//!   (optionally `.inner()`) `.create(`. A manager bound to an unrelated name and
//!   then `.create(`-ed is not seen. The type-level fix — an admission token the
//!   spawn primitives require — is a recorded follow-up.
//! * A block comment is recognised when `/*` opens a line; a `/*` in the middle
//!   of a code line is not tracked.
//! * The scan sees a spawn PRIMITIVE, so a path that reaches `claude` by some
//!   other construction is invisible until its shape is added to
//!   `primitive_res`. `Command::new("claude")` was exactly that until review
//!   round 2 added it.
//! * `autonomous_sites_bypassing_the_gate` reads the SITE fn's own body, so it
//!   cannot see which `SpawnOrigin` a CALLER passes to an origin-parameterised
//!   door. Every door added by this plan has that shape (`run_prompt`,
//!   `run_unified_workflow`, `resume_task_run`, …): the door reads clean here
//!   while its operator twin supplies `OperatorTerminal`. What keeps that sound
//!   is a separate control — the twins must not be reachable by an automation,
//!   which `every_operator_site_is_a_tauri_command` now asserts against the UI
//!   Bridge allowlist rather than by inspecting origins.
//! * The one door call this scan DOES see is the in-process one,
//!   `operator_doors::call_door_in_process(path, body, origin)`: its caller
//!   chooses the origin, so every caller is a site and declares how it gates
//!   (plan `2026-11-06-what-the-fleet-records-and-advertises-matches-what-actually-ran`,
//!   Phase 3, which added the spec flywheel's execute as a second caller beside
//!   the scheduler's launch). A direct call of a door core (`run_unified_workflow(`)
//!   with a caller-chosen origin is still not seen.
//! * Only `helper` rows propagate to their callers. An `operator` or `exempt`
//!   wrapper around an already-gated door gets no row of its own, so a wrapper
//!   that widened its door's reach would not be flagged here.
//! * A green scan is therefore NOT the claim "every autonomous spawn path is
//!   gated". It is "every path this scan RECOGNISES is declared, and every
//!   declared autonomous one branches on a gate call in its own body".
//! * "Branches on the gate result" is judged per statement: a gate call is BARE
//!   only when its statement is nothing but the (path-qualified) call, optionally
//!   `.await`-ed, ending in `;` — or `let _ = …;`. Anything that consumes the
//!   value (`if`, `if let`, `match`, `let name =`, `?`, an argument, a tail
//!   expression) passes.

use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::runner_close_sites::child_module_files;

const SITES_REL: &str = "src/runner_spawn_sites.txt";
const SELF_FILE: &str = "runner_spawn_sites.rs";
const CLASSES: &[&str] = &["autonomous", "operator", "helper", "exempt"];

/// The fifth column of an `autonomous` row: what the site launches.
const SPAWN_KINDS: &[&str] = &["pty", "headless", "n/a"];

/// Calls that pass the drain gate. `authorize_spawn` and the fan-out variants
/// run [`crate::coord_drain_state::drain_gate`] first for a `DrainAdmission::Origin`.
const GATE_CALLS: &[&str] = &[
    "drain_gate(",
    "drain_gate_for_work(",
    "authorize_spawn(",
    "authorize_fanout_spawn(",
    "authorize_fanout_spawn_with_budget(",
    // Holds: they block until autonomous spawns may run, so they cannot be
    // "discarded" the way a verdict can.
    "wait_until_allowed(",
    "held_until_allowed(",
];

/// The [`GATE_CALLS`] that HOLD rather than answer: a bare `.await;` of one is
/// the whole point, not a discarded verdict.
const HOLD_CALLS: &[&str] = &["wait_until_allowed(", "held_until_allowed("];

/// Text that makes a gate call NOT a drain gate for an autonomous site.
const GATE_DEFEATERS: &[&str] = &[
    "DrainAdmission::Exempt",
    "SpawnOrigin::OperatorTerminal",
    "SpawnOrigin::OperatorChat",
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    class: String,
    detail: String,
    /// The spawn kind (`pty` / `headless` / `n/a`) — `Some` exactly on
    /// `autonomous` rows.
    kind: Option<String>,
    /// The run-ledger facts column — see `runner_spawn_sites.txt` and
    /// [`sites_missing_run_facts`]. `Some` exactly on autonomous / operator rows.
    facts: Option<String>,
}

pub(crate) type Sources = BTreeMap<String, String>;
type Rows = BTreeMap<(String, String), Row>;

fn src_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries =
        std::fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()));
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

pub(crate) fn load_sources() -> Sources {
    let root = src_root();
    let mut files = Vec::new();
    collect_rs(&root, &mut files);
    assert!(
        files.len() > 100,
        "walked {} files — a vacuous scan",
        files.len()
    );
    files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(&root)
                .expect("under src")
                .to_string_lossy()
                .replace('\\', "/");
            (rel, std::fs::read_to_string(&p).expect("read source"))
        })
        .collect()
}

/// Per line: is it a comment? `//` lines, and every line of a `/* … */` block
/// that opens a line. A `*`-led CODE line (`*slot = tm.create(..)`) is code —
/// only inside a block comment does a leading `*` mean a comment.
pub(crate) fn comment_mask(lines: &[&str]) -> Vec<bool> {
    let mut in_block = false;
    lines
        .iter()
        .map(|line| {
            let t = line.trim_start();
            if in_block {
                if t.contains("*/") {
                    in_block = false;
                }
                return true;
            }
            if t.starts_with("//") {
                return true;
            }
            if t.starts_with("/*") {
                in_block = !t.contains("*/");
                return true;
            }
            false
        })
        .collect()
}

/// Line spans covered by a `#[cfg(test)] mod … { … }`.
///
/// The block ends at the first line that is a bare `}` at the `mod` line's own
/// indentation (rustfmt's layout), NOT where a raw brace count returns to zero.
/// A raw count also counts braces inside string and char literals — door-scan
/// fixtures such as `"fn door() {\n"`, a `b'{'` match arm — so it closed
/// `terminal/spawn_refusal.rs`'s test module hundreds of lines early and
/// reported that module's fixtures as unlisted spawn sites.
pub(crate) fn test_spans(lines: &[&str]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if !line.trim_start().starts_with("#[cfg(test)]") {
            continue;
        }
        let Some(open) = (i + 1..(i + 8).min(lines.len()))
            .find(|&j| lines[j].contains("mod ") && lines[j].contains('{'))
        else {
            continue;
        };
        if code_part(lines[open]).ends_with('}') {
            // `mod x { … }` on one line (a trailing `// …` allowed).
            spans.push((open, open + 1));
            continue;
        }
        let indent = lines[open].len() - lines[open].trim_start().len();
        let prefix = lines[open].get(..indent).unwrap_or("");
        // `}` at the mod's own indentation, a trailing `// …` allowed.
        let closes = |l: &str| {
            l.strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('}') && code_part(rest) == "}")
        };
        if let Some(j) = (open + 1..lines.len()).find(|&j| closes(lines[j])) {
            spans.push((open, j + 1));
        }
    }
    spans
}

/// Files that are test code as a whole: declared `#[cfg(test)] mod name;` at the
/// top level of a file, or `mod name;` in such a file.
///
/// A wrong skip would hide a production spawn site without a word, so a file is
/// scanned whenever production code declares it too, or any `#[path]` or
/// indented declaration might name it: those are matched by the end of the path.
fn test_only_files(sources: &Sources) -> BTreeSet<String> {
    let decl = Regex::new(r"^(\s*)(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;")
        .expect("module declaration regex");
    let path_attr =
        Regex::new(r#"path\s*=\s*"(?:\.{1,2}/)*([^"]+)""#).expect("path attribute regex");
    // (declaring file, declared file, under `#[cfg(test)]`)
    let mut decls: Vec<(&str, String, bool)> = Vec::new();
    let mut unresolved: BTreeSet<String> = BTreeSet::new();
    for (file, src) in sources {
        let (mut test, mut moved) = (false, false);
        for line in src.lines() {
            let text = line.trim();
            if text.starts_with("//") {
                continue;
            }
            // rustfmt gives `path` a line of its own in a long `#[cfg_attr(…)]`.
            if text.starts_with("#[") || text.starts_with("path") {
                if let Some(m) = path_attr.captures(text) {
                    unresolved.insert(m[1].to_string());
                    moved = true;
                }
            }
            // An attribute on a line of its own counts for the item below it.
            if text.starts_with("#[") && text.ends_with(']') {
                test |= text == "#[cfg(test)]";
                continue;
            }
            // The text test first: this runs over every line of the tree.
            if let Some(m) = line.contains("mod ").then(|| decl.captures(line)).flatten() {
                if !m[1].is_empty() {
                    unresolved.extend([format!("{}.rs", &m[2]), format!("{}/mod.rs", &m[2])]);
                } else if !moved {
                    decls.extend(
                        child_module_files(file, &m[2]).map(|child| (file.as_str(), child, test)),
                    );
                }
            }
            (test, moved) = (false, false);
        }
    }
    let named = |child: &String| {
        unresolved.iter().any(|end| {
            child
                .strip_suffix(end.as_str())
                .is_some_and(|dir| dir.is_empty() || dir.ends_with('/'))
        })
    };
    let mut files = BTreeSet::new();
    loop {
        let is_test = |(file, _, test): &&(&str, String, bool)| *test || files.contains(*file);
        let production: BTreeSet<&String> =
            decls.iter().filter(|d| !is_test(d)).map(|d| &d.1).collect();
        let next: BTreeSet<String> = decls
            .iter()
            .filter(is_test)
            .map(|d| &d.1)
            .filter(|child| !production.contains(child) && !named(child))
            .cloned()
            .collect();
        if next == files {
            return files;
        }
        files = next;
    }
}

/// `line` without a trailing `// …` comment or surrounding whitespace. Only used
/// on a `mod` line or a candidate closing line, where `//` cannot sit in a
/// literal that matters.
fn code_part(line: &str) -> &str {
    line.split_once("//").map_or(line, |(code, _)| code).trim()
}

fn fn_decl_re() -> Regex {
    Regex::new(r"^(\s*)(?:pub(?:\([a-z]+\))?\s+)?(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)")
        .expect("fn decl regex")
}

/// The spawn primitives. Multi-line: a receiver on one line and `.create(` on
/// the next is still a call.
fn primitive_res() -> Vec<Regex> {
    primitive_families()
        .into_iter()
        .flat_map(|(_, res)| res)
        .collect()
}

/// The spawn primitives grouped by the FAMILY they detect, because that is the
/// granularity the vacuity floor has to work at.
///
/// Within a family the entries are alternative SPELLINGS of one thing — the
/// four `TerminalManager::create` receiver shapes, say — and an alternative
/// matching nothing is normal: it is there for a spelling this tree does not
/// currently use. A whole family matching nothing is not normal; it means the
/// scan has gone blind to a class of spawn while the other families keep a lump
/// total up and the guard still reads green.
fn primitive_families() -> Vec<(&'static str, Vec<Regex>)> {
    let fam = |name: &'static str, pats: &[&str]| {
        (
            name,
            pats.iter()
                .map(|p| Regex::new(p).expect("primitive regex"))
                .collect::<Vec<_>>(),
        )
    };
    vec![
        // TerminalManager::create, by receiver shape (see the module's limits).
        fam(
            "TerminalManager::create",
            &[
                r"\b[A-Za-z_]*terminal_manager[A-Za-z0-9_]*\s*\.\s*create\s*\(",
                r"\b(?:tm|mgr|manager|create_manager)\s*\.\s*create\s*\(",
                r"\bget_terminal_manager\s*\([^)]*\)\s*\.\s*create\s*\(",
                r"TerminalManager\s*>+\s*\(\s*\)\s*(?:\.\s*inner\s*\(\s*\)\s*)?\.\s*create\s*\(",
            ],
        ),
        fam(
            "create_tracked_terminal_session_backend",
            &[r"\bcreate_tracked_terminal_session_backend\s*\("],
        ),
        // AI-session and `claude` launches.
        fam(
            "claude launch",
            &[
                r"\bClaudeSession::spawn\s*\(",
                r"\brun_claude_session_with_retry\s*\(",
                r"\bspawn_claude_child\s*\(",
                r#""spawn-independent-claude\.py""#,
                // A DIRECT `claude` process build — `tokio::process::Command::new("claude")`
                // or the std twin. Added by review round 2: this was a blind spot, and
                // `orchestration_loop/fix_agent.rs` sat in it. Nothing was wrong there
                // (it carries a `DrainAdmission::Exempt`), but the roster would have
                // stayed green if it had not.
                r#"Command::new\s*\(\s*"claude"\s*\)"#,
            ],
        ),
        // Workflow runs.
        fam(
            "workflow run",
            &[
                r"\bspawn_workflow_with_panic_guard\s*\(",
                r"\bspawn_sequence_with_panic_guard\s*\(",
            ],
        ),
        // A spawn door called in-process, under an origin its caller chooses
        // (see the module's limits).
        fam("in-process door", &[r"\bcall_door_in_process\s*\("]),
    ]
}

/// A literal call token (`foo(`, `.start_inner(`) as a regex that tolerates
/// whitespace before the paren.
pub(crate) fn token_re(token: &str) -> Regex {
    let (head, paren) = match token.strip_suffix('(') {
        Some(h) => (h, r"\s*\("),
        None => (token, ""),
    };
    let boundary = if head.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        r"\b"
    } else {
        ""
    };
    Regex::new(&format!("{boundary}{}{paren}", regex::escape(head))).expect("token regex")
}

/// `(file, fn)` for every production call of any pattern in `patterns`.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn scan_calls(sources: &Sources, patterns: &[Regex]) -> BTreeSet<(String, String)> {
    let decl = fn_decl_re();
    let test_files = test_only_files(sources);
    let mut out = BTreeSet::new();
    for (file, src) in sources {
        if file == SELF_FILE || test_files.contains(file) {
            continue;
        }
        let lines: Vec<&str> = src.lines().collect();
        let spans = test_spans(&lines);
        let comments = comment_mask(&lines);
        // Blank comment and test-module lines, keeping line numbering, so a
        // multi-line call can be matched on the joined text.
        let code: Vec<&str> = lines
            .iter()
            .enumerate()
            .map(|(i, l)| {
                if comments[i] || spans.iter().any(|(s, e)| i >= *s && i < *e) {
                    ""
                } else {
                    *l
                }
            })
            .collect();
        let joined = code.join("\n");
        for re in patterns {
            for m in re.find_iter(&joined) {
                let line = joined[..m.start()].matches('\n').count();
                if decl.is_match(code[line]) {
                    continue;
                }
                let enclosing = (0..=line)
                    .rev()
                    .find_map(|j| decl.captures(lines[j]).map(|c| c[2].to_string()))
                    .unwrap_or_else(|| "<file scope>".to_string());
                out.insert((file.clone(), enclosing));
            }
        }
    }
    out
}

/// Every site: primitive callers, then callers of each `helper` row's token.
fn scan_sites(sources: &Sources, rows: &Rows) -> BTreeSet<(String, String)> {
    let mut patterns = primitive_res();
    patterns.extend(
        rows.values()
            .filter(|r| r.class == "helper")
            .map(|r| token_re(&r.detail)),
    );
    scan_calls(sources, &patterns)
}

/// The text of `fn name` in `src`, comment lines dropped: its declaration line
/// to the next fn declaration at the same or a shallower indentation.
fn fn_body(src: &str, name: &str) -> Option<String> {
    let decl = fn_decl_re();
    let lines: Vec<&str> = src.lines().collect();
    let (start, indent) = lines.iter().enumerate().find_map(|(i, l)| {
        decl.captures(l)
            .filter(|c| &c[2] == name)
            .map(|c| (i, c[1].len()))
    })?;
    let end = (start + 1..lines.len())
        .find(|&j| {
            decl.captures(lines[j])
                .is_some_and(|c| c[1].len() <= indent)
        })
        .unwrap_or(lines.len());
    let comments = comment_mask(&lines);
    Some(
        (start..end)
            .filter(|&i| !comments[i])
            .map(|i| lines[i])
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// A chain hop: `fn` in the site's file, or `path.rs::fn` in another file.
fn resolve_hop<'a>(hop: &'a str, site_file: &'a str) -> (&'a str, &'a str) {
    match hop.rsplit_once("::") {
        Some((file, func)) if file.ends_with(".rs") => (file, func),
        _ => (site_file, hop),
    }
}

/// The drain-gate calls in `body` whose result is DISCARDED (see [`bare_calls`]).
fn bare_gate_calls(body: &str) -> Vec<&'static str> {
    let verdicts: Vec<&'static str> = GATE_CALLS
        .iter()
        .filter(|c| !HOLD_CALLS.contains(c))
        .copied()
        .collect();
    bare_calls(body, &verdicts)
}

/// The `calls` in `body` whose result is DISCARDED: the statement is nothing but
/// the (path-qualified) call, optionally `.await`-ed, ending in `;` — or
/// `let _ = …;`. Returns the offending call tokens.
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn bare_calls(body: &str, calls: &[&'static str]) -> Vec<&'static str> {
    let path_only =
        Regex::new(r"^(?:let\s+_\s*=\s*)?(?:[A-Za-z_][A-Za-z0-9_]*::)*$").expect("path-only regex");
    let mut bare = Vec::new();
    for call in calls {
        for m in token_re(call).find_iter(body) {
            // Statement start: the last `;`, `{` or `}` that ends its line.
            let before = &body[..m.start()];
            let start = before
                .char_indices()
                .rev()
                .find(|&(i, c)| {
                    matches!(c, ';' | '{' | '}')
                        && body[i + 1..]
                            .split('\n')
                            .next()
                            .is_some_and(|rest| rest.trim().is_empty())
                })
                .map(|(i, _)| i + 1)
                .unwrap_or(0);
            // Back up over the path qualifier the token regex left out.
            let mut qual_start = m.start();
            while qual_start > 0 {
                let c = body[..qual_start].chars().next_back().expect("non-empty");
                if c.is_alphanumeric() || c == '_' || c == ':' {
                    qual_start -= c.len_utf8();
                } else {
                    break;
                }
            }
            if !path_only.is_match(body[start..qual_start].trim()) {
                continue;
            }
            // Statement end: past the matching `)`, an optional `.await`, then `;`.
            let open = m.end() - 1;
            let mut depth = 0usize;
            let mut close = None;
            for (i, c) in body[open..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + i + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(close) = close else { continue };
            let rest = body[close..].trim_start();
            let rest = rest.strip_prefix(".await").unwrap_or(rest).trim_start();
            if rest.starts_with(';') {
                bare.push(*call);
            }
        }
    }
    bare
}

/// Autonomous rows whose gate chain does not hold. PURE over the sources.
fn autonomous_sites_bypassing_the_gate(sources: &Sources, rows: &Rows) -> Vec<String> {
    let mut out = Vec::new();
    for ((file, func), row) in rows.iter().filter(|(_, r)| r.class == "autonomous") {
        let hops: Vec<&str> = row.detail.split('>').map(str::trim).collect();
        if hops.iter().any(|h| h.is_empty() || *h == "-") {
            out.push(format!("{file}:{func} (empty gate chain)"));
            continue;
        }
        let (gate_file, gate_fn) = resolve_hop(hops[0], file);
        let Some(gate_body) = sources.get(gate_file).and_then(|s| fn_body(s, gate_fn)) else {
            out.push(format!(
                "{file}:{func} (gate fn {gate_file}:{gate_fn} not found)"
            ));
            continue;
        };
        if !GATE_CALLS.iter().any(|c| token_re(c).is_match(&gate_body)) {
            out.push(format!("{file}:{func} (no drain gate call in {gate_fn})"));
            continue;
        }
        if let Some(d) = GATE_DEFEATERS.iter().find(|d| gate_body.contains(*d)) {
            out.push(format!("{file}:{func} ({gate_fn} gates with {d})"));
            continue;
        }
        if let Some(call) = bare_gate_calls(&gate_body).first() {
            out.push(format!(
                "{file}:{func} ({gate_fn} discards the result of {call})"
            ));
            continue;
        }
        // Each hop calls the next; the last hop calls the site unless it is it.
        let mut chain: Vec<(&str, &str)> = hops.iter().map(|h| resolve_hop(h, file)).collect();
        if chain.last() != Some(&(file.as_str(), func.as_str())) {
            chain.push((file.as_str(), func.as_str()));
        }
        for pair in chain.windows(2) {
            let ((caller_file, caller), (_, callee)) = (pair[0], pair[1]);
            let calls = sources
                .get(caller_file)
                .and_then(|s| fn_body(s, caller))
                .is_some_and(|b| token_re(&format!("{callee}(")).is_match(&b));
            if !calls {
                out.push(format!(
                    "{file}:{func} (gate chain broken: {caller} does not call {callee})"
                ));
                break;
            }
        }
    }
    out
}

/// The unattended gate's entry points a `pty` site may call, path-qualified as
/// `unattended_spawn_gate::<name>(`. `admit` HOLDS and never refuses: it returns
/// a `Released` handle a site may simply drop (dropping keeps the slot), so a
/// bare `.await;` of it is allowed; the other two answer a verdict that must be
/// consumed ([`UNATTENDED_VERDICT_CALLS`]).
const UNATTENDED_GATE_CALLS: &[&str] = &["admit(", "admit_or_defer(", "check_request("];

/// The [`UNATTENDED_GATE_CALLS`] whose result must not be discarded.
const UNATTENDED_VERDICT_CALLS: &[&str] = &["admit_or_defer(", "check_request("];

/// Reads of coord's device drain: the drain gate itself, and the spawn
/// authorization that consults it first.
///
/// The "no drain read after the gate" rule built on this is textual, over the
/// site's own body, and has two known gaps: a raw
/// `coord_drain_state::current()` read (a state read rather than a gate call)
/// is not matched, and neither is a drain read inside a helper the site calls
/// after its gate. Both would need the reviewer, not this guard, to catch them.
fn drain_read_re() -> Regex {
    Regex::new(r"\b(?:drain_gate|drain_gate_for_work|authorize_spawn|authorize_fanout_spawn)\s*\(")
        .expect("drain read regex")
}

/// Origin literals that would make the unattended gate a no-op if passed to it.
const OPERATOR_ORIGINS: &[&str] = &["SpawnOrigin::OperatorTerminal", "SpawnOrigin::OperatorChat"];

/// A call to one of the [`UNATTENDED_GATE_CALLS`]. Any other function in the
/// module (`health_json`, `load_precheck`) is not a gate, and a
/// `use crate::unattended_spawn_gate::…` line is not a call.
fn unattended_gate_call_re() -> Regex {
    let names: Vec<&str> = UNATTENDED_GATE_CALLS
        .iter()
        .map(|c| c.trim_end_matches('('))
        .collect();
    Regex::new(&format!(
        r"\bunattended_spawn_gate::(?:{})\s*\(",
        names.join("|")
    ))
    .expect("unattended gate regex")
}

/// `body` without the bodies of fns nested inside it: a gate call made by an
/// inner `fn` is not a call the site makes.
fn strip_nested_fns(body: &str) -> String {
    let decl = fn_decl_re();
    let lines: Vec<&str> = body.lines().collect();
    let Some(first) = lines.first() else {
        return String::new();
    };
    let outer = first.len() - first.trim_start().len();
    let mut kept = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let nested = i > 0 && decl.captures(lines[i]).is_some_and(|c| c[1].len() > outer);
        if !nested {
            kept.push(lines[i]);
            i += 1;
            continue;
        }
        let mut depth = 0usize;
        let mut opened = false;
        while i < lines.len() {
            let line = lines[i];
            i += 1;
            let opens = line.matches('{').count();
            depth += opens;
            depth = depth.saturating_sub(line.matches('}').count());
            opened |= opens > 0;
            // A body-less declaration (`fn f();`) ends at its `;`.
            if (opened && depth == 0) || (!opened && line.trim_end().ends_with(';')) {
                break;
            }
        }
    }
    kept.join("\n")
}

/// `let <name> = [match] …unattended_spawn_gate::check_request(` — the binding
/// whose `.commit().await` keeps a request door's slot.
fn check_request_binding_re() -> Regex {
    Regex::new(
        r"let\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*(?::[^=]*)?=\s*(?:match\s+)?(?:crate::)?unattended_spawn_gate::check_request\s*\(",
    )
    .expect("check_request binding regex")
}

/// The text of a call's argument list, from the `(` at `open` to its matching
/// `)` inclusive.
fn call_args(body: &str, open: usize) -> Option<&str> {
    let tail = body.get(open..)?;
    let mut depth = 0usize;
    for (i, c) in tail.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return tail.get(..=i);
                }
            }
            _ => {}
        }
    }
    None
}

/// The primitives that open a PTY: the `TerminalManager::create` receiver
/// family, the terminal-session backends, the resumed-pane seam, and the
/// `SessionRegistry` starts whose PTY / claude_cli transports create a terminal.
fn pty_primitive_res() -> Vec<Regex> {
    let mut res: Vec<Regex> = primitive_families()
        .into_iter()
        .filter(|(name, _)| {
            *name == "TerminalManager::create" || *name == "create_tracked_terminal_session_backend"
        })
        .flat_map(|(_, res)| res)
        .collect();
    for p in [
        r"\bcreate_terminal_session_backend\s*\(",
        r"\bspawn_resumed_pane\s*\(",
        r"\.start_with_parent\s*\(",
        r"\.start_inner\s*\(",
        // `SessionRegistry::start` / a transport's `start`, whatever the argument
        // is called: both reach a PTY for the terminal session kinds.
        r"\btransport\s*\.\s*start\s*\(",
        r"\.start\s*\(\s*&?\s*[A-Za-z_][A-Za-z0-9_]*\s*\)",
    ] {
        res.push(Regex::new(p).expect("pty primitive regex"));
    }
    res
}

/// Autonomous rows that break the spawn-kind contract. PURE over the sources,
/// reading each site's own body with nested fns stripped. A `pty` row must:
/// call one of the [`UNATTENDED_GATE_CALLS`]; consume the verdict of the ones
/// that answer one; pass it no operator origin literal; not read coord's drain
/// in its own body after it (round-3 review B1: nothing waits in the gate for a
/// drain, and work coord already dispatched runs through one that arms later;
/// see [`drain_read_re`] for what the textual check cannot see);
/// call it BEFORE the first PTY primitive; and, for `check_request`,
/// `.commit().await` the slot
/// before that primitive too — an un-awaited commit is a future that never runs.
/// A row classed anything but `pty` must reach no PTY primitive.
fn autonomous_terminal_sites_bypassing_the_unattended_gate(
    sources: &Sources,
    rows: &Rows,
) -> Vec<String> {
    let gate = unattended_gate_call_re();
    let pty = pty_primitive_res();
    let mut out = Vec::new();
    for ((file, func), row) in rows.iter().filter(|(_, r)| r.class == "autonomous") {
        let Some(raw) = sources.get(file).and_then(|s| fn_body(s, func)) else {
            out.push(format!("{file}:{func} (site fn not found)"));
            continue;
        };
        let body = strip_nested_fns(&raw);
        let first_pty = pty
            .iter()
            .filter_map(|re| re.find(&body).map(|m| m.start()))
            .min();
        let site = format!("{file}:{func}");
        match row.kind.as_deref() {
            Some("pty") => {
                let calls: Vec<regex::Match<'_>> = gate.find_iter(&body).collect();
                let Some(first_call) = calls.first() else {
                    out.push(format!("{site} {NO_GATE_CALL}"));
                    continue;
                };
                if let Some(call) = bare_calls(&body, UNATTENDED_VERDICT_CALLS).first() {
                    out.push(format!(
                        "{site} (discards the result of unattended_spawn_gate::{call})"
                    ));
                    continue;
                }
                let operator = calls.iter().find_map(|m| {
                    call_args(&body, m.end() - 1)
                        .and_then(|args| OPERATOR_ORIGINS.iter().find(|o| args.contains(**o)))
                });
                if let Some(origin) = operator {
                    out.push(format!("{site} (passes {origin} to the unattended gate)"));
                    continue;
                }
                if drain_read_re()
                    .find_iter(&body)
                    .any(|m| m.start() > first_call.start())
                {
                    out.push(format!(
                        "{site} (reads coord's drain after the unattended gate)"
                    ));
                    continue;
                }
                if first_pty.is_some_and(|p| p < first_call.start()) {
                    out.push(format!("{site} (opens its PTY before the unattended gate)"));
                    continue;
                }
                let requests = calls.iter().any(|m| m.as_str().contains("check_request"));
                // The slot's OWN `.commit().await`: the binding `check_request`
                // returned into, not any `.commit()` (a DB transaction) in the
                // body, and awaited — `commit` is async, so an un-awaited call
                // neither keeps the slot nor paces the PTY.
                let committed = check_request_binding_re()
                    .captures(&body)
                    .and_then(|c| c.get(1))
                    .and_then(|name| {
                        Regex::new(&format!(
                            r"\b{}\s*\.\s*commit\s*\(\s*\)\s*\.\s*await\b",
                            regex::escape(name.as_str())
                        ))
                        .ok()
                    })
                    .and_then(|re| re.find(&body).map(|m| m.start()))
                    .is_some_and(|c| first_pty.is_none_or(|p| c < p));
                if requests && !committed {
                    out.push(format!(
                        "{site} (never commits its check_request slot before the PTY)"
                    ));
                }
            }
            Some(kind) => {
                if first_pty.is_some() {
                    out.push(format!("{site} (opens a PTY but is classed {kind})"));
                }
            }
            None => out.push(format!("{site} (autonomous row with no spawn kind)")),
        }
    }
    out
}

/// The violation text for a `pty` site with no gate call.
const NO_GATE_CALL: &str = "(a pty site whose own body calls no unattended_spawn_gate entry point)";

/// The call that carries a route's facts. `stamp` is checked in the SITE's body;
/// `agentic` there or in a hop the site calls into (a shared launch body such as
/// `open_ai_session`); `record` in the facts fn's.
fn run_facts_route_tokens(route: &str) -> Option<&'static [&'static str]> {
    match route {
        "stamp" => Some(&["stamp_spawn_facts("]),
        "agentic" => Some(&["register_session_in(", "agentic_headless_start("]),
        "record" => Some(&["spawn: Some("]),
        _ => None,
    }
}

/// Autonomous / operator rows whose `facts` column does not hold against the
/// source (plan `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
/// Phase 4). PURE over the sources. A row says how the session it launches
/// reaches the run ledger: `<route> <origins> [@ hops]`, or `none: <reason>`.
fn sites_missing_run_facts(sources: &Sources, rows: &Rows) -> Vec<String> {
    let mut out = Vec::new();
    let wire_to_variant: BTreeMap<&str, String> = crate::coord_drain_state::SpawnOrigin::ALL
        .iter()
        .map(|o| (o.as_wire(), format!("{o:?}")))
        .collect();
    for ((file, func), row) in rows
        .iter()
        .filter(|(_, r)| r.class == "autonomous" || r.class == "operator")
    {
        let site = format!("{file}:{func}");
        let Some(facts) = row
            .facts
            .as_deref()
            .map(str::trim)
            .filter(|f| !f.is_empty())
        else {
            out.push(format!("{site} (no facts column)"));
            continue;
        };
        if let Some(reason) = facts.strip_prefix("none:") {
            if reason.trim().len() < 20 {
                out.push(format!("{site} (`none:` must say why — got {reason:?})"));
            }
            continue;
        }
        let (head, hops) = match facts.split_once('@') {
            Some((h, chain)) => (
                h.trim(),
                chain.split('>').map(str::trim).collect::<Vec<_>>(),
            ),
            None => (facts, Vec::new()),
        };
        let Some((route, origins)) = head.split_once(char::is_whitespace) else {
            out.push(format!(
                "{site} (facts {facts:?} is not `<route> <origins>`)"
            ));
            continue;
        };
        let Some(route_tokens) = run_facts_route_tokens(route) else {
            out.push(format!("{site} (unknown facts route {route:?})"));
            continue;
        };
        let Some(site_body) = sources.get(file).and_then(|s| fn_body(s, func)) else {
            out.push(format!("{site} (site fn not found)"));
            continue;
        };
        if hops.iter().any(|h| h.is_empty()) {
            out.push(format!("{site} (empty hop in {facts:?})"));
            continue;
        }
        let body_of = |(f, name): (&str, &str)| sources.get(f).and_then(|s| fn_body(s, name));
        // The facts fn: the last hop, else the site itself.
        let facts_body = match hops.last().map(|h| resolve_hop(h, file)) {
            Some(hop) => match body_of(hop) {
                Some(b) => b,
                None => {
                    out.push(format!("{site} (facts fn {}:{} not found)", hop.0, hop.1));
                    continue;
                }
            },
            None => site_body.clone(),
        };
        // The hops are a real chain, connected to the site.
        let mut called_hop_bodies: Vec<String> = Vec::new();
        if !hops.is_empty() {
            let chain: Vec<(&str, &str)> = hops.iter().map(|h| resolve_hop(h, file)).collect();
            let broken = chain.windows(2).find_map(|pair| {
                let calls = body_of(pair[0])
                    .is_some_and(|b| token_re(&format!("{}(", pair[1].1)).is_match(&b));
                (!calls).then(|| format!("{} does not call {}", pair[0].1, pair[1].1))
            });
            if let Some(why) = broken {
                out.push(format!("{site} (facts chain broken: {why})"));
                continue;
            }
            let site_calls_first = token_re(&format!("{}(", chain[0].1)).is_match(&site_body);
            let a_hop_calls_site = chain
                .iter()
                .any(|&h| body_of(h).is_some_and(|b| token_re(&format!("{func}(")).is_match(&b)));
            if !site_calls_first && !a_hop_calls_site {
                out.push(format!(
                    "{site} (facts chain is not connected to the site: neither calls the other)"
                ));
                continue;
            }
            if site_calls_first {
                called_hop_bodies = chain.iter().filter_map(|&h| body_of(h)).collect();
            }
        }
        // The route's carrying call.
        let carries = |body: &String| route_tokens.iter().any(|t| body.contains(t));
        let carried = match route {
            "record" => carries(&facts_body),
            "agentic" => carries(&site_body) || called_hop_bodies.iter().any(carries),
            _ => carries(&site_body),
        };
        if !carried {
            out.push(format!(
                "{site} (route `{route}` needs one of {route_tokens:?} — the facts never reach the run ledger)"
            ));
            continue;
        }
        // The facts themselves, with every declared origin.
        if !facts_body.contains("SpawnFacts::new(") {
            out.push(format!("{site} (no `SpawnFacts::new(` in the facts fn)"));
            continue;
        }
        for origin in origins.split('+').map(str::trim) {
            if origin == "caller" {
                if !facts_body.contains("SpawnFacts::new(origin") {
                    out.push(format!(
                        "{site} (origin `caller` needs `SpawnFacts::new(origin` in the facts fn)"
                    ));
                }
                continue;
            }
            let Some(variant) = wire_to_variant.get(origin) else {
                out.push(format!(
                    "{site} ({origin:?} is not a SpawnOrigin wire name)"
                ));
                continue;
            };
            if !facts_body.contains(&format!("SpawnOrigin::{variant}")) {
                out.push(format!(
                    "{site} (declares origin {origin} but the facts fn never names SpawnOrigin::{variant})"
                ));
            }
        }
    }
    out
}

/// Operator rows that are not a `#[tauri::command]`.
fn operator_sites_not_tauri_commands(sources: &Sources, rows: &Rows) -> Vec<String> {
    let decl = fn_decl_re();
    rows.iter()
        .filter(|(_, r)| r.class == "operator")
        .filter_map(|((file, func), _)| {
            let src = sources.get(file)?;
            let lines: Vec<&str> = src.lines().collect();
            let at = lines
                .iter()
                .position(|l| decl.captures(l).is_some_and(|c| &c[2] == func));
            // Only the attribute/doc block directly above the declaration: a
            // blank or code line ends it, so a neighbouring fn's attribute
            // never counts.
            let is_command = at.is_some_and(|i| {
                lines[..i]
                    .iter()
                    .rev()
                    .take_while(|l| {
                        let t = l.trim_start();
                        t.starts_with("#[") || t.starts_with("///")
                    })
                    .any(|l| l.trim_start().starts_with("#[tauri::command"))
            });
            (!is_command).then(|| format!("{file}:{func}"))
        })
        .collect()
}

/// The roster's `operator` rows as `(file, fn)`, for controls that live in the
/// module they guard rather than here. `#[cfg(test)]` like the rest of this
/// module, so it compiles into no shipped binary.
pub(crate) fn operator_rows() -> Vec<(String, String)> {
    load_rows()
        .into_iter()
        .filter(|(_, r)| r.class == "operator")
        .map(|((file, func), _)| (file, func))
        .collect()
}

/// The property that actually makes `operator` SAFE: an automation cannot
/// borrow the door. Being a `#[tauri::command]` is necessary and nowhere near
/// sufficient — `spawn_worker_session` was a `#[tauri::command]`, passed
/// [`operator_sites_not_tauri_commands`] for months, and was reachable the whole
/// time over `POST /ui-bridge/invoke/spawn_worker_session`, which starts a
/// `claude` PTY with `--dangerously-skip-permissions`. The UI Bridge invoke
/// allowlist is the borrow route, so every `operator` row must be absent from it.
///
/// Both of those doors were deleted by Phase 4 of
/// `2026-09-12-consolidate-local-orchestration-onto-conductor`, so neither name
/// resolves any more — the history is kept because it is the reason this check
/// exists, not because the sites do.
///
/// Derived from the ROSTER rather than a hardcoded name list, because a list of
/// eight cannot catch the ninth: any surviving `operator` row is one allowlist
/// entry away from exactly the same hole, and this returns it the moment that
/// entry is added.
fn operator_sites_reachable_by_an_automation(rows: &Rows) -> Vec<String> {
    rows.iter()
        .filter(|(_, r)| r.class == "operator")
        .filter(|((_, func), _)| crate::ui_bridge_invoke::is_allowlisted(func))
        .map(|((file, func), _)| format!("{file}:{func}"))
        .collect()
}

fn parse_sites(text: &str) -> Rows {
    let mut out = BTreeMap::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cells: Vec<&str> = line.splitn(4, '|').map(str::trim).collect();
        assert_eq!(
            cells.len(),
            4,
            "runner_spawn_sites.txt:{}: expected `file | fn | class | detail [| kind] [| facts]`, got {line:?}",
            n + 1
        );
        assert!(
            CLASSES.contains(&cells[2]),
            "runner_spawn_sites.txt:{}: class {:?} is not one of {CLASSES:?}",
            n + 1,
            cells[2]
        );
        // The run-ledger facts column is the LAST column of every row that
        // LAUNCHES a session (autonomous / operator), and of no other; their
        // detail may contain a `|`, so other rows are not split.
        let launches = cells[2] == "autonomous" || cells[2] == "operator";
        let facts = if launches {
            let (rest, facts) = cells[3].rsplit_once('|').unwrap_or_else(|| {
                panic!(
                    "runner_spawn_sites.txt:{}: a {} row must state the `facts` column \
                     (its last column)",
                    n + 1,
                    cells[2]
                )
            });
            let facts = facts.trim();
            assert!(
                !facts.is_empty(),
                "runner_spawn_sites.txt:{}: a {} row must state the `facts` column",
                n + 1,
                cells[2]
            );
            cells[3] = rest.trim();
            Some(facts.to_string())
        } else {
            None
        };
        // An autonomous row carries the spawn kind before its facts; no other row
        // does.
        let kind = if cells[2] == "autonomous" {
            let (detail, kind) = cells[3].rsplit_once('|').unwrap_or_else(|| {
                panic!(
                    "runner_spawn_sites.txt:{}: an autonomous row needs the spawn kind \
                     ({SPAWN_KINDS:?}) before its facts: \
                     `file | fn | autonomous | chain | kind | facts`",
                    n + 1
                )
            });
            let kind = kind.trim();
            assert!(
                SPAWN_KINDS.contains(&kind),
                "runner_spawn_sites.txt:{}: spawn kind {kind:?} is not one of {SPAWN_KINDS:?}",
                n + 1
            );
            cells[3] = detail.trim();
            Some(kind.to_string())
        } else {
            None
        };
        assert!(
            !cells[3].is_empty(),
            "runner_spawn_sites.txt:{}: empty detail",
            n + 1
        );
        if cells[2] == "exempt" || cells[2] == "helper" {
            assert_ne!(
                cells[3],
                "-",
                "runner_spawn_sites.txt:{}: an {} row must say {}",
                n + 1,
                cells[2],
                if cells[2] == "exempt" {
                    "why"
                } else {
                    "its call token"
                }
            );
        }
        let prev = out.insert(
            (cells[0].to_string(), cells[1].to_string()),
            Row {
                class: cells[2].to_string(),
                detail: cells[3].to_string(),
                kind,
                facts,
            },
        );
        assert!(
            prev.is_none(),
            "runner_spawn_sites.txt:{}: duplicate row",
            n + 1
        );
    }
    out
}

fn load_rows() -> Rows {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(SITES_REL);
    parse_sites(&std::fs::read_to_string(path).expect("read runner_spawn_sites.txt"))
}

#[test]
fn every_spawn_site_is_listed_and_no_row_is_a_ghost() {
    let sources = load_sources();
    let rows = load_rows();
    let found = scan_sites(&sources, &rows);
    // Per-PRIMITIVE coverage, not one lump total. A single floor degrades
    // quietly: a regex that stops matching a whole family (a receiver rename, a
    // moved primitive) keeps the total up on the other families and the scan
    // still reads green while it has gone blind to a whole class.
    let sources_for_count = &sources;
    let blind: Vec<&str> = primitive_families()
        .into_iter()
        .filter(|(_, res)| scan_calls(sources_for_count, res).is_empty())
        .map(|(name, _)| name)
        .collect();
    assert!(
        blind.is_empty(),
        "these spawn primitives matched NOTHING — the regex has gone blind to a whole \
         family, and the other families keep the total up so a lump floor would not \
         have said so: {blind:?}"
    );
    assert!(
        found.len() >= 20,
        "found only {} spawn sites — scan broken?",
        found.len()
    );
    let listed: BTreeSet<(String, String)> = rows.keys().cloned().collect();
    let unlisted: Vec<_> = found.difference(&listed).collect();
    assert!(
        unlisted.is_empty(),
        "spawn sites with no runner_spawn_sites.txt row — declare `file | fn | class | detail` \
         (autonomous sites must pass the coord device drain gate): {unlisted:#?}"
    );
    let ghosts: Vec<_> = listed.difference(&found).collect();
    assert!(
        ghosts.is_empty(),
        "rows naming no current spawn site — delete them: {ghosts:#?}"
    );
}

#[test]
fn every_autonomous_site_passes_the_drain_gate() {
    let rows = load_rows();
    assert!(
        rows.values().filter(|r| r.class == "autonomous").count() >= 25,
        "too few autonomous rows — the guard would be vacuous"
    );
    let violations = autonomous_sites_bypassing_the_gate(&load_sources(), &rows);
    assert!(
        violations.is_empty(),
        "autonomous spawn sites that bypass the coord device drain gate: {violations:#?}"
    );
}

#[test]
fn every_autonomous_terminal_site_passes_the_unattended_spawn_gate() {
    let rows = load_rows();
    let pty_rows: Vec<_> = rows
        .iter()
        .filter(|(_, r)| r.class == "autonomous" && r.kind.as_deref() == Some("pty"))
        .map(|((file, func), _)| format!("{file}:{func}"))
        .collect();
    assert!(
        pty_rows.len() >= 10,
        "only {} autonomous pty rows — the guard would be vacuous: {pty_rows:#?}",
        pty_rows.len()
    );
    let violations =
        autonomous_terminal_sites_bypassing_the_unattended_gate(&load_sources(), &rows);
    assert!(
        violations.is_empty(),
        "autonomous PTY spawn sites that bypass the unattended spawn gate (call \
         `unattended_spawn_gate::admit` or `admit_or_defer` immediately before the PTY \
         create, or `check_request` at a request door and `.commit().await` its slot before \
         the PTY, with the drain read before the gate), or rows whose spawn kind is wrong: \
         {violations:#?}"
    );
}

/// Mutation twin: take the gate call out of the continuation terminal path and
/// the guard must go red on exactly that row.
#[test]
fn removing_the_unattended_gate_from_run_continuation_terminal_fails_the_guard() {
    let mut sources = load_sources();
    let rows = load_rows();
    let file = "agent_runtime.rs".to_string();
    let src = sources.get(&file).expect("agent_runtime.rs").clone();
    let fn_at = src
        .find("async fn run_continuation_terminal(")
        .expect("run_continuation_terminal exists");
    let (head, tail) = (
        src.get(..fn_at).expect("head"),
        src.get(fn_at..).expect("tail"),
    );
    assert!(
        tail.contains("unattended_spawn_gate::admit("),
        "fixture: run_continuation_terminal must call the gate"
    );
    let mutated = format!(
        "{head}{}",
        tail.replacen("unattended_spawn_gate::admit(", "removed_gate::admit(", 1)
    );
    sources.insert(file, mutated);
    assert_eq!(
        autonomous_terminal_sites_bypassing_the_unattended_gate(&sources, &rows),
        vec![format!(
            "agent_runtime.rs:run_continuation_terminal {NO_GATE_CALL}"
        )],
        "exactly the mutated site must be reported"
    );
}

#[test]
fn an_ungated_pty_site_and_a_pty_site_classed_headless_fail_the_unattended_guard() {
    let mut sources = BTreeMap::new();
    sources.insert(
        "x.rs".to_string(),
        "async fn gated(tm: &T) {\n    crate::unattended_spawn_gate::admit(o, w, k).await;\n    tm.create(a);\n}\n\
         async fn ungated(tm: &T) {\n    tm.create(a);\n}\n\
         async fn imported_only(tm: &T) {\n    use crate::unattended_spawn_gate::admit;\n    tm.create(a);\n}\n\
         async fn mislabelled() {\n    spawn_resumed_pane(&app, &tm, &r, spec);\n}\n\
         async fn honest_headless() {\n    spawn_claude_child(a, b);\n}\n"
            .to_string(),
    );
    let row = |kind: &str| Row {
        class: "autonomous".into(),
        detail: "-".into(),
        kind: Some(kind.into()),
        facts: None,
    };
    let mut rows = BTreeMap::new();
    rows.insert(("x.rs".into(), "gated".into()), row("pty"));
    rows.insert(("x.rs".into(), "ungated".into()), row("pty"));
    rows.insert(("x.rs".into(), "imported_only".into()), row("pty"));
    rows.insert(("x.rs".into(), "mislabelled".into()), row("headless"));
    rows.insert(("x.rs".into(), "honest_headless".into()), row("headless"));
    assert_eq!(
        autonomous_terminal_sites_bypassing_the_unattended_gate(&sources, &rows),
        vec![
            format!("x.rs:imported_only {NO_GATE_CALL}"),
            "x.rs:mislabelled (opens a PTY but is classed headless)".to_string(),
            format!("x.rs:ungated {NO_GATE_CALL}"),
        ]
    );
}

/// Mutation fixtures for the stricter rules: each site below fools a check that
/// only asks "does the body name `unattended_spawn_gate::`?", and each must be
/// reported for its own reason; the two honest sites must pass.
#[test]
fn a_gate_call_that_is_wrong_discarded_late_nested_operator_or_uncommitted_fails_the_guard() {
    let mut sources = BTreeMap::new();
    sources.insert(
        "x.rs".to_string(),
        [
            "async fn honest_admit(tm: &T) {",
            "    crate::unattended_spawn_gate::admit(o, w, k).await;",
            "    tm.create(a);",
            "}",
            "async fn honest_request(tm: &T) {",
            "    let slot = match crate::unattended_spawn_gate::check_request(o, w, k) {",
            "        Ok(slot) => slot,",
            "        Err(_) => return,",
            "    };",
            "    slot.commit().await;",
            "    tm.create(a);",
            "}",
            "async fn wrong_fn(tm: &T) {",
            "    let _ = crate::unattended_spawn_gate::health_json();",
            "    tm.create(a);",
            "}",
            "async fn discarded(tm: &T) {",
            "    let _ = crate::unattended_spawn_gate::check_request(o, w, k);",
            "    tm.create(a);",
            "}",
            "async fn bare_defer(tm: &T) {",
            "    crate::unattended_spawn_gate::admit_or_defer(o, w, k, d).await;",
            "    tm.create(a);",
            "}",
            "async fn operator(tm: &T) {",
            "    crate::unattended_spawn_gate::admit(SpawnOrigin::OperatorTerminal, w, k).await;",
            "    tm.create(a);",
            "}",
            "async fn late(tm: &T) {",
            "    tm.create(a);",
            "    crate::unattended_spawn_gate::admit(o, w, k).await;",
            "}",
            "async fn nested(tm: &T) {",
            "    fn inner() {",
            "        crate::unattended_spawn_gate::admit(o, w, k);",
            "    }",
            "    tm.create(a);",
            "}",
            "async fn uncommitted(tm: &T) {",
            "    let slot = match crate::unattended_spawn_gate::check_request(o, w, k) {",
            "        Ok(slot) => slot,",
            "        Err(_) => return,",
            "    };",
            "    db.commit();",
            "    tm.create(a);",
            "}",
            "async fn unawaited_commit(tm: &T) {",
            "    let slot = match crate::unattended_spawn_gate::check_request(o, w, k) {",
            "        Ok(slot) => slot,",
            "        Err(_) => return,",
            "    };",
            "    let _pending = slot.commit();",
            "    tm.create(a);",
            "}",
            "async fn drain_first(tm: &T) {",
            "    if !drain_gate_for_work(o, k).allows() {",
            "        return;",
            "    }",
            "    crate::unattended_spawn_gate::admit(o, w, k).await;",
            "    tm.create(a);",
            "}",
            "async fn drain_after(tm: &T) {",
            "    crate::unattended_spawn_gate::admit(o, w, k).await;",
            "    if !drain_gate_for_work(o, k).allows() {",
            "        return;",
            "    }",
            "    tm.create(a);",
            "}",
            "async fn headless_transport(transport: &P) {",
            "    let h = transport.start(&spec)?;",
            "}",
            "async fn na_registry(registry: &R) {",
            "    let child = registry.start(spec)?;",
            "}",
            "",
        ]
        .join("\n"),
    );
    let row = |kind: &str| Row {
        class: "autonomous".into(),
        detail: "-".into(),
        kind: Some(kind.into()),
        facts: None,
    };
    let mut rows = BTreeMap::new();
    for f in [
        "honest_admit",
        "honest_request",
        "wrong_fn",
        "discarded",
        "bare_defer",
        "operator",
        "late",
        "nested",
        "uncommitted",
        "unawaited_commit",
        "drain_first",
        "drain_after",
    ] {
        rows.insert(("x.rs".to_string(), f.to_string()), row("pty"));
    }
    rows.insert(
        ("x.rs".into(), "headless_transport".into()),
        row("headless"),
    );
    rows.insert(("x.rs".into(), "na_registry".into()), row("n/a"));
    assert_eq!(
        autonomous_terminal_sites_bypassing_the_unattended_gate(&sources, &rows),
        vec![
            "x.rs:bare_defer (discards the result of unattended_spawn_gate::admit_or_defer()"
                .to_string(),
            "x.rs:discarded (discards the result of unattended_spawn_gate::check_request()"
                .to_string(),
            "x.rs:drain_after (reads coord's drain after the unattended gate)".to_string(),
            "x.rs:headless_transport (opens a PTY but is classed headless)".to_string(),
            "x.rs:late (opens its PTY before the unattended gate)".to_string(),
            "x.rs:na_registry (opens a PTY but is classed n/a)".to_string(),
            format!("x.rs:nested {NO_GATE_CALL}"),
            "x.rs:operator (passes SpawnOrigin::OperatorTerminal to the unattended gate)"
                .to_string(),
            "x.rs:unawaited_commit (never commits its check_request slot before the PTY)"
                .to_string(),
            "x.rs:uncommitted (never commits its check_request slot before the PTY)".to_string(),
            format!("x.rs:wrong_fn {NO_GATE_CALL}"),
        ]
    );
}

#[test]
fn an_autonomous_row_needs_a_known_spawn_kind_and_other_rows_take_none() {
    let rows = parse_sites(
        "a.rs | f | autonomous | f | pty | stamp steward\n\
         b.rs | g | exempt | why | with a bar\n\
         c.rs | h | operator | - | stamp operator\n",
    );
    let key = |file: &str, func: &str| (file.to_string(), func.to_string());
    assert_eq!(rows[&key("a.rs", "f")].kind.as_deref(), Some("pty"));
    assert_eq!(rows[&key("a.rs", "f")].detail, "f");
    assert_eq!(
        rows[&key("a.rs", "f")].facts.as_deref(),
        Some("stamp steward"),
        "the facts column is the last one, after the kind"
    );
    let operator = &rows[&key("c.rs", "h")];
    assert_eq!(operator.kind, None);
    assert_eq!(operator.detail, "-");
    assert_eq!(operator.facts.as_deref(), Some("stamp operator"));
    let exempt = &rows[&key("b.rs", "g")];
    assert_eq!(exempt.kind, None);
    assert_eq!(exempt.facts, None);
    assert_eq!(
        exempt.detail, "why | with a bar",
        "a non-autonomous detail is not split"
    );
    for bad in [
        "a.rs | f | autonomous | f\n",
        "a.rs | f | autonomous | f | pty\n",
        "a.rs | f | autonomous | f | stamp steward\n",
        "a.rs | f | autonomous | f | gpu | stamp steward\n",
        "c.rs | h | operator | -\n",
    ] {
        assert!(
            std::panic::catch_unwind(|| parse_sites(bad)).is_err(),
            "must be refused: {bad:?}"
        );
    }
}

/// Every row that launches a session states how that session reaches the run
/// ledger with its spawn facts, and the statement holds against the source
/// (plan `2026-10-23-session-duration-by-work-type-and-per-device-session-load`,
/// Phase 4).
#[test]
fn every_launching_site_states_its_run_facts() {
    let rows = load_rows();
    let launching = rows
        .values()
        .filter(|r| r.class == "autonomous" || r.class == "operator")
        .count();
    let covered = rows
        .values()
        .filter(|r| r.facts.as_deref().is_some_and(|f| !f.starts_with("none:")))
        .count();
    assert!(
        launching >= 25 && covered >= 15,
        "too few launching rows ({launching}) or covered ones ({covered}) — vacuous"
    );
    let violations = sites_missing_run_facts(&load_sources(), &rows);
    assert!(
        violations.is_empty(),
        "launch sites whose run-ledger facts do not hold: {violations:#?}"
    );
}

/// Mutation twin: remove the facts stamp from the operator's "new terminal"
/// and the guard goes red on exactly that row.
#[test]
fn removing_the_facts_stamp_from_terminal_create_fails_the_guard() {
    let mut sources = load_sources();
    let rows = load_rows();
    let file = "commands/terminal.rs".to_string();
    let src = sources.get(&file).expect("commands/terminal.rs").clone();
    let fn_at = src
        .find("pub async fn terminal_create(")
        .expect("terminal_create exists");
    let marker = "stamp_spawn_facts(";
    let at = src
        .get(fn_at..)
        .and_then(|rest| rest.find(marker))
        .map(|m| fn_at + m)
        .expect("terminal_create stamps its run facts");
    let mutated = format!(
        "{}removed_stamp({}",
        src.get(..at).expect("prefix"),
        src.get(at + marker.len()..).expect("suffix")
    );
    sources.insert(file, mutated);
    let violations = sites_missing_run_facts(&sources, &rows);
    assert_eq!(
        violations.len(),
        1,
        "exactly the mutated row: {violations:#?}"
    );
    assert!(
        violations[0].starts_with("commands/terminal.rs:terminal_create (route `stamp`"),
        "{violations:#?}"
    );
}

/// The checker's other arms, on synthetic rows: a wrong origin, an unconnected
/// hop, a reasonless `none:`, a missing fn, and the `caller` form passing.
#[test]
fn a_wrong_origin_a_broken_hop_or_a_bare_none_fails_the_run_facts_guard() {
    let mut sources = BTreeMap::new();
    sources.insert(
        "x.rs".to_string(),
        "fn good() {\n    stamp_spawn_facts(a, t, SpawnFacts::new(SpawnOrigin::Steward), s);\n}\n\
         fn wrong_origin() {\n    stamp_spawn_facts(a, t, SpawnFacts::new(SpawnOrigin::Steward), s);\n}\n\
         fn via_hop() {\n    stamp_spawn_facts(a, t, facts_of(), s);\n}\n\
         fn facts_of() -> F {\n    SpawnFacts::new(SpawnOrigin::Respawn)\n}\n\
         fn unconnected() {\n    stamp_spawn_facts(a, t, f, s);\n}\n\
         fn by_caller(origin: O) {\n    stamp_spawn_facts(a, t, SpawnFacts::new(origin), s);\n}\n\
         fn shared_body() {\n    register_session_in(SpawnFacts::new(SpawnOrigin::OperatorChat));\n}\n\
         fn via_shared_body() {\n    shared_body();\n}\n\
         fn unregistered_body() {\n    SpawnFacts::new(SpawnOrigin::OperatorChat);\n}\n\
         fn via_unregistered_body() {\n    unregistered_body();\n}\n\
         fn called_by_registrar() {\n    spawn();\n}\n\
         fn registrar() {\n    register_session_in(SpawnFacts::new(SpawnOrigin::OperatorChat));\n    called_by_registrar();\n}\n"
            .to_string(),
    );
    let row = |facts: &str| Row {
        class: "autonomous".into(),
        detail: "-".into(),
        kind: None,
        facts: Some(facts.into()),
    };
    let mut rows = BTreeMap::new();
    rows.insert(("x.rs".into(), "good".into()), row("stamp steward"));
    rows.insert(("x.rs".into(), "wrong_origin".into()), row("stamp respawn"));
    rows.insert(
        ("x.rs".into(), "via_hop".into()),
        row("stamp respawn @ facts_of"),
    );
    rows.insert(
        ("x.rs".into(), "unconnected".into()),
        row("stamp respawn @ facts_of"),
    );
    rows.insert(("x.rs".into(), "by_caller".into()), row("stamp caller"));
    // `agentic` holds through a shared body the site calls INTO that registers
    // the session; not through one that never registers it, nor through a hop
    // that merely calls the site.
    rows.insert(
        ("x.rs".into(), "via_shared_body".into()),
        row("agentic operator_chat @ shared_body"),
    );
    rows.insert(
        ("x.rs".into(), "via_unregistered_body".into()),
        row("agentic operator_chat @ unregistered_body"),
    );
    rows.insert(
        ("x.rs".into(), "called_by_registrar".into()),
        row("agentic operator_chat @ registrar"),
    );
    rows.insert(("x.rs".into(), "bare_none".into()), row("none: x"));
    rows.insert(("x.rs".into(), "bad_name".into()), row("stamp steward"));
    let mut got = sites_missing_run_facts(&sources, &rows);
    got.sort();
    assert_eq!(
        got,
        vec![
            "x.rs:bad_name (site fn not found)".to_string(),
            "x.rs:bare_none (`none:` must say why — got \" x\")".to_string(),
            "x.rs:called_by_registrar (route `agentic` needs one of [\"register_session_in(\", \"agentic_headless_start(\"] — the facts never reach the run ledger)"
                .to_string(),
            "x.rs:unconnected (facts chain is not connected to the site: neither calls the other)"
                .to_string(),
            "x.rs:via_unregistered_body (route `agentic` needs one of [\"register_session_in(\", \"agentic_headless_start(\"] — the facts never reach the run ledger)"
                .to_string(),
            "x.rs:wrong_origin (declares origin respawn but the facts fn never names SpawnOrigin::Respawn)"
                .to_string(),
        ]
    );
}

#[test]
fn every_operator_site_is_a_tauri_command() {
    let rows = load_rows();
    let violations = operator_sites_not_tauri_commands(&load_sources(), &rows);
    assert!(
        violations.is_empty(),
        "`operator` is reserved for the runner UI's own Tauri commands (D3) — an HTTP or \
         relay door is autonomous: {violations:#?}"
    );

    // …and the property that being a Tauri command does NOT give you. Asserted
    // here, beside the weaker one, so an `operator` row cannot be defended by
    // the necessary condition alone.
    let borrowable = operator_sites_reachable_by_an_automation(&rows);
    assert!(
        borrowable.is_empty(),
        "an `operator` row is on the UI Bridge invoke allowlist, so an automation can \
         borrow it and spawn on a drained device — either gate it and reclassify it \
         `autonomous`, or take it off the allowlist: {borrowable:#?}"
    );
}

/// The mutation twin for the control above: a row that IS allowlisted must be
/// returned, or the check is vacuous. `spawn_worker_session` was the real case
/// the review found and was this fixture until Phase 4 deleted the command; the
/// fixture is now `terminal_set_title`, which is allowlisted today. It is NOT an
/// `operator` row in the real roster — the row below is synthetic, and asserts
/// what the check WOULD say if a live allowlisted command were classed
/// `operator`, exactly as it would have said of `spawn_worker_session`.
#[test]
fn an_allowlisted_operator_row_is_caught() {
    assert!(
        crate::ui_bridge_invoke::is_allowlisted("terminal_set_title"),
        "fixture: terminal_set_title must stay allowlisted — pick another allowlisted \
         command here if it is ever removed, or this check goes vacuous"
    );
    let mut rows: Rows = BTreeMap::new();
    rows.insert(
        (
            "commands/terminal.rs".to_string(),
            "terminal_set_title".to_string(),
        ),
        Row {
            class: "operator".to_string(),
            detail: "-".to_string(),
            kind: None,
            facts: None,
        },
    );
    assert_eq!(
        operator_sites_reachable_by_an_automation(&rows),
        vec!["commands/terminal.rs:terminal_set_title".to_string()],
        "an allowlisted `operator` row must be reported"
    );

    // And a row that is NOT allowlisted passes, so the check is not "always red".
    // `terminal_create` is a real `operator` row and is deliberately off the
    // allowlist — which is the property the control above enforces.
    assert!(
        !crate::ui_bridge_invoke::is_allowlisted("terminal_create"),
        "fixture: terminal_create must stay OFF the allowlist"
    );
    let mut clean: Rows = BTreeMap::new();
    clean.insert(
        (
            "commands/terminal.rs".to_string(),
            "terminal_create".to_string(),
        ),
        Row {
            class: "operator".to_string(),
            detail: "-".to_string(),
            kind: None,
            facts: None,
        },
    );
    assert!(operator_sites_reachable_by_an_automation(&clean).is_empty());
}

/// Mutation check: delete the gate call from the steward start path and the
/// guard must go red on exactly that row.
#[test]
#[expect(
    clippy::string_slice,
    reason = "legacy str byte slice — migrate to str::get / char_indices / str_utils::truncate_str; plan 2026-09-14-runner-str-byte-slice-class-has-no-lint-gate"
)]
fn removing_the_drain_gate_from_start_steward_fails_the_guard() {
    let mut sources = load_sources();
    let rows = load_rows();
    let file = "mcp/steward.rs".to_string();
    let src = sources.get(&file).expect("mcp/steward.rs").clone();
    let marker = "drain_gate_for_work(";
    let at = src
        .find("async fn start_steward(")
        .and_then(|fn_at| src[fn_at..].find(marker).map(|m| fn_at + m))
        .expect("start_steward calls drain_gate_for_work");
    let mutated = format!("{}removed_gate({}", &src[..at], &src[at + marker.len()..]);
    sources.insert(file, mutated);
    assert_eq!(
        autonomous_sites_bypassing_the_gate(&sources, &rows),
        vec!["mcp/steward.rs:start_steward (no drain gate call in start_steward)".to_string()],
        "exactly the mutated site must be reported"
    );
}

#[test]
fn a_new_primitive_caller_and_a_helper_caller_are_found_but_test_modules_are_not() {
    let mut sources = BTreeMap::new();
    sources.insert(
        "new_door.rs".to_string(),
        "pub async fn open_door(tm: &T) {\n    let _ = tm\n        .create(a, b);\n}\n\
         fn recipe() {\n    let _ = ClaudeSession::spawn(x);\n}\n\
         fn uses_recipe() {\n    recipe();\n}\n\
         #[cfg(test)]\nmod tests {\n    fn t() { recipe(); tm.create(a); }\n}\n"
            .to_string(),
    );
    let mut rows = BTreeMap::new();
    rows.insert(
        ("new_door.rs".to_string(), "recipe".to_string()),
        Row {
            class: "helper".into(),
            detail: "recipe(".into(),
            kind: None,
            facts: None,
        },
    );
    let found: Vec<_> = scan_sites(&sources, &rows).into_iter().collect();
    assert_eq!(
        found,
        vec![
            ("new_door.rs".to_string(), "open_door".to_string()),
            ("new_door.rs".to_string(), "recipe".to_string()),
            ("new_door.rs".to_string(), "uses_recipe".to_string()),
        ]
    );
}

/// A test module in a file of its own is skipped like an inline one, and so is
/// its child. A production module, and a file declared both ways, is scanned.
#[test]
fn a_test_module_in_its_own_file_is_not_a_spawn_site() {
    let spawn = "fn go() {\n    ClaudeSession::spawn(x);\n}\n";
    let sources: Sources = [
        (
            "door.rs",
            "mod real;\n#[cfg(test)]\n#[allow(dead_code)]\nmod tests;\nmod after;\n".to_string(),
        ),
        ("door/real.rs", spawn.to_string()),
        ("door/tests.rs", format!("mod fixtures;\n{spawn}")),
        ("door/tests/fixtures.rs", spawn.to_string()),
        ("door/after.rs", spawn.to_string()),
        ("lib.rs", "#[cfg(test)]\nmod shared;\n".to_string()),
        ("main.rs", "mod shared;\n".to_string()),
        ("shared.rs", spawn.to_string()),
    ]
    .into_iter()
    .map(|(file, src)| (file.to_string(), src))
    .collect();
    let found: Vec<_> = scan_sites(&sources, &BTreeMap::new())
        .into_iter()
        .map(|(file, _)| file)
        .collect();
    assert_eq!(found, vec!["door/after.rs", "door/real.rs", "shared.rs"]);
}

/// A file is scanned, never skipped, when production code may declare it in a
/// way the scan does not resolve, or when no test attribute reaches it.
#[test]
fn a_file_production_code_may_declare_is_never_skipped_as_a_test_module() {
    let spawn = "fn go() {\n    ClaudeSession::spawn(x);\n}\n";
    let test_decl = "#[cfg(test)]\nmod t;\n";
    for (why, door, main) in [
        (
            "an attribute on its item's line",
            "#[cfg(test)] use x::Y;\nmod t;\n",
            "",
        ),
        ("a compound cfg", "#[cfg(any(test, unix))]\nmod t;\n", ""),
        (
            "a test module moved by #[path]",
            "#[cfg(test)]\n#[path = \"u.rs\"]\nmod t;\n",
            "",
        ),
        (
            "a production #[path]",
            test_decl,
            "#[path = \"./door/t.rs\"]\nmod other;\n",
        ),
        (
            "a production path on a line of its own",
            test_decl,
            "#[cfg_attr(\n    unix,\n    path = \"door/t.rs\"\n)]\nmod other;\n",
        ),
        (
            "a production inline module",
            test_decl,
            "mod door {\n    pub mod t;\n}\n",
        ),
        (
            "a restricted visibility",
            "#[cfg(test)]\nmod t;\n#[cfg(unix)]\npub(in crate::a) mod t;\n",
            "",
        ),
    ] {
        let sources: Sources = [("door.rs", door), ("main.rs", main), ("door/t.rs", spawn)]
            .into_iter()
            .map(|(file, src)| (file.to_string(), src.to_string()))
            .collect();
        let found = scan_sites(&sources, &BTreeMap::new());
        assert!(
            found.contains(&("door/t.rs".to_string(), "go".to_string())),
            "{why}: the spawn site was skipped"
        );
    }
}

/// The test-module span ends at the `mod` line's own-indentation `}` — not
/// where a raw brace count returns to zero, which braces inside string and
/// char literals throw off (they closed `terminal/spawn_refusal.rs`'s test
/// module early and reported its fixtures as unlisted spawn sites).
#[test]
fn a_test_module_span_ignores_braces_in_literals_and_ends_at_its_own_closer() {
    let src = "#[cfg(test)]\nmod tests {\n    fn lex(b: u8) {\n        match b {\n            \
               b'\x7b' => emit(b\"\x7b\"),\n            _ => {}\n        }\n        \
               let _ = \"}\\n}\\n\";\n        tm.create(a);\n    }\n} // mod tests\n\
               fn prod() {\n    tm.create(b);\n}\n\
               #[cfg(test)]\nmod one_line { fn t() { tm.create(c); } } // one line\n\
               fn prod2() {\n    tm.create(d);\n}\n";
    let lines: Vec<&str> = src.lines().collect();
    assert_eq!(test_spans(&lines), vec![(1, 11), (15, 16)]);
    let sources = BTreeMap::from([("x.rs".to_string(), src.to_string())]);
    let found: Vec<_> = scan_sites(&sources, &BTreeMap::new()).into_iter().collect();
    assert_eq!(
        found,
        vec![
            ("x.rs".to_string(), "prod".to_string()),
            ("x.rs".to_string(), "prod2".to_string()),
        ]
    );
}

#[test]
fn a_broken_chain_an_exempt_admission_or_an_operator_origin_fails_the_guard() {
    let mut sources = BTreeMap::new();
    sources.insert(
        "x.rs".to_string(),
        "async fn gate_then_forget() {\n    let d = authorize_spawn(None, p, SpawnOrigin::Steward).await;\n}\n\
         async fn orphan_site() {\n    tm.create(a);\n}\n\
         async fn exempted() {\n    authorize_spawn(None, p, DrainAdmission::Exempt { why: \"x\" }).await;\n    tm.create(a);\n}\n\
         async fn as_operator() {\n    authorize_spawn(None, p, SpawnOrigin::OperatorChat).await;\n    tm.create(a);\n}\n\
         async fn gated() {\n    if drain_gate(o).allows() { helper_call(); }\n}\n\
         fn helper_call() {\n    tm.create(a);\n}\n"
            .to_string(),
    );
    let row = |detail: &str| Row {
        class: "autonomous".into(),
        detail: detail.into(),
        kind: None,
        facts: None,
    };
    let mut rows = BTreeMap::new();
    rows.insert(
        ("x.rs".into(), "orphan_site".into()),
        row("gate_then_forget"),
    );
    rows.insert(("x.rs".into(), "exempted".into()), row("exempted"));
    rows.insert(("x.rs".into(), "as_operator".into()), row("as_operator"));
    rows.insert(("x.rs".into(), "helper_call".into()), row("gated"));
    assert_eq!(
        autonomous_sites_bypassing_the_gate(&sources, &rows),
        vec![
            "x.rs:as_operator (as_operator gates with SpawnOrigin::OperatorChat)".to_string(),
            "x.rs:exempted (exempted gates with DrainAdmission::Exempt)".to_string(),
            "x.rs:orphan_site (gate chain broken: gate_then_forget does not call orphan_site)"
                .to_string(),
        ],
        "the gated chain passes; the other three fail for their own reason"
    );
}

#[test]
fn an_operator_row_must_be_a_tauri_command() {
    let mut sources = BTreeMap::new();
    sources.insert(
        "c.rs".to_string(),
        "#[tauri::command]\npub async fn ui_new_terminal() {}\n\npub async fn http_door() {}\n"
            .to_string(),
    );
    let mut rows = BTreeMap::new();
    for f in ["ui_new_terminal", "http_door"] {
        rows.insert(
            ("c.rs".to_string(), f.to_string()),
            Row {
                class: "operator".into(),
                detail: "-".into(),
                kind: None,
                facts: None,
            },
        );
    }
    assert_eq!(
        operator_sites_not_tauri_commands(&sources, &rows),
        vec!["c.rs:http_door".to_string()]
    );
}

#[test]
fn a_bare_gate_call_whose_result_is_discarded_fails_the_guard() {
    let mut sources = BTreeMap::new();
    sources.insert(
        "x.rs".to_string(),
        "async fn bare() {\n    crate::coord_drain_state::drain_gate(o);\n    tm.create(a);\n}\n\
         async fn ignored() {\n    let _ = crate::agent_authorization::authorize_spawn(n, p, o).await;\n    tm.create(a);\n}\n\
         async fn branched() {\n    if let DrainGate::Defer { reason, class } =\n        crate::coord_drain_state::drain_gate_for_work(origin, &key)\n    {\n        return;\n    }\n    tm.create(a);\n}\n\
         async fn bound() {\n    let authz = authorize_spawn(n, p, o).await;\n    if !authz.allows_spawn() { return; }\n    tm.create(a);\n}\n\
         async fn closure_tail() {\n    let hold = hold(\n        || {\n            crate::agent_authorization::authorize_spawn(n, p, o)\n        },\n    )\n    .await;\n    tm.create(a);\n}\n\
         async fn questioned() {\n    gate_or_err(drain_gate(o))?;\n    tm.create(a);\n}\n"
            .to_string(),
    );
    let mut rows = BTreeMap::new();
    for f in [
        "bare",
        "ignored",
        "branched",
        "bound",
        "closure_tail",
        "questioned",
    ] {
        rows.insert(
            ("x.rs".to_string(), f.to_string()),
            Row {
                class: "autonomous".into(),
                detail: f.into(),
                kind: None,
                facts: None,
            },
        );
    }
    assert_eq!(
        autonomous_sites_bypassing_the_gate(&sources, &rows),
        vec![
            "x.rs:bare (bare discards the result of drain_gate()".to_string(),
            "x.rs:ignored (ignored discards the result of authorize_spawn()".to_string(),
        ]
    );
}

#[test]
fn a_manager_reached_through_any_receiver_shape_is_a_site() {
    let mut sources = BTreeMap::new();
    sources.insert(
        "doors.rs".to_string(),
        "fn via_getter(state: &S) {\n    let _ = get_terminal_manager(&state).create(a);\n}\n\
         fn via_field(&self) {\n    let info = self\n        .terminal_manager\n        .create(a);\n}\n\
         fn via_state(app: &A) {\n    app.state::<Arc<TerminalManager>>().inner().create(a);\n}\n\
         fn via_star(slot: &mut Option<T>, tm: &M) {\n    *slot = tm.create(a);\n}\n\
         fn via_script() {\n    let p = dir.join(\"spawn-independent-claude.py\");\n}\n\
         fn in_block_comment() {\n    /*\n     * tm.create(a)\n     */\n}\n"
            .to_string(),
    );
    let found: Vec<_> = scan_sites(&sources, &BTreeMap::new())
        .into_iter()
        .map(|(_, f)| f)
        .collect();
    assert_eq!(
        found,
        vec![
            "via_field",
            "via_getter",
            "via_script",
            "via_star",
            "via_state"
        ],
        "every receiver shape is found; a block comment is not code"
    );
}

#[test]
fn a_star_led_code_line_is_code_and_a_block_comment_is_not() {
    let lines = [
        "fn f() {",
        "    *slot = tm.create(a);",
        "    /* one-line */",
        "    /*",
        "     * tm.create(b)",
        "     */",
        "    // tm.create(c)",
        "}",
    ];
    assert_eq!(
        comment_mask(&lines),
        vec![false, false, true, true, true, true, true, false]
    );
}
