//! The carry finds a session's transcript in any project folder of an account,
//! and leaves one copy of it at the destination ([`super::folder`]).

use super::newest::{rank, Newest};
use super::*;
use crate::terminal::transcript::session_transcript_path;
use std::collections::BTreeMap;

const WD: &str = "/home/u/proj";
const SID: &str = "4b106ec9-00d5-4b4a-842f-f180183fc288";
/// A project folder that is not [`WD`]'s.
const ELSEWHERE: &str = "-home-u-proj-sub";

fn turn(minute: u32, text: &str) -> String {
    format!(
        r#"{{"type":"user","timestamp":"2026-11-14T00:{minute:02}:00.000Z","message":{{"content":"{text}"}}}}"#
    ) + "\n"
}

/// An old copy, and the conversation that went on from it.
fn stale() -> String {
    turn(1, "first")
}
fn live() -> String {
    stale() + &turn(2, "second")
}
/// An old copy that went its own way.
fn fork() -> String {
    turn(0, "a fork")
}

fn recorded(root: &Path) -> PathBuf {
    session_transcript_path(root, WD, SID)
}

fn in_folder(root: &Path, folder: &str) -> PathBuf {
    root.join("projects")
        .join(folder)
        .join(format!("{SID}.jsonl"))
}

fn put(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn put_subagents(main: &Path) {
    for id in ["a1", "a2"] {
        let agent = main.with_file_name(SID).join("subagents");
        put(&agent.join(format!("agent-{id}.jsonl")), "{}\n");
        put(&agent.join(format!("agent-{id}.meta.json")), "{}");
    }
}

fn carry(src: &Path, dst: &Path) -> Result<TranscriptCopy, String> {
    copy_transcript(src.to_str().unwrap(), dst.to_str().unwrap(), WD, SID)
}

fn ids(carried: &TranscriptCopy) -> Vec<&str> {
    let agents = carried.subagents.iter();
    agents.map(|agent| agent.agent_id.as_str()).collect()
}

/// Every file directly in a project folder of `root`, with its bytes.
fn files(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut files = BTreeMap::new();
    for folder in std::fs::read_dir(root.join("projects")).unwrap().flatten() {
        let Ok(entries) = std::fs::read_dir(folder.path()) else {
            continue; // a plain file
        };
        for file in entries.flatten().filter(|f| f.path().is_file()) {
            files.insert(file.path(), std::fs::read_to_string(file.path()).unwrap());
        }
    }
    files
}

/// Asserts `main` is the account's only `<sid>.jsonl`, and that `aside` are the
/// bytes of the copies moved aside.
fn assert_only(root: &Path, main: &Path, body: &str, aside: &[&str]) {
    let mut files = files(root);
    assert_eq!(files.remove(main).as_deref(), Some(body), "{files:?}");
    for path in files.keys() {
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with(&format!("{SID}.jsonl.diverged-")),
            "{name}"
        );
    }
    let mut moved: Vec<&str> = files.values().map(String::as_str).collect();
    moved.sort_unstable();
    let mut aside = aside.to_vec();
    aside.sort_unstable();
    assert_eq!(moved, aside);
}

fn accounts() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let (src, dst) = (tmp.path().join("a"), tmp.path().join("b"));
    (tmp, src, dst)
}

#[test]
fn a_session_in_another_project_folder_is_carried_whole() {
    let (_tmp, src, dst) = accounts();
    let main = in_folder(&src, ELSEWHERE);
    put(&main, &live());
    put_subagents(&main);

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, in_folder(&dst, ELSEWHERE));
    assert_only(&dst, &carried.path, &live(), &[]);
    assert_eq!(ids(&carried), ["a1", "a2"]);
    assert_eq!(carried.src_session_dir, main.with_file_name(SID));
    assert_eq!(std::fs::read_to_string(&main).unwrap(), live());

    // Without a ranking too: the respawn receiver's carry.
    let other = src.with_file_name("c");
    let carried = carry_for_respawn(
        src.to_str().unwrap(),
        other.to_str().unwrap(),
        WD,
        SID,
        RespawnCarry::ExtendPrefix,
    )
    .unwrap();
    assert_eq!(carried.path, in_folder(&other, ELSEWHERE));
    assert_eq!(ids(&carried), ["a1", "a2"]);
}

/// A link in the recorded folder, as made by hand to get such a session moved:
/// the destination stays in the recorded folder, and the subagents, which are
/// beside the real file, come along.
#[cfg(unix)]
#[test]
fn a_session_behind_a_link_brings_its_subagents() {
    let (_tmp, src, dst) = accounts();
    let main = in_folder(&src, ELSEWHERE);
    put(&main, &live());
    put_subagents(&main);
    std::fs::create_dir_all(recorded(&src).parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&main, recorded(&src)).unwrap();

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, recorded(&dst));
    assert_only(&dst, &carried.path, &live(), &[]);
    assert_eq!(ids(&carried), ["a1", "a2"]);
    assert_eq!(carried.src_session_dir, main.with_file_name(SID));
}

