//! The cross-version test (plan `2026-10-28-one-session-lifecycle-authority`
//! Phase 39; architecture §3.6): "closeability only narrows across versions:
//! for every fixture, the set of states a newer `fn_version` may close is a
//! subset of what any older version may close, unless a fixture explicitly
//! records a widening reviewed against the hard requirement."
//!
//! A **cell** is one decision a fixture makes: `<file>#<step>` for a step
//! fixture (a fleet's sessions numbered in order), `<file>#<session id>` for the
//! CL-14 ladder's kernel rung. A version's closeability is the set of cells
//! whose finished session its guard clears. Up to 0.2.0 `decide` closed exactly
//! those.
//!
//! Two kinds of older version are compared against:
//!
//! * **Recorded** — `fixtures/closeability/<version>.json`, the matrix a version
//!   computed over the fixtures it shipped with. The file for the CURRENT
//!   `FN_VERSION` must equal what the kernel computes now, so a change to what
//!   clears without a version bump fails here; bumping the version keeps the old
//!   file as the next version's comparison.
//! * **Reconstructed** — a version that shipped before any matrix was recorded,
//!   rebuilt by running today's fixtures with that version's rules restored
//!   through the mutation switch ([`PRIORS`]). Each restored rule is the one the
//!   newer version replaced at the same site, read from that version's source.
//!
//! Against either, a cell the current kernel clears and the older one did not
//! is a widening, allowed only in a fixture whose `widening` field records what
//! it was reviewed against; and every recorded widening must actually widen
//! against some older version (a record nothing exercises is stale).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{cases, ladder, mutation, parse, run, Fixture};
use crate::model::{SemVer, FN_VERSION};
use crate::mutation::Mutation;
use crate::testkit::clears;

/// A version that shipped before closeability matrices were recorded.
struct Prior {
    version: SemVer,
    /// The rules this version used where the next one replaced them.
    rules: &'static [Mutation],
    what: &'static str,
}

const PRIORS: &[Prior] = &[Prior {
    version: SemVer {
        major: 0,
        minor: 1,
        patch: 0,
    },
    rules: &[
        // No `NothingTouched`: an empty touched set read Unknown (E-CU1 C2).
        Mutation::EmptyTouchedSetUnknown,
        // The custody slot was always a source: a missing slot read Unknown
        // even for a touched primary (E-CU1 C5).
        Mutation::SlotCrossCheckAsSource,
        // No `TouchedPrimary` member: a primary the session wrote to was not
        // judged (E-CU1 C6).
        Mutation::TouchedPrimaryNotJudged,
        // Commits missing from every remote but patch-landed read UNKNOWN
        // (`unpushed_but_patch_landed`), never Clean (T11). The switch reads
        // them Dirty; neither clears, so the closeability is the same.
        Mutation::ReplacePatchEquivWithRevList,
        // Any `/loop` tick that ended with no wakeup inferred a keepalive, with
        // no flag gate (E-CR1 CR-1).
        Mutation::TypedTickArms,
        Mutation::NoKeepaliveFlagGate,
    ],
    what: "the Phase 37 kernel (qontinui-runner 03db62f42, before #3339): \
           evaluate/custody.rs and evaluate/transcript.rs at that commit",
}];

/// The closeability matrix file of one version.
#[derive(Deserialize, Serialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Matrix {
    fn_version: String,
    /// Every cell evaluated.
    cells: BTreeSet<String>,
    /// The cells that clear.
    cleared: BTreeSet<String>,
}

fn ver(v: SemVer) -> String {
    format!("{}.{}.{}", v.major, v.minor, v.patch)
}

fn parse_ver(s: &str) -> SemVer {
    let p: Vec<u32> = s
        .split('.')
        .map(|n| n.parse().unwrap_or_else(|_| panic!("version {s}")))
        .collect();
    assert_eq!(p.len(), 3, "version {s}");
    SemVer {
        major: p[0],
        minor: p[1],
        patch: p[2],
    }
}

