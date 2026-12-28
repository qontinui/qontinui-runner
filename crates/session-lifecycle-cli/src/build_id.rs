//! Narrowing conjunct I1: is the RUNNING runner build one the interim host's
//! actions were validated on, and is the cell (Claude Code version x pane
//! launch x pane hosting) admitted for the action at hand?
//!
//! The key is the running runner's `/health` `provenance` (see
//! `src-tauri/src/build_provenance.rs`): `gitSha` (12 hex) and `treeHash`,
//! exactly as Phases 4-6 recorded their cells. NEVER `buildId`, which embeds
//! each binary's own build time. A build matches only when it is stamped
//! (`unstamped: false`), clean (`gitDirty: false`), its two halves agree
//! (`halvesAgree: true`) and its `treeHash` is present: every one of those
//! fields is nullable on the wire, and a null, absent or unknown value
//! matches nothing.
//!
//! The list is compiled in (`allowlist.toml`): a running runner cannot add
//! itself.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use session_lifecycle::HostCaps;

const ALLOWLIST_TOML: &str = include_str!("../allowlist.toml");

/// The commit that ships build X's own close path (R3). When the running build
/// contains it, the interim host retires itself to report-only. Absent until
/// R3 lands, which makes the retirement verdict report-only today.
pub const R3_COMMIT: Option<&str> = None;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Launch {
    /// The pane's PTY child is `claude`.
    Direct,
    /// `claude` is a child of the pane's bash.
    Bash,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hosting {
    InProcess,
    Holder,
}

/// The OS the runner (and this host) runs on. Every experiment so far ran on
/// Linux, and the PTY, pane-shape and process facts behind each cell are
/// OS-specific, so an OS is part of the cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    Linux,
    Windows,
    Macos,
}

impl HostOs {
    /// From `std::env::consts::OS`; any other OS is unknown (`None`), which
    /// matches nothing.
    pub fn from_os_str(os: &str) -> Option<HostOs> {
        match os {
            "linux" => Some(HostOs::Linux),
            "windows" => Some(HostOs::Windows),
            "macos" => Some(HostOs::Macos),
            _ => None,
        }
    }

    /// The OS this binary was built for and is running on.
    pub fn current() -> Option<HostOs> {
        Self::from_os_str(std::env::consts::OS)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Admit {
    /// A typed `/exit` ended the session cleanly there (E-CL1). No action of
    /// this crate: I1 asks for it where a session's end is judged.
    Close,
    Witness,
    Paste,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub git_sha12: String,
    pub tree_hash: String,
    pub host_os: HostOs,
    pub cc_version: String,
    pub launch: Launch,
    pub hosting: Hosting,
    pub admit: Vec<Admit>,
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Allowlist {
    #[serde(rename = "entry")]
    pub entries: Vec<Entry>,
}

impl Allowlist {
    /// The compiled-in list. A malformed list is a build defect the tests
    /// catch; at run time it degrades to an EMPTY list (nothing admitted).
    pub fn compiled() -> Allowlist {
        Self::parse(ALLOWLIST_TOML).unwrap_or(Allowlist {
            entries: Vec::new(),
        })
    }

    pub fn parse(text: &str) -> Result<Allowlist, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }
}

/// The identity fields of `/health` `provenance`, each kept three-valued.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Provenance {
    pub git_sha: Option<String>,
    pub tree_hash: Option<String>,
    pub unstamped: Option<bool>,
    pub git_dirty: Option<bool>,
    pub halves_agree: Option<bool>,
    /// Recorded for the report only; never part of the match.
    pub build_id: Option<String>,
}

impl Provenance {
    /// Read `provenance` from a `/health` body (top level, or under `data` if
    /// a future build wraps it). `None` when the body carries no provenance
    /// object at all.
    pub fn from_health(health: &Value) -> Option<Provenance> {
        let p = health
            .get("provenance")
            .or_else(|| health.get("data").and_then(|d| d.get("provenance")))?;
        if !p.is_object() {
            return None;
        }
        let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
        let b = |k: &str| p.get(k).and_then(Value::as_bool);
        Some(Provenance {
            git_sha: s("gitSha"),
            tree_hash: s("treeHash"),
            unstamped: b("unstamped"),
            git_dirty: b("gitDirty"),
            halves_agree: b("halvesAgree"),
            build_id: s("buildId"),
        })
    }
}

/// The build half of I1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum BuildMatch {
    /// The running build is identified and on the list.
    Listed {
        git_sha12: String,
        tree_hash: String,
    },
    /// The running build is identified (stamped, clean, halves agree) but no
    /// entry names it.
    NotListed {
        git_sha12: String,
        tree_hash: String,
    },
    /// The running build cannot be identified, so it matches nothing.
    Unidentified { reason: String },
}

