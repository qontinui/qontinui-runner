use super::*;

const SID: &str = "5d1f2c3b-0a4e-4b6c-9d8e-7f6a5b4c3d2e";
const DAY: i64 = 24 * 60 * 60 * 1000;

fn lines(path: &Path) -> Vec<Line> {
    let text = std::fs::read_to_string(path).unwrap();
    let parsed = text.lines().map(|l| serde_json::from_str(l).unwrap());
    parsed.collect()
}

#[test]
fn a_number_is_above_every_earlier_one_and_above_the_rows_own() {
    let counter = RunSeqCounter::in_memory();
    assert_eq!(counter.next(SID, 0), 1);
    assert_eq!(counter.next(SID, 0), 2, "above what was given out");
    assert_eq!(counter.next(SID, 6), 7, "above the row's own");
    assert_eq!(counter.next("other", 0), 1, "each session counts alone");
}

#[test]
fn a_number_is_on_disk_when_it_is_given_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("numbers.jsonl");
    let counter = RunSeqCounter::open(path.clone());
    counter.next(SID, 0);
    counter.next(SID, 0);
    let seqs: Vec<u32> = lines(&path).iter().map(|l| l.seq).collect();
    assert_eq!(seqs, [1, 2]);
    assert_eq!(RunSeqCounter::open(path).next(SID, 0), 3);
}

#[test]
fn raise_only_ever_goes_up() {
    let counter = RunSeqCounter::in_memory();
    counter.raise([(SID, 4)]);
    counter.raise([(SID, 2)]);
    assert_eq!(counter.next(SID, 0), 5);
}

#[test]
fn a_boot_leaves_one_line_per_session_and_drops_one_after_430_days() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("numbers.jsonl");
    let now = 1_800_000_000_000;
    let mut text = line("kept", 1, now - 500 * DAY);
    text.extend(line("kept", 2, now - 430 * DAY));
    text.extend(line("gone", 3, now - 431 * DAY));
    std::fs::write(&path, text).unwrap();
    let counter = RunSeqCounter::open_at(path.clone(), now);
    let left = lines(&path);
    assert_eq!(left.len(), 1);
    assert_eq!((left[0].session.as_str(), left[0].seq), ("kept", 2));
    assert_eq!(counter.next("kept", 0), 3);
}

/// The row held 2. The counter's last line is half written, its file is gone,
/// or its file cannot be written: the next number is above 2 each time.
#[test]
fn a_cut_off_a_missing_and_an_unwritable_file_still_go_above_the_rows_number() {
    let dir = tempfile::tempdir().unwrap();

    let cut = dir.path().join("cut.jsonl");
    let mut text = line(SID, 1, Utc::now().timestamp_millis());
    text.extend_from_slice(&line(SID, 2, 0)[..30]);
    std::fs::write(&cut, text).unwrap();
    assert_eq!(RunSeqCounter::open(cut.clone()).next(SID, 2), 3);
    // The new line did not land on the half one.
    assert_eq!(RunSeqCounter::open(cut).next(SID, 0), 4);

    let missing = dir.path().join("new-folder").join("numbers.jsonl");
    assert_eq!(RunSeqCounter::open(missing.clone()).next(SID, 2), 3);
    assert_eq!(RunSeqCounter::open(missing).next(SID, 0), 4);

    // A directory in the file's place can be neither read nor written.
    let counter = RunSeqCounter::open(dir.path().to_path_buf());
    assert_eq!(counter.next(SID, 2), 3);
    assert_eq!(counter.next(SID, 2), 4, "and it still counts in memory");
}

/// The half line is still there when the file could not be rewritten at boot.
#[test]
fn a_line_after_a_half_one_starts_on_its_own_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("numbers.jsonl");
    std::fs::write(&path, "{\"session\":\"5d1").unwrap();
    let counter = RunSeqCounter {
        state: Mutex::new(State {
            path: Some(path.clone()),
            cut_off: true,
            ..State::default()
        }),
    };
    assert_eq!(counter.next(SID, 2), 3);
    assert_eq!(RunSeqCounter::open(path).next(SID, 0), 4);
}