#[test]
fn a_plain_file_among_the_project_folders_is_passed_over() {
    let (_tmp, src, dst) = accounts();
    put(&recorded(&src), &live());
    put(&dst.join("projects").join("notes.txt"), "x");

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, recorded(&dst));
    assert_eq!(carried.main, MainCarry::Copied);
    assert_only(&dst, &carried.path, &live(), &[]);
}

/// `--resume` takes the copy in the folder it runs in, so a stale one there
/// would be resumed instead of the carried one.
#[test]
fn a_stale_copy_in_the_destinations_recorded_folder_is_moved_aside() {
    let (_tmp, src, dst) = accounts();
    put(&in_folder(&src, ELSEWHERE), &live());
    put(&recorded(&dst), &stale());

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, in_folder(&dst, ELSEWHERE));
    assert_only(&dst, &carried.path, &live(), &[&stale()]);
}

#[test]
fn a_stale_copy_in_another_folder_of_the_destination_is_moved_aside() {
    let (_tmp, src, dst) = accounts();
    put(&recorded(&src), &live());
    put(&in_folder(&dst, ELSEWHERE), &stale());

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, recorded(&dst));
    assert_only(&dst, &carried.path, &live(), &[&stale()]);
}

/// A rename that fails, before or after it moved the file, leaves the
/// destination as it was.
#[test]
fn a_copy_that_cannot_be_moved_aside_fails_the_carry_and_moves_the_others_back() {
    for moves_first in [false, true] {
        let (_tmp, src, dst) = accounts();
        put(&recorded(&src), &live());
        put(&in_folder(&dst, ELSEWHERE), &stale());
        put(&in_folder(&dst, "-other"), &fork()); // listed second
        let before = files(&dst);
        let mut renames = 0;

        let failed = carry_session_with(
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
            WD,
            SID,
            MainTranscript::LiveSourceWins,
            |from, to| {
                renames += 1;
                if renames == 1 || moves_first {
                    std::fs::rename(from, to)?;
                }
                match renames {
                    1 => Ok(()),
                    _ => Err(std::io::Error::other("held open")),
                }
            },
            || {},
        )
        .unwrap_err();

        assert!(failed.contains("held open"), "{failed}");
        assert_eq!(renames, 2);
        assert_eq!(files(&dst), before, "moves_first={moves_first}");
    }
}

/// So does a main transcript that cannot be written afterwards: here the
/// destination's own fork cannot be moved aside.
#[test]
fn a_main_transcript_that_cannot_be_written_moves_the_others_back() {
    let (_tmp, src, dst) = accounts();
    put(&recorded(&src), &live());
    put(&recorded(&dst), &fork());
    put(&in_folder(&dst, ELSEWHERE), &stale());
    let before = files(&dst);

    let failed = carry_session_with(
        src.to_str().unwrap(),
        dst.to_str().unwrap(),
        WD,
        SID,
        MainTranscript::LiveSourceWins,
        |from, to| {
            if from == recorded(&dst) {
                return Err(std::io::Error::other("held open"));
            }
            std::fs::rename(from, to)
        },
        || {},
    )
    .unwrap_err();

    assert!(failed.contains("held open"), "{failed}");
    assert_eq!(files(&dst), before);
}

#[cfg(unix)]
#[test]
fn a_link_to_the_destination_file_is_left_alone() {
    let (_tmp, src, dst) = accounts();
    put(&in_folder(&src, ELSEWHERE), &live());
    let main = in_folder(&dst, ELSEWHERE);
    put(&main, &stale());
    std::fs::create_dir_all(recorded(&dst).parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&main, recorded(&dst)).unwrap();

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, main);
    assert_eq!(carried.main, MainCarry::ExtendedPrefix);
    assert_eq!(std::fs::read_link(recorded(&dst)).unwrap(), main);
    assert_eq!(std::fs::read_to_string(recorded(&dst)).unwrap(), live());
    assert_eq!(files(&dst).len(), 2, "nothing was moved aside");
}

/// One stale copy reached through two folders, one a link to the other, is
/// moved once.
#[cfg(unix)]
#[test]
fn a_stale_copy_behind_a_linked_folder_is_moved_once() {
    let (_tmp, src, dst) = accounts();
    put(&recorded(&src), &live());
    let other = in_folder(&dst, ELSEWHERE);
    put(&other, &stale());
    let folder = other.parent().unwrap();
    std::os::unix::fs::symlink(folder, folder.with_file_name("-a-link")).unwrap();

    carry(&src, &dst).unwrap();

    assert!(!other.exists());
    let aside = std::fs::read_dir(folder).unwrap().count();
    assert_eq!(aside, 1, "one backup, and no placeholder");
}

