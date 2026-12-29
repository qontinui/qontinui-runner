//! The spawn-site scan against module declarations that move a file.
//!
//! The fixtures below contain `path` attributes. The bundle premise check in
//! `.pre-commit-hooks/lib/gen-events-attribution.sh` refuses such text in a file
//! that also names a shell or Python script or the bundled skills tree, so keep
//! both out of here.

use super::{scan_sites, Sources};
use std::collections::BTreeMap;

/// A file is scanned, never skipped, when production code may declare it in a
/// way the scan does not resolve, or when no test attribute reaches it.
#[test]
fn a_file_production_code_may_declare_is_never_skipped_as_a_test_module() {
    let spawn = "fn go() {\n    ClaudeSession::spawn(x);\n}\n";
    let test_decl = "#[cfg(test)]\nmod t;\n";
    for (why, door, main) in [
        (
            "an attribute on its item's line",
            "#[cfg(test)] use x::Y;\nmod t;\n",
            "",
        ),
        ("a compound cfg", "#[cfg(any(test, unix))]\nmod t;\n", ""),
        (
            "a test module moved by #[path]",
            "#[cfg(test)]\n#[path = \"u.rs\"]\nmod t;\n",
            "",
        ),
        (
            "a production #[path]",
            test_decl,
            "#[path = \"./door/t.rs\"]\nmod other;\n",
        ),
        (
            "a production path on a line of its own",
            test_decl,
            "#[cfg_attr(\n    unix,\n    path = \"door/t.rs\"\n)]\nmod other;\n",
        ),
        (
            "a production inline module",
            test_decl,
            "mod door {\n    pub mod t;\n}\n",
        ),
        (
            "a restricted visibility",
            "#[cfg(test)]\nmod t;\n#[cfg(unix)]\npub(in crate::a) mod t;\n",
            "",
        ),
    ] {
        let sources: Sources = [("door.rs", door), ("main.rs", main), ("door/t.rs", spawn)]
            .into_iter()
            .map(|(file, src)| (file.to_string(), src.to_string()))
            .collect();
        let found = scan_sites(&sources, &BTreeMap::new());
        assert!(
            found.contains(&("door/t.rs".to_string(), "go".to_string())),
            "{why}: the spawn site was skipped"
        );
    }
}
