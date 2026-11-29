//! Which cgroups hold the host's swap: the `swap_attribution` key of
//! `cgroup_slices` (plan
//! `2026-11-28-devops-nawa-swap-alert-open-five-days-because-no-surface-reads-per-cgroup-swap`,
//! Phase 3).
//!
//! # Why this exists
//!
//! The host sample's swap gauges cannot tell guest pages from tmpfs residue
//! from a live working set, so a `swap_ratio` alert carried no attribution and
//! every steward cycle re-derived one by hand. Per-cgroup `memory.swap.current`
//! attributes all of it. The measurements, on two machines, are in the plan's
//! Evidence section (qontinui-dev-notes
//! `plans/2026-11-28-devops-nawa-swap-alert-open-five-days-because-no-surface-reads-per-cgroup-swap.md`).
//!
//! # What is read
//!
//! cgroupfs alone, with no `/proc` walk, since this runs every 30 s: the
//! `memory.swap.current` of every cgroup to [`SWAP_WALK_MAXDEPTH`] under the
//! root, breadth first and at most [`SWAP_WALK_MAX_NODES`] of them, and the
//! `memory.stat` `swapcached` key of the published rows only. The file is
//! HIERARCHICAL: a cgroup's reading includes its descendants'. The host root
//! has no `memory.swap.current`, and the root is never a row.
//!
//! # Wire shape
//!
//! ```text
//! "swap_attribution": {"maxdepth": 3, "depth1_sum_bytes": N | null,
//!     "cgroups_unread": n,
//!     "rows": [{"path": "ci.slice/ci-winvm.slice/machine-qemu\\x2d2\\x2dqontinui\\x2dwinvm.scope",
//!               "depth": 3, "swap_bytes": N, "swapcached_bytes": N | null}, ...]}
//! ```
//!
//! * `depth1_sum_bytes` sums the depth-1 cgroups, which is the tree's total.
//!   It is `null` when a depth-1 cgroup was not read, the root could not be
//!   listed in full, or the sum would overflow a `u64`.
//! * `rows` holds at most [`SWAP_ROWS_MAX`] cgroups, largest `swap_bytes`
//!   first (ties by path), under the DEEPEST-ROW rule: a cgroup with a read
//!   child holding at least [`DOMINANT_CHILD_PCT`] % of its swap is dropped,
//!   and that child carries the attribution instead; then the largest
//!   remaining are taken. A slice spread over many units keeps its own row.
//!   Rows nest (`ci.slice` and its VM scope can both be rows), so they are
//!   never summed, which is why `depth` and the depth-1 sum are carried. A
//!   cgroup holding no swap is no row.
//! * `swapcached_bytes` is the row's `memory.stat` `swapcached`: the swap
//!   cache charged to the cgroup's MEMORY side. A page swapped back in keeps
//!   its slot charged until the slot is freed, so this is usually inside
//!   `swap_bytes`, but the two are separate charges and need not land on the
//!   same cgroup: a page faulted in from a slot an offline cgroup owns is
//!   charged to whoever faulted it. So it can exceed `swap_bytes` (measured
//!   on merytshost 2026-11-29: 3 of 119 memory cgroups, all under 1 MB of
//!   swap), and `swap_bytes - swapcached_bytes` is neither a floor nor
//!   non-negative. `null` when the key is absent or unreadable.
//! * `cgroups_unread` counts the memory cgroups the walk found to `maxdepth`
//!   and did not read, and is always published, `0` included. A memory cgroup
//!   goes unread when its `memory.swap.current` is missing or does not parse,
//!   when its name is not UTF-8 or its path too long to publish
//!   ([`MAX_PUBLISHED_NAME_BYTES`]), or when the walk's budget is spent; an
//!   entry or a directory that could not be listed counts as one, and so does
//!   a cgroup whose `cgroup.controllers` could not be read. A cgroup not read
//!   is not walked into, so what is below it is not counted: the count is a
//!   floor. A row may stand for unread cgroups beneath it. `0` is a measured
//!   complete walk to `maxdepth` (the naming follows `cpu_attribution`'s
//!   `ci_children_omitted` and `ci_children_unlisted`).
//!
//! A cgroup whose `cgroup.controllers` does not list `memory` is not a memory
//! cgroup: it has no `memory.swap.current` because its parent does not enable
//! the controller for it, and its charge is wholly inside its parent's
//! reading (merytshost's `system.slice/systemd-udevd.service/udev`, under
//! systemd 257). It is no row and is not counted.
//!
//! The key is absent when no cgroup yielded a reading: swap accounting is off
//! (no `memory.swap.current` anywhere), or the root could not be listed. It is
//! never zeros. It names no slice, so every reader that grades slice memory
//! skips it as it skips `cpu_attribution` (coord's
//! `resource_headroom_slice::is_slice_key`, qontinui-web's `isSliceKey`).

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};
use tracing::debug;