impl BuildMatch {
    pub fn is_listed(&self) -> bool {
        matches!(self, BuildMatch::Listed { .. })
    }
}

fn is_sha12(s: &str) -> bool {
    s.len() == 12
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Identify the running build and look it up.
pub fn build_match(prov: Option<&Provenance>, list: &Allowlist) -> BuildMatch {
    let unidentified = |reason: &str| BuildMatch::Unidentified {
        reason: reason.to_string(),
    };
    let Some(p) = prov else {
        return unidentified("no /health provenance");
    };
    match p.unstamped {
        Some(false) => {}
        Some(true) => return unidentified("unstamped build"),
        None => return unidentified("unstamped is unknown"),
    }
    match p.git_dirty {
        Some(false) => {}
        Some(true) => return unidentified("dirty build (gitDirty: true)"),
        None => return unidentified("gitDirty is unknown"),
    }
    match p.halves_agree {
        Some(true) => {}
        Some(false) => return unidentified("frontend and Rust halves disagree"),
        None => return unidentified("halvesAgree is unknown"),
    }
    let Some(sha) = p.git_sha.as_deref().filter(|s| is_sha12(s)) else {
        return unidentified("gitSha is absent or not 12 lowercase hex");
    };
    let Some(tree) = p.tree_hash.as_deref().filter(|t| !t.is_empty()) else {
        return unidentified("treeHash is unknown");
    };
    let listed = list
        .entries
        .iter()
        .any(|e| e.git_sha12 == sha && e.tree_hash == tree);
    let (git_sha12, tree_hash) = (sha.to_string(), tree.to_string());
    if listed {
        BuildMatch::Listed {
            git_sha12,
            tree_hash,
        }
    } else {
        BuildMatch::NotListed {
            git_sha12,
            tree_hash,
        }
    }
}

/// The cell a pane is in. Every field unknown is a cell that matches nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CellKey {
    /// The host OS; at run time [`HostOs::current`].
    pub host_os: Option<HostOs>,
    pub cc_version: Option<String>,
    pub launch: Option<Launch>,
    pub hosting: Option<Hosting>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Admission {
    pub admitted: bool,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// The whole I1 question for one action: the build is listed, the cell is
/// fully known, and an entry for this build and cell admits the action.
pub fn admitted(build: &BuildMatch, cell: &CellKey, action: Admit, list: &Allowlist) -> Admission {
    let refuse = |reason: String| Admission {
        admitted: false,
        reason,
        evidence: None,
    };
    let BuildMatch::Listed {
        git_sha12,
        tree_hash,
    } = build
    else {
        return refuse("build is not on the allow-list".into());
    };
    let (Some(os), Some(ver), Some(launch), Some(hosting)) = (
        cell.host_os,
        cell.cc_version.as_deref(),
        cell.launch,
        cell.hosting,
    ) else {
        return refuse(
            "cell is not fully known (host OS, Claude Code version, launch, hosting)".into(),
        );
    };
    let entry = list.entries.iter().find(|e| {
        &e.git_sha12 == git_sha12
            && &e.tree_hash == tree_hash
            && e.host_os == os
            && e.cc_version == ver
            && e.launch == launch
            && e.hosting == hosting
    });
    match entry {
        None => refuse(format!(
            "no entry for {os:?} / Claude Code {ver} / {launch:?} / {hosting:?} on this build"
        )),
        Some(e) if !e.admit.contains(&action) => {
            refuse(format!("cell is listed but not admitted for {action:?}"))
        }
        Some(e) => Admission {
            admitted: true,
            reason: format!("admitted for {action:?}"),
            evidence: Some(e.evidence.clone()),
        },
    }
}

/// Whether the running build contains a commit, as the caller could establish
/// it (from a checkout's `merge-base --is-ancestor`, say).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ancestry {
    Contains,
    DoesNotContain,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Retirement {
    /// The interim host may act (still subject to every other conjunct).
    Active,
    /// The interim host only reports. Fail-closed: any doubt lands here.
    ReportOnly { reason: String },
}

/// The fail-closed self-retirement keyed on R3's commit.
pub fn retirement(r3_commit: Option<&str>, ancestry: Ancestry) -> Retirement {
    let report_only = |reason: &str| Retirement::ReportOnly {
        reason: reason.to_string(),
    };
    match (r3_commit, ancestry) {
        (None, _) => report_only("R3 commit is not on the list"),
        (Some(_), Ancestry::Unknown) => {
            report_only("whether the running build contains R3 is unknown")
        }
        (Some(_), Ancestry::Contains) => report_only("the running build contains R3: retired"),
        (Some(_), Ancestry::DoesNotContain) => Retirement::Active,
    }
}

/// The host capabilities the kernel decides from, with I1's two bits set from
/// the match. Built from the interim host's shape, never handed out as
/// [`HostCaps::INTERIM`] unchanged: that constant asserts both bits true.
///
/// `required` is every action the decision at hand may take. The kernel's
/// `cell_allowlisted` is one bit, so it is set only when EVERY required action
/// is admitted for this cell: a close-only cell asked for a decision that also
/// reads the composer witness is not allow-listed. An empty `required` admits
/// nothing.
pub fn host_caps(
    build: &BuildMatch,
    cell: &CellKey,
    required: &[Admit],
    list: &Allowlist,
) -> HostCaps {
    let build_allowlisted = build.is_listed();
    let cell_allowlisted = build_allowlisted
        && !required.is_empty()
        && required
            .iter()
            .all(|&a| admitted(build, cell, a, list).admitted);
    HostCaps {
        build_allowlisted,
        cell_allowlisted,
        ..HostCaps::INTERIM
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "7764c4cd079b";
    const TREE: &str = "8e6296e0692b6a15a90b8401fe905f82d73c0d71";

    fn good() -> Provenance {
        Provenance {
            git_sha: Some(SHA.into()),
            tree_hash: Some(TREE.into()),
            unstamped: Some(false),
            git_dirty: Some(false),
            halves_agree: Some(true),
            build_id: Some("7764c4cd0-1795722512262".into()),
        }
    }

    fn cell(ver: &str, launch: Launch, hosting: Hosting) -> CellKey {
        CellKey {
            host_os: Some(HostOs::Linux),
            cc_version: Some(ver.into()),
            launch: Some(launch),
            hosting: Some(hosting),
        }
    }

    fn list() -> Allowlist {
        Allowlist::parse(ALLOWLIST_TOML).expect("the compiled-in allow-list parses")
    }

    #[test]
    fn the_compiled_list_parses_and_carries_the_seeded_cells() {
        let l = list();
        assert_eq!(l, Allowlist::compiled());
        assert_eq!(l.entries.len(), 7);
        assert!(l
            .entries
            .iter()
            .all(|e| e.git_sha12 == SHA && e.tree_hash == TREE && e.host_os == HostOs::Linux));
    }

    #[test]
    fn the_seed_build_reads_from_the_recorded_health_body() {
        // E-CL1/provenance.json's `health_provenance`, verbatim.
        let health = serde_json::json!({ "provenance": {
            "buildId": "7764c4cd0-1795722512262",
            "frontendSrcHash": "59774c7c7bbea1d94d28f2087abad9beaa3b29c7",
            "gitDirty": false, "gitSha": SHA, "halvesAgree": true,
            "rustSrcHash": "375be42dbfd13ce420cbc4466ba290b14531c8c3",
            "treeHash": TREE, "unstamped": false } });
        let p = Provenance::from_health(&health).expect("provenance");
        assert!(build_match(Some(&p), &list()).is_listed());
    }

    #[test]
    fn seeded_admissions() {
        let l = list();
        let b = build_match(Some(&good()), &l);
        let yes = |c: CellKey, a| admitted(&b, &c, a, &l).admitted;
        for v in ["2.1.306", "2.1.312", "2.1.332"] {
            for h in [Hosting::InProcess, Hosting::Holder] {
                assert!(yes(cell(v, Launch::Direct, h), Admit::Close), "{v} {h:?}");
            }
        }
        assert!(yes(
            cell("2.1.332", Launch::Direct, Hosting::InProcess),
            Admit::Witness
        ));
        assert!(yes(
            cell("2.1.332", Launch::Direct, Hosting::InProcess),
            Admit::Paste
        ));
        assert!(yes(
            cell("2.1.332", Launch::Bash, Hosting::InProcess),
            Admit::Paste
        ));
        // Not measured, or measured UNKNOWN: not admitted.
        assert!(!yes(
            cell("2.1.332", Launch::Bash, Hosting::InProcess),
            Admit::Close
        ));
        assert!(!yes(
            cell("2.1.332", Launch::Direct, Hosting::Holder),
            Admit::Witness
        ));
        assert!(!yes(
            cell("2.1.332", Launch::Direct, Hosting::Holder),
            Admit::Paste
        ));
        assert!(!yes(
            cell("2.1.306", Launch::Direct, Hosting::InProcess),
            Admit::Witness
        ));
    }

    /// Spec cell (d): every unidentifiable or unlisted shape matches nothing.
    #[test]
    fn allow_list_cells_that_must_not_match() {
        let l = list();
        let close_ok = cell("2.1.332", Launch::Direct, Hosting::InProcess);
        let cases: Vec<(&str, Provenance)> = vec![
            (
                "unstamped",
                Provenance {
                    unstamped: Some(true),
                    ..good()
                },
            ),
            (
                "unstamped unknown",
                Provenance {
                    unstamped: None,
                    ..good()
                },
            ),
            (
                "dirty",
                Provenance {
                    git_dirty: Some(true),
                    ..good()
                },
            ),
            (
                "dirty unknown",
                Provenance {
                    git_dirty: None,
                    ..good()
                },
            ),
            (
                "halves disagree",
                Provenance {
                    halves_agree: Some(false),
                    ..good()
                },
            ),
            (
                "halves unknown",
                Provenance {
                    halves_agree: None,
                    ..good()
                },
            ),
            (
                "null treeHash",
                Provenance {
                    tree_hash: None,
                    ..good()
                },
            ),
            (
                "other treeHash",
                Provenance {
                    tree_hash: Some("0".repeat(40)),
                    ..good()
                },
            ),
            (
                "buildId only",
                Provenance {
                    build_id: Some("7764c4cd0-1795722512262".into()),
                    ..Provenance::default()
                },
            ),
            (
                "short sha",
                Provenance {
                    git_sha: Some("7764c4cd0".into()),
                    ..good()
                },
            ),
            (
                "other sha",
                Provenance {
                    git_sha: Some("aaaaaaaaaaaa".into()),
                    ..good()
                },
            ),
        ];
        for (what, p) in cases {
            let b = build_match(Some(&p), &l);
            assert!(!b.is_listed(), "{what} must not match: {b:?}");
            let adm = admitted(&b, &close_ok, Admit::Close, &l);
            assert!(!adm.admitted, "{what}");
            let caps = host_caps(&b, &close_ok, &[Admit::Close], &l);
            assert!(!caps.build_allowlisted && !caps.cell_allowlisted, "{what}");
        }
        assert!(!build_match(None, &l).is_listed());
        assert_eq!(
            Provenance::from_health(&serde_json::json!({"ok": true})),
            None
        );

        let b = build_match(Some(&good()), &l);
        let cell_misses: Vec<(&str, CellKey)> = vec![
            (
                "unknown CC version",
                cell("2.1.999", Launch::Direct, Hosting::InProcess),
            ),
            (
                "CC version absent",
                CellKey {
                    cc_version: None,
                    ..close_ok.clone()
                },
            ),
            (
                "unknown hosting",
                CellKey {
                    hosting: None,
                    ..close_ok.clone()
                },
            ),
            (
                "unknown launch",
                CellKey {
                    launch: None,
                    ..close_ok.clone()
                },
            ),
            (
                "unknown host OS",
                CellKey {
                    host_os: None,
                    ..close_ok.clone()
                },
            ),
            (
                "windows host",
                CellKey {
                    host_os: Some(HostOs::Windows),
                    ..close_ok.clone()
                },
            ),
        ];
        for (what, c) in cell_misses {
            let adm = admitted(&b, &c, Admit::Close, &l);
            assert!(!adm.admitted, "{what}");
            assert!(
                !host_caps(&b, &c, &[Admit::Close], &l).cell_allowlisted,
                "{what}"
            );
        }
    }

    #[test]
    fn host_caps_is_never_interim_unchanged_for_an_unlisted_build() {
        let l = list();
        let c = cell("2.1.332", Launch::Direct, Hosting::InProcess);
        let b = BuildMatch::Unidentified { reason: "x".into() };
        let caps = host_caps(&b, &c, &[Admit::Close], &l);
        assert!(!caps.build_allowlisted);
        assert!(!caps.cell_allowlisted);
        assert_ne!(caps, HostCaps::INTERIM);
        assert!(caps.is_interim());

        let b = build_match(Some(&good()), &l);
        let caps = host_caps(&b, &c, &[Admit::Close, Admit::Witness, Admit::Paste], &l);
        assert!(caps.build_allowlisted && caps.cell_allowlisted);
        // Nothing required admits nothing.
        assert!(!host_caps(&b, &c, &[], &l).cell_allowlisted);
    }

    /// A3: the one kernel bit holds only when EVERY action the decision needs
    /// is admitted.
    #[test]
    fn a_close_only_cell_is_not_allowlisted_for_close_and_witness() {
        let l = list();
        let b = build_match(Some(&good()), &l);
        let c = cell("2.1.306", Launch::Direct, Hosting::InProcess);
        assert!(host_caps(&b, &c, &[Admit::Close], &l).cell_allowlisted);
        let caps = host_caps(&b, &c, &[Admit::Close, Admit::Witness], &l);
        assert!(caps.build_allowlisted);
        assert!(!caps.cell_allowlisted);
    }

    /// A2: the seeded cells were all measured on Linux; the same build and
    /// cell on another OS admits nothing.
    #[test]
    fn a_windows_host_on_the_seed_build_admits_nothing() {
        let l = list();
        let b = build_match(Some(&good()), &l);
        for (ver, launch) in [
            ("2.1.332", Launch::Direct),
            ("2.1.332", Launch::Bash),
            ("2.1.306", Launch::Direct),
        ] {
            for hosting in [Hosting::InProcess, Hosting::Holder] {
                for os in [Some(HostOs::Windows), Some(HostOs::Macos), None] {
                    let c = CellKey {
                        host_os: os,
                        ..cell(ver, launch, hosting)
                    };
                    for a in [Admit::Close, Admit::Witness, Admit::Paste] {
                        assert!(
                            !admitted(&b, &c, a, &l).admitted,
                            "{os:?} {ver} {launch:?} {hosting:?} {a:?}"
                        );
                    }
                    assert!(!host_caps(&b, &c, &[Admit::Close], &l).cell_allowlisted);
                }
            }
        }
        assert_eq!(HostOs::from_os_str("linux"), Some(HostOs::Linux));
        assert_eq!(HostOs::from_os_str("windows"), Some(HostOs::Windows));
        assert_eq!(HostOs::from_os_str("macos"), Some(HostOs::Macos));
        assert_eq!(HostOs::from_os_str("freebsd"), None);
    }

    #[test]
    fn retirement_is_fail_closed() {
        assert_eq!(R3_COMMIT, None);
        for a in [
            Ancestry::Contains,
            Ancestry::DoesNotContain,
            Ancestry::Unknown,
        ] {
            assert!(matches!(
                retirement(R3_COMMIT, a),
                Retirement::ReportOnly { .. }
            ));
        }
        let r3 = Some("0123456789ab");
        assert!(matches!(
            retirement(r3, Ancestry::Unknown),
            Retirement::ReportOnly { .. }
        ));
        assert!(matches!(
            retirement(r3, Ancestry::Contains),
            Retirement::ReportOnly { .. }
        ));
        assert_eq!(retirement(r3, Ancestry::DoesNotContain), Retirement::Active);
    }
}
