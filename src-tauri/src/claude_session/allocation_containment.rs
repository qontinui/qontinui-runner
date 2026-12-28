//! Structural readings of where a directory belongs: does a directory that
//! resolves OUTSIDE the workspace root stand for something the workspace itself
//! names?
//!
//! These widen a trust fence (`terminal::manager`'s scope for minting Claude
//! workspace trust, and `paths`' `strict_cwd` boundary), so every one of them
//! refuses what it cannot resolve or read.

use std::path::Path;

use qontinui_runner_lib::observable_bridge::git_ops::origin_url;

use crate::agent_worktree::canonical_paths::origin_names_repo;

/// Do two resolved paths name one directory? Compared exactly, as paths, on
/// every OS: no name is case folded. On Windows `Path` equality folds only
/// the drive letter, which `canonicalize` reports in one case anyway.
///
/// Both readings that ask this ([`within_managed_primary`], and the second
/// reading of `trust_gate::path_is_within`) ask it of the resolved target of an
/// entry of a root and an ancestor of a resolved directory. Both come from
/// `std::fs::canonicalize`, which on Windows reports a directory by its final
/// path, verbatim prefix included. On a local volume each name is spelled as
/// the file system stores it. On a network path the server and share are
/// spelled as the route it was opened through named them, so two routes to
/// one directory can spell it differently (a short host name and its full
/// one, say); the compare then refuses, which is the side a trust reading must
/// fail on. A case fold here would read a directory beside that target, or
/// beside one of its ancestors, whose name folds to that directory's name (in
/// a case-sensitive place, or U+212A KELVIN SIGN against `k`) as that
/// directory, and a tree beneath it as under the root. Creating one takes
/// write access on the target's side, typically a data volume.
pub(crate) fn same_resolved(a: &Path, b: &Path) -> bool {
    a == b
}

/// Is `dir` a primary checkout the workspace names, or beneath one, although
/// it resolves outside `workspace_root`?
///
/// A fleet box may keep its checkouts on a data volume and link each into the
/// workspace: `<ws>/<repo>` is a symlink to `<data>/<repo>`. A directory there
/// canonicalizes outside the workspace root, so containment alone refuses it.
/// This reading admits it when some ancestor-or-self `A` of the resolved `dir`
/// is a [managed primary](is_managed_primary).
///
/// It is never wider than the physical layout it stands in for: linking a
/// checkout into the workspace takes the same write access as placing a clone
/// there, and a physical child of the workspace is in scope with no origin
/// check at all.
pub(crate) fn within_managed_primary(dir: &Path, workspace_root: &Path) -> bool {
    within_managed_primary_from(dir, workspace_root, dirs::home_dir().as_deref())
}

/// [`within_managed_primary`] over an injected home. Whatever does not resolve
/// refuses: the directory, the workspace root, or the home (`None` included),
/// without which condition 4 cannot be checked.
fn within_managed_primary_from(dir: &Path, workspace_root: &Path, home: Option<&Path>) -> bool {
    let Some(home) = home else {
        return false;
    };
    let (Ok(dir), Ok(workspace_root), Ok(home)) = (
        std::fs::canonicalize(dir),
        std::fs::canonicalize(workspace_root),
        std::fs::canonicalize(home),
    ) else {
        return false;
    };
    dir.ancestors()
        .any(|a| is_managed_primary(a, &workspace_root, &home))
}

/// Is the resolved `checkout` a primary checkout the workspace names under its
/// own name? All three paths are already canonical. Every condition must hold:
///
/// 1. `<ws>/<name>`, where `<name>` is `checkout`'s own directory name,
///    resolves to exactly `checkout`. The workspace itself names this checkout,
///    under its own name, at depth 1.
/// 2. `checkout/.git` is a directory and not a link to one, so `checkout` is a
///    primary checkout rather than a linked worktree or a plain directory.
/// 3. `checkout`'s `origin` names a repo called `<name>`. A missing or
///    unreadable origin refuses.
/// 4. `checkout` is neither the workspace root nor the user's home, nor an
///    ancestor of either: admitting one would admit everything beneath it.
fn is_managed_primary(checkout: &Path, workspace_root: &Path, home: &Path) -> bool {
    let Some(name) = checkout.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let named_by_workspace = std::fs::canonicalize(workspace_root.join(name))
        .is_ok_and(|target| same_resolved(&target, checkout));
    named_by_workspace
        && std::fs::symlink_metadata(checkout.join(".git")).is_ok_and(|m| m.is_dir())
        && origin_url(checkout).is_some_and(|url| origin_names_repo(&url, name))
        && !workspace_root.starts_with(checkout)
        && !home.starts_with(checkout)
}