use super::cpu::{published_len, MAX_PUBLISHED_NAME_BYTES};
use super::{parse_bytes, parse_stat_key, read};

/// The `cgroup_slices` key holding the breakdown.
pub(super) const SWAP_ATTRIBUTION_KEY: &str = "swap_attribution";

/// How deep under the cgroup root the walk reads. Depth 1 is the root's own
/// children (`ci.slice`); depth 3 reaches a unit inside a nested slice
/// (`ci.slice/ci-winvm.slice/machine-qemu\x2d2\x2dqontinui\x2dwinvm.scope`,
/// `ci.slice/ci-runners.slice/actions.runner.*.service`).
pub(super) const SWAP_WALK_MAXDEPTH: usize = 3;

/// Most cgroups one walk reads. A busy host holds a few hundred cgroups to
/// depth 3 (merytshost: 120 on 2026-11-29); a container host can hold
/// thousands. The walk is breadth first, so a walk cut short here has read
/// every shallower cgroup before any deeper one. Past the budget it still
/// lists the directories of the cgroups it read, at most this many, to count
/// what it left unread.
pub(super) const SWAP_WALK_MAX_NODES: usize = 2048;

/// Most rows published.
pub(super) const SWAP_ROWS_MAX: usize = 5;

/// A read child holding at least this percentage of its parent's swap carries
/// the attribution in its parent's place (the deepest-row rule).
const DOMINANT_CHILD_PCT: u128 = 90;

/// One `memory.swap.current` read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwapRead {
    Bytes(u64),
    /// The cgroup was removed between its listing and the read. Its charge
    /// stays inside its parent's hierarchical reading, and nothing is unread.
    Gone,
    /// The cgroup is there and is not a memory cgroup: its
    /// `cgroup.controllers` does not list `memory`. It has no swap of its own
    /// to read, its charge is in its parent's reading, and nothing is unread.
    NotMemcg,
    /// The cgroup is there and the reading could not be taken: a memory
    /// cgroup whose file is missing or does not parse, or one whose
    /// `cgroup.controllers` could not be read. No reading, never `0`.
    Unknown,
}

fn read_swap_current(dir: &Path) -> SwapRead {
    match fs::read_to_string(dir.join("memory.swap.current")) {
        Ok(text) => parse_bytes(&text).map_or(SwapRead::Unknown, SwapRead::Bytes),
        Err(e) if e.kind() == ErrorKind::NotFound => without_swap_file(dir),
        Err(_) => SwapRead::Unknown,
    }
}

/// A cgroup directory with no `memory.swap.current`: not a memory cgroup, a
/// memory cgroup whose file is missing, or removed since its listing (then it
/// has no `cgroup.controllers` and no directory either). Classified by its
/// own `cgroup.controllers`, as the swap census classifies it.
fn without_swap_file(dir: &Path) -> SwapRead {
    match fs::read_to_string(dir.join("cgroup.controllers")) {
        Ok(controllers) if !controllers.split_whitespace().any(|c| c == "memory") => {
            SwapRead::NotMemcg
        }
        Ok(_) => SwapRead::Unknown,
        Err(e) if e.kind() == ErrorKind::NotFound && !dir.is_dir() => SwapRead::Gone,
        Err(_) => SwapRead::Unknown,
    }
}

/// One entry of a cgroup directory's listing.
enum Entry {
    /// A child cgroup: its name and its directory.
    Cgroup(String, PathBuf),
    /// A control file, or a child removed since the listing.
    Other,
    /// An entry that could not be read, or a child whose name is not UTF-8
    /// and so cannot be named in a published path: unknown.
    Unknown,
}

fn classify(entry: std::io::Result<fs::DirEntry>) -> Entry {
    let Ok(entry) = entry else {
        return Entry::Unknown;
    };
    match entry.file_type() {
        Ok(t) if t.is_dir() => {}
        Ok(_) => return Entry::Other,
        Err(e) if e.kind() == ErrorKind::NotFound => return Entry::Other,
        Err(_) => return Entry::Unknown,
    }
    match entry.file_name().into_string() {
        Ok(name) => Entry::Cgroup(name, entry.path()),
        Err(_) => Entry::Unknown,
    }
}

/// A cgroup the walk read.
struct Node {
    /// The cgroup's directory, for the reads that follow.
    dir: PathBuf,
    /// The cgroup's path relative to the cgroup root, `/`-separated, as
    /// published. It fits [`MAX_PUBLISHED_NAME_BYTES`].
    path: String,
    depth: usize,
    /// Its `memory.swap.current`, descendants included.
    swap: u64,
    /// The largest `memory.swap.current` among the children the walk read.
    max_child: Option<u64>,
}

