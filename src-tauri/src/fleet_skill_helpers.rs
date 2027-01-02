//! Whose text is a helper file of a provisioned skill?
//!
//! A `SKILL.md` carries a mark that says whether somebody edited it
//! ([`crate::provenance`]). A helper file beside it cannot: a key line in a
//! `.sh` is a syntax error. So before [`crate::fleet_skills`] replaces a helper
//! that is already on disk, [`runners_helpers`] looks for its bytes in what the
//! runner is known to have written there:
//!
//! 1. the text this pass would write;
//! 2. the blobs the skill's mark records for it (`helpers=`, and `replaced=` after
//!    a pass that did not finish), exact for every file a build since then wrote;
//! 3. [`SHIPPED_HELPERS`], every text the file was ever bundled with, for the
//!    marks of older builds;
//! 4. for a `source=canonical` mark without `helpers=`, the file at the mark's
//!    `canonical_sha`, when the runner's mirror still holds that commit.
//!
//! A helper found in none of them is the user's, and so is one that cannot be
//! read: git could not bring an untracked file back. A helper the runner wrote
//! and no longer ships is asked about as well: the skill's folder is hidden from
//! `git status`, so an edit to it would go unseen.

use std::collections::BTreeMap;
use std::path::Path;

use crate::canonical_corpus::Mirror;
use crate::fleet_agents::fold_crlf;
use crate::fleet_skills::{FLEET_SKILLS, SKILL_MANIFEST};
use crate::provenance::{
    decode_helper_path, encode_helper_path, git_blob_id, own_mark, skill_canonical,
    strip_provenance, ProvenanceLine,
};
use crate::provision_exclude::{same_bytes, Owner};
use crate::provision_guard::TrackedPaths;
use qontinui_types::agent_text_units::AgentTextUnitFiles;

/// Every text each helper file was ever bundled with, one line per file:
/// `<skill>/<path> <blob> <blob>...`, blobs sorted, the name spelled as in a mark
/// ([`encode_helper_path`]).
///
/// A line lists the file's history in `src/fleet_skills/` of this repository
/// (`origin/main` and every release tag) and its source's history in
/// `.claude/skills/` on qontinui-claude-config main, which the canonical rung
/// serves from. Files no longer bundled keep their lines: an old workdir may
/// still hold them. A blob missing here keeps an old copy in place and destroys
/// nothing, and
/// [`tests::every_bundled_helper_is_in_the_shipped_list`] fails when a bundled
/// text is not listed, so a re-sync must add its blob.
const SHIPPED_HELPERS: &str = include_str!("fleet_skill_helpers.txt");

/// True when `list` names one of `blobs` for the helper `unit`
/// (`<skill>/<path>`).
fn list_names(list: &str, unit: &str, blobs: &[String]) -> bool {
    let unit = encode_helper_path(unit);
    list.lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(name, _)| *name == unit)
        .any(|(_, known)| known.split(' ').any(|k| blobs.iter().any(|b| b == k)))
}

/// The path inside `skill` of every helper [`SHIPPED_HELPERS`] knows for it.
fn listed_paths(skill: &str) -> Vec<String> {
    let prefix = encode_helper_path(skill) + "/";
    SHIPPED_HELPERS
        .lines()
        .filter_map(|line| line.split_once(' ')?.0.strip_prefix(&prefix))
        .filter_map(decode_helper_path)
        .collect()
}

/// Why `relative` cannot be written safely under `root`: something on the way to
/// it is there and is no real directory (a symbolic link would carry the write
/// out of this tree), or it exists itself and is no regular file. `None` when it
/// is absent or a regular file.
pub(crate) fn not_a_plain_file(root: &Path, relative: &Path) -> Option<String> {
    let mut path = root.to_path_buf();
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let is_last = parts.peek().is_none();
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => return Some(format!("{} could not be inspected ({e})", path.display())),
            Ok(meta) if is_last && meta.is_file() => return None,
            Ok(meta) if !is_last && meta.is_dir() => {}
            Ok(_) => {
                let wanted = if is_last {
                    "regular file"
                } else {
                    "real directory"
                };
                return Some(format!("{} is not a {wanted}", path.display()));
            }
        }
    }
    None
}

/// A skill's files on disk, every one of them the runner's own.
pub(crate) struct RunnersCopy {
    /// The mark in its `SKILL.md`, if there is one.
    pub(crate) mark: Option<ProvenanceLine>,
    /// `SKILL.md` as it was read, or `None` when it is absent.
    pub(crate) manifest: Option<Vec<u8>>,
    /// The bytes of each helper that exists, by path inside the skill. It holds
    /// the ones the runner wrote and no longer ships too.
    pub(crate) helpers: BTreeMap<String, Vec<u8>>,
}

