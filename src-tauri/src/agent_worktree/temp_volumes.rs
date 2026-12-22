//! The mounts that hold this machine's temp directories, reported beside the
//! ordinary volumes.
//!
//! Plan `2026-12-22-devops-inode-exhaustion-on-a-temp-mount-is-invisible-to-fleet-telemetry`
//! (D3, Phase 3). On 2026-12-22 a tmpfs `/tmp` was at 99.9 % of its inodes and
//! new shells could not start on that machine. A tmpfs can do that with most of its
//! bytes free, and `sysinfo` drops tmpfs from its mount list, so no volume report
//! could show it.
//!
//! The mount is resolved here from the kernel's own answer, never by prefix over
//! the `sysinfo` list (`ci_node::admission::pick_volume`): that list has no
//! tmpfs, so `/tmp` would resolve to `/` and report the wrong filesystem.
//!
//! # Wire shape
//!
//! `temp_volumes` is a top-level key of the `POST /coord/worktree-census/:device_id`
//! body, sent only on the 60 s volumes-only tick:
//!
//! ```json
//! {
//!   "device_id": "…", "tenant_id": null, "worktrees": [],
//!   "volumes": [
//!     {"volume": "/", "total_bytes": 500, "free_bytes": 200, "read_only": false,
//!      "inodes_total": 32768, "inodes_free": 30000, "inodes_unknown_reason": null}
//!   ],
//!   "temp_volumes": [
//!     {"path": "/tmp", "volume": "/tmp", "total_bytes": 800, "free_bytes": 790,
//!      "bytes_unknown_reason": null,
//!      "inodes_total": 1048576, "inodes_free": 782, "inodes_unknown_reason": null}
//!   ]
//! }
//! ```
//!
//! * Key absent: this body says nothing about temp mounts (a census-walk chunk, a
//!   probe that did not finish in time, or a build predating the field). `[]`:
//!   probed, and every temp directory lives on a mount already in `volumes`.
//! * Every key of an item is always present; unknown is `null`, never `0`.
//! * **`volume` is `null` when the mount could not be resolved.** Then every
//!   number is `null` and both reasons are [`MOUNT_UNRESOLVED`]; `path` is the
//!   temp directory that was asked about. A consumer must not require `volume`.
//! * `free_bytes` counts blocks reserved for root (`f_bfree`); on a `volumes` item
//!   it does not. A tmpfs reserves none, so there the two agree.
//! * An item never carries `drive_letter`, `removable` or `read_only`.
//! * The three inode keys are [`InodeReading`]'s, the same on `volumes` items.
//!
//! A coord that does not know the key ignores it: its request structs do not deny
//! unknown fields. That is why this is a separate key and not more `volumes`
//! rows, which such a coord would take for ordinary disks.

use std::path::{Path, PathBuf};

use serde::Serialize;

use super::census::{is_reported_volume, volume_key, VolumeReport};
use super::fs_capacity::{capacity_unknown, fs_capacity, FsCapacity, InodeReading};

/// The mount holding a temp directory could not be established (the directory is
/// missing, or the mount table is unreadable or names no holder).
pub const MOUNT_UNRESOLVED: &str = "mount_unresolved";

/// One temp mount's capacity. See the module doc for the wire contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TempVolumeReport {
    /// The temp directory that led to this mount (the first one, when several
    /// share it), forward-slashed.
    pub path: String,
    /// The mount point, in the same spelling as [`VolumeReport::volume`].
    pub volume: Option<String>,
    pub total_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub bytes_unknown_reason: Option<&'static str>,
    #[serde(flatten)]
    pub inodes: InodeReading,
}

impl TempVolumeReport {
    fn new(path: &Path, volume: Option<String>, capacity: &FsCapacity) -> Self {
        let bytes_measured = capacity.bytes_pct_used.is_some();
        Self {
            path: path.to_string_lossy().replace('\\', "/"),
            volume,
            total_bytes: bytes_measured.then_some(capacity.bytes_total),
            free_bytes: bytes_measured.then_some(capacity.bytes_free),
            bytes_unknown_reason: capacity.bytes_unknown_reason,
            inodes: InodeReading::from(capacity),
        }
    }
}