impl Node {
    /// A read child holds at least [`DOMINANT_CHILD_PCT`] % of this cgroup's
    /// swap, so the child carries the attribution instead.
    fn has_dominant_child(&self) -> bool {
        self.max_child
            .is_some_and(|c| u128::from(c) * 100 >= u128::from(self.swap) * DOMINANT_CHILD_PCT)
    }
}

/// The breadth-first walk [`swap_attribution_from`] runs.
struct Walk {
    /// Every cgroup read, shallower before deeper.
    nodes: Vec<Node>,
    /// Cgroups the walk may still read.
    budget: usize,
    /// Cgroups found and not read, and listings that failed (`cgroups_unread`).
    unread: u64,
    /// Of `unread`, the cgroups left unread because the budget was spent.
    cut: u64,
    /// Every depth-1 cgroup was listed and read.
    depth1_whole: bool,
}

impl Walk {
    /// Read every cgroup to `maxdepth` under `root`, breadth first, within a
    /// budget of `max_nodes` reads.
    fn run(root: &Path, maxdepth: usize, max_nodes: usize) -> Self {
        let mut walk = Self {
            nodes: Vec::new(),
            budget: max_nodes,
            unread: 0,
            cut: 0,
            depth1_whole: true,
        };
        walk.expand(root, None, 1);
        let mut next = 0;
        while next < walk.nodes.len() {
            let depth = walk.nodes[next].depth;
            if depth < maxdepth {
                let dir = walk.nodes[next].dir.clone();
                walk.expand(&dir, Some(next), depth + 1);
            }
            next += 1;
        }
        walk
    }

    /// List `dir`'s child cgroups and visit each, as depth-`depth` children of
    /// node `parent` (`None`: the cgroup root).
    fn expand(&mut self, dir: &Path, parent: Option<usize>, depth: usize) {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            // Removed since it was read: nothing under it is left unread.
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(_) => {
                self.mark_unread(depth);
                return;
            }
        };
        for entry in entries {
            match classify(entry) {
                Entry::Cgroup(name, child) => self.visit(&name, child, parent, depth),
                Entry::Other => {}
                Entry::Unknown => self.mark_unread(depth),
            }
        }
    }

    /// Read one listed child, or count it unread: past the budget, past the
    /// published-path cap, or with no reading.
    fn visit(&mut self, name: &str, dir: PathBuf, parent: Option<usize>, depth: usize) {
        if self.budget == 0 {
            self.cut += 1;
            self.mark_unread(depth);
            return;
        }
        let path = match parent {
            Some(p) => format!("{}/{name}", self.nodes[p].path),
            None => name.to_owned(),
        };
        if published_len(&path) > MAX_PUBLISHED_NAME_BYTES {
            self.mark_unread(depth);
            return;
        }
        self.budget -= 1;
        match read_swap_current(&dir) {
            SwapRead::Bytes(swap) => self.record(parent, dir, path, depth, swap),
            SwapRead::Gone | SwapRead::NotMemcg => {}
            SwapRead::Unknown => self.mark_unread(depth),
        }
    }

    fn record(
        &mut self,
        parent: Option<usize>,
        dir: PathBuf,
        path: String,
        depth: usize,
        swap: u64,
    ) {
        if let Some(p) = parent {
            let max = &mut self.nodes[p].max_child;
            *max = Some(max.map_or(swap, |m| m.max(swap)));
        }
        self.nodes.push(Node {
            dir,
            path,
            depth,
            swap,
            max_child: None,
        });
    }

    /// A cgroup at `depth`, or a listing of depth-`depth` cgroups, went unread.
    fn mark_unread(&mut self, depth: usize) {
        self.unread += 1;
        if depth == 1 {
            self.depth1_whole = false;
        }
    }

    /// The depth-1 cgroups' sum, when every one of them was read.
    fn depth1_sum(&self) -> Option<u64> {
        if !self.depth1_whole {
            return None;
        }
        self.nodes
            .iter()
            .filter(|n| n.depth == 1)
            .try_fold(0u64, |sum, n| sum.checked_add(n.swap))
    }

    /// The published rows, under the deepest-row rule.
    fn rows(&self) -> Vec<Value> {
        let mut kept: Vec<&Node> = self
            .nodes
            .iter()
            .filter(|n| n.swap > 0 && !n.has_dominant_child())
            .collect();
        kept.sort_by(|a, b| b.swap.cmp(&a.swap).then_with(|| a.path.cmp(&b.path)));
        kept.truncate(SWAP_ROWS_MAX);
        kept.into_iter().map(row).collect()
    }
}

