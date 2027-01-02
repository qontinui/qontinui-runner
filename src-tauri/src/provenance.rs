//! The `qontinui-provenance:` frontmatter key every provisioned markdown file
//! carries — ONE implementation, shared by both fleet provisioners.
//!
//! A provisioned command body (`crate::fleet_commands`) and a provisioned
//! `SKILL.md` (`crate::fleet_skills`) are written with one generated key at
//! line 2 of their YAML frontmatter:
//!
//! ```text
//! qontinui-provenance: source=<builtin|served|disk_cache|canonical> canonical=qontinui-claude-config:<path> blob=<sha1> runner_build=<RUNNER_BUILD_ID> [canonical_sha=<sha12>] [helpers=<path>:<sha1>,...] [replaced=<path>:<sha1>,...]
//! ```
//!
//! `helpers` is present exactly on a `SKILL.md` whose skill has helper files:
//! the git blob id of each one as the runner wrote it beside the manifest,
//! sorted by path. A helper cannot carry a mark of its own, so this is what
//! tells a helper the user edited from one the runner wrote
//! (`crate::fleet_skills`). Each path segment is percent-encoded, so a value
//! never holds a space, a comma or a colon of a file name.
//!
//! `replaced` is there only while a pass is changing helper files, or after one
//! that did not finish: the texts those files may still hold, in the same
//! spelling, where one path may have several. The manifest is written before its
//! helpers, so whatever cuts a pass short, the mark knows every text on disk.
//!
//! `canonical_sha` is present exactly when `source=canonical`: the body was read
//! out of the runner's mirror of `qontinui-claude-config` (`crate::canonical_corpus`)
//! at that `origin/main` commit, so `git -C qontinui-claude-config show
//! <canonical_sha>:<path> | git hash-object --stdin` equals `blob`. Every other
//! source omits it, so a pre-canonical file and a builtin one read identically.
//!
//! `canonical` names the file in `qontinui-claude-config` the body is a copy
//! of — `.claude/commands/<name>.md` for a command ([`command_canonical`]),
//! `.claude/skills/<name>/SKILL.md` for a skill ([`skill_canonical`]). It is
//! the only thing that differs between the two callers, so it is the one
//! parameter; the grammar, the hash rule and the strip rule are shared. Two
//! copies of a hash rule diverge, and a comparator would then need two strip
//! rules to read one tree.
//!
//! `blob` is the git blob id of the body bytes with the key excluded. For a
//! builtin it equals `git hash-object` of the VENDORED file this build
//! embedded — and of the canonical file only while the two are in byte parity.
//! After a fetch, `git -C qontinui-claude-config log --all --find-object=<blob>
//! -- <path>` separates a stale copy (the blob is an older canonical version)
//! from a fork (no version of that file ever held it).
//!
//! A provisioned file is checkable on its own — no sibling checkout, no runner —
//! by [`provenance_consistent`], or from a shell: when line 3 is `---` (a
//! prepended block) `tail -n +4 <file> | git hash-object --stdin`, otherwise
//! (the key was inserted into existing frontmatter) `sed 2d <file> | git
//! hash-object --stdin`; with no git at all, the sha1 of
//! `blob <byte-length>\0<body>`. The key is a write-time transform only: the
//! embedded sources and the files beside the provisioners never carry it, so a
//! stamped file inside a git-tracked `.claude/` is a provisioner overwrite
//! proven by the file itself.
//!
//! Its Python twin is `qontinui-claude-config/scripts/lib/provenance_stamp.py`
//! — a grammar change here is a change there, in the same PR pair.

use std::collections::BTreeMap;

/// The YAML frontmatter key [`with_provenance`] writes at line 2 of every
/// provisioned markdown file.
pub(crate) const PROVENANCE_KEY: &str = "qontinui-provenance:";

/// The build identity stamped into `runner_build=` — the same compile-time
/// value `/health` reports as `buildId`.
pub(crate) const RUNNER_BUILD: &str = env!("RUNNER_BUILD_ID");

/// The repository every `canonical=` path is relative to.
const CANONICAL_REPO: &str = "qontinui-claude-config";

/// `canonical=` for a bundled command: `.claude/commands/<name>.md`.
pub(crate) fn command_canonical(name: &str) -> String {
    format!("{CANONICAL_REPO}:.claude/commands/{name}.md")
}

/// `canonical=` for a bundled skill's manifest: `.claude/skills/<name>/SKILL.md`.
pub(crate) fn skill_canonical(name: &str) -> String {
    format!("{CANONICAL_REPO}:.claude/skills/{name}/SKILL.md")
}