/// The destination's newest copy is hidden behind a stale one in the recorded
/// folder. Ranked alone, that one would have lost to the source, and the live
/// conversation would have been moved aside.
#[test]
fn the_newest_copy_in_another_folder_of_the_destination_is_kept() {
    let (_tmp, src, dst) = accounts();
    put(&recorded(&src), &(stale() + &turn(2, "sec")));
    put(&recorded(&dst), &stale());
    let main = in_folder(&dst, ELSEWHERE);
    let newest = stale() + &turn(5, "went on here");
    put(&main, &newest);
    put_subagents(&main);

    let kept = carry(&src, &dst).unwrap();

    assert_eq!(kept.path, main);
    assert_eq!(kept.main, MainCarry::Present);
    assert_eq!(kept.carried_from, dst);
    assert_eq!(ids(&kept), ["a1", "a2"]);
    assert_only(&dst, &main, &newest, &[&stale()]);
}

#[test]
fn the_newest_copy_in_another_folder_of_the_source_is_carried() {
    let (_tmp, src, dst) = accounts();
    put(&recorded(&src), &stale());
    put(&in_folder(&src, ELSEWHERE), &live());

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, in_folder(&dst, ELSEWHERE));
    assert_only(&dst, &carried.path, &live(), &[]);
}

#[test]
fn a_third_accounts_newest_copy_in_another_folder_is_carried() {
    let (tmp, src, dst) = accounts();
    let third = tmp.path().join("c");
    put(&recorded(&src), &stale());
    put(&recorded(&third), &stale());
    let main = in_folder(&third, ELSEWHERE);
    put(&main, &live());
    let roots = [src.clone(), dst.clone(), third.clone()];

    assert_eq!(
        rank(&src, &dst, &roots, WD, SID),
        Newest::Other {
            root: third.clone(),
            path: main,
            unranked: None
        }
    );
    let (from, to) = (src.to_str().unwrap(), dst.to_str().unwrap());
    let carried = copy_transcript_among(&roots, from, to, WD, SID).unwrap();
    assert_eq!(carried.carried_from, third);
    assert_eq!(carried.path, in_folder(&dst, ELSEWHERE));
    assert_only(&dst, &carried.path, &live(), &[]);
}

/// A move back to an account where a link in the recorded folder leads to the
/// old copy: the live conversation goes to the file behind the link. Written to
/// the link's own path, it would leave the old copy for `--resume` to take.
#[cfg(unix)]
#[test]
fn a_destination_behind_a_link_is_written_where_the_file_is() {
    for (old, main, aside) in [
        (stale(), MainCarry::ExtendedPrefix, 0),
        (
            fork(),
            MainCarry::DivergedPreserved {
                backup: PathBuf::new(),
            },
            1,
        ),
    ] {
        let (_tmp, src, dst) = accounts();
        put(&recorded(&src), &live());
        put_subagents(&recorded(&src));
        let real = in_folder(&dst, ELSEWHERE);
        put(&real, &old);
        std::fs::create_dir_all(recorded(&dst).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, recorded(&dst)).unwrap();

        let carried = carry(&src, &dst).unwrap();

        assert_eq!(carried.path, real);
        assert_eq!(carried.main.event_name(), main.event_name());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), live());
        assert_eq!(std::fs::read_link(recorded(&dst)).unwrap(), real);
        assert_eq!(carried.dst_session_dir, real.with_file_name(SID));
        assert_eq!(ids(&carried), ["a1", "a2"]);
        // The file, the link to it, and the fork's backup.
        assert_eq!(files(&dst).len(), 2 + aside);
    }
}

