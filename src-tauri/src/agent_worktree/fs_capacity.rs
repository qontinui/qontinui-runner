//! Filesystem capacity — bytes AND inodes, read from the superblock with
//! `statvfs(3)` (never a walk).
//!
//! Shared by the orphan-target reaper, which logs both axes beside every root it
//! judges, and by the 60 s volume publisher ([`super::census`]), which reports
//! the inode pair to coord ([`InodeReading`]). Why a filesystem needs two axes:
//! "The pressure signal has TWO axes" in [`super::orphan_target_reaper`].

use std::path::Path;

use serde::Serialize;

/// The filesystem reports no inode cap (`f_files == 0`): a tmpfs mounted
/// `nr_inodes=0`, or btrfs. (XFS and ZFS also allocate inodes on demand, but
/// report a computed total, so there the pair is an estimate that moves with the
/// free space.)
/// "0 used of 0" would compute as 0 % — the healthiest possible reading on
/// exactly the filesystems where nothing is measurable.
pub const INODE_LIMIT_NOT_REPORTED: &str = "inode_limit_not_reported";
/// The filesystem reports no block count (`f_blocks == 0`) — the byte-axis
/// twin of [`INODE_LIMIT_NOT_REPORTED`].
pub const BLOCK_COUNT_NOT_REPORTED: &str = "block_count_not_reported";
/// `statvfs(3)` is POSIX and this is not a POSIX platform. A stated gap, and
/// deliberately not a green reading — see the "Named gap" in
/// [`super::orphan_target_reaper`]'s module doc.
pub const STATVFS_UNAVAILABLE: &str = "statvfs_unavailable_on_this_platform";
/// The `statvfs(3)` call itself failed (the path vanished, an interior NUL,
/// a permission fault). A MISSING READING, never a measurement of zero.
pub const STATVFS_FAILED: &str = "statvfs_call_failed";

/// Capacity of the mount a path lives on, on **both** axes.
///
/// Every field pair is `total` / `free` plus an `Option<f64>` percentage that is
/// `None` exactly when the axis is UNKNOWN, alongside the reason it is unknown.
/// The two axes are independent all the way through: one being unmeasurable
/// never nulls the other, because throwing away a reading that WAS taken is as
/// dishonest as fabricating one that was not.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct FsCapacity {
    pub bytes_total: u64,
    pub bytes_free: u64,
    /// `None` ⇒ UNKNOWN, with [`Self::bytes_unknown_reason`] saying why.
    pub bytes_pct_used: Option<f64>,
    pub bytes_unknown_reason: Option<&'static str>,
    pub inodes_total: u64,
    pub inodes_free: u64,
    /// `None` ⇒ UNKNOWN, with [`Self::inodes_unknown_reason`] saying why. This
    /// is the axis the 2026-09-01 `/tmp` exhaustion was invisible on.
    pub inodes_pct_used: Option<f64>,
    pub inodes_unknown_reason: Option<&'static str>,
}

/// One axis's verdict. A tri-state for the same reason [`super::orphan_target_reaper::DirtyProbe`]
/// is one:
/// "this filesystem is not under pressure" is an OBSERVATION, and an axis that
/// reports no limit has not made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressureAxis {
    Ok,
    Pressured,
    Unknown,
}

impl PressureAxis {
    pub fn as_str(self) -> &'static str {
        match self {
            PressureAxis::Ok => "OK",
            PressureAxis::Pressured => "PRESSURED",
            PressureAxis::Unknown => "UNKNOWN",
        }
    }
}

/// Percentage used from a `total` / `free` pair. `None` iff `total == 0` — the
/// UNKNOWN arm, never 0 %.
fn pct_used(total: u64, free: u64) -> Option<f64> {
    if total == 0 {
        return None;
    }
    // A filesystem can report `free > total` (reserved blocks accounting);
    // clamping keeps the percentage in range without inventing a reading.
    let free = free.min(total);
    Some(((total - free) as f64 / total as f64) * 100.0)
}

