//! Source guard for the boot path's coord-sync spawn block in `main.rs`
//! (plan `2026-11-20-coord-native-sessions-phase-9-reverified-cleanup`
//! Phase 2). `.setup()` cannot be driven from a unit test (it needs a live
//! Tauri app), so this reads source text and fails on either of two edits: any
//! change to the pinned set of `start_*` calls in that block, or any builder of
//! a tenant-policy URL anywhere in `src-tauri/src`. The last one, the
//! transcript-sync licence read in `transcript_autobind.rs`, was removed on
//! main by plan
//! `2026-11-26-the-transcript-adoption-licence-reads-a-tenant-policy-field-coord-retired-so-no-transcript-binds`,
//! so the runner reads `/tenant-policy` nowhere and a revived poll is a new
//! builder (plan
//! `2026-12-02-boot-path-tenant-policy-census-is-stale-against-main`).
//! Comment lines are skipped in both scans, so prose that names a loop or
//! spells the URL cannot trip (or satisfy) it. Known blind spots of the line
//! scan: the needle inside a `/* */` block still counts (a false red), and a
//! URL split across `concat!`/`format!` pieces does not (a false green). Do not
//! re-add an allow-list entry here: a new reader of `/tenant-policy` is exactly
//! what this guard exists to catch.
//!
//! It was a unit test in `src-tauri/src/session/coord_sync.rs`, reading
//! `main.rs` through `include_str!`, and so could only go red after the whole
//! runner test compile. It was the single most frequent lint-as-test first red
//! on runner merge candidates, so it moved here (plan
//! `2026-12-06-runner-candidate-ci-runs-its-long-suites-before-its-cheap-checks-so-a-red-candidate-holds-the-lane-longer`,
//! Phase 2).

use crate::common;

#[test]
fn the_boot_path_registers_no_tenant_policy_flag_poll() {
    let src = common::runner_src_tauri().join("src");
    let main_path = src.join("main.rs");
    let main_src = std::fs::read_to_string(&main_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", main_path.display()));
    let anchor = "let loop_registry = registry.clone();";
    assert_eq!(
        main_src.matches(anchor).count(),
        1,
        "the coord-sync loop spawn block must be unique in main.rs"
    );
    let (_, after) = main_src.split_once(anchor).unwrap();
    let block = after
        .split_once("app.manage(registry);")
        .expect("the spawn block ends before the registry is managed")
        .0;
    let mut started: Vec<&str> = block
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(|line| line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')))
        .filter(|ident| ident.starts_with("start_"))
        .collect();
    started.sort_unstable();
    assert_eq!(
        started,
        [
            "start_drain_task",
            "start_heartbeat_task",
            "start_poll_task",
            "start_poll_task",
            "start_receiver_task",
        ],
        "the boot path's coord-sync spawn block started an unexpected set of loops"
    );

    // Assembled so a scan that ever widens to this file does not match it.
    let needle = format!("{}-policy", "/tenant");
    let mut builders = Vec::new();
    let mut scanned = 0usize;
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for entry in
            std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
                scanned += 1;
                if text
                    .lines()
                    .any(|line| !line.trim_start().starts_with("//") && line.contains(&needle))
                {
                    builders.push(common::repo_rel(&path));
                }
            }
        }
    }
    // Vacuity floor: `src-tauri/src` holds well over 1000 `.rs` files.
    assert!(
        scanned >= 1000,
        "scanned only {scanned} files under {}; the walk lost the tree",
        src.display()
    );
    builders.sort();
    assert_eq!(
        builders,
        Vec::<String>::new(),
        "no runner source may build a tenant-policy URL"
    );
}