/// Checkouts written by hand, with no `git` process: the reading only looks at
/// `.git`'s shape and the declared origin.
#[cfg(test)]
pub(crate) mod test_fixtures {
    use std::path::{Path, PathBuf};

    /// A primary checkout at `at` whose origin is `https://github.com/acme/<origin_repo>.git`,
    /// or which declares no origin.
    pub(crate) fn primary(at: &Path, origin_repo: Option<&str>) -> PathBuf {
        let git = at.join(".git");
        std::fs::create_dir_all(&git).unwrap();
        let config = match origin_repo {
            Some(repo) => format!(
                "[core]\n\tbare = false\n[remote \"origin\"]\n\turl = https://github.com/acme/{repo}.git\n"
            ),
            None => "[core]\n\tbare = false\n".to_string(),
        };
        std::fs::write(git.join("config"), config).unwrap();
        at.to_path_buf()
    }

    /// A linked worktree at `at`, of `primary`.
    #[cfg(unix)]
    pub(crate) fn linked_worktree(at: &Path, primary: &Path) -> PathBuf {
        let gitdir = primary.join(".git").join("worktrees").join("wt");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::create_dir_all(at).unwrap();
        std::fs::write(at.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        at.to_path_buf()
    }

    /// A workspace whose checkouts live on a separate data volume: `ws`, `data`
    /// and an unrelated `home`, all canonical.
    #[cfg(unix)]
    pub(crate) struct LinkedWorkspace {
        pub(crate) ws: PathBuf,
        pub(crate) data: PathBuf,
        pub(crate) home: PathBuf,
        _ws: tempfile::TempDir,
        _data: tempfile::TempDir,
    }

    #[cfg(unix)]
    impl LinkedWorkspace {
        pub(crate) fn new() -> Self {
            let (ws_tmp, data_tmp) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let ws = ws_tmp.path().canonicalize().unwrap().join("ws");
            let outer = data_tmp.path().canonicalize().unwrap();
            let (data, home) = (outer.join("data"), outer.join("home"));
            for dir in [&ws, &data, &home] {
                std::fs::create_dir(dir).unwrap();
            }
            Self {
                ws,
                data,
                home,
                _ws: ws_tmp,
                _data: data_tmp,
            }
        }

        /// `<ws>/<entry>`, a symlink to `target`.
        pub(crate) fn link(&self, entry: &str, target: &Path) -> PathBuf {
            let link = self.ws.join(entry);
            std::os::unix::fs::symlink(target, &link).unwrap();
            link
        }

        /// The managed layout: `<ws>/<repo>` linked to a primary at
        /// `<data>/<repo>` whose origin names `<repo>`. Returns `(link, primary)`.
        pub(crate) fn managed(&self, repo: &str) -> (PathBuf, PathBuf) {
            let checkout = primary(&self.data.join(repo), Some(repo));
            (self.link(repo, &checkout), checkout)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `same_resolved`, the compare both entry readings make between the
    /// resolved target of a root's entry and an ancestor of the resolved
    /// directory, is exact on every OS. A case fold there would read a
    /// directory beside the target, or beside one of its ancestors as every
    /// pair here does, whose name folds to that directory's name (a
    /// case-sensitive place on Windows, or U+212A KELVIN SIGN against `k`) as
    /// that directory, so a tree beneath it would read as under the root. This
    /// pins the compare, not the readings' use of it: the filesystem tests of
    /// the readings run off Windows only. Pure paths: none of them need exist.
    #[test]
    fn the_entry_reading_compares_resolved_paths_exactly() {
        for path in [
            r"\\?\D:\data\worktrees-data\01a0-uuid",
            "/data/worktrees-data/01a0-uuid",
        ] {
            assert!(same_resolved(Path::new(path), Path::new(path)));
        }
        for (target, beside) in [
            (
                r"\\?\D:\data\worktrees-data\01a0-uuid",
                r"\\?\D:\data\Worktrees-Data\01a0-uuid",
            ),
            (
                r"\\?\D:\data\worktrees-data\01a0-uuid",
                "\\\\?\\D:\\data\\wor\u{212A}trees-data\\01a0-uuid",
            ),
            (
                "/data/worktrees-data/01a0-uuid",
                "/data/wor\u{212A}trees-data/01a0-uuid",
            ),
            (
                "/data/worktrees-data/01a0-uuid",
                "/data/Worktrees-Data/01a0-uuid",
            ),
        ] {
            assert!(
                !same_resolved(Path::new(target), Path::new(beside)),
                "{beside} is not {target}"
            );
        }
    }

    /// The reading, over the layout it exists for. Symlinks, so unix only.
    #[cfg(unix)]
    mod managed_primary {
        use std::path::Path;

        use super::super::test_fixtures::{linked_worktree, primary, LinkedWorkspace};
        use super::super::within_managed_primary_from;

        fn reads(l: &LinkedWorkspace, dir: &Path) -> bool {
            within_managed_primary_from(dir, &l.ws, Some(&l.home))
        }

        #[test]
        fn a_linked_primary_is_admitted_by_link_by_target_and_beneath() {
            let l = LinkedWorkspace::new();
            let (link, checkout) = l.managed("repo");
            let sub = checkout.join("src").join("deep");
            std::fs::create_dir_all(&sub).unwrap();
            assert!(reads(&l, &link));
            assert!(reads(&l, &checkout));
            assert!(reads(&l, &sub));
            assert!(reads(&l, &link.join("src")));
        }

        #[test]
        fn a_linked_worktree_physically_beneath_a_managed_primary_is_admitted() {
            let l = LinkedWorkspace::new();
            let (_, checkout) = l.managed("repo");
            let wt = linked_worktree(&checkout.join("wt").join("a1"), &checkout);
            assert!(reads(&l, &wt));
        }

        #[test]
        fn a_link_to_a_plain_directory_is_refused() {
            let l = LinkedWorkspace::new();
            let plain = l.data.join("repo");
            std::fs::create_dir(&plain).unwrap();
            let link = l.link("repo", &plain);
            assert!(!reads(&l, &link));
            assert!(!reads(&l, &plain));
        }

        #[test]
        fn a_checkout_with_no_origin_is_refused() {
            let l = LinkedWorkspace::new();
            let link = l.link("repo", &primary(&l.data.join("repo"), None));
            assert!(!reads(&l, &link));
        }

        #[test]
        fn a_checkout_whose_origin_names_another_repo_is_refused() {
            let l = LinkedWorkspace::new();
            let link = l.link("repo", &primary(&l.data.join("repo"), Some("other")));
            assert!(!reads(&l, &link));
        }

        #[test]
        fn a_link_to_a_primary_of_another_name_is_refused() {
            let l = LinkedWorkspace::new();
            let link = l.link("repo", &primary(&l.data.join("other"), Some("other")));
            assert!(!reads(&l, &link));
        }

        /// The entry resolves to the PARENT of a directory that satisfies every
        /// other condition, so only an exact compare refuses it.
        #[test]
        fn a_link_to_the_parent_of_a_same_named_primary_is_refused() {
            let l = LinkedWorkspace::new();
            let checkout = primary(&l.data.join("repo"), Some("repo"));
            let link = l.link("repo", &l.data);
            assert!(!reads(&l, &checkout));
            assert!(!reads(&l, &link.join("repo")));
        }

        /// The worktree carries the workspace's name for it and its origin
        /// (read through the common dir) names the repo: only the shape of
        /// `.git` refuses it.
        #[test]
        fn a_link_to_a_linked_worktree_is_refused() {
            let l = LinkedWorkspace::new();
            let elsewhere = primary(&l.data.join("primaries").join("repo"), Some("repo"));
            let link = l.link("repo", &linked_worktree(&l.data.join("repo"), &elsewhere));
            assert!(!reads(&l, &link));
        }

        #[test]
        fn a_checkout_whose_git_dir_is_itself_a_link_is_refused() {
            let l = LinkedWorkspace::new();
            let elsewhere = primary(&l.data.join("primaries").join("repo"), Some("repo"));
            let checkout = l.data.join("repo");
            std::fs::create_dir(&checkout).unwrap();
            std::os::unix::fs::symlink(elsewhere.join(".git"), checkout.join(".git")).unwrap();
            let link = l.link("repo", &checkout);
            assert!(!reads(&l, &link));
        }

        #[test]
        fn a_link_at_depth_two_is_refused() {
            let l = LinkedWorkspace::new();
            let checkout = primary(&l.data.join("repo"), Some("repo"));
            std::fs::create_dir(l.ws.join("group")).unwrap();
            let link = l.link("group/repo", &checkout);
            assert!(!reads(&l, &link));
        }

        #[test]
        fn the_data_directory_itself_is_refused() {
            let l = LinkedWorkspace::new();
            l.managed("repo");
            assert!(!reads(&l, &l.data));
            // Nor does an unlinked neighbour ride along.
            assert!(!reads(
                &l,
                &primary(&l.data.join("unlinked"), Some("unlinked"))
            ));
        }

        #[test]
        fn a_dangling_link_is_refused() {
            let l = LinkedWorkspace::new();
            let link = l.link("repo", &l.data.join("not-there"));
            assert!(!reads(&l, &link));
        }

        /// A link inside a managed primary does not carry the primary with it:
        /// the directory is judged by where it resolves.
        #[test]
        fn a_link_out_of_a_managed_primary_is_refused() {
            let l = LinkedWorkspace::new();
            let (link, checkout) = l.managed("repo");
            let outside = l.data.join("outside");
            std::fs::create_dir(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, checkout.join("out")).unwrap();
            assert!(!reads(&l, &link.join("out")));
            assert!(!reads(&l, &link.join("..").join("outside")));
        }

        /// Every other condition holds for the home here: it is a git repo
        /// whose origin matches, linked under its own name.
        #[test]
        fn a_link_to_the_home_is_refused() {
            let l = LinkedWorkspace::new();
            let (link, home) = l.managed("me");
            assert!(within_managed_primary_from(&link, &l.ws, Some(&l.home)));
            assert!(!within_managed_primary_from(&link, &l.ws, Some(&home)));
            // Spelled through a link, the home is still the home.
            assert!(!within_managed_primary_from(&link, &l.ws, Some(&link)));
        }

        #[test]
        fn a_link_to_an_ancestor_of_the_home_is_refused() {
            let l = LinkedWorkspace::new();
            let (link, users) = l.managed("users");
            let home = users.join("me");
            std::fs::create_dir(&home).unwrap();
            assert!(!within_managed_primary_from(&link, &l.ws, Some(&home)));
            assert!(!within_managed_primary_from(&home, &l.ws, Some(&home)));
        }

        #[test]
        fn a_link_to_the_workspace_or_an_ancestor_of_it_is_refused() {
            let l = LinkedWorkspace::new();
            let outer = primary(&l.data.join("outer"), Some("outer"));
            let ws = primary(&outer.join("nested"), Some("nested"));
            for (name, target) in [("outer", &outer), ("nested", &ws)] {
                std::os::unix::fs::symlink(target, ws.join(name)).unwrap();
                assert!(
                    !within_managed_primary_from(target, &ws, Some(&l.home)),
                    "{name}"
                );
            }
        }

        #[test]
        fn an_unresolvable_home_or_workspace_is_refused() {
            let l = LinkedWorkspace::new();
            let (link, _) = l.managed("repo");
            let absent = l.data.join("not-there");
            assert!(!within_managed_primary_from(&link, &l.ws, None));
            assert!(!within_managed_primary_from(&link, &l.ws, Some(&absent)));
            assert!(!within_managed_primary_from(&link, &absent, Some(&l.home)));
        }
    }
}