/// The pure arithmetic half of the capacity read, over the raw `statvfs(3)`
/// fields. Split out from [`fs_capacity`] so the percentages and — the part
/// that matters — the UNKNOWN arm are unit-testable on every platform, with no
/// mount and no privileges.
pub fn capacity_from_statvfs(
    block_size: u64,
    f_blocks: u64,
    f_bfree: u64,
    f_files: u64,
    f_ffree: u64,
) -> FsCapacity {
    // The percentages are computed on the COUNTS, not on the byte products, so
    // a large filesystem cannot overflow its way to a wrong ratio.
    let (bytes_pct_used, bytes_unknown_reason) = match pct_used(f_blocks, f_bfree) {
        Some(p) => (Some(p), None),
        None => (None, Some(BLOCK_COUNT_NOT_REPORTED)),
    };
    let (inodes_pct_used, inodes_unknown_reason) = match pct_used(f_files, f_ffree) {
        Some(p) => (Some(p), None),
        None => (None, Some(INODE_LIMIT_NOT_REPORTED)),
    };
    FsCapacity {
        bytes_total: f_blocks.saturating_mul(block_size),
        bytes_free: f_bfree.saturating_mul(block_size),
        bytes_pct_used,
        bytes_unknown_reason,
        inodes_total: f_files,
        inodes_free: f_ffree,
        inodes_pct_used,
        inodes_unknown_reason,
    }
}

/// A capacity that could not be read at all, on either axis, for one stated
/// reason. Both percentages are `None` — never zeroes.
pub(super) fn capacity_unknown(reason: &'static str) -> FsCapacity {
    FsCapacity {
        bytes_unknown_reason: Some(reason),
        inodes_unknown_reason: Some(reason),
        ..FsCapacity::default()
    }
}

/// Read both capacity axes for the mount `path` lives on.
///
/// `statvfs(3)` reads the **superblock**, so this is O(1) regardless of how many
/// files the filesystem holds. That is why it is exempt from the orphan
/// reaper's otherwise-strict no-walking discipline: the inode count that mattered on
/// 2026-09-01 was 987,519 files, and counting them by walking would have cost
/// more than the outage.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // These fields are u64 on Linux, but several are u32 on macOS.
pub fn fs_capacity(path: &Path) -> FsCapacity {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return capacity_unknown(STATVFS_FAILED);
    };
    let mut buf = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is a NUL-terminated path valid for the call, and `buf` is
    // a correctly-sized, suitably-aligned `statvfs` the kernel fills in full on
    // success. The return code is checked before `assume_init`.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), buf.as_mut_ptr()) };
    if rc != 0 {
        return capacity_unknown(STATVFS_FAILED);
    }
    // SAFETY: `statvfs` returned 0, so `buf` is initialised.
    let s = unsafe { buf.assume_init() };
    // `f_frsize` is the fragment size the block counts are denominated in;
    // `f_bsize` is the preferred I/O size and only a fallback for the
    // filesystems that leave `f_frsize` zero.
    let block_size = if s.f_frsize != 0 {
        s.f_frsize as u64
    } else {
        s.f_bsize as u64
    };
    capacity_from_statvfs(
        block_size,
        s.f_blocks as u64,
        s.f_bfree as u64,
        s.f_files as u64,
        s.f_ffree as u64,
    )
}

#[cfg(not(unix))]
pub fn fs_capacity(_path: &Path) -> FsCapacity {
    capacity_unknown(STATVFS_UNAVAILABLE)
}

impl FsCapacity {
    /// The byte axis's verdict at `threshold` percent used.
    pub fn bytes_axis(&self, threshold: f64) -> PressureAxis {
        axis_verdict(self.bytes_pct_used, threshold)
    }

