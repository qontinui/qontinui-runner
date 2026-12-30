//! What git knows of a checkout and `git status` does not say.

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
        if mode == "160000" {
            index.modules.push(path);
        } else if tag == "S" || tag.chars().all(char::is_lowercase) {
            index.overlooked.push((path, id.to_string()));
        }
    }
    Ok(index)
}

impl Index {
    /// The overlooked files that differ from what git has. One that is not there
    /// belongs to a part of the repository that was never checked out.
    pub fn changed_unseen(&self, git: &Git) -> Result<Vec<String>, String> {
        let there = self.overlooked.iter();
        let there = there.filter(|(path, _)| git.tree.path.join(path).is_file());
        let there: Vec<_> = there.collect();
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
}