fn matrix_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/closeability")
}

/// The live fixtures whose decisions are cells: every case that is not whole
/// ignored and decides something (restore fixtures decide nothing).
fn fixtures() -> Vec<(&'static str, Fixture)> {
    cases::CASES
        .iter()
        .filter(|c| c.ignore.is_none())
        .map(|c| (c.file, parse(c.file, c.json)))
        .filter(|(_, f)| !f.steps.is_empty() || f.ladder.is_some())
        .collect()
}

/// The matrix under the given rules (none: the current kernel).
fn compute(rules: &[Mutation]) -> Matrix {
    mutation::with(rules, || {
        let mut cells = BTreeSet::new();
        let mut cleared = BTreeSet::new();
        for (file, f) in fixtures() {
            if let Some(l) = &f.ladder {
                let r = ladder::rungs(l);
                for s in &l.sessions {
                    let cell = format!("{file}#{}", s.id);
                    if r.kernel_ids.contains(&s.id) {
                        cleared.insert(cell.clone());
                    }
                    cells.insert(cell);
                }
                continue;
            }
            for (i, d) in run(&f).decisions.iter().enumerate() {
                let cell = format!("{file}#{i}");
                if clears(d) {
                    cleared.insert(cell.clone());
                }
                cells.insert(cell);
            }
        }
        Matrix {
            fn_version: ver(FN_VERSION),
            cells,
            cleared,
        }
    })
}

fn recorded() -> BTreeMap<SemVer, Matrix> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(matrix_dir()).expect("fixtures/closeability exists") {
        let p = e.expect("dir entry").path();
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let Some(v) = name.strip_suffix(".json") else {
            continue;
        };
        let m: Matrix = serde_json::from_str(&std::fs::read_to_string(&p).expect("read matrix"))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(m.fn_version, v, "{name}: fn_version names its file");
        out.insert(parse_ver(v), m);
    }
    out
}

fn file_of(cell: &str) -> &str {
    cell.split('#').next().unwrap_or(cell)
}

/// Cells the current matrix clears that `older` evaluated and did not clear.
fn widened<'a>(current: &'a Matrix, older: &Matrix) -> Vec<&'a String> {
    current
        .cleared
        .iter()
        .filter(|c| older.cells.contains(*c) && !older.cleared.contains(*c))
        .collect()
}

#[test]
fn the_current_version_records_its_closeability_matrix() {
    let current = compute(&[]);
    assert!(
        !current.cleared.is_empty() && current.cells.len() > current.cleared.len(),
        "a vacuous matrix: {} cells, {} cleared",
        current.cells.len(),
        current.cleared.len()
    );
    let rec = recorded();
    let stored = rec.get(&FN_VERSION).unwrap_or_else(|| {
        panic!(
            "no fixtures/closeability/{}.json: record the current matrix (the \
             print_closeability_matrix test prints it)",
            ver(FN_VERSION)
        )
    });
    let gained: Vec<_> = current.cleared.difference(&stored.cleared).collect();
    let lost: Vec<_> = stored.cleared.difference(&current.cleared).collect();
    let cells_gained: Vec<_> = current.cells.difference(&stored.cells).collect();
    let cells_lost: Vec<_> = stored.cells.difference(&current.cells).collect();
    assert!(
        gained.is_empty() && lost.is_empty() && cells_gained.is_empty() && cells_lost.is_empty(),
        "what fn_version {} clears changed without a version bump: now clears {gained:?}, \
         no longer clears {lost:?}; cells added {cells_gained:?}, removed {cells_lost:?}. \
         A change to closeability bumps FN_VERSION and records a new matrix beside \
         the old one (a new fixture's cells alone may be re-recorded in place).",
        ver(FN_VERSION)
    );
}

