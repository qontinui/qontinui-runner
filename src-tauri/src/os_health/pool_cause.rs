//! What the Windows kernel pool holds, and whether it is still growing.
//!
//! A large pool has two very different causes. A leak (Token, Process or
//! Thread objects) is cleared by a restart. A file-system cache is given back
//! by Windows on its own, and a restart buys nothing. S8 grades the size of
//! the pool, which cannot tell them apart; this module reads the pool TAGS.
//!
//! Every number here is a compiled constant, pinned to a literal by a test.
//! qontinui-coord `kernel_pool_cause.rs` holds the same table and numbers under
//! the same test, so the fleet alert and this machine's banner agree. Change
//! both together.

use chrono::{DateTime, Duration as ChronoDuration, Utc};

use super::parse::PoolTag;

/// Tags that grow with leaked Token, Process or Thread objects.
pub(crate) const LEAK_TAGS: [&str; 6] = ["Toke", "SeAt", "SeTd", "SeTl", "Proc", "Thre"];

/// Tags that grow with cached files: Filter Manager names, NTFS per-file
/// control blocks, memory-manager segments and control areas for cached
/// files, and Defender's scan contexts.
///
/// `File` is in NEITHER class: it topped the 2026-10-15 token leak and also
/// sat in the 2026-12-20 file-cache reading.
pub(crate) const FILE_CACHE_TAGS: [&str; 8] = [
    "FMfn", "FMsl", "NtfF", "Ntff", "MmSt", "MmCa", "MPsc", "NtxI",
];

/// Tags older than this say nothing about the pool now. They are re-read every
/// 150 s, so this is two missed reads plus one 30 s tick; the snapshot's own
/// 120 s bound would call healthy tags stale at the end of every cycle.
///
/// It bounds tags dated AFTER the pool reading too: two clocks may be behind
/// the two stamps. A tighter bound on that side would make the cause flip on
/// every re-read for a clock a minute or two ahead.
pub(crate) const POOL_TAGS_STALE_AFTER_SECS: i64 = 330;

/// `leak` when leak tags hold at least this share of the top tags' bytes.
pub(crate) const LEAK_SHARE_PCT: i64 = 25;
/// `file_cache` needs at least this share...
pub(crate) const FILE_CACHE_SHARE_PCT: i64 = 60;
/// ...and at most this share of leak tags.
pub(crate) const FILE_CACHE_MAX_LEAK_PCT: i64 = 10;
/// Below this share of the whole pool, the top tags do not explain it.
pub(crate) const MIN_COVERAGE_PCT: i64 = 30;

/// The trend compares the latest total with a reading at least this old...
pub(crate) const POOL_TREND_MIN_SPAN: ChronoDuration = ChronoDuration::minutes(15);
/// ...and at most this old.
pub(crate) const POOL_TREND_MAX_SPAN: ChronoDuration = ChronoDuration::minutes(30);
/// Growth up to this much over the span is still `non_rising`.
pub(crate) const POOL_TREND_TOLERANCE_PCT: i64 = 2;
/// Boot itself fills the pool, so there is no trend before this.
pub(crate) const POOL_TREND_MIN_SINCE_BOOT: ChronoDuration = ChronoDuration::hours(1);

/// What the pool's largest tags say it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolCause {
    Leak,
    FileCache,
    /// The tags were read and point to neither class.
    Mixed,
    /// The tags were not read, or are too old.
    Unknown,
}

impl PoolCause {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Leak => "leak",
            Self::FileCache => "file_cache",
            Self::Mixed => "mixed",
            Self::Unknown => "unknown",
        }
    }
}

/// Whether the pool total is still growing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolTrend {
    Rising,
    NonRising,
    /// No comparable earlier reading. Never treated as `NonRising`.
    Unknown,
}

impl PoolTrend {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Rising => "rising",
            Self::NonRising => "non_rising",
            Self::Unknown => "unknown",
        }
    }
}

/// `part` is at least `pct` percent of `whole`, exactly.
fn at_least_pct(part: i128, whole: i128, pct: i64) -> bool {
    part * 100 >= whole * i128::from(pct)
}