    /// The inode axis's verdict at `threshold` percent used.
    pub fn inodes_axis(&self, threshold: f64) -> PressureAxis {
        axis_verdict(self.inodes_pct_used, threshold)
    }

    /// **OR, never AND.** Either axis at or above the threshold is pressure.
    ///
    /// ANDing the two reproduces the 2026-09-01 outage exactly: `/tmp` at 100 %
    /// inodes and 27 % bytes, verdict "healthy", every session's Bash tool gone.
    /// An axis that could not be measured contributes NEITHER a fire nor a
    /// clear — it is simply absent from this predicate, and
    /// [`Self::render`] states it separately so a false quiet is visible.
    pub fn pressured(&self, threshold: f64) -> bool {
        matches!(self.bytes_axis(threshold), PressureAxis::Pressured)
            || matches!(self.inodes_axis(threshold), PressureAxis::Pressured)
    }

    /// True iff NEITHER axis could be measured — the one case where "no pressure
    /// observed" would be a fabricated all-clear.
    pub fn wholly_unknown(&self) -> bool {
        self.bytes_pct_used.is_none() && self.inodes_pct_used.is_none()
    }

    fn render_bytes(&self) -> String {
        match (self.bytes_pct_used, self.bytes_unknown_reason) {
            (Some(p), _) => format!(
                "{p:.1}% used ({:.2} GB total, {:.2} GB free)",
                self.bytes_total as f64 / 1_073_741_824.0,
                self.bytes_free as f64 / 1_073_741_824.0
            ),
            (None, Some(r)) => format!("UNKNOWN ({r})"),
            (None, None) => "UNKNOWN (no reason recorded)".to_string(),
        }
    }

    fn render_inodes(&self) -> String {
        match (self.inodes_pct_used, self.inodes_unknown_reason) {
            (Some(p), _) => format!(
                "{p:.1}% used ({} total, {} free)",
                self.inodes_total, self.inodes_free
            ),
            (None, Some(r)) => format!("UNKNOWN ({r})"),
            (None, None) => "UNKNOWN (no reason recorded)".to_string(),
        }
    }

    /// The operator-facing capacity line. Both axes always appear, each with its
    /// own verdict, so a divergence between them is legible at a glance — that
    /// divergence IS the 2026-09-01 finding.
    pub fn render(&self, threshold: f64) -> String {
        let verdict = if self.pressured(threshold) {
            "PRESSURED"
        } else if self.wholly_unknown() {
            "UNKNOWN — neither axis could be measured, which is NOT an all-clear"
        } else {
            "no pressure on any axis that could be measured"
        };
        format!(
            "bytes {} | inodes {} | pressure(>= {threshold:.1}% used): bytes={} inodes={} => {}",
            self.render_bytes(),
            self.render_inodes(),
            self.bytes_axis(threshold).as_str(),
            self.inodes_axis(threshold).as_str(),
            verdict,
        )
    }
}

fn axis_verdict(pct: Option<f64>, threshold: f64) -> PressureAxis {
    match pct {
        None => PressureAxis::Unknown,
        Some(p) if p >= threshold => PressureAxis::Pressured,
        Some(_) => PressureAxis::Ok,
    }
}

/// The inode half of a volume report, as it goes on the wire. Flattened into
/// each volume item, so all three keys are always present:
///
/// * **measured** — `inodes_total` and `inodes_free` are numbers and
///   `inodes_unknown_reason` is `null`;
/// * **unknown** — both numbers are `null`, never `0`, and
///   `inodes_unknown_reason` is a string ([`INODE_LIMIT_NOT_REPORTED`],
///   [`STATVFS_UNAVAILABLE`], [`STATVFS_FAILED`], or, for a temp volume,
///   [`super::temp_volumes::MOUNT_UNRESOLVED`]).
///
/// All three `null` (or absent, from a build predating the fields) means the
/// runner did not say. `inodes_free` is sent as the filesystem reported it, so a
/// consumer must handle a value above `inodes_total`.
///
/// The fields are private so that the only way to fill them is from an
/// [`FsCapacity`], which holds `0` in its unknown arms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct InodeReading {
    inodes_total: Option<u64>,
    inodes_free: Option<u64>,
    inodes_unknown_reason: Option<&'static str>,
}