/// The helpers of `skill` on disk, or, as the reason to keep the whole skill, the
/// first one that the runner is not known to have written.
///
/// `files` are the texts this pass would write, by path inside the skill. A file
/// git tracks is not asked about. `mirror` is where a mark's `canonical_sha` is
/// looked up.
pub(crate) fn runners_helpers(
    skills_dir: &Path,
    skill: &str,
    files: &AgentTextUnitFiles,
    tracked: &TrackedPaths,
    mirror: Option<&Mirror>,
) -> Result<RunnersCopy, String> {
    let dir = skills_dir.join(skill);
    // The caller has already kept a skill whose SKILL.md is the user's, so an
    // absent mark here means there is no SKILL.md, or one without a mark.
    let mark = own_mark(&dir.join(SKILL_MANIFEST), &skill_canonical(skill));
    let mut paths: Vec<String> = files.keys().cloned().collect();
    let written_before = match &mark {
        Some(m) if m.helpers.is_some() => m.helper_paths(),
        Some(_) => listed_paths(skill),
        None => Vec::new(),
    };
    paths.extend(
        written_before
            .into_iter()
            .filter(|p| !files.contains_key(p)),
    );
    paths.retain(|p| p != SKILL_MANIFEST && !tracked.contains(&Path::new(skill).join(p)));

    let mut found = BTreeMap::new();
    let mut at_sha: Option<Result<BTreeMap<String, String>, String>> = None;
    for rel in paths {
        let unit = format!("{skill}/{rel}");
        if let Some(why) = not_a_plain_file(skills_dir, Path::new(&unit)) {
            return Err(format!("its helper file {rel} was not checked: {why}"));
        }
        let bytes = match std::fs::read(dir.join(&rel)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("its helper file {rel} could not be read ({e})")),
        };
        // A checkout or an editor may have given the runner's text other line
        // ends; that alone is no work of the user's.
        let ships_now = files
            .get(&rel)
            .is_some_and(|text| fold_crlf(&bytes) == fold_crlf(text.as_bytes()));
        if ships_now || is_known(mark.as_ref(), &unit, &rel, &bytes) {
            found.insert(rel, bytes);
            continue;
        }
        let why = match &mark {
            Some(ProvenanceLine {
                helpers: None,
                canonical_sha: Some(sha),
                ..
            }) => match at_sha.get_or_insert_with(|| blobs_at(mirror, sha, skill)) {
                Ok(at) if at.get(&rel).is_some_and(|b| blobs_of(&bytes).contains(b)) => {
                    found.insert(rel, bytes);
                    continue;
                }
                Ok(_) => format!("differs from what the runner wrote there (commit {sha})"),
                Err(e) => format!("has an origin that could not be read: {e}"),
            },
            Some(m) if m.helpers.is_none() && matches!(&*m.source, "served" | "disk_cache") => {
                "has an origin that could not be read: the account's text of that time is not \
                 kept"
                    .to_string()
            }
            Some(_) => "differs from every text the runner wrote there".to_string(),
            None => {
                let why = "has an origin that could not be read: no mark in SKILL.md, and it is \
                           none of the texts this program ever shipped there";
                if dir.join(SKILL_MANIFEST).exists() {
                    why.to_string()
                } else {
                    format!(
                        "{why}. SKILL.md is missing; to get Qontinui's version of this skill back, \
                         delete its whole folder {}",
                        dir.display()
                    )
                }
            }
        };
        return Err(format!("its helper file {rel} {why}"));
    }
    Ok(RunnersCopy {
        mark,
        manifest: None,
        helpers: found,
    })
}

/// The blob of `bytes` as they are and, if that is another, with CRLF folded to LF.
fn blobs_of(bytes: &[u8]) -> Vec<String> {
    let mut blobs = vec![git_blob_id(bytes)];
    if bytes.windows(2).any(|pair| pair == b"\r\n") {
        blobs.push(git_blob_id(&fold_crlf(bytes)));
    }
    blobs
}

/// True when `mark` or [`SHIPPED_HELPERS`] names `bytes` as a text the runner
/// wrote at `rel`, which is `unit` (`<skill>/<rel>`).
fn is_known(mark: Option<&ProvenanceLine>, unit: &str, rel: &str, bytes: &[u8]) -> bool {
    let blobs = blobs_of(bytes);
    let recorded = mark.map_or_else(Vec::new, |m| m.known_blobs(rel));
    recorded.iter().any(|r| blobs.iter().any(|b| b == r))
        || list_names(SHIPPED_HELPERS, unit, &blobs)
}

/// Whose a skill's folder or file is, for the exclude pass.
pub(crate) const OWNER: Owner = Owner { is_ours, was_ours };