/// The parsed fields of one `qontinui-provenance:` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProvenanceLine {
    /// Which rung supplied the body: `builtin` / `served` / `disk_cache` /
    /// `canonical`.
    pub source: String,
    /// `qontinui-claude-config:<path>` — see [`command_canonical`] and
    /// [`skill_canonical`].
    pub canonical: String,
    /// Lowercase 40-hex git blob id of the body, provenance excluded.
    pub blob: String,
    /// The `RUNNER_BUILD_ID` of the binary that wrote the file.
    pub runner_build: String,
    /// The first 12 hex digits of the `qontinui-claude-config` commit a
    /// `source=canonical` body was read at. Optional: absent for every other
    /// source.
    pub canonical_sha: Option<String>,
    /// The blob of each helper file the runner wrote beside this `SKILL.md`,
    /// keyed by its path as the line spells it (read one with
    /// [`Self::helper_blob`]). `None`: the line names no helpers, as every line
    /// of an older build does.
    pub helpers: Option<BTreeMap<String, String>>,
    /// The texts an unfinished pass may have left in place of those in
    /// [`Self::helpers`]: path as the line spells it, and blob.
    pub replaced: Vec<(String, String)>,
}

impl ProvenanceLine {
    /// Parse the text after [`PROVENANCE_KEY`]. `None` unless all four
    /// required fields are present; the other fields are optional, but a
    /// `helpers` or `replaced` value that is not a list this runner writes
    /// refuses the whole line: somebody changed it.
    fn parse(value: &str) -> Option<Self> {
        let (mut source, mut canonical, mut blob, mut runner_build, mut canonical_sha) =
            (None, None, None, None, None);
        let (mut helpers, mut replaced) = (None, None);
        for token in value.split_whitespace() {
            let (k, v) = token.split_once('=')?;
            let slot = match k {
                "source" => &mut source,
                "canonical" => &mut canonical,
                "blob" => &mut blob,
                "runner_build" => &mut runner_build,
                "canonical_sha" => &mut canonical_sha,
                "helpers" => &mut helpers,
                "replaced" => &mut replaced,
                _ => continue,
            };
            *slot = Some(v.to_string());
        }
        Some(Self {
            source: source?,
            canonical: canonical?,
            blob: blob?,
            runner_build: runner_build?,
            canonical_sha,
            helpers: match helpers {
                Some(list) => Some(parse_helpers(&list)?),
                None => None,
            },
            replaced: match replaced {
                Some(list) => parse_blob_list(&list)?,
                None => Vec::new(),
            },
        })
    }

    /// The blob this line records for the helper at `rel`, a `/`-separated path
    /// inside the skill.
    pub(crate) fn helper_blob(&self, rel: &str) -> Option<&str> {
        let helpers = self.helpers.as_ref()?;
        helpers.get(&encode_helper_path(rel)).map(String::as_str)
    }

    /// Every blob this line gives the helper at `rel`: the recorded one, and
    /// those an unfinished pass may have left.
    pub(crate) fn known_blobs(&self, rel: &str) -> Vec<&str> {
        let spelled = encode_helper_path(rel);
        let replaced = self.replaced.iter().filter(|(path, _)| *path == spelled);
        self.helper_blob(rel)
            .into_iter()
            .chain(replaced.map(|(_, blob)| blob.as_str()))
            .collect()
    }

    /// The path inside the skill of every helper this line records. Each is safe
    /// to join to the skill's folder: [`is_helper_path`] admitted it.
    pub(crate) fn helper_paths(&self) -> Vec<String> {
        self.helpers
            .iter()
            .flat_map(BTreeMap::keys)
            .filter_map(|spelled| decode_helper_path(spelled))
            .collect()
    }
}

/// `rel` as a `helpers=` list spells it: each segment percent-encoded except
/// for letters, digits and `-_.~`.
pub(crate) fn encode_helper_path(rel: &str) -> String {
    let segments: Vec<_> = rel.split('/').map(urlencoding::encode).collect();
    segments.join("/")
}

/// The path inside a skill that `spelled` stands for, when it is the one spelling
/// [`encode_helper_path`] gives that path. With one spelling per path, two items
/// of a list cannot name one file. A path that leaves the skill is none.
pub(crate) fn decode_helper_path(spelled: &str) -> Option<String> {
    let rel = urlencoding::decode(spelled).ok()?;
    let inside = encode_helper_path(&rel) == spelled
        && !rel.contains('\0')
        // `\` and a drive lead out of the folder on Windows; no unit's path has them.
        && !rel.contains('\\')
        && rel.as_bytes().get(1) != Some(&b':')
        && !rel.split('/').any(|s| matches!(s, "" | "." | ".."));
    inside.then(|| rel.into_owned())
}