/// One published row, its `swapcached` read now.
fn row(n: &Node) -> Value {
    let swapcached =
        read(&n.dir.join("memory.stat")).and_then(|t| parse_stat_key(&t, "swapcached"));
    json!({
        "path": n.path,
        "depth": n.depth,
        "swap_bytes": n.swap,
        "swapcached_bytes": swapcached,
    })
}

/// The `swap_attribution` breakdown of the tree under `cgroup_root`, read to
/// `maxdepth` (at least 1) within `max_nodes` reads; the module docs give the
/// shape. `None` when no cgroup yielded a reading.
pub(super) fn swap_attribution_from(
    cgroup_root: &Path,
    maxdepth: usize,
    max_nodes: usize,
) -> Option<Value> {
    let maxdepth = maxdepth.max(1);
    let walk = Walk::run(cgroup_root, maxdepth, max_nodes);
    if walk.cut > 0 {
        debug!(
            read = walk.nodes.len(),
            cut = walk.cut,
            max_nodes,
            "slice telemetry: swap walk spent its cgroup budget; the cut cgroups are in cgroups_unread"
        );
    }
    if walk.nodes.is_empty() {
        return None;
    }
    Some(json!({
        "maxdepth": maxdepth,
        "depth1_sum_bytes": walk.depth1_sum(),
        "cgroups_unread": walk.unread,
        "rows": walk.rows(),
    }))
}

/// Add `swap_attribution` to `slices` when the tree under `cgroup_root` was
/// measured ([`swap_attribution_from`]).
pub(super) fn attach(cgroup_root: &Path, slices: &mut Map<String, Value>) {
    if let Some(a) = swap_attribution_from(cgroup_root, SWAP_WALK_MAXDEPTH, SWAP_WALK_MAX_NODES) {
        slices.insert(SWAP_ATTRIBUTION_KEY.into(), a);
    }
}

/// Fixture trees, shared with `slice_telemetry`'s own `collect_from` tests.
#[cfg(test)]
pub(super) mod fixture {
    use std::fs;
    use std::path::Path;

    use serde_json::Value;

    pub(in crate::fleet::slice_telemetry) const MIB: u64 = 1024 * 1024;

    /// The VM scope's real name carries systemd's `\x2d` escapes. A backslash
    /// separates paths on Windows, where the fixture names it plainly.
    #[cfg(unix)]
    pub(in crate::fleet::slice_telemetry) const VM_SCOPE: &str =
        r"machine-qemu\x2d2\x2dqontinui\x2dwinvm.scope";
    #[cfg(not(unix))]
    pub(in crate::fleet::slice_telemetry) const VM_SCOPE: &str =
        "machine-qemu-2-qontinui-winvm.scope";

    /// The depth-1 sum of [`nawa_swap_tree`].
    pub(in crate::fleet::slice_telemetry) const NAWA_DEPTH1_SUM: u64 =
        (34_611 + 1_331 + 1_331 + 1) * MIB;