/// Is `relative`, under `skills_dir`, the runner's own, with nobody's change in it?
/// It is a skill's folder or one file in it.
///
/// A folder is the runner's when everything in it is. A file the user added makes
/// it theirs too: one line hides the whole folder from git, and that file with it.
/// Each worktree's own pass and a pass that looks at the others ask this same
/// question, so the line does not come and go.
pub(crate) fn is_ours(skills_dir: &Path, relative: &Path, written_to: Option<&Path>) -> bool {
    let Some(spelled) = relative.to_str().map(|r| r.replace('\\', "/")) else {
        return false;
    };
    let (skill, file) = match spelled.split_once('/') {
        Some((skill, file)) => (skill, Some(file)),
        None => (spelled.as_str(), None),
    };
    // Read and hashed only once a file differs from the one this pass wrote.
    let mark = std::cell::OnceCell::new();
    let mark = || {
        let manifest = skills_dir.join(skill).join(SKILL_MANIFEST);
        mark.get_or_init(|| own_mark(&manifest, &skill_canonical(skill)))
            .as_ref()
    };
    let file_is_ours = |rel: &str| {
        let unit = format!("{skill}/{rel}");
        let path = skills_dir.join(&unit);
        if not_a_plain_file(skills_dir, Path::new(&unit)).is_some() {
            false
        } else if written_to.is_some_and(|here| same_bytes(&path, &here.join(&unit))) {
            true
        } else if rel == SKILL_MANIFEST {
            mark().is_some()
        } else {
            std::fs::read(&path).is_ok_and(|bytes| is_known(mark(), &unit, rel, &bytes))
        }
    };
    match file {
        Some(rel) => file_is_ours(rel),
        None => {
            file_is_ours(SKILL_MANIFEST)
                && files_below(&skills_dir.join(skill), "")
                    .is_some_and(|all| all.iter().all(|rel| file_is_ours(rel)))
        }
    }
}

/// Did this runner ever write the skill `relative` is in? It bundles the name, as
/// it does every name it ever did, or `SKILL.md` has a mark, intact or not.
fn was_ours(skills_dir: &Path, relative: &Path) -> bool {
    let Some(skill) = relative.components().next() else {
        return false;
    };
    let skill = Path::new(&skill);
    FLEET_SKILLS.get_dir(skill).is_some()
        || std::fs::read_to_string(skills_dir.join(skill).join(SKILL_MANIFEST))
            .is_ok_and(|text| strip_provenance(&text).is_some())
}

/// Every path below `dir`, each after `prefix`, without what a run of a helper
/// leaves (`__pycache__`) and the temporary file of a write. `None` when a folder
/// cannot be listed or a name is not text.
fn files_below(dir: &Path, prefix: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        let rel = format!("{prefix}{name}");
        if entry.file_type().ok()?.is_dir() {
            if name != "__pycache__" {
                out.extend(files_below(&entry.path(), &format!("{rel}/"))?);
            }
        } else if !(name.starts_with('.') && name.ends_with(".tmp")) {
            out.push(rel);
        }
    }
    Some(out)
}

/// The blobs of `skill`'s files at the commit `sha`, out of the runner's mirror.
fn blobs_at(
    mirror: Option<&Mirror>,
    sha: &str,
    skill: &str,
) -> Result<BTreeMap<String, String>, String> {
    mirror
        .ok_or_else(|| "there is no mirror".to_string())
        .and_then(|m| m.skill_blobs(sha, skill))
        .map_err(|e| format!("commit {sha} is not readable in the runner's mirror ({e})"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bundled text that is missing from the list would be kept as the user's
    /// by every later version, so a re-sync must add its blob.
    #[test]
    fn every_bundled_helper_is_in_the_shipped_list() {
        let mut checked = 0usize;
        for skill in crate::fleet_skills::embedded_skills() {
            for (rel, text) in &skill.files {
                if rel == crate::fleet_skills::SKILL_MANIFEST {
                    continue;
                }
                let unit = format!("{}/{rel}", skill.name);
                let blob = git_blob_id(text.as_bytes());
                assert!(
                    list_names(SHIPPED_HELPERS, &unit, &[blob.clone()]),
                    "{unit}'s bundled blob {blob} is missing from src/fleet_skill_helpers.txt; \
                     add it to its line"
                );
                checked += 1;
            }
        }
        assert!(checked > 0, "no helper file was checked");
    }

    /// A space in a file's name does not split its line.
    #[test]
    fn the_list_spells_a_name_as_a_mark_does() {
        let blob = git_blob_id(b"x");
        let list = format!("a/u%20v.sh {blob}\n");
        assert!(list_names(&list, "a/u v.sh", &[blob.clone()]));
        assert!(!list_names(&list, "a/u", &[blob]));
    }

    /// The list is read line by line with no parser to complain, so its shape is
    /// held here: one line per file, sorted, each blob once.
    #[test]
    fn the_shipped_list_is_well_formed() {
        let names: Vec<&str> = SHIPPED_HELPERS
            .lines()
            .map(|line| {
                let (name, blobs) = line.split_once(' ').expect("a name and its blobs");
                assert!(crate::provenance::is_helper_path(name), "{name}");
                let blobs: Vec<&str> = blobs.split(' ').collect();
                assert!(blobs.is_sorted_by(|a, b| a < b), "{name}");
                for blob in blobs {
                    assert!(blob.len() == 40, "{name} {blob}");
                    assert!(blob.bytes().all(|b| b.is_ascii_hexdigit()), "{name} {blob}");
                }
                name
            })
            .collect();
        assert!(names.is_sorted_by(|a, b| a < b));
    }
}
