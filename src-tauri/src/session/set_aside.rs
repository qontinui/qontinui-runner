//! Files that could not be read and are kept beside the place where their next
//! version is written, for two weeks, in case somebody can still use them.

use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

const KEPT_FOR: i64 = 14 * 24 * 60 * 60 * 1000;

/// Move the file at `path` out of the way of its next version.
pub(crate) fn set_aside(path: &Path, now: i64) -> io::Result<PathBuf> {
    let aside = path.with_extension(format!("unread-{now}.json"));
    std::fs::rename(path, &aside)?;
    Ok(aside)
}

/// Delete what was set aside from `path` more than two weeks ago.
pub(crate) fn drop_old(path: &Path, now: i64) {
    let Some((folder, stem)) = path.parent().zip(path.file_stem().and_then(OsStr::to_str)) else {
        return;
    };
    let start = format!("{stem}.unread-");
    let set_aside_at = |file: &Path| -> Option<i64> {
        let name = file.file_name()?.to_str()?;
        let at = name.strip_prefix(&start)?.strip_suffix(".json")?;
        at.parse().ok()
    };
    for file in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let file = file.path();
        if set_aside_at(&file).is_some_and(|at| now - at >= KEPT_FOR) {
            if let Err(e) = std::fs::remove_file(&file) {
                tracing::warn!(file = %file.display(), error = %e, "an old unreadable file was not deleted");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_798_106_520_000;

    #[test]
    fn what_was_set_aside_is_there_for_two_weeks() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("list.json");
        let names = || {
            let files = std::fs::read_dir(folder.path()).unwrap();
            let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
            let mut names: Vec<_> = names.collect();
            names.sort();
            names
        };
        std::fs::write(&path, "{ half").unwrap();
        // Nothing of these is the file's own.
        let others = ["list.unread-soon.json", "other.unread-7.json"];
        for other in others {
            std::fs::write(folder.path().join(other), "").unwrap();
        }
        let aside = set_aside(&path, NOW).unwrap();
        assert_eq!(std::fs::read_to_string(&aside).unwrap(), "{ half");
        drop_old(&path, NOW + KEPT_FOR - 1);
        assert_eq!(names().len(), 3);
        drop_old(&path, NOW + KEPT_FOR);
        assert_eq!(names(), others);
    }

    #[test]
    fn a_file_that_cannot_be_moved_stays_where_it_is() {
        let folder = tempfile::tempdir().unwrap();
        assert!(set_aside(&folder.path().join("none.json"), NOW).is_err());
    }
}