/// True when [`decode_helper_path`] reads `spelled`.
pub(crate) fn is_helper_path(spelled: &str) -> bool {
    decode_helper_path(spelled).is_some()
}

/// Parse a list of `<path>:<blob>` items, comma-separated. `None` for an empty
/// list or an item of any other shape.
fn parse_blob_list(list: &str) -> Option<Vec<(String, String)>> {
    list.split(',')
        .map(|item| {
            let (path, blob) = item.split_once(':')?;
            let well_formed = is_helper_path(path)
                && blob.len() == 40
                && blob.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            well_formed.then(|| (path.to_string(), blob.to_string()))
        })
        .collect()
}

/// Parse a `helpers=` value: a [`parse_blob_list`] that repeats no path.
fn parse_helpers(list: &str) -> Option<BTreeMap<String, String>> {
    let items = parse_blob_list(list)?;
    let count = items.len();
    let helpers: BTreeMap<String, String> = items.into_iter().collect();
    (helpers.len() == count).then_some(helpers)
}

/// Why [`provenance_consistent`] refused a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProvenanceError {
    /// No well-formed `qontinui-provenance:` line at line 2 of a frontmatter
    /// block — the file carries no claim to check.
    Missing,
    /// The body no longer hashes to the blob the line recorded: it was edited
    /// after it was written, or the line was copied onto another body.
    BlobMismatch { recorded: String, actual: String },
}

/// Git blob id (`git hash-object`) of `bytes`, lowercase 40-hex.
pub(crate) fn git_blob_id(bytes: &[u8]) -> String {
    // Hashing an in-memory buffer cannot fail for the Blob type; the fallback
    // keeps this total rather than panicking inside a fail-soft provisioner.
    git2::Oid::hash_object(git2::ObjectType::Blob, bytes)
        .map(|oid| oid.to_string())
        .unwrap_or_default()
}

