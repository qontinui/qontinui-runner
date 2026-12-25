//! What git knows of a checkout and `git status` does not say.

use super::git::Git;

/// Windows takes no more than 32,000 characters for one command.
const AT_ONCE: usize = 50;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Index {
    /// The folders of its submodules, checked out or not.
    pub modules: Vec<String>,
    /// Files that git was told to take for unchanged (`--assume-unchanged`,
    /// `--skip-worktree`), with the number of what it has of them.
    overlooked: Vec<(String, String)>,
}

pub(super) fn of(git: &Git) -> Result<Index, String> {
    let printed = git.ask(&["ls-files", "--stage", "-v", "-z"])?;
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
