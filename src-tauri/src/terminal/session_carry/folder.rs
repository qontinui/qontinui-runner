//! Where one account holds a session's transcript, and leaving exactly one
//! copy there after a migration.
//!
//! Claude Code keeps `<sid>.jsonl` in the project folder of the directory it
//! ran in, which is not always the one the session's record names: `claude`
//! started in a subdirectory, or through a symlink, writes into another folder
//! of the same account. `claude --resume <sid>` finds a lone copy in any of
//! them. With two it takes the one in the folder of the directory it runs in,
//! not the newest (probed with 2.1.358 on 2027-01-02). So the carry looks in
//! every folder, and a migration leaves no second copy at its destination.
//! Plan `2027-01-02-account-move-makes-a-stopped-subagent-block-the-finish`,
//! Phase 2.

use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tracing::{error, warn};

use super::{claim_diverged_backup, path_is_free, rename_with_retry};
use crate::terminal::transcript::session_transcript_path;

/// The copies of one session's transcript that one account holds.
#[derive(Debug, Default)]
pub(super) struct Copies {
    /// The recorded folder's first, then the others by folder name. A link to
    /// a transcript, or a linked folder, is listed under its own path.
    pub paths: Vec<PathBuf>,
    /// Why a place could not be looked at. What is there is UNKNOWN, never
    /// "no copy".
    pub failures: Vec<String>,
}

/// Every `<root>/projects/*/<sid>.jsonl`. Only "not found" means no copy, which
/// includes a link whose target is gone. A plain file in `projects/` is not a
/// project folder and is passed over.
pub(super) fn copies_in(root: &Path, working_dir: &str, claude_session_id: &str) -> Copies {
    let recorded = session_transcript_path(root, working_dir, claude_session_id);
    let mut copies = Copies::default();
    copies.look_at(recorded.clone());
    let projects = root.join("projects");
    let listed =
        std::fs::read_dir(&projects).and_then(Iterator::collect::<std::io::Result<Vec<_>>>);
    let mut folders: Vec<PathBuf> = match listed {
        Ok(entries) => entries.iter().map(std::fs::DirEntry::path).collect(),
        Err(e) if e.kind() == ErrorKind::NotFound => return copies,
        Err(e) => {
            let why = format!("list {} failed: {e}", projects.display());
            copies.failures.push(why);
            return copies;
        }
    };
    folders.sort_unstable();
    for folder in folders {
        if Some(folder.as_path()) == recorded.parent() {
            continue;
        }
        // Follows links: a linked folder is one Claude Code can resume from.
        match std::fs::metadata(&folder) {
            Ok(meta) if meta.is_dir() => {
                copies.look_at(folder.join(format!("{claude_session_id}.jsonl")));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                let why = format!("stat {} failed: {e}", folder.display());
                copies.failures.push(why);
            }
        }
    }
    copies
}

impl Copies {
    fn look_at(&mut self, path: PathBuf) {
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => self.paths.push(path),
            Ok(_) => self
                .failures
                .push(format!("{} is not a regular file", path.display())),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => self
                .failures
                .push(format!("stat {} failed: {e}", path.display())),
        }
    }
}

/// The name of the project folder `transcript` is in.
pub(super) fn folder_name(transcript: &Path) -> Option<&OsStr> {
    transcript.parent()?.file_name()
}

/// The file behind `found`, a copy under `root`, when `found` is reached
/// through a link to another project folder of the same account; otherwise
/// `found` itself. The session's `<sid>/` is beside the real file, not beside
/// the link.
pub(super) fn real_file(root: &Path, found: &Path) -> PathBuf {
    let behind = || {
        let real = std::fs::canonicalize(found).ok()?;
        let folder = folder_name(&real)?;
        let same_account = real.parent()?.parent()?
            == std::fs::canonicalize(root.join("projects")).ok()?.as_path();
        let elsewhere = Some(folder) != folder_name(found);
        let same_name = real.file_name() == found.file_name();
        // Spelled from `root`, not canonically.
        let spelled = root.join("projects").join(folder).join(found.file_name()?);
        (same_account && elsewhere && same_name).then_some(spelled)
    };
    behind().unwrap_or_else(|| found.to_path_buf())
}