/// Every temp mount not already in `volumes`. Blocking: call it on the blocking
/// pool.
pub(super) fn probe_temp_volumes(volumes: &[VolumeReport]) -> Vec<TempVolumeReport> {
    temp_volumes_from(
        &temp_dirs(),
        resolve_mount,
        |mount| is_reported_volume(volumes, mount) || shares_a_device_with(volumes, mount),
        fs_capacity,
    )
}

/// The directories whose mounts are reported. Both are needed on Unix: a runner
/// with a private temp directory has a `temp_dir()` that is not the `/tmp` its
/// sessions share.
fn temp_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![std::env::temp_dir()];
    if cfg!(unix) {
        dirs.push(PathBuf::from("/tmp"));
    }
    dirs
}

/// PURE core of [`probe_temp_volumes`]: one entry per distinct mount, nothing for
/// a mount already reported, and an unread entry for a path with no resolvable
/// mount.
fn temp_volumes_from(
    dirs: &[PathBuf],
    resolve: impl Fn(&Path) -> Option<PathBuf>,
    already_reported: impl Fn(&Path) -> bool,
    capacity: impl Fn(&Path) -> FsCapacity,
) -> Vec<TempVolumeReport> {
    let mut out: Vec<TempVolumeReport> = Vec::new();
    for dir in dirs {
        let report = match resolve(dir) {
            Some(mount) if already_reported(&mount) => continue,
            Some(mount) => TempVolumeReport::new(dir, Some(volume_key(&mount)), &capacity(dir)),
            None => TempVolumeReport::new(dir, None, &capacity_unknown(MOUNT_UNRESOLVED)),
        };
        let duplicate = out.iter().any(|seen| match &report.volume {
            Some(volume) => seen.volume.as_ref() == Some(volume),
            None => seen.volume.is_none() && seen.path == report.path,
        });
        if !duplicate {
            out.push(report);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Which mount holds a path — one answer per platform.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn resolve_mount(path: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(path).ok()?;
    let table = std::fs::read("/proc/self/mountinfo").ok()?;
    // Lossy: one mount elsewhere with a non-UTF-8 name must not hide the rest.
    // `real` is required to be UTF-8, so a replaced name cannot match it.
    mount_holding(&String::from_utf8_lossy(&table), real.to_str()?).map(PathBuf::from)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn resolve_mount(path: &Path) -> Option<PathBuf> {
    mount_by_device(&std::fs::canonicalize(path).ok()?, device_of)
}

/// `GetVolumePathNameW`: the mount point holding the path, a drive root or a
/// folder a volume is mounted into.
#[cfg(windows)]
fn resolve_mount(path: &Path) -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

    let real = std::fs::canonicalize(path).ok()?;
    let wide: Vec<u16> = real.as_os_str().encode_wide().chain(Some(0)).collect();
    // The mount point is a prefix of the path, plus at most a trailing separator.
    let mut buf = vec![0u16; wide.len() + 1];
    // SAFETY: `wide` is NUL-terminated and `buf` is writable for the length
    // passed; both outlive the call.
    let ok = unsafe {
        GetVolumePathNameW(
            wide.as_ptr(),
            buf.as_mut_ptr(),
            u32::try_from(buf.len()).ok()?,
        )
    };
    if ok == 0 {
        return None;
    }
    let len = buf.iter().position(|c| *c == 0)?;
    let mount = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
    // `canonicalize` answers in the verbatim form (`\\?\C:\`); the reported
    // volumes are keyed on the plain one.
    Some(PathBuf::from(super::census::comparable_path(&mount)))
}

/// Is `mount` on the same device as a reported volume? Asked only where
/// [`mount_by_device`] resolves the mount: a macOS firmlink may make that walk stop
/// at a directory that is not a mount point, so its path alone can miss a match.
#[cfg(all(unix, not(target_os = "linux")))]
fn shares_a_device_with(volumes: &[VolumeReport], mount: &Path) -> bool {
    device_of(mount).is_some_and(|dev| {
        volumes
            .iter()
            .any(|v| device_of(Path::new(&v.volume)) == Some(dev))
    })
}

#[cfg(not(all(unix, not(target_os = "linux"))))]
fn shares_a_device_with(_volumes: &[VolumeReport], _mount: &Path) -> bool {
    false
}

#[cfg(all(unix, not(target_os = "linux")))]
fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.dev())
}

/// The highest ancestor of `path` (or `path` itself) reached while the device
/// stays the same. `None` when any device on the way cannot be read: stopping
/// there would name a directory that may not be the mount.
#[cfg(any(all(unix, not(target_os = "linux")), test))]
fn mount_by_device(path: &Path, device_of: impl Fn(&Path) -> Option<u64>) -> Option<PathBuf> {
    let device = device_of(path)?;
    let mut mount = path;
    while let Some(parent) = mount.parent() {
        if device_of(parent)? != device {
            break;
        }
        mount = parent;
    }
    Some(mount.to_path_buf())
}

/// The mount point holding `path` (absolute, symlinks already resolved),
/// according to the text of `/proc/self/mountinfo`.
///
/// The longest mount point that is a path-component prefix wins. Stacked mounts
/// on one point need no tie-break: the last one hides the others, all of them
/// have the same name, and the capacity is read through the path itself. A mount
/// hidden by a later one on its PARENT can still win here; the numbers stay right,
/// for the same reason, but the name is the hidden mount's.
/// `None` when nothing holds the path or a line does not parse: the unreadable
/// line could be the holder, and a guess would report the wrong filesystem.
///
/// Pure over text, so it is tested on every platform.
#[cfg(any(target_os = "linux", test))]
fn mount_holding(mountinfo: &str, path: &str) -> Option<String> {
    let mut best: Option<String> = None;
    for line in mountinfo.lines() {
        // `36 35 98:0 /root /mount/point rw,noatime master:1 - ext3 /dev/x rw`
        let mount = unescape_octal(line.split(' ').nth(4)?);
        if !mount.starts_with('/') {
            return None;
        }
        let holds = path
            .strip_prefix(mount.trim_end_matches('/'))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
        if holds && best.as_ref().is_none_or(|b| mount.len() > b.len()) {
            best = Some(mount);
        }
    }
    best
}

/// Undo the kernel's `\ooo` escapes, which it uses for space, tab, newline,
/// backslash and `#`. Anything else that looks like an escape is left alone.
#[cfg(any(target_os = "linux", test))]
fn unescape_octal(field: &str) -> String {
    let mut parts = field.split('\\');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let decoded = part.split_at_checked(3).and_then(|(digits, rest)| {
            let octal = digits.bytes().all(|b| (b'0'..=b'7').contains(&b));
            let code = u8::from_str_radix(digits, 8).ok().filter(u8::is_ascii)?;
            octal.then_some((char::from(code), rest))
        });
        match decoded {
            Some((character, rest)) => {
                out.push(character);
                out.push_str(rest);
            }
            None => {
                out.push('\\');
                out.push_str(part);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::fs_capacity::{
        capacity_from_statvfs, INODE_LIMIT_NOT_REPORTED, STATVFS_UNAVAILABLE,
    };
    use super::*;

    /// A tmpfs `/tmp` beside `/`, as on the machine in the incident.
    const TMPFS_TMP: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
23 22 0:21 / /proc rw,nosuid shared:12 - proc proc rw
40 22 0:35 / /tmp rw,nosuid,nodev shared:20 - tmpfs tmpfs rw,nr_inodes=1048576
";

    /// `/tmp` as an ordinary directory of `/`.
    const PLAIN_TMP: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
23 22 0:21 / /proc rw,nosuid shared:12 - proc proc rw
";

    /// The incident's inode numbers, with most bytes free.
    fn nearly_out_of_inodes() -> FsCapacity {
        capacity_from_statvfs(4096, 1_000, 900, 1_048_576, 782)
    }

    fn dirs(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    /// [`temp_volumes_from`] on a Linux mount table, with `/` the only volume
    /// `sysinfo` reported.
    fn on_linux(table: &str, paths: &[&str], capacity: FsCapacity) -> Vec<TempVolumeReport> {
        temp_volumes_from(
            &dirs(paths),
            |p| mount_holding(table, p.to_str().unwrap()).map(PathBuf::from),
            |mount| mount == Path::new("/"),
            |_| capacity,
        )
    }

    #[test]
    fn a_tmpfs_tmp_is_reported_as_tmp_when_sysinfo_lists_only_root() {
        let got = on_linux(TMPFS_TMP, &["/tmp"], nearly_out_of_inodes());
        assert_eq!(
            serde_json::to_value(&got).unwrap(),
            serde_json::json!([{
                "path": "/tmp",
                "volume": "/tmp",
                "total_bytes": 4_096_000,
                "free_bytes": 3_686_400,
                "bytes_unknown_reason": null,
                "inodes_total": 1_048_576,
                "inodes_free": 782,
                "inodes_unknown_reason": null,
            }])
        );
    }

    #[test]
    fn a_tmp_on_the_root_mount_adds_no_second_row() {
        let got = on_linux(PLAIN_TMP, &["/tmp"], nearly_out_of_inodes());
        assert_eq!(got, vec![]);
    }

    /// A private `TMPDIR` below `/tmp` shares its mount; one on its own mount
    /// does not.
    #[test]
    fn temp_dirs_are_reported_once_per_mount() {
        let shared = on_linux(TMPFS_TMP, &["/tmp/private", "/tmp"], nearly_out_of_inodes());
        assert_eq!(shared.len(), 1, "{shared:?}");
        assert_eq!(shared[0].volume.as_deref(), Some("/tmp"));

        let own_mount = format!("{TMPFS_TMP}41 22 0:36 / /run/user/1000 rw - tmpfs tmpfs rw\n");
        let separate = on_linux(
            &own_mount,
            &["/run/user/1000/tmp", "/tmp"],
            nearly_out_of_inodes(),
        );
        let volumes: Vec<_> = separate.iter().map(|v| v.volume.as_deref()).collect();
        assert_eq!(volumes, vec![Some("/run/user/1000"), Some("/tmp")]);
    }

    /// An unresolvable mount is reported unread: no volume, no numbers (even
    /// though the capacity reader would answer), and a reason on both axes.
    #[test]
    fn an_unresolvable_mount_is_reported_unread_not_guessed() {
        let got = on_linux("", &["/tmp", "/tmp"], nearly_out_of_inodes());
        assert_eq!(
            serde_json::to_value(&got).unwrap(),
            serde_json::json!([{
                "path": "/tmp",
                "volume": null,
                "total_bytes": null,
                "free_bytes": null,
                "bytes_unknown_reason": MOUNT_UNRESOLVED,
                "inodes_total": null,
                "inodes_free": null,
                "inodes_unknown_reason": MOUNT_UNRESOLVED,
            }])
        );
    }

    /// The two axes are independent: no inode ceiling nulls the inode pair and
    /// keeps the bytes; no `statvfs` nulls both.
    #[test]
    fn an_unmeasured_axis_is_null_and_never_zero() {
        let no_ceiling = on_linux(
            TMPFS_TMP,
            &["/tmp"],
            capacity_from_statvfs(4096, 1_000, 900, 0, 0),
        );
        let wire = serde_json::to_value(&no_ceiling[0]).unwrap();
        assert_eq!(wire["inodes_total"], serde_json::Value::Null);
        assert_eq!(wire["inodes_free"], serde_json::Value::Null);
        assert_eq!(wire["inodes_unknown_reason"], INODE_LIMIT_NOT_REPORTED);
        assert_eq!(wire["free_bytes"], 3_686_400);

        let blind = on_linux(TMPFS_TMP, &["/tmp"], capacity_unknown(STATVFS_UNAVAILABLE));
        let wire = serde_json::to_value(&blind[0]).unwrap();
        assert_eq!(wire["total_bytes"], serde_json::Value::Null);
        assert_eq!(wire["free_bytes"], serde_json::Value::Null);
        assert_eq!(wire["bytes_unknown_reason"], STATVFS_UNAVAILABLE);
    }

    #[test]
    fn the_longest_component_prefix_holds_the_path() {
        let table = format!(
            "{TMPFS_TMP}\
             41 40 0:36 / /tmp/deep rw - tmpfs tmpfs rw\n\
             42 22 0:37 / /tm rw - tmpfs tmpfs rw\n"
        );
        let holder = |p| mount_holding(&table, p);
        assert_eq!(holder("/tmp/deep/x").as_deref(), Some("/tmp/deep"));
        assert_eq!(holder("/tmp/deeper").as_deref(), Some("/tmp"));
        assert_eq!(holder("/tmp").as_deref(), Some("/tmp"));
        assert_eq!(holder("/home/x").as_deref(), Some("/"));
    }

    #[test]
    fn a_mount_table_that_cannot_answer_answers_nothing() {
        assert_eq!(mount_holding("", "/tmp"), None);
        assert_eq!(
            mount_holding("40 22 0:35 / /tmp rw - tmpfs tmpfs rw\n", "/home"),
            None,
            "no mount holds the path"
        );
        assert_eq!(
            mount_holding(&format!("{PLAIN_TMP}40 22 0:35\n"), "/tmp"),
            None,
            "the truncated line may be the one that holds /tmp"
        );
    }

    #[test]
    fn octal_escapes_in_a_mount_point_are_undone() {
        let table = format!("{PLAIN_TMP}40 22 0:35 / /mnt/my\\040tmp rw - tmpfs tmpfs rw\n");
        assert_eq!(
            mount_holding(&table, "/mnt/my tmp/x").as_deref(),
            Some("/mnt/my tmp")
        );
        assert_eq!(unescape_octal(r"a\011b\012c\134d\043e"), "a\tb\nc\\d#e");
        assert_eq!(unescape_octal(r"\134040"), r"\040", "decoded once");
        assert_eq!(unescape_octal(r"é\0é\999\"), r"é\0é\999\");
    }

    /// The stop is where the device changes, and an unreadable ancestor is no
    /// answer.
    #[test]
    fn the_device_walk_stops_where_the_device_changes() {
        let device_of = |p: &Path| match p.to_str().unwrap() {
            "/" => Some(1),
            "/a" => None,
            p if p.starts_with("/a/") => Some(3),
            _ => Some(2),
        };
        let walk = |p| mount_by_device(Path::new(p), device_of);
        assert_eq!(walk("/vol/tmp/x"), Some(PathBuf::from("/vol")));
        assert_eq!(walk("/"), Some(PathBuf::from("/")));
        assert_eq!(walk("/a/b"), None);
    }

    /// The live probe, on whatever machine runs it: this process's temp dir
    /// resolves, and nothing already in the volume list is reported again.
    #[test]
    fn the_live_temp_probe_resolves_and_never_repeats_a_volume() {
        let mount = resolve_mount(&std::env::temp_dir()).expect("the temp dir has a mount");
        let volumes = super::super::census::collect_all_volumes();
        let got = probe_temp_volumes(&volumes);
        assert_eq!(
            got.iter()
                .any(|v| v.volume.as_deref() == Some(volume_key(&mount).as_str())),
            !is_reported_volume(&volumes, &mount) && !shares_a_device_with(&volumes, &mount),
            "mount {mount:?}, volumes {volumes:?}, temp {got:?}"
        );
        assert_eq!(resolve_mount(Path::new("/no/such/dir/here")), None);
    }

    /// The Windows temp dir is on an ordinary drive, so it adds no row: the
    /// resolved mount has to match that drive's key.
    #[cfg(windows)]
    #[test]
    fn the_windows_temp_dir_is_on_a_volume_already_reported() {
        let volumes = super::super::census::collect_all_volumes();
        assert_eq!(probe_temp_volumes(&volumes), vec![], "{volumes:?}");
    }

    /// The kernel's own table: `/proc` is always its own mount.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_live_mount_table_names_proc() {
        assert_eq!(
            resolve_mount(Path::new("/proc/self")),
            Some(PathBuf::from("/proc"))
        );
    }
}
