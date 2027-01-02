//! A carried subagent meta keeps the time the agent was launched at, and no
//! other carried file keeps its time ([`super::write_partial`]).

use super::*;
use crate::terminal::transcript::session_transcript_path;

const WD: &str = "/home/u/proj";
const SID: &str = "4b106ec9-00d5-4b4a-842f-f180183fc288";
const META: &str = "subagents/agent-a1.meta.json";
const AGENT: &str = "subagents/agent-a1.jsonl";

fn set_time(path: &Path, at: SystemTime) {
    filetime::set_file_mtime(path, at.into()).unwrap();
}

fn time_of(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

fn hours_ago(hours: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(hours * 3600)
}

/// A session with one subagent, every file of it an hour old, carried to
/// another account.
fn carried(root: &Path) -> TranscriptCopy {
    let (src, dst) = (root.join("a"), root.join("b"));
    let main = session_transcript_path(&src, WD, SID);
    let side = main.with_file_name(SID);
    std::fs::create_dir_all(side.join("subagents")).unwrap();
    std::fs::write(&main, "{\"type\":\"user\"}\n").unwrap();
    std::fs::write(side.join(AGENT), "{\"type\":\"user\"}\n").unwrap();
    std::fs::write(side.join(META), r#"{"requestShape":"background"}"#).unwrap();
    for file in [main, side.join(AGENT), side.join(META)] {
        set_time(&file, hours_ago(1));
    }
    copy_transcript(src.to_str().unwrap(), dst.to_str().unwrap(), WD, SID).unwrap()
}

/// Readers pick the newest `.jsonl` as the live copy, so a carried one is new.
/// A minute's margin: a file's time can lie a little behind the clock.
#[test]
fn a_carried_transcript_gets_a_fresh_time() {
    let root = tempfile::tempdir().unwrap();
    let carried = carried(root.path());
    for file in [carried.path.clone(), carried.dst_session_dir.join(AGENT)] {
        let age = SystemTime::now().duration_since(time_of(&file));
        assert!(
            age.unwrap_or_default() < Duration::from_secs(60),
            "{}",
            file.display()
        );
    }
    assert_eq!(
        time_of(&carried.dst_session_dir.join(META)),
        time_of(&carried.src_session_dir.join(META))
    );
}

/// The later sync keeps it too, and a meta nobody touched is unchanged to it.
#[test]
fn the_delta_sync_keeps_a_metas_time() {
    let root = tempfile::tempdir().unwrap();
    let untouched = carried(root.path());
    let done = delta_sync(&untouched).unwrap();
    assert_eq!((done.copied, done.unchanged), (0, 2), "{done:?}");

    let root = tempfile::tempdir().unwrap();
    let carried = carried(root.path());
    let meta = carried.src_session_dir.join(META);
    std::fs::write(&meta, r#"{"requestShape":"background","finished":true}"#).unwrap();
    set_time(&meta, hours_ago(2));
    let done = delta_sync(&carried).unwrap();
    assert_eq!((done.copied, done.unchanged), (1, 1), "{done:?}");
    let copied = carried.dst_session_dir.join(META);
    assert_eq!(
        std::fs::read(&copied).unwrap(),
        std::fs::read(&meta).unwrap()
    );
    assert_eq!(time_of(&copied), time_of(&meta));
}