/// The copies a migration moved out of the way, to move back when it fails.
#[derive(Debug, Default)]
#[must_use = "a carry that fails afterwards must move them back"]
pub(super) struct MovedAside(Vec<(PathBuf, PathBuf)>);

/// Move every one of `copies`, the destination account's, aside, to
/// `<sid>.jsonl.diverged-<ms>` beside it, except `keep` and other ways to reach
/// that file. `keep` need not exist yet. The caller passes as `keep` the live
/// source when one of the copies is that very file ([`same_file_among`]), so it
/// is never moved. All or nothing: when a copy cannot be moved, or the account
/// could not be listed completely, the ones already moved are moved back and
/// the error says so.
pub(super) fn move_others_aside(
    copies: Copies,
    keep: &Path,
    rename_aside: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
) -> Result<MovedAside, String> {
    if !copies.failures.is_empty() {
        return Err(format!(
            "cannot tell whether the destination holds another copy of the transcript: {} — nothing written",
            copies.failures.join("; ")
        ));
    }
    let keep = resolved(keep);
    let mut moved = MovedAside::default();
    for copy in copies.paths {
        // One that is gone went with an earlier one: the same file through a
        // linked folder, or a link to it.
        let gone = std::fs::metadata(&copy).is_err_and(|e| e.kind() == ErrorKind::NotFound);
        if gone || resolved(&copy) == keep {
            continue;
        }
        if let Err(error) = moved.move_aside(&copy, rename_aside) {
            return Err(format!(
                "another copy of the transcript, {}, could not be moved aside: {error}{}",
                copy.display(),
                moved.restore()
            ));
        }
    }
    Ok(moved)
}

/// The one of `copies` that is the same file as `source`, when accounts share a
/// folder or one holds a link into the other.
pub(super) fn same_file_among<'a>(copies: &'a Copies, source: &Path) -> Option<&'a Path> {
    let source = std::fs::canonicalize(source).ok()?;
    let mut copies = copies.paths.iter().map(PathBuf::as_path);
    copies.find(|copy| std::fs::canonicalize(copy).is_ok_and(|real| real == source))
}

/// Whether `a` and `b` are in the same folder, whatever links lead there. Of
/// the same transcript: whether both have the same `<sid>/` beside them.
pub(super) fn same_folder(a: &Path, b: &Path) -> bool {
    let folder = |path: &Path| std::fs::canonicalize(path.parent()?).ok();
    folder(a).is_some_and(|a| folder(b) == Some(a))
}

/// `path` with its links resolved; for a file that is not there, its folder's.
fn resolved(path: &Path) -> PathBuf {
    std::fs::canonicalize(path)
        .ok()
        .or_else(|| {
            let folder = std::fs::canonicalize(path.parent()?).ok()?;
            Some(folder.join(path.file_name()?))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

impl MovedAside {
    fn move_aside(
        &mut self,
        copy: &Path,
        rename_aside: &mut dyn FnMut(&Path, &Path) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        let backup = claim_diverged_backup(copy)?;
        let renamed = rename_aside(copy, &backup);
        // A rename can move the file and then report an error.
        if renamed.is_ok() || path_is_free(copy) {
            warn!(
                copy = %copy.display(),
                backup = %backup.display(),
                "session transcript carry: another copy of the session in the destination account was moved aside, since --resume could take it instead of the live one"
            );
            self.0.push((copy.to_path_buf(), backup));
        } else if std::fs::symlink_metadata(&backup).is_ok_and(|m| m.is_file() && m.len() == 0) {
            // The placeholder the claim created.
            let _ = std::fs::remove_file(&backup);
        }
        renamed
    }

    /// Move them back, each only onto a free path, and say for the caller's
    /// error where any that could not be moved back is.
    pub(super) fn restore(self) -> String {
        let mut kept = String::new();
        for (copy, backup) in self.0.into_iter().rev() {
            let back = if path_is_free(&copy) {
                rename_with_retry(&backup, &copy)
            } else {
                Err(std::io::Error::from(ErrorKind::AlreadyExists))
            };
            if let Err(e) = back {
                error!(copy = %copy.display(), backup = %backup.display(), error = %e, "session transcript carry: a copy moved aside could not be moved back");
                kept.push_str(&format!(
                    "; {} is preserved at {} ({e})",
                    copy.display(),
                    backup.display()
                ));
            }
        }
        kept
    }
}