/// Classify the pool from its largest tags. PURE.
///
/// Shares are of the TOP TAGS' bytes, because only those are published. The
/// order matters: a leak is reported however little of the pool the top tags
/// cover, while a file cache needs enough coverage to be believed.
pub(crate) fn classify_kernel_pool(
    top_tags: Option<&[PoolTag]>,
    tags_at: Option<DateTime<Utc>>,
    pool_total: Option<i64>,
    read_at: DateTime<Utc>,
) -> PoolCause {
    let (Some(tags), Some(tags_at)) = (top_tags, tags_at) else {
        return PoolCause::Unknown;
    };
    if (read_at - tags_at).num_seconds().abs() > POOL_TAGS_STALE_AFTER_SECS {
        return PoolCause::Unknown;
    }
    let sum = |class: Option<&[&str]>| -> i128 {
        tags.iter()
            .filter(|t| class.is_none_or(|c| c.contains(&t.tag.as_str())))
            .map(|t| i128::from(t.bytes.max(0)))
            .sum()
    };
    let top = sum(None);
    if top == 0 {
        return PoolCause::Unknown;
    }
    let leak = sum(Some(&LEAK_TAGS));
    if at_least_pct(leak, top, LEAK_SHARE_PCT) {
        return PoolCause::Leak;
    }
    let covered =
        pool_total.is_some_and(|total| at_least_pct(top, i128::from(total), MIN_COVERAGE_PCT));
    let cache = sum(Some(&FILE_CACHE_TAGS));
    if covered
        && at_least_pct(cache, top, FILE_CACHE_SHARE_PCT)
        && leak * 100 <= top * i128::from(FILE_CACHE_MAX_LEAK_PCT)
    {
        PoolCause::FileCache
    } else {
        PoolCause::Mixed
    }
}

/// One remembered pool total.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PoolSample {
    pub(crate) at: DateTime<Utc>,
    pub(crate) total: i64,
}