impl From<&FsCapacity> for InodeReading {
    fn from(c: &FsCapacity) -> Self {
        let measured = c.inodes_pct_used.is_some();
        Self {
            inodes_total: measured.then_some(c.inodes_total),
            inodes_free: measured.then_some(c.inodes_free),
            inodes_unknown_reason: c.inodes_unknown_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn capacity_arithmetic_is_percent_used_on_both_axes() {
        // 100 blocks of 4 KiB with 25 free ⇒ 75 % used; 400 inodes, 100 free ⇒ 75 %.
        let c = capacity_from_statvfs(4096, 100, 25, 400, 100);
        assert_eq!(c.bytes_total, 409_600);
        assert_eq!(c.bytes_free, 102_400);
        assert_eq!(c.inodes_total, 400);
        assert_eq!(c.inodes_free, 100);
        assert!((c.bytes_pct_used.unwrap() - 75.0).abs() < 1e-9);
        assert!((c.inodes_pct_used.unwrap() - 75.0).abs() < 1e-9);
        assert_eq!(c.bytes_unknown_reason, None);
        assert_eq!(c.inodes_unknown_reason, None);
        assert_eq!(c.bytes_axis(90.0), PressureAxis::Ok);
        assert_eq!(c.inodes_axis(70.0), PressureAxis::Pressured);
    }

    /// **`f_files == 0` is UNKNOWN, not 0 %.** A tmpfs mounted `nr_inodes=0`,
    /// and btrfs, report no inode cap — so "0 used of 0"
    /// computes as the HEALTHIEST possible reading on exactly the filesystems
    /// where nothing is measurable. And the byte half, which IS a genuine
    /// measurement, must survive: nulling both throws away a reading that was
    /// actually taken.
    #[test]
    fn a_filesystem_reporting_no_inode_cap_is_unknown_and_the_byte_half_survives() {
        let c = capacity_from_statvfs(4096, 100, 25, 0, 0);
        assert_eq!(c.inodes_pct_used, None);
        assert_eq!(c.inodes_unknown_reason, Some(INODE_LIMIT_NOT_REPORTED));
        assert_eq!(c.inodes_axis(90.0), PressureAxis::Unknown);
        assert!((c.bytes_pct_used.unwrap() - 75.0).abs() < 1e-9);
        assert_eq!(c.bytes_axis(90.0), PressureAxis::Ok);
        assert_eq!(c.bytes_unknown_reason, None);
        assert!(!c.wholly_unknown());
        assert!(c.render(90.0).contains(INODE_LIMIT_NOT_REPORTED));
        assert!(c.render(90.0).contains("75.0% used"));

        // The mirror case: no block count, a real inode reading.
        let n = capacity_from_statvfs(4096, 0, 0, 400, 100);
        assert_eq!(n.bytes_pct_used, None);
        assert_eq!(n.bytes_unknown_reason, Some(BLOCK_COUNT_NOT_REPORTED));
        assert!((n.inodes_pct_used.unwrap() - 75.0).abs() < 1e-9);
    }

    /// The 2026-09-01 invariant as ARITHMETIC: inode pressure fires while the
    /// byte axis reads healthy. ANDing the two reproduces the outage exactly —
    /// `/tmp` at 100 % inodes, 27 % bytes, and every session's Bash tool gone.
    #[test]
    fn inode_pressure_fires_while_the_byte_axis_reads_healthy() {
        // The measured shape of `/tmp` on the operator box during the incident.
        let c = capacity_from_statvfs(4096, 48_344_193, 35_549_375, 1_048_576, 0);
        assert_eq!(c.inodes_pct_used, Some(100.0));
        assert!(
            c.bytes_pct_used.unwrap() < 30.0,
            "the byte axis read healthy throughout: {:?}",
            c.bytes_pct_used
        );
        assert_eq!(c.inodes_axis(90.0), PressureAxis::Pressured);
        assert_eq!(c.bytes_axis(90.0), PressureAxis::Ok);
        assert!(
            c.pressured(90.0),
            "OR, never AND — an AND here IS the outage"
        );
        assert!(c.render(90.0).contains("=> PRESSURED"));
    }

    /// Both axes unmeasurable must render UNKNOWN, never an all-clear.
    #[test]
    fn neither_axis_measurable_renders_unknown_not_an_all_clear() {
        let c = capacity_from_statvfs(4096, 0, 0, 0, 0);
        assert!(c.wholly_unknown());
        assert!(!c.pressured(90.0));
        assert!(c.render(90.0).contains("NOT an all-clear"));
    }

    /// The threshold is inclusive, and an unmeasured axis is neither side of it.
    #[test]
    fn an_axis_is_pressured_from_the_threshold_up() {
        assert_eq!(axis_verdict(Some(90.0), 90.0), PressureAxis::Pressured);
        assert_eq!(axis_verdict(Some(89.9), 90.0), PressureAxis::Ok);
        assert_eq!(axis_verdict(None, 90.0), PressureAxis::Unknown);
    }

    /// A live capacity read of the process's own temp dir must PARSE — the axes
    /// are either measured or UNKNOWN-with-a-reason, never a silent zero.
    #[test]
    fn a_live_capacity_read_is_measured_or_unknown_with_a_reason() {
        let c = fs_capacity(&std::env::temp_dir());
        assert_eq!(
            c.bytes_pct_used.is_none(),
            c.bytes_unknown_reason.is_some(),
            "an unknown axis always carries its reason, and a known one never does"
        );
        assert_eq!(
            c.inodes_pct_used.is_none(),
            c.inodes_unknown_reason.is_some()
        );
    }

    const INODE_FIXTURE_ENV: &str = "QONTINUI_REAPER_INODE_FIXTURE_DIR";
    const INNER_PROBE: &str = "agent_worktree::fs_capacity::tests::capped_mount_inner_probe";

    /// The inner half of [`a_capped_scratch_mount_diverges_on_the_two_axes`],
    /// run by that test INSIDE a user+mount namespace where the capped tmpfs is
    /// visible. `#[ignore]` because it is meaningless outside that namespace; a
    /// plain `cargo test` never runs it, and the outer test invokes it by exact
    /// name.
    #[test]
    #[ignore = "driven by a_capped_scratch_mount_diverges_on_the_two_axes, inside a mount namespace"]
    fn capped_mount_inner_probe() {
        let dir = std::env::var(INODE_FIXTURE_ENV).expect("the outer test sets the fixture dir");
        let cap = fs_capacity(Path::new(&dir));
        let inodes = cap
            .inodes_pct_used
            .expect("a tmpfs mounted with nr_inodes reports f_files");
        let bytes = cap.bytes_pct_used.expect("a tmpfs reports f_blocks");
        assert!(inodes >= 99.0, "inodes_pct_used = {inodes}");
        assert!(bytes < 1.0, "bytes_pct_used = {bytes}");
        assert_eq!(cap.inodes_axis(90.0), PressureAxis::Pressured);
        assert_eq!(cap.bytes_axis(90.0), PressureAxis::Ok);
        assert!(cap.pressured(90.0));
    }

    /// **Parity with the shell probe.** `qontinui-claude-config`'s
    /// `scripts/tmpfs-inode-probe.sh` asserts the same divergence invariant on a
    /// scratch mount; this asserts it through the RUST reader, so the two cannot
    /// drift on the property that matters: `inodes_pct_used >= 99` while
    /// `bytes_pct_used == 0` on a capped mount.
    ///
    /// The mount is created in a user+mount namespace, so it needs no
    /// privileges — but it does need unprivileged userns to be enabled. Where it
    /// is not, this test SKIPS LOUDLY rather than reading green, and the pure
    /// arithmetic above carries the invariant instead.
    #[test]
    fn a_capped_scratch_mount_diverges_on_the_two_axes() {
        const SKIP: &str = "SKIPPED (LOUDLY) a_capped_scratch_mount_diverges_on_the_two_axes";
        if !cfg!(target_os = "linux") {
            eprintln!(
                "{SKIP}: not Linux — no tmpfs `nr_inodes` fixture is constructible here. \
                       The invariant is still asserted as arithmetic by \
                       `inode_pressure_fires_while_the_byte_axis_reads_healthy`."
            );
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            eprintln!("{SKIP}: could not locate the test binary to re-enter.");
            return;
        };
        let holder = tempfile::tempdir().unwrap();
        let mp = holder.path().join("capped");
        fs::create_dir_all(&mp).unwrap();
        let script = format!(
            "set -e\n\
             mount -t tmpfs -o nr_inodes=200,size=64M tmpfs '{mp}'\n\
             i=0; while [ $i -lt 400 ]; do : > '{mp}'/f$i 2>/dev/null || true; i=$((i+1)); done\n\
             exec '{exe}' --ignored --exact {INNER_PROBE} --nocapture\n",
            mp = mp.display(),
            exe = exe.display(),
        );
        let out = match std::process::Command::new("unshare")
            .args(["-Urm", "bash", "-c", &script])
            .env(INODE_FIXTURE_ENV, &mp)
            .output()
        {
            Ok(out) => out,
            Err(e) => {
                eprintln!("{SKIP}: `unshare` could not be run ({e}).");
                return;
            }
        };
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stdout.contains("test result: ok.") {
            return; // the invariant held against a real capped mount
        }
        // Distinguish "the invariant FAILED" from "the fixture could not be
        // built here". Only the first may fail the suite; the second must be
        // loud, because a test that cannot fire must never read green.
        if stdout.contains("test result: FAILED") || stdout.contains("panicked at") {
            panic!(
                "the capped-mount divergence invariant FAILED:\n--- stdout ---\n{stdout}\n\
                 --- stderr ---\n{stderr}"
            );
        }
        eprintln!(
            "{SKIP}: the capped tmpfs fixture could not be created in this environment \
             (unprivileged user namespaces or `mount` unavailable). The divergence invariant \
             is still asserted as arithmetic by \
             `inode_pressure_fires_while_the_byte_axis_reads_healthy`.\n\
             --- fixture stderr ---\n{stderr}"
        );
    }

    /// An unknown inode axis is `null` on the wire with its reason, never the
    /// `0` that [`FsCapacity`] holds in that arm; a measured one, including a
    /// real zero free, is numbers with a `null` reason.
    #[test]
    fn an_unknown_inode_axis_is_null_on_the_wire_with_its_reason() {
        let wire =
            |c: FsCapacity| serde_json::to_value(InodeReading::from(&c)).expect("serializable");
        assert_eq!(
            wire(capacity_from_statvfs(4096, 100, 25, 0, 0)),
            serde_json::json!({
                "inodes_total": null,
                "inodes_free": null,
                "inodes_unknown_reason": INODE_LIMIT_NOT_REPORTED,
            })
        );
        assert_eq!(
            wire(capacity_unknown(STATVFS_UNAVAILABLE)),
            serde_json::json!({
                "inodes_total": null,
                "inodes_free": null,
                "inodes_unknown_reason": STATVFS_UNAVAILABLE,
            })
        );
        assert_eq!(
            wire(capacity_from_statvfs(4096, 100, 25, 1_048_576, 0)),
            serde_json::json!({
                "inodes_total": 1_048_576,
                "inodes_free": 0,
                "inodes_unknown_reason": null,
            })
        );
    }
}