/// The destination reaches the live file itself: through a shared `projects`, a
/// linked folder under another name, a link to the file, or because the
/// source's copy is a link to the destination's. It is never renamed or
/// replaced, and a stale copy beside it still goes aside.
#[cfg(unix)]
#[test]
fn the_live_file_reached_from_the_destination_is_never_moved() {
    use std::os::unix::fs::{symlink, MetadataExt};
    for layout in ["projects", "folder", "file", "source links here"] {
        let (_tmp, src, dst) = accounts();
        let (real, reached) = match layout {
            "projects" => (recorded(&src), recorded(&dst)),
            "folder" => (in_folder(&src, ELSEWHERE), in_folder(&dst, "-linked")),
            "file" => (recorded(&src), in_folder(&dst, "-linked")),
            _ => (in_folder(&dst, ELSEWHERE), in_folder(&dst, ELSEWHERE)),
        };
        put(&real, &live());
        put_subagents(&real);
        let folder = |path: &Path| path.parent().unwrap().to_path_buf();
        match layout {
            "projects" => {
                std::fs::create_dir_all(&dst).unwrap();
                symlink(src.join("projects"), dst.join("projects")).unwrap();
            }
            "folder" => {
                std::fs::create_dir_all(dst.join("projects")).unwrap();
                symlink(folder(&real), folder(&reached)).unwrap();
            }
            "file" => {
                std::fs::create_dir_all(folder(&reached)).unwrap();
                symlink(&real, &reached).unwrap();
            }
            _ => {
                std::fs::create_dir_all(folder(&recorded(&src))).unwrap();
                symlink(&real, recorded(&src)).unwrap();
            }
        }
        let old = in_folder(&dst, "-old");
        put(&old, &stale());
        let inode = std::fs::metadata(&real).unwrap().ino();

        let carried = carry(&src, &dst).unwrap();

        assert_eq!(carried.path, reached, "{layout}");
        assert_eq!(carried.main, MainCarry::Present, "{layout}");
        assert_eq!(ids(&carried), ["a1", "a2"], "{layout}");
        assert_eq!(std::fs::metadata(&real).unwrap().ino(), inode, "{layout}");
        assert_eq!(std::fs::read_to_string(&reached).unwrap(), live());
        assert!(!old.exists(), "{layout}");
    }
}

/// The same file, but the source ran it through its own link and has a
/// subagent beside that: it comes along.
#[cfg(unix)]
#[test]
fn a_source_link_to_the_destinations_file_brings_its_own_subagents() {
    let (_tmp, src, dst) = accounts();
    let real = in_folder(&dst, ELSEWHERE);
    put(&real, &live());
    std::fs::create_dir_all(recorded(&src).parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&real, recorded(&src)).unwrap();
    put_subagents(&recorded(&src));

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, real);
    assert_eq!(carried.main, MainCarry::Present);
    assert_eq!(ids(&carried), ["a1", "a2"]);
    let agent = real.with_file_name(SID).join("subagents/agent-a1.jsonl");
    assert!(agent.is_file());
    assert!(!real.is_symlink());
}

/// A transcript copied by hand into the recorded folder left its subagents in
/// the folder it came from.
#[test]
fn of_identical_copies_the_one_with_the_subagents_is_carried() {
    let (_tmp, src, dst) = accounts();
    put(&recorded(&src), &live());
    let whole = in_folder(&src, ELSEWHERE);
    put(&whole, &live());
    put_subagents(&whole);

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.src_session_dir, whole.with_file_name(SID));
    assert_eq!(ids(&carried), ["a1", "a2"]);
    assert_only(&dst, &in_folder(&dst, ELSEWHERE), &live(), &[]);
}

/// A diverged copy with no turn to rank it by.
const UNRANKED: &str = "{\"x\":\"no turn\"}\n";

/// With a copy that cannot be ranked, only the byte order counts. An extension
/// of one of the source's copies wins when it is, or extends, all of them.
#[test]
fn several_source_copies_with_an_unrankable_one() {
    let (tmp, src, dst) = accounts();
    let third = tmp.path().join("c");
    let roots = [third.clone()];
    put(&recorded(&third), UNRANKED);
    put(&recorded(&src), &stale());
    let other = in_folder(&src, ELSEWHERE);
    put(&other, &live());
    assert_eq!(
        rank(&src, &dst, &roots, WD, SID),
        Newest::Source {
            path: other.clone()
        }
    );

    // The destination extends one source copy; the other went its own way.
    put(&other, &fork());
    put(&recorded(&dst), &live());
    let verdict = rank(&src, &dst, &roots, WD, SID);
    assert!(matches!(verdict, Newest::Unknown(_)), "{verdict:?}");
}

/// Without a ranking the source's transcript is found in another folder too.
#[test]
fn an_unrankable_source_in_another_folder_is_carried() {
    let (_tmp, src, dst) = accounts();
    put(&in_folder(&src, ELSEWHERE), UNRANKED);
    put(&recorded(&dst), &fork());

    let carried = carry(&src, &dst).unwrap();

    assert_eq!(carried.path, in_folder(&dst, ELSEWHERE));
    assert_only(&dst, &carried.path, UNRANKED, &[&fork()]);
}

#[test]
fn a_kept_destination_whose_stale_copy_cannot_be_moved_fails() {
    let (_tmp, _src, dst) = accounts();
    put(&recorded(&dst), &stale());
    let main = in_folder(&dst, ELSEWHERE);
    put(&main, &live());
    let before = files(&dst);

    let mut held_open = |_: &Path, _: &Path| Err(std::io::Error::other("held open"));
    let to = dst.to_str().unwrap();
    let failed = super::newest::keep_destination(main, to, WD, SID, &mut held_open).unwrap_err();

    assert!(failed.contains("held open"), "{failed}");
    assert_eq!(files(&dst), before);
}