/// The trend of `latest` against `earlier`, which must hold only samples of
/// the same boot. PURE.
///
/// The reference is the NEWEST sample 15 to 30 minutes older than `latest`,
/// not the oldest of a long window: a pool that climbed for two hours and has
/// been draining for twenty minutes is not rising.
pub(crate) fn pool_trend(
    latest: PoolSample,
    booted_at: DateTime<Utc>,
    earlier: impl Iterator<Item = PoolSample>,
) -> PoolTrend {
    if latest.at - booted_at < POOL_TREND_MIN_SINCE_BOOT {
        return PoolTrend::Unknown;
    }
    let reference = earlier
        .filter(|s| {
            let age = latest.at - s.at;
            age >= POOL_TREND_MIN_SPAN && age <= POOL_TREND_MAX_SPAN
        })
        .max_by_key(|s| s.at);
    match reference {
        None => PoolTrend::Unknown,
        Some(r)
            if i128::from(latest.total) * 100
                <= i128::from(r.total) * i128::from(100 + POOL_TREND_TOLERANCE_PCT) =>
        {
            PoolTrend::NonRising
        }
        Some(_) => PoolTrend::Rising,
    }
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_pool_tags;
    use super::*;

    const POOL_TAGS_26200: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/os_health/fixtures/pool_tags_26200.bin"
    ));

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn now() -> DateTime<Utc> {
        at("2026-12-20T12:41:00Z")
    }

    /// Readings are recorded in units of 0.01 GB.
    fn tags(list: &[(&str, i64)]) -> Vec<PoolTag> {
        list.iter()
            .map(|(tag, centi_gb)| PoolTag {
                tag: (*tag).into(),
                bytes: centi_gb * 10_000_000,
                outstanding_allocs: 1,
            })
            .collect()
    }

    fn cause(list: &[(&str, i64)], pool_centi_gb: i64) -> PoolCause {
        classify_kernel_pool(
            Some(&tags(list)),
            Some(now()),
            Some(pool_centi_gb * 10_000_000),
            now(),
        )
    }

    const READING_12_20_1341: &[(&str, i64)] = &[
        ("FMfn", 261),
        ("NtfF", 258),
        ("Ntff", 129),
        ("FMsl", 114),
        ("MmSt", 103),
        ("File", 72),
        ("MPsc", 67),
        ("MmCa", 52),
    ];

    /// The same literals are asserted in qontinui-coord `kernel_pool_cause.rs`.
    #[test]
    fn the_table_and_the_cuts_are_the_pinned_literals() {
        assert_eq!(LEAK_TAGS, ["Toke", "SeAt", "SeTd", "SeTl", "Proc", "Thre"]);
        assert_eq!(
            FILE_CACHE_TAGS,
            ["FMfn", "FMsl", "NtfF", "Ntff", "MmSt", "MmCa", "MPsc", "NtxI"]
        );
        assert_eq!(POOL_TAGS_STALE_AFTER_SECS, 330);
        assert_eq!(LEAK_SHARE_PCT, 25);
        assert_eq!(FILE_CACHE_SHARE_PCT, 60);
        assert_eq!(FILE_CACHE_MAX_LEAK_PCT, 10);
        assert_eq!(MIN_COVERAGE_PCT, 30);
        assert_eq!(POOL_TREND_MIN_SPAN.num_seconds(), 900);
        assert_eq!(POOL_TREND_MAX_SPAN.num_seconds(), 1_800);
        assert_eq!(POOL_TREND_TOLERANCE_PCT, 2);
        assert_eq!(POOL_TREND_MIN_SINCE_BOOT.num_seconds(), 3_600);
    }

    #[test]
    fn the_recorded_file_cache_readings_are_file_cache() {
        assert_eq!(cause(READING_12_20_1341, 2_223), PoolCause::FileCache);
        // Three minutes later, draining.
        let later = [
            ("NtfF", 227),
            ("FMfn", 216),
            ("Ntff", 106),
            ("FMsl", 98),
            ("MmSt", 87),
            ("File", 59),
            ("MPsc", 55),
            ("MmCa", 43),
        ];
        assert_eq!(cause(&later, 2_132), PoolCause::FileCache);
        // 2026-12-27: 3.81 of the top 8's 4.47 GB, in a 13.98 GB pool (32%).
        assert_eq!(
            cause(&[("FMfn", 381), ("File", 66)], 1_398),
            PoolCause::FileCache
        );
    }

    #[test]
    fn the_12_19_process_leak_is_a_leak() {
        // Only three tags were recorded; the pool was at least 21.6 GB.
        let recorded = [("Thre", 1_140), ("Proc", 220), ("Toke", 140)];
        assert_eq!(cause(&recorded, 2_500), PoolCause::Leak);
        // Not a measurement: the largest the five unrecorded slots could be
        // while still ranking below `Toke`.
        let mut worst = recorded.to_vec();
        worst.extend([
            ("AAAA", 140),
            ("BBBB", 140),
            ("CCCC", 140),
            ("DDDD", 140),
            ("EEEE", 140),
        ]);
        assert_eq!(cause(&worst, 2_500), PoolCause::Leak);
    }

    #[test]
    fn the_10_19_token_leak_capture_is_a_leak() {
        let top = parse_pool_tags(POOL_TAGS_26200).unwrap().top;
        assert_eq!(
            classify_kernel_pool(Some(&top), Some(now()), Some(39_357_702_144), now()),
            PoolCause::Leak
        );
    }

    #[test]
    fn unread_or_old_tags_are_unknown() {
        let t = tags(READING_12_20_1341);
        let total = Some(22_230_000_000);
        assert_eq!(
            classify_kernel_pool(None, Some(now()), total, now()),
            PoolCause::Unknown
        );
        assert_eq!(
            classify_kernel_pool(Some(&t), None, total, now()),
            PoolCause::Unknown
        );
        assert_eq!(
            classify_kernel_pool(Some(&[]), Some(now()), total, now()),
            PoolCause::Unknown
        );
        for (age, want) in [
            (0, PoolCause::FileCache),
            (149, PoolCause::FileCache),
            (330, PoolCause::FileCache),
            (331, PoolCause::Unknown),
            (-330, PoolCause::FileCache),
            (-331, PoolCause::Unknown),
        ] {
            let read = Some(now() - ChronoDuration::seconds(age));
            assert_eq!(
                classify_kernel_pool(Some(&t), read, total, now()),
                want,
                "tags {age} s old"
            );
        }
    }

    #[test]
    fn each_cut_sits_exactly_where_the_table_says() {
        // Leak share 25%, whatever the coverage.
        assert_eq!(
            cause(&[("Toke", 25), ("File", 75)], 100_000),
            PoolCause::Leak
        );
        assert_eq!(cause(&[("Toke", 24), ("File", 76)], 100), PoolCause::Mixed);
        // File-cache share 60%.
        assert_eq!(
            cause(&[("FMfn", 60), ("File", 40)], 100),
            PoolCause::FileCache
        );
        assert_eq!(cause(&[("FMfn", 59), ("File", 41)], 100), PoolCause::Mixed);
        // At most 10% leak beside it.
        let beside = |leak| [("FMfn", 80), ("Toke", leak), ("File", 20 - leak)];
        assert_eq!(cause(&beside(10), 100), PoolCause::FileCache);
        assert_eq!(cause(&beside(11), 100), PoolCause::Mixed);
        // Coverage 30%, and an unread total is no coverage.
        assert_eq!(cause(&[("FMfn", 300)], 1_000), PoolCause::FileCache);
        assert_eq!(cause(&[("FMfn", 299)], 1_000), PoolCause::Mixed);
        assert_eq!(
            classify_kernel_pool(Some(&tags(&[("FMfn", 300)])), Some(now()), None, now()),
            PoolCause::Mixed
        );
    }

    fn trend(latest_total: i64, earlier: &[(i64, i64)]) -> PoolTrend {
        let latest = PoolSample {
            at: now(),
            total: latest_total,
        };
        let samples = earlier.iter().map(|(min_ago, total)| PoolSample {
            at: now() - ChronoDuration::minutes(*min_ago),
            total: *total,
        });
        pool_trend(latest, now() - ChronoDuration::hours(5), samples)
    }

    #[test]
    fn the_trend_tolerates_two_percent() {
        assert_eq!(trend(1_000, &[(15, 1_000)]), PoolTrend::NonRising);
        assert_eq!(trend(1_020, &[(15, 1_000)]), PoolTrend::NonRising);
        assert_eq!(trend(1_021, &[(15, 1_000)]), PoolTrend::Rising);
        assert_eq!(trend(1_030, &[(15, 1_000)]), PoolTrend::Rising);
    }

    #[test]
    fn a_climb_followed_by_a_fall_is_not_rising() {
        let history = [(120, 100), (60, 900), (20, 1_200), (10, 1_100)];
        assert_eq!(trend(1_000, &history), PoolTrend::NonRising);
    }

    #[test]
    fn the_reference_is_the_newest_sample_in_the_span() {
        // Against the 29-minute-old sample this would be rising.
        assert_eq!(
            trend(1_000, &[(29, 500), (16, 1_000), (14, 10)]),
            PoolTrend::NonRising
        );
    }

    #[test]
    fn no_sample_in_the_span_or_a_fresh_boot_is_unknown() {
        assert_eq!(trend(1_000, &[]), PoolTrend::Unknown);
        assert_eq!(
            trend(1_000, &[(14, 1_000), (31, 1_000)]),
            PoolTrend::Unknown
        );
        assert_eq!(trend(1_000, &[(30, 1_000)]), PoolTrend::NonRising);
        let latest = PoolSample {
            at: now(),
            total: 1_000,
        };
        let earlier = PoolSample {
            at: now() - ChronoDuration::minutes(20),
            total: 1_000,
        };
        for (up_min, want) in [(59, PoolTrend::Unknown), (60, PoolTrend::NonRising)] {
            assert_eq!(
                pool_trend(
                    latest,
                    now() - ChronoDuration::minutes(up_min),
                    std::iter::once(earlier)
                ),
                want,
                "{up_min} min since boot"
            );
        }
    }
}
