//! What git knows of a checkout and `git status` does not say.

use std::io::ErrorKind;

use super::git::Git;

/// Windows takes no more than 32,000 characters for one command.
const AT_ONCE: usize = 50;

/// How much of the list of all files is kept. One takes about 100 bytes, and some
/// repositories have half a million.
const LONGEST: usize = 64 * 1024 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Index {
    /// The folders of its submodules, checked out or not.
    pub modules: Vec<String>,
    /// Files that git was told to take for unchanged (`--assume-unchanged`,
    /// `--skip-worktree`), with the number of what it has of them.
    overlooked: Vec<(String, String)>,
    /// Those of both whose name is not UTF-8. The name kept here leads to nothing.
    pub unnamed: Vec<String>,
}

pub(super) fn of(git: &Git) -> Result<Index, String> {
    let printed = git.ask_for(&["ls-files", "--stage", "-v", "-z"], LONGEST)?;
    if printed.cut {
        return Err("git ls-files listed more files than can be kept".into());
    }
    let mut index = Index::default();
    let text = String::from_utf8_lossy(&printed.out);
    for record in text.split('\0').filter(|record| !record.is_empty()) {
        // `<tag> <mode> <number> <stage>`, a tab, and the path.
        let parts = record.split_once('\t').and_then(|(fields, path)| {
            let fields: Vec<&str> = fields.split(' ').collect();
            let [tag, mode, id, _] = fields[..] else {
                return None;
            };
            Some((tag, mode, id, path.to_string()))
        });
        let (tag, mode, id, path) =
            parts.ok_or_else(|| format!("git ls-files printed an unknown record: {record}"))?;
        let module = mode == "160000";
        if !module && tag != "S" && !tag.chars().all(char::is_lowercase) {
            continue;
        }
        if path.contains(char::REPLACEMENT_CHARACTER) {
            index.unnamed.push(path);
        } else if module {
            index.modules.push(path);
        } else {
            index.overlooked.push((path, id.to_string()));
        }
    }
    Ok(index)
}

impl Index {
    /// The overlooked files that differ from what git has. One that is not there
    /// belongs to a part of the repository that was never checked out.
    pub fn changed_unseen(&self, git: &Git) -> Result<Vec<String>, String> {
        let mut there = Vec::new();
        for some in &self.overlooked {
            match std::fs::metadata(git.tree.path.join(&some.0)) {
                Ok(meta) if meta.is_file() => there.push(some),
                Ok(_) => {}
                Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
                Err(e) => return Err(format!("{}: {e}", some.0)),
            }
        }
        let mut changed = Vec::new();
        for some in there.chunks(AT_ONCE) {
            let mut args = vec!["hash-object", "--"];
            args.extend(some.iter().map(|(path, _)| path.as_str()));
            let ids = git.lines(&args)?;
            if ids.len() != some.len() {
                return Err("git hash-object did not answer for every file".into());
            }
            let differ = some.iter().zip(ids).filter(|((_, id), now)| id != now);
            changed.extend(differ.map(|((path, _), _)| path.clone()));
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::only_here;
    use super::super::testing::{git, soon, World};
    use super::*;
    use crate::process_helpers::{no_window, run_with_timeout_input, MAX_CAPTURED_BYTES};

    /// The list of all its files is longer than what is kept of other answers.
    #[test]
    fn a_repository_with_very_many_files_is_read_to_its_end() {
        let world = World::new();
        let tree = world.worktree("a");
        let id_of = |what: &str| git(&tree.path, &["rev-parse", what]);
        let (file, commit) = (id_of("HEAD:read.me"), id_of("HEAD"));
        let folder = "a-folder-with-a-rather-long-name/".repeat(6);
        let mut entries: String = (0..20_000)
            .map(|n| format!("100644 {file} 0\t{folder}{n}\n"))
            .collect();
        entries += &format!("160000 {commit} 0\tz-the-last-one\n");
        let mut fill = no_window("git");
        fill.current_dir(&tree.path)
            .args(["update-index", "--index-info"]);
        run_with_timeout_input(fill, std::time::Duration::from_secs(60), entries.into()).unwrap();

        let git = Git {
            tree: &tree,
            until: soon(),
        };
        let list = git.ask(&["ls-files", "--stage", "-v", "-z"]).unwrap();
        assert!(list.cut && list.out.len() == MAX_CAPTURED_BYTES);
        assert_eq!(of(&git).unwrap().modules, ["z-the-last-one"]);
    }

    /// Only some systems have such names. What is in the file does not matter:
    /// by the name git printed it is not to be found.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_overlooked_file_whose_name_is_not_utf_8_is_told_apart() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let world = World::new();
        let tree = world.worktree("a");
        std::fs::write(tree.path.join(OsStr::from_bytes(b"caf\xe9")), "one").unwrap();
        git(&tree.path, &["add", "-A"]);
        let list = || {
            let until = soon();
            of(&Git { tree: &tree, until }).unwrap()
        };
        assert_eq!(list(), Index::default());
        let mut overlook = no_window("git");
        overlook.current_dir(&tree.path);
        overlook.args(["update-index", "--skip-worktree", "-z", "--stdin"]);
        let limit = std::time::Duration::from_secs(60);
        run_with_timeout_input(overlook, limit, b"caf\xe9\0read.me\0".to_vec()).unwrap();
        let list = list();
        assert_eq!(list.unnamed, ["caf\u{fffd}"]);
        // The others are looked at all the same.
        let overlooked = list.overlooked.iter().map(|(path, _)| path.as_str());
        assert_eq!(overlooked.collect::<Vec<_>>(), ["read.me"]);

        let look = only_here::look(&tree, None, soon());
        let expected = "the name of caf\u{fffd} is not UTF-8";
        assert!(
            look.unread.iter().any(|why| why.ends_with(expected)),
            "{look:?}"
        );
    }
}