/// The content of a line with its terminator (`\n` or `\r\n`) removed.
fn line_content(line: &str) -> &str {
    line.strip_suffix('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .unwrap_or(line)
}

/// `text` split into its first line (terminator included) and the remainder.
fn split_first_line(text: &str) -> (&str, &str) {
    match text.find('\n') {
        Some(i) => text.split_at(i + 1),
        None => (text, ""),
    }
}

/// `body` with ONE generated `qontinui-provenance:` key placed at line 2, in
/// YAML frontmatter. `canonical` is the full `qontinui-claude-config:<path>`
/// value ([`command_canonical`] / [`skill_canonical`]); `source` is the rung's
/// wire string; `canonical_sha` is the 12-hex `qontinui-claude-config` commit a
/// `source=canonical` body was read at, and `None` for every other source.
///
/// Placement, because YAML frontmatter is recognised only when it starts at
/// line 1 (the convention Claude Code's command and skill loaders follow) —
/// nothing is ever put above an existing `---`:
/// - a body that opens a NON-EMPTY frontmatter block (`---\n` or `---\r\n`
///   followed by anything but a closing `---`) gets the key inserted as the
///   first line inside it, with the opener's own line ending;
/// - every other body gets a new `---\n<key>\n---\n` block prepended and is
///   otherwise unchanged. That includes a body opening an EMPTY block
///   (`---\n---\n`): inserting into it would produce bytes identical to a
///   prepended block over the empty block's remainder, and
///   [`strip_provenance`] could not tell the two apart.
///
/// `blob` is computed over `body` BEFORE the key is added, so it equals
/// `git hash-object` of the vendored file for an unmodified builtin (and of the
/// canonical file only while the two are in byte parity).
pub(crate) fn with_provenance(
    canonical: &str,
    body: &str,
    source: &str,
    canonical_sha: Option<&str>,
) -> String {
    with_provenance_and_helpers(
        canonical,
        body,
        source,
        canonical_sha,
        &BTreeMap::new(),
        &[],
    )
}

/// [`with_provenance`] for a `SKILL.md`, naming the blob of each helper file
/// written beside it: `helpers` maps the helper's `/`-separated path inside the
/// skill to its blob. `replaced` holds the texts that may still be there in
/// their place, until the pass has written them all. A key with nothing to say
/// is left out.
pub(crate) fn with_provenance_and_helpers(
    canonical: &str,
    body: &str,
    source: &str,
    canonical_sha: Option<&str>,
    helpers: &BTreeMap<String, String>,
    replaced: &[(String, String)],
) -> String {
    let mut key = format!(
        "{PROVENANCE_KEY} source={source} canonical={canonical} blob={} \
         runner_build={RUNNER_BUILD}",
        git_blob_id(body.as_bytes()),
    );
    if let Some(sha) = canonical_sha {
        key.push_str(" canonical_sha=");
        key.push_str(sha);
    }
    let item = |rel: &str, blob: &str| format!("{}:{blob}", encode_helper_path(rel));
    let written: Vec<String> = helpers.iter().map(|(rel, blob)| item(rel, blob)).collect();
    let replaced: Vec<String> = replaced.iter().map(|(rel, blob)| item(rel, blob)).collect();
    for (name, items) in [("helpers", written), ("replaced", replaced)] {
        if !items.is_empty() {
            key.push_str(&format!(" {name}={}", items.join(",")));
        }
    }
    let (first, rest) = split_first_line(body);
    let opens_block = first == "---\n" || first == "---\r\n";
    let (second, _) = split_first_line(rest);
    if opens_block && line_content(second) != "---" {
        let eol = if first.ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        format!("{first}{key}{eol}{rest}")
    } else {
        format!("---\n{key}\n---\n{body}")
    }
}

/// Undo [`with_provenance`]: remove exactly the one `qontinui-provenance:` line
/// at line 2 — and the frontmatter block around it when that block is then
/// empty (the one `with_provenance` created) — returning the parsed line and
/// the original body, byte-for-byte. `None` when line 2 is not a well-formed
/// provenance line inside a frontmatter opener.
pub(crate) fn strip_provenance(text: &str) -> Option<(ProvenanceLine, String)> {
    let (first, rest) = split_first_line(text);
    if first != "---\n" && first != "---\r\n" {
        return None;
    }
    let (key_line, after_key) = split_first_line(rest);
    let value = line_content(key_line).strip_prefix(PROVENANCE_KEY)?;
    let parsed = ProvenanceLine::parse(value)?;
    let (third, after_third) = split_first_line(after_key);
    let body = if line_content(third) == "---" {
        // The block holds nothing but the key: `with_provenance` created it.
        after_third.to_string()
    } else {
        format!("{first}{after_key}")
    };
    Some((parsed, body))
}

/// Check a provisioned file against its own provenance line: strip the line,
/// re-hash what remains, and compare with the recorded `blob`. Needs nothing
/// but the file — no sibling checkout, no runner.
pub(crate) fn provenance_consistent(text: &str) -> Result<ProvenanceLine, ProvenanceError> {
    let (line, body) = strip_provenance(text).ok_or(ProvenanceError::Missing)?;
    let actual = git_blob_id(body.as_bytes());
    if actual == line.blob {
        Ok(line)
    } else {
        Err(ProvenanceError::BlobMismatch {
            recorded: line.blob,
            actual,
        })
    }
}

/// [`provenance_consistent`], where line ends alone are no edit: a checkout or an
/// editor may have turned the runner's LF into CRLF. Only the provisioners ask
/// this way, to decide whose file it is.
pub(crate) fn unedited(text: &str) -> Result<ProvenanceLine, ProvenanceError> {
    provenance_consistent(text).or_else(|edited| {
        if text.contains("\r\n") {
            provenance_consistent(&text.replace("\r\n", "\n")).map_err(|_| edited)
        } else {
            Err(edited)
        }
    })
}

/// The mark of the file at `path`, when this runner wrote it there as its copy of
/// `canonical` and nobody changed it since. `None` for everything else: another
/// file's text, an edit, no mark, a link, and what cannot be read.
pub(crate) fn own_mark(path: &std::path::Path, canonical: &str) -> Option<ProvenanceLine> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mark = unedited(&std::fs::read_to_string(path).ok()?).ok()?;
    (mark.canonical == canonical).then_some(mark)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Known answer: `printf 'hello\n' | git hash-object --stdin`.
    #[test]
    fn the_blob_id_is_git_hash_object() {
        assert_eq!(
            git_blob_id(b"hello\n"),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }

    /// `strip_provenance` is the exact inverse of `with_provenance` for every
    /// shape — including CRLF frontmatter and the empty-block edge case whose
    /// insertion would be ambiguous — and for both canonical path families.
    #[test]
    fn strip_provenance_round_trips_every_shape() {
        let shapes = [
            "# plain\nbody\n",
            "---\ndescription: x\n---\n# body\n",
            "---\r\ndescription: x\r\nname: y\r\n---\r\n# body\r\n",
            "---\n---\n# empty block\n",
            "---\r\n---\r\n# empty CRLF block\n",
            "---\n",
            "---",
            "",
            "no trailing newline",
        ];
        for canonical in [command_canonical("x"), skill_canonical("x")] {
            for body in shapes {
                for source in ["builtin", "served", "disk_cache"] {
                    let written = with_provenance(&canonical, body, source, None);
                    assert!(
                        written.starts_with("---"),
                        "frontmatter must start at line 1"
                    );
                    let (line, stripped) = strip_provenance(&written)
                        .unwrap_or_else(|| panic!("no provenance found in {written:?}"));
                    assert_eq!(stripped, body, "round trip of {body:?}");
                    assert_eq!(line.source, source);
                    assert_eq!(line.canonical, canonical);
                    assert_eq!(line.runner_build, RUNNER_BUILD);
                    assert_eq!(provenance_consistent(&written), Ok(line));
                }
            }
        }
        // CRLF frontmatter keeps its own line endings on the inserted line.
        let crlf = with_provenance(
            &command_canonical("x"),
            "---\r\na: 1\r\n---\r\n",
            "builtin",
            None,
        );
        assert!(crlf
            .split_once("\r\n")
            .unwrap()
            .1
            .starts_with(PROVENANCE_KEY));
        assert!(!crlf.contains("\n---\n"), "no LF-only fence introduced");
        // A file with no provenance line is not mistaken for one.
        assert_eq!(strip_provenance("---\ndescription: x\n---\n"), None);
        assert_eq!(strip_provenance("# plain\n"), None);
    }

    /// `canonical_sha` is the ONE optional field: rendered last, parsed when
    /// present, and absent from every non-canonical line.
    #[test]
    fn canonical_sha_is_rendered_and_parsed_only_for_canonical_bodies() {
        let body = "---\nname: x\n---\n# x\n";
        let written = with_provenance(
            &command_canonical("x"),
            body,
            "canonical",
            Some("0123456789ab"),
        );
        let key_line = written.lines().nth(1).unwrap();
        assert!(
            key_line.ends_with(" canonical_sha=0123456789ab"),
            "{key_line}"
        );
        let line = provenance_consistent(&written).expect("consistent");
        assert_eq!(line.source, "canonical");
        assert_eq!(line.canonical_sha.as_deref(), Some("0123456789ab"));
        assert_eq!(strip_provenance(&written).unwrap().1, body);

        let builtin = with_provenance(&command_canonical("x"), body, "builtin", None);
        assert!(!builtin.contains("canonical_sha"));
        assert_eq!(provenance_consistent(&builtin).unwrap().canonical_sha, None);
    }

    /// The helper hashes round-trip for any file name, and a changed list
    /// refuses the line instead of reading as a mark without helpers.
    #[test]
    fn helper_blobs_are_rendered_and_parsed_and_a_broken_list_refuses_the_line() {
        let (one, two) = (git_blob_id(b"one"), git_blob_id(b"two"));
        let helpers = BTreeMap::from([
            ("lib/a b,c:d\u{e9}=.sh".to_string(), one.clone()),
            ("run.sh".to_string(), two.clone()),
        ]);
        let canonical = skill_canonical("x");
        let stamp = |h: &BTreeMap<String, String>| {
            with_provenance_and_helpers(&canonical, "# x\n", "builtin", None, h, &[])
        };
        let written = stamp(&helpers);
        let line = provenance_consistent(&written).expect("consistent");
        assert_eq!(
            line.helper_blob("lib/a b,c:d\u{e9}=.sh"),
            Some(one.as_str())
        );
        assert_eq!(line.helper_blob("run.sh"), Some(two.as_str()));
        assert_eq!(line.helper_blob("other.sh"), None);
        assert_eq!(strip_provenance(&written).unwrap().1, "# x\n");

        let without = stamp(&BTreeMap::new());
        assert_eq!(
            without,
            with_provenance(&canonical, "# x\n", "builtin", None)
        );
        assert_eq!(provenance_consistent(&without).unwrap().helpers, None);

        let good = format!("run.sh:{two}");
        for bad in [
            String::new(),
            "run.sh".to_string(),
            "run.sh:12".to_string(),
            format!("{good},{good}"),
            format!("{good},"),
            format!("r\u{e9}n.sh:{two}"),
            format!("%72un.sh:{two}"),
            format!("a%2Fb:{two}"),
            format!("%zz:{two}"),
            format!("%FF:{two}"),
            format!("a%00:{two}"),
            format!("../x:{two}"),
            format!("/etc/x:{two}"),
            format!("..%5Cx:{two}"),
            format!("C%3Ax:{two}"),
        ] {
            let broken =
                stamp(&BTreeMap::from([("run.sh".to_string(), two.clone())])).replace(&good, &bad);
            assert_eq!(
                provenance_consistent(&broken),
                Err(ProvenanceError::Missing),
                "{bad:?}"
            );
        }
    }

    /// An unfinished pass leaves the old texts in the mark beside the new ones,
    /// more than one for a path if need be, and a changed list refuses the line.
    #[test]
    fn replaced_blobs_are_rendered_and_parsed() {
        let [old, older, new] = [b"old", b"ol2", b"new"].map(|t| git_blob_id(t));
        let helpers = BTreeMap::from([("a b.sh".to_string(), new.clone())]);
        let replaced = [&old, &older].map(|blob| ("a b.sh".to_string(), blob.clone()));
        let canonical = skill_canonical("x");
        let written =
            with_provenance_and_helpers(&canonical, "# x\n", "builtin", None, &helpers, &replaced);
        let line = provenance_consistent(&written).expect("consistent");
        assert_eq!(line.helper_blob("a b.sh"), Some(new.as_str()));
        assert_eq!(line.known_blobs("a b.sh"), [&new, &old, &older]);
        assert_eq!(line.known_blobs("b.sh"), Vec::<&str>::new());
        assert_eq!(line.helper_paths(), ["a b.sh"]);

        let broken = written.replace(&format!(":{older}"), ":12");
        assert_eq!(
            provenance_consistent(&broken),
            Err(ProvenanceError::Missing)
        );
    }

    /// CRLF line ends alone are no edit to the provisioners, whatever the shape
    /// of the file; a changed word still is.
    #[test]
    fn line_ends_alone_are_no_edit() {
        for body in ["# x\nline\n", "---\nname: x\n---\n# x\nline\n"] {
            let written = with_provenance(&skill_canonical("x"), body, "builtin", None);
            let crlf = written.replace('\n', "\r\n");
            assert!(provenance_consistent(&crlf).is_err(), "proves nothing");
            assert!(unedited(&written).is_ok());
            assert!(unedited(&crlf).is_ok());
            assert!(unedited(&crlf.replace("line", "mine")).is_err());
        }
    }

    #[test]
    fn the_canonical_paths_name_the_claude_config_file() {
        assert_eq!(
            command_canonical("vet-plan"),
            "qontinui-claude-config:.claude/commands/vet-plan.md"
        );
        assert_eq!(
            skill_canonical("coord-revive"),
            "qontinui-claude-config:.claude/skills/coord-revive/SKILL.md"
        );
    }

    #[test]
    fn a_tampered_body_is_a_blob_mismatch() {
        let written = with_provenance(
            &skill_canonical("s"),
            "---\nname: s\n---\n# s\n",
            "builtin",
            None,
        );
        assert!(provenance_consistent(&written).is_ok());
        let tampered = written.replace("# s", "# t");
        assert!(matches!(
            provenance_consistent(&tampered),
            Err(ProvenanceError::BlobMismatch { .. })
        ));
        assert_eq!(
            provenance_consistent("# no provenance\n"),
            Err(ProvenanceError::Missing)
        );
    }

    /// One case of `qontinui-claude-config`'s shared known-answer fixture,
    /// `scripts/lib/provenance_stamp_kat.json` (added in its commit
    /// `c0cca9ef`), copied here as literal bytes: the runner cannot read a
    /// sibling checkout at test time, and the point is that BOTH
    /// implementations answer the same literal bytes.
    struct Kat {
        name: &'static str,
        /// `None`: a derived file, not `with_provenance` output.
        body: Option<&'static str>,
        source: &'static str,
        canonical: &'static str,
        runner_build: &'static str,
        canonical_sha: Option<&'static str>,
        /// The helper files, path to blob; empty: the line names none.
        helpers: &'static [(&'static str, &'static str)],
        /// What an unfinished pass may have left in their place, in this order.
        replaced: &'static [(&'static str, &'static str)],
        blob: &'static str,
        stamped: &'static str,
        self_identifies: bool,
        stripped: &'static str,
    }

    const KAT: &[Kat] = &[
        Kat {
            name: "a-frontmatter-insert",
            body: Some("---\ndescription: x\n---\n# body\n"),
            source: "builtin",
            canonical: "qontinui-claude-config:.claude/commands/kat-a.md",
            runner_build: "kat-build-1",
            canonical_sha: None,
            helpers: &[],
            replaced: &[],
            blob: "0a4a3c1294e0123af099d760dd21e33e8c2c967e",
            stamped: "---\nqontinui-provenance: source=builtin canonical=qontinui-claude-config:.claude/commands/kat-a.md blob=0a4a3c1294e0123af099d760dd21e33e8c2c967e runner_build=kat-build-1\ndescription: x\n---\n# body\n",
            self_identifies: true,
            stripped: "---\ndescription: x\n---\n# body\n",
        },
        Kat {
            name: "b-no-frontmatter-prepend",
            body: Some("# body\nline two\n"),
            source: "served",
            canonical: "qontinui-claude-config:.claude/commands/kat-b.md",
            runner_build: "kat-build-1",
            canonical_sha: None,
            helpers: &[],
            replaced: &[],
            blob: "2b152925f556a5c31ba1b230f20ed4cac50ece1e",
            stamped: "---\nqontinui-provenance: source=served canonical=qontinui-claude-config:.claude/commands/kat-b.md blob=2b152925f556a5c31ba1b230f20ed4cac50ece1e runner_build=kat-build-1\n---\n# body\nline two\n",
            self_identifies: true,
            stripped: "# body\nline two\n",
        },
        Kat {
            name: "c-skill-md-crlf-insert",
            body: Some("---\r\nname: kat-c\r\ndescription: y\r\n---\r\n# skill\r\n"),
            source: "builtin",
            canonical: "qontinui-claude-config:.claude/skills/kat-c/SKILL.md",
            runner_build: "kat-build-1",
            canonical_sha: None,
            helpers: &[],
            replaced: &[],
            blob: "20ae160aadba27c0431efaf4751df9073849f851",
            stamped: "---\r\nqontinui-provenance: source=builtin canonical=qontinui-claude-config:.claude/skills/kat-c/SKILL.md blob=20ae160aadba27c0431efaf4751df9073849f851 runner_build=kat-build-1\r\nname: kat-c\r\ndescription: y\r\n---\r\n# skill\r\n",
            self_identifies: true,
            stripped: "---\r\nname: kat-c\r\ndescription: y\r\n---\r\n# skill\r\n",
        },
        Kat {
            name: "d-canonical-sha-empty-block-prepend",
            body: Some("---\n---\n# empty block\n"),
            source: "canonical",
            canonical: "qontinui-claude-config:.claude/commands/kat-d.md",
            runner_build: "kat-build-1",
            canonical_sha: Some("0123456789ab"),
            helpers: &[],
            replaced: &[],
            blob: "8899feed45cb914271ab8f44968e9043d7cce033",
            stamped: "---\nqontinui-provenance: source=canonical canonical=qontinui-claude-config:.claude/commands/kat-d.md blob=8899feed45cb914271ab8f44968e9043d7cce033 runner_build=kat-build-1 canonical_sha=0123456789ab\n---\n---\n---\n# empty block\n",
            self_identifies: true,
            stripped: "---\n---\n# empty block\n",
        },
        Kat {
            name: "e-crlf-converted-prepend",
            body: None,
            source: "served",
            canonical: "qontinui-claude-config:.claude/commands/kat-b.md",
            runner_build: "kat-build-1",
            canonical_sha: None,
            helpers: &[],
            replaced: &[],
            blob: "2b152925f556a5c31ba1b230f20ed4cac50ece1e",
            stamped: "---\r\nqontinui-provenance: source=served canonical=qontinui-claude-config:.claude/commands/kat-b.md blob=2b152925f556a5c31ba1b230f20ed4cac50ece1e runner_build=kat-build-1\r\n---\r\n# body\r\nline two\r\n",
            self_identifies: false,
            stripped: "# body\r\nline two\r\n",
        },
        Kat {
            name: "f-skill-md-with-helpers",
            body: Some("---\nname: kat-f\n---\n# skill\n"),
            source: "canonical",
            canonical: "qontinui-claude-config:.claude/skills/kat-f/SKILL.md",
            runner_build: "kat-build-1",
            canonical_sha: Some("0123456789ab"),
            helpers: &[
                ("lib/a b.py", "5626abf0f72e58d7a153368ba57db4c673c0e171"),
                ("run.sh", "f719efd430d52bcfc8566a43b2eb655688d38871"),
            ],
            replaced: &[],
            blob: "5c76eae4c246b8d503725d7608e6c83a0a194d5d",
            stamped: "---\nqontinui-provenance: source=canonical canonical=qontinui-claude-config:.claude/skills/kat-f/SKILL.md blob=5c76eae4c246b8d503725d7608e6c83a0a194d5d runner_build=kat-build-1 canonical_sha=0123456789ab helpers=lib/a%20b.py:5626abf0f72e58d7a153368ba57db4c673c0e171,run.sh:f719efd430d52bcfc8566a43b2eb655688d38871\nname: kat-f\n---\n# skill\n",
            self_identifies: true,
            stripped: "---\nname: kat-f\n---\n# skill\n",
        },
        Kat {
            name: "f-skill-md-with-helpers and the texts an unfinished pass replaces",
            body: Some("---\nname: kat-f\n---\n# skill\n"),
            source: "canonical",
            canonical: "qontinui-claude-config:.claude/skills/kat-f/SKILL.md",
            runner_build: "kat-build-1",
            canonical_sha: Some("0123456789ab"),
            helpers: &[
                ("lib/a b.py", "5626abf0f72e58d7a153368ba57db4c673c0e171"),
                ("run.sh", "f719efd430d52bcfc8566a43b2eb655688d38871"),
            ],
            replaced: &[
                ("lib/a b.py", "1111111111111111111111111111111111111111"),
                ("lib/a b.py", "2222222222222222222222222222222222222222"),
            ],
            blob: "5c76eae4c246b8d503725d7608e6c83a0a194d5d",
            stamped: "---\nqontinui-provenance: source=canonical canonical=qontinui-claude-config:.claude/skills/kat-f/SKILL.md blob=5c76eae4c246b8d503725d7608e6c83a0a194d5d runner_build=kat-build-1 canonical_sha=0123456789ab helpers=lib/a%20b.py:5626abf0f72e58d7a153368ba57db4c673c0e171,run.sh:f719efd430d52bcfc8566a43b2eb655688d38871 replaced=lib/a%20b.py:1111111111111111111111111111111111111111,lib/a%20b.py:2222222222222222222222222222222222222222\nname: kat-f\n---\n# skill\n",
            self_identifies: true,
            stripped: "---\nname: kat-f\n---\n# skill\n",
        },
    ];

    /// The Rust stamp, strip, parse and verify answer the shared fixture's
    /// literal bytes. `with_provenance` always writes THIS build's id, so its
    /// output is compared with the fixture's `runner_build` substituted in.
    #[test]
    fn the_shared_known_answer_fixture_holds() {
        for kat in KAT {
            let name = kat.name;
            if let Some(body) = kat.body {
                assert_eq!(git_blob_id(body.as_bytes()), kat.blob, "{name}: blob");
                let helpers = kat
                    .helpers
                    .iter()
                    .map(|(rel, blob)| (rel.to_string(), blob.to_string()))
                    .collect();
                let replaced: Vec<(String, String)> = kat
                    .replaced
                    .iter()
                    .map(|(rel, blob)| (rel.to_string(), blob.to_string()))
                    .collect();
                let written = with_provenance_and_helpers(
                    kat.canonical,
                    body,
                    kat.source,
                    kat.canonical_sha,
                    &helpers,
                    &replaced,
                )
                .replacen(
                    &format!("runner_build={RUNNER_BUILD}"),
                    &format!("runner_build={}", kat.runner_build),
                    1,
                );
                assert_eq!(written, kat.stamped, "{name}: stamped bytes");
            }
            let (line, stripped) = strip_provenance(kat.stamped).expect(name);
            assert_eq!(stripped, kat.stripped, "{name}: stripped bytes");
            for (rel, blob) in kat.helpers {
                assert_eq!(line.helper_blob(rel), Some(*blob), "{name}: {rel}");
            }
            let replaced: Vec<(String, String)> = kat
                .replaced
                .iter()
                .map(|(rel, blob)| (encode_helper_path(rel), blob.to_string()))
                .collect();
            assert_eq!(
                line.helpers.as_ref().map_or(0, |h| h.len()),
                kat.helpers.len(),
                "{name}: helper count"
            );
            assert_eq!(
                line,
                ProvenanceLine {
                    source: kat.source.to_string(),
                    canonical: kat.canonical.to_string(),
                    blob: kat.blob.to_string(),
                    runner_build: kat.runner_build.to_string(),
                    canonical_sha: kat.canonical_sha.map(str::to_string),
                    helpers: line.helpers.clone(),
                    replaced,
                },
                "{name}: parsed line"
            );
            assert_eq!(
                provenance_consistent(kat.stamped).is_ok(),
                kat.self_identifies,
                "{name}: self-identification"
            );
        }
    }
}