#[test]
fn closeability_only_narrows_across_versions_unless_a_fixture_records_a_widening() {
    let current = compute(&[]);
    let by_file: BTreeMap<&str, Fixture> = fixtures().into_iter().collect();
    let mut olders: Vec<(String, Matrix)> = recorded()
        .into_iter()
        .filter(|(v, _)| *v < FN_VERSION)
        .map(|(v, m)| (format!("recorded {}", ver(v)), m))
        .collect();
    for p in PRIORS {
        assert!(
            p.version < FN_VERSION,
            "a reconstructed prior {} is not older than {}",
            ver(p.version),
            ver(FN_VERSION)
        );
        olders.push((
            format!("reconstructed {} ({})", ver(p.version), p.what),
            compute(p.rules),
        ));
    }
    assert!(!olders.is_empty(), "no older version to compare against");
    let mut exercised: BTreeSet<&str> = BTreeSet::new();
    let mut unreviewed: Vec<String> = Vec::new();
    for (name, older) in &olders {
        for cell in widened(&current, older) {
            let file = file_of(cell);
            if by_file[file].widening.is_none() {
                unreviewed.push(format!("{cell} (held by {name})"));
            }
            exercised.insert(file);
        }
    }
    assert!(
        unreviewed.is_empty(),
        "fn_version {} clears what an older version held, and the fixture records no \
         reviewed widening: {unreviewed:#?}",
        ver(FN_VERSION)
    );
    // Every recorded widening widens something: a record nothing exercises is
    // stale (the rule it excused is gone, or it never widened at all).
    for (file, f) in &by_file {
        if f.widening.is_some() {
            assert!(
                exercised.contains(file),
                "{file}: records a widening, but clears nothing any older version held"
            );
        }
    }
}

#[test]
fn the_reviewed_widenings_are_exactly_the_recorded_ones() {
    // Phase 38 recorded five. Phase 39 adds T15 (the CL-14 ladder's root
    // sessions, E-CU1 C2's rule on the measured 38) and the seven cells Phase 38
    // changed under the same rules without recording them (E-CR1's typed tick
    // and flag gate; T11's patch equivalence in E-CU1 C9/C12), each found
    // widening against the reconstructed 0.1.0. The CR-1 unreadable-flag
    // fixture (E-CR1-synth-flag-unknown) adds its overdue loop under the same
    // flag-gate rule.
    let mut recorded: Vec<&str> = fixtures()
        .into_iter()
        .filter(|(_, f)| f.widening.is_some())
        .map(|(file, _)| file)
        .collect();
    recorded.sort_unstable();
    assert_eq!(
        recorded,
        [
            "E-CR1-keep",
            "E-CR1-keep2",
            "E-CR1-keep4",
            "E-CR1-loopi",
            "E-CR1-mix",
            "E-CR1-synth-flag-unknown",
            "E-CR1-wake",
            "E-CU1-C12",
            "E-CU1-C2",
            "E-CU1-C5",
            "E-CU1-C6",
            "E-CU1-C9",
            "T11-460934fe",
            "T15-cl14-ladder",
        ]
    );
}

/// Print the current matrix (for recording a new version's file):
/// `cargo test -p session-lifecycle print_closeability_matrix -- --ignored --nocapture`.
#[test]
#[ignore = "a recording aid, not a check: prints the current closeability matrix"]
fn print_closeability_matrix() {
    println!(
        "{}",
        serde_json::to_string_pretty(&compute(&[])).expect("serialize")
    );
}

/// Attribute each widening against a reconstructed prior to the one restored
/// rule that causes it (for reviewing a reconstruction):
/// `cargo test -p session-lifecycle print_widening_by_rule -- --ignored --nocapture`.
#[test]
#[ignore = "a review aid, not a check: prints each prior rule's widened cells"]
fn print_widening_by_rule() {
    let current = compute(&[]);
    for p in PRIORS {
        for m in p.rules {
            let older = compute(&[*m]);
            println!("{} {m:?}: {:?}", ver(p.version), widened(&current, &older));
        }
    }
}