    pub(in crate::fleet::slice_telemetry) fn write(dir: &Path, rel: &str, body: &str) {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    pub(in crate::fleet::slice_telemetry) fn swap_file(root: &Path, rel: &str, mib: u64) {
        write(
            root,
            &format!("{rel}/memory.swap.current"),
            &format!("{}\n", mib * MIB),
        );
    }

    pub(in crate::fleet::slice_telemetry) fn stat_file(
        root: &Path,
        rel: &str,
        swapcached_mib: u64,
    ) {
        write(
            root,
            &format!("{rel}/memory.stat"),
            &format!(
                "anon 1\nfile 2\nswapcached {}\nshmem 3\n",
                swapcached_mib * MIB
            ),
        );
    }

    /// A tree shaped like nawa's (the plan's Evidence), with illustrative
    /// numbers in MiB: the Windows VM's scope holds all of `ci-winvm.slice`;
    /// `ci-runners.slice` holds its swap spread over 60 runner units plus
    /// charge no unit holds; the user manager holds nearly all of
    /// `user.slice`. The root has no `memory.swap.current`, as on a real host,
    /// and every cgroup to depth 3 has one.
    pub(in crate::fleet::slice_telemetry) fn nawa_swap_tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "cpuset cpu io memory pids\n");
        let vm = format!("ci.slice/ci-winvm.slice/{VM_SCOPE}");
        swap_file(r, "ci.slice", 34_611);
        swap_file(r, "ci.slice/ci-winvm.slice", 22_118);
        swap_file(r, &vm, 22_118);
        // Deeper than the walk reads: never walked, so never a row.
        swap_file(r, &format!("{vm}/libvirt"), 22_118);
        swap_file(r, "ci.slice/ci-runners.slice", 12_493);
        for n in 0..60 {
            swap_file(
                r,
                &format!("ci.slice/ci-runners.slice/actions.runner.ci-{n}.service"),
                200,
            );
        }
        swap_file(r, "user.slice", 1_331);
        swap_file(r, "user.slice/user-1000.slice", 1_300);
        swap_file(r, "user.slice/user-1000.slice/user@1000.service", 1_250);
        swap_file(
            r,
            "user.slice/user-1000.slice/user@1000.service/app.slice",
            1_250,
        );
        swap_file(r, "system.slice", 1_331);
        swap_file(r, "system.slice/docker-a.scope", 400);
        swap_file(r, "system.slice/ssh.service", 10);
        swap_file(r, "init.scope", 1);
        swap_file(r, "sys-kernel-debug.mount", 0);
        stat_file(r, "ci.slice", 4_000);
        stat_file(r, &vm, 900);
        stat_file(r, "ci.slice/ci-runners.slice", 3_100);
        // A memory.stat with no swapcached line.
        write(r, "system.slice/memory.stat", "anon 1\nfile 2\n");
        // user@1000.service has no memory.stat at all.
        d
    }

    pub(in crate::fleet::slice_telemetry) fn row_paths(attribution: &Value) -> Vec<&str> {
        attribution["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["path"].as_str().unwrap())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::*;
    use super::*;

    /// The rendered breakdown on nawa's shape. The VM scope carries the row in
    /// `ci-winvm.slice`'s place (it holds 100 % of it), and the user manager
    /// in `user.slice`'s; `ci.slice` and `ci-runners.slice` keep theirs, no
    /// child holding 90 % of either; the top-5 cut leaves out `docker-a.scope`
    /// and the 60 runner units. Every cgroup to depth 3 was read.
    #[test]
    fn swap_attribution_on_nawas_tree_names_the_vm_scope_in_its_slices_place() {
        let d = nawa_swap_tree();
        let a = swap_attribution_from(d.path(), SWAP_WALK_MAXDEPTH, SWAP_WALK_MAX_NODES).unwrap();
        let vm = format!("ci.slice/ci-winvm.slice/{VM_SCOPE}");
        assert_eq!(
            a,
            json!({
                "maxdepth": 3,
                "depth1_sum_bytes": NAWA_DEPTH1_SUM,
                "cgroups_unread": 0,
                "rows": [
                    {"path": "ci.slice", "depth": 1,
                     "swap_bytes": 34_611 * MIB, "swapcached_bytes": 4_000 * MIB},
                    {"path": vm, "depth": 3,
                     "swap_bytes": 22_118 * MIB, "swapcached_bytes": 900 * MIB},
                    {"path": "ci.slice/ci-runners.slice", "depth": 2,
                     "swap_bytes": 12_493 * MIB, "swapcached_bytes": 3_100 * MIB},
                    {"path": "system.slice", "depth": 1,
                     "swap_bytes": 1_331 * MIB, "swapcached_bytes": null},
                    {"path": "user.slice/user-1000.slice/user@1000.service", "depth": 3,
                     "swap_bytes": 1_250 * MIB, "swapcached_bytes": null},
                ],
            })
        );
        let paths = row_paths(&a);
        assert!(
            !paths.contains(&"ci.slice/ci-winvm.slice"),
            "the VM scope replaces the slice it fills"
        );
        assert!(
            paths.contains(&"ci.slice/ci-runners.slice"),
            "a slice spread over many units keeps its own row"
        );
        assert!(
            !paths.contains(&"system.slice/docker-a.scope"),
            "the sixth-largest row is cut"
        );
        assert!(
            paths
                .iter()
                .all(|p| !p.ends_with("/libvirt") && !p.ends_with("/app.slice")),
            "nothing deeper than maxdepth is walked"
        );
        assert!(
            a["rows"][3]
                .as_object()
                .unwrap()
                .contains_key("swapcached_bytes"),
            "an absent swapcached is an explicit null, never 0"
        );
    }

    /// The 90 % bar is inclusive: a child holding exactly 90 % of its parent's
    /// swap carries the row; one holding less leaves the parent its own row,
    /// beside the child's.
    #[test]
    fn a_child_carries_its_parents_row_from_ninety_percent() {
        for (child, parent_is_row) in [(89, true), (90, false), (100, false)] {
            let d = tempfile::tempdir().unwrap();
            write(d.path(), "cgroup.controllers", "memory\n");
            swap_file(d.path(), "a.slice", 100);
            swap_file(d.path(), "a.slice/b.service", child);
            let a = swap_attribution_from(d.path(), 3, 64).unwrap();
            assert_eq!(
                row_paths(&a).contains(&"a.slice"),
                parent_is_row,
                "child at {child} %"
            );
            assert!(row_paths(&a).contains(&"a.slice/b.service"));
        }
    }

    /// The four outcomes of one read: a reading, a cgroup removed since its
    /// listing, a cgroup that is not a memory cgroup (neither is unread), and
    /// a cgroup that is there with no reading.
    #[test]
    fn a_read_tells_a_removed_cgroup_from_one_with_no_reading() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        swap_file(r, "a.slice", 3);
        write(r, "b.slice/cgroup.controllers", "cpu memory\n");
        write(r, "udev/cgroup.controllers", "");
        fs::create_dir_all(r.join("no-controllers")).unwrap();
        assert_eq!(
            read_swap_current(&r.join("a.slice")),
            SwapRead::Bytes(3 * MIB)
        );
        assert_eq!(
            read_swap_current(&r.join("udev")),
            SwapRead::NotMemcg,
            "cgroup.controllers lists no memory: not a memory cgroup"
        );
        assert_eq!(
            read_swap_current(&r.join("no-controllers")),
            SwapRead::Unknown,
            "a cgroup.controllers that cannot be read is no answer"
        );
        assert_eq!(
            read_swap_current(&r.join("removed.slice")),
            SwapRead::Gone,
            "no directory: removed since its listing"
        );
        assert_eq!(
            read_swap_current(&r.join("b.slice")),
            SwapRead::Unknown,
            "a memory cgroup with no swap file"
        );
    }

    /// A depth-1 memory cgroup that is there with no `memory.swap.current`,
    /// beside cgroups that read, withholds the depth-1 sum and is counted
    /// unread, never read as 0 or as removed.
    #[test]
    fn a_depth1_cgroup_without_the_file_withholds_the_sum() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "memory\n");
        swap_file(r, "a.slice", 30);
        swap_file(r, "b.slice", 12);
        write(r, "c.slice/cgroup.controllers", "cpu io memory pids\n");
        write(r, "c.slice/memory.current", "4096\n");
        let a = swap_attribution_from(r, 3, 64).unwrap();
        assert_eq!(a["depth1_sum_bytes"], Value::Null);
        assert_eq!(a["cgroups_unread"], json!(1));
        assert_eq!(row_paths(&a), vec!["a.slice", "b.slice"]);
    }

    /// A reading that could not be taken is `null`, never `0`: a depth-1
    /// cgroup whose `memory.swap.current` is unreadable (here a directory) or
    /// does not parse withholds the depth-1 sum, is no row, and is not walked
    /// into; the readable cgroups still publish their rows.
    #[test]
    fn an_unreadable_swap_reading_is_null_never_zero() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "memory\n");
        swap_file(r, "ci.slice", 500);
        fs::create_dir_all(r.join("machine.slice/memory.swap.current")).unwrap();
        swap_file(r, "machine.slice/vm.scope", 9_000);
        let a = swap_attribution_from(r, 3, 64).unwrap();
        assert_eq!(a["depth1_sum_bytes"], Value::Null);
        assert!(a.as_object().unwrap().contains_key("depth1_sum_bytes"));
        assert_eq!(
            a["cgroups_unread"],
            json!(1),
            "the unreadable cgroup; its subtree is not walked"
        );
        assert_eq!(
            row_paths(&a),
            vec!["ci.slice"],
            "the unreadable cgroup and its subtree are no rows"
        );
        assert_eq!(
            a["rows"][0]["swapcached_bytes"],
            Value::Null,
            "no memory.stat"
        );

        fs::remove_dir_all(r.join("machine.slice/memory.swap.current")).unwrap();
        write(r, "machine.slice/memory.swap.current", "lots\n");
        let a = swap_attribution_from(r, 3, 64).unwrap();
        assert_eq!(
            a["depth1_sum_bytes"],
            Value::Null,
            "a reading that does not parse"
        );
    }

    /// `system.slice/systemd-udevd.service` with a child that is not a memory
    /// cgroup, as merytshost's `udev` is (its `cgroup.controllers` and its
    /// parent's `cgroup.subtree_control` are empty), next to a sibling.
    fn udevd_tree(child_controllers: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "memory\n");
        swap_file(r, "system.slice", 100);
        swap_file(r, "system.slice/systemd-udevd.service", 95);
        let udev = "system.slice/systemd-udevd.service/udev";
        write(r, &format!("{udev}/cgroup.controllers"), child_controllers);
        swap_file(r, "system.slice/ssh.service", 5);
        d
    }

    /// A child that is not a memory cgroup has no swap of its own: its charge
    /// is in its parent's reading, so it is no row and not counted, and a walk
    /// that misses nothing reads 0.
    #[test]
    fn a_child_that_is_not_a_memory_cgroup_is_not_counted() {
        let d = udevd_tree("");
        let a = swap_attribution_from(d.path(), 3, 64).unwrap();
        assert_eq!(a["cgroups_unread"], json!(0), "{a}");
        assert_eq!(a["depth1_sum_bytes"], json!(100 * MIB));
        assert_eq!(
            row_paths(&a),
            vec![
                "system.slice/systemd-udevd.service",
                "system.slice/ssh.service"
            ]
        );
    }

    /// A child that IS a memory cgroup with no `memory.swap.current` is
    /// counted unread: its parent's row then stands for it, and the count
    /// says so. The depth-1 sum is untouched.
    #[test]
    fn a_memory_cgroup_with_no_reading_is_counted_and_its_parent_keeps_the_row() {
        let d = udevd_tree("cpu memory pids\n");
        let a = swap_attribution_from(d.path(), 3, 64).unwrap();
        assert_eq!(a["cgroups_unread"], json!(1), "{a}");
        assert_eq!(a["depth1_sum_bytes"], json!(100 * MIB));
        assert_eq!(
            row_paths(&a),
            vec![
                "system.slice/systemd-udevd.service",
                "system.slice/ssh.service"
            ],
            "udevd keeps its row for its unread child"
        );
    }

    /// A directory that could not be listed is counted as one unread cgroup,
    /// and its own row stands for what is below it. A root that could not be
    /// listed yields no breakdown at all. (Skipped where permissions are not
    /// enforced, such as a run as root: `unlistable` says so.)
    #[cfg(unix)]
    #[test]
    fn a_directory_that_could_not_be_listed_is_counted_unread() {
        use super::super::cpu::tests::unlistable;
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "memory\n");
        swap_file(r, "a.slice", 10);
        swap_file(r, "b.slice", 20);
        swap_file(r, "b.slice/c.service", 19);
        let Some(guard) = unlistable(&r.join("b.slice")) else {
            return;
        };
        let a = swap_attribution_from(r, 3, 64).unwrap();
        assert_eq!(a["cgroups_unread"], json!(1), "{a}");
        assert_eq!(a["depth1_sum_bytes"], json!(30 * MIB));
        assert_eq!(
            row_paths(&a),
            vec!["b.slice", "a.slice"],
            "b.slice keeps its row: its child was never read"
        );
        drop(guard);
        let Some(_root_guard) = unlistable(r) else {
            return;
        };
        assert_eq!(swap_attribution_from(r, 3, 64), None);
    }

    /// The host root has no `memory.swap.current`; a cgroup-namespace root
    /// does. Either way the root is no row and not in the depth-1 sum.
    #[test]
    fn the_root_is_never_a_row() {
        for root_reading in [None, Some(7_000)] {
            let d = tempfile::tempdir().unwrap();
            write(d.path(), "cgroup.controllers", "memory\n");
            if let Some(mib) = root_reading {
                write(d.path(), "memory.swap.current", &format!("{}\n", mib * MIB));
            }
            swap_file(d.path(), "a.slice", 30);
            swap_file(d.path(), "b.slice", 12);
            let a = swap_attribution_from(d.path(), 3, 64).unwrap();
            assert_eq!(a["depth1_sum_bytes"], json!(42 * MIB), "{root_reading:?}");
            assert_eq!(a["cgroups_unread"], json!(0));
            assert_eq!(row_paths(&a), vec!["a.slice", "b.slice"]);
        }
    }

    /// A cgroup whose path would not fit `MAX_PUBLISHED_NAME_BYTES` is not
    /// read: it is counted unread, is no row and carries no row in its
    /// parent's place, while its swap stays in its parent's reading. (Unix
    /// only: the fixture's path passes Windows' `MAX_PATH`, and the walk runs
    /// in production on Linux alone.)
    #[cfg(unix)]
    #[test]
    fn a_path_too_long_to_publish_is_unread_and_leaves_its_parent_the_row() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "memory\n");
        let mid = format!("a.slice/{}", "m".repeat(255));
        let long = format!("{mid}/{}", "l".repeat(255));
        swap_file(r, "a.slice", 100);
        swap_file(r, &mid, 100);
        swap_file(r, &long, 100);
        assert!(published_len(&mid) <= MAX_PUBLISHED_NAME_BYTES);
        assert!(published_len(&long) > MAX_PUBLISHED_NAME_BYTES);
        let a = swap_attribution_from(r, 3, 64).unwrap();
        assert_eq!(row_paths(&a), vec![mid.as_str()]);
        assert_eq!(a["depth1_sum_bytes"], json!(100 * MIB));
        assert_eq!(a["cgroups_unread"], json!(1));
    }

    /// A child whose name is not UTF-8 cannot be named in a published path, so
    /// it reads unknown, as `cpu`'s listings do: counted unread, never a lossy
    /// path. At depth 1 it withholds the sum.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_utf8_is_unread_never_a_lossy_path() {
        use std::os::unix::ffi::OsStrExt;
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "memory\n");
        swap_file(r, "a.slice", 10);
        let odd = r.join(std::ffi::OsStr::from_bytes(b"odd-\xff.slice"));
        if let Err(e) = fs::create_dir(&odd) {
            eprintln!("SKIPPED: this filesystem refuses a name that is not UTF-8: {e}");
            return;
        }
        fs::write(odd.join("memory.swap.current"), format!("{}\n", 900 * MIB)).unwrap();
        let a = swap_attribution_from(r, 3, 64).unwrap();
        assert_eq!(a["cgroups_unread"], json!(1));
        assert_eq!(a["depth1_sum_bytes"], Value::Null);
        assert_eq!(row_paths(&a), vec!["a.slice"]);
    }

    /// No `memory.swap.current` anywhere is swap accounting absent: no
    /// breakdown, never zeros. A tree with swap accounting and nothing swapped
    /// is a measured zero.
    #[test]
    fn no_swap_accounting_is_no_breakdown_and_no_swap_is_a_measured_zero() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "memory\n");
        write(r, "ci.slice/memory.current", "9000\n");
        write(r, "ci.slice/ci-runners.slice/memory.current", "900\n");
        assert_eq!(swap_attribution_from(r, 3, 64), None);

        swap_file(r, "ci.slice", 0);
        swap_file(r, "ci.slice/ci-runners.slice", 0);
        assert_eq!(
            swap_attribution_from(r, 3, 64),
            Some(json!({"maxdepth": 3, "depth1_sum_bytes": 0, "cgroups_unread": 0, "rows": []}))
        );
    }

    /// The walk is bounded: breadth first, so a budget that covers depth 1
    /// keeps the depth-1 sum whole, and the deeper cgroups it could not read
    /// are counted; one that cuts depth 1 withholds the sum. `maxdepth` bounds
    /// it the same way, and what lies past `maxdepth` is not counted.
    #[test]
    fn the_swap_walk_is_bounded_breadth_first() {
        let d = nawa_swap_tree();
        // Five depth-1 cgroups: ci, user, system, init, sys-kernel-debug.
        let a = swap_attribution_from(d.path(), 3, 5).unwrap();
        assert_eq!(a["depth1_sum_bytes"], json!(NAWA_DEPTH1_SUM));
        assert_eq!(
            row_paths(&a),
            vec!["ci.slice", "system.slice", "user.slice", "init.scope"],
            "no child read, so no parent is replaced"
        );
        assert_eq!(
            a["cgroups_unread"],
            json!(5),
            "ci's two children, user's one, system's two"
        );
        let a = swap_attribution_from(d.path(), 3, 3).unwrap();
        assert_eq!(a["depth1_sum_bytes"], Value::Null, "depth 1 itself cut");
        assert!(row_paths(&a).len() <= 3);
        assert!(a["cgroups_unread"].as_u64().unwrap() >= 2);

        let a = swap_attribution_from(d.path(), 1, SWAP_WALK_MAX_NODES).unwrap();
        assert_eq!(a["maxdepth"], json!(1));
        assert_eq!(a["depth1_sum_bytes"], json!(NAWA_DEPTH1_SUM));
        assert_eq!(a["cgroups_unread"], json!(0));
        assert!(a["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["depth"] == json!(1)));
    }

    /// Only what was left unread is counted: a budget that is exactly the
    /// tree's size reads every cgroup, and a childless cgroup reached after
    /// the budget is spent leaves nothing unread.
    #[test]
    fn a_budget_that_covers_the_tree_leaves_nothing_unread() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        write(r, "cgroup.controllers", "memory\n");
        swap_file(r, "a.slice", 30);
        swap_file(r, "a.slice/b.service", 20);
        swap_file(r, "c.slice", 12);
        let a = swap_attribution_from(r, 3, 3).unwrap();
        assert_eq!(a["cgroups_unread"], json!(0), "{a}");
        assert_eq!(a["depth1_sum_bytes"], json!(42 * MIB));
        let a = swap_attribution_from(r, 3, 2).unwrap();
        assert_eq!(a["cgroups_unread"], json!(1), "b.service was cut: {a}");
    }
}
