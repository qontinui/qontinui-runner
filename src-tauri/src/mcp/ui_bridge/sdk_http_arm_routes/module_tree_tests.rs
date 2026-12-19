//! The module-tree walk ([`super::module_tree`]) on fixtures, and its crate
//! roots held to the manifest.

use super::module_tree::{is_crate_root, test_only_files};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Files declared out of line under `#[cfg(test)]`, and everything under them,
/// are not production; the files beside them are.
#[test]
fn out_of_line_test_modules_are_not_production() {
    let files: BTreeMap<String, String> = [
        (
            "main.rs",
            "mod a;\n#[cfg(test)]\nmod b;\n#[cfg(test)]\n#[path = \"c_tests.rs\"]\nmod c;\n\
             mod d { #[cfg(test)] mod e; }\n#[cfg(test)]\nmod f { mod g; }\nmod x;\n",
        ),
        ("a.rs", "#[cfg(test)]\nmod tests;\nmod real;\n"),
        ("a/tests.rs", "fn t() {}"),
        ("a/real.rs", "fn r() {}"),
        ("b.rs", "mod deep;"),
        ("b/deep.rs", "fn d() {}"),
        ("c_tests.rs", "fn c() {}"),
        ("d/e.rs", "fn e() {}"),
        ("f/g.rs", "fn g() {}"),
        ("x/mod.rs", "#[cfg(all(test, unix))]\nmod t;\nmod u;\n"),
        ("x/t.rs", "fn t() {}"),
        ("x/u.rs", "fn u() {}"),
        // Every `bin/*.rs` is its own crate root (cargo's autobins), so a
        // test module of a bin lives below a `bin/<name>/main.rs`.
        ("bin/tool/main.rs", "#[cfg(test)]\nmod tool_tests;\n"),
        ("bin/tool/tool_tests.rs", "fn t() {}"),
        ("bin/other.rs", "fn main() {}"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let want: BTreeSet<String> = [
        "a/tests.rs",
        "b.rs",
        "b/deep.rs",
        "c_tests.rs",
        "d/e.rs",
        "f/g.rs",
        "x/t.rs",
        "bin/tool/tool_tests.rs",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(test_only_files(&files), want);
}

/// `#[path]` is resolved as rustc resolves it, a production file stays
/// production whatever directory it sits in, and a module edge whose
/// location is not certain (`cfg_attr(…, path = …)`) marks nothing.
#[test]
fn path_attributes_resolve_as_rustc_does() {
    let files: BTreeMap<String, String> = [
        (
            "main.rs",
            "mod a;\nmod t;\n\
             #[cfg(test)]\n#[path = \"d\"]\nmod inl { mod b; }\n\
             #[path = \"inl/b.rs\"]\nmod prod_b;\n\
             #[cfg(test)]\n#[cfg_attr(unix, path = \"u_unix.rs\")]\nmod u;\n\
             #[cfg(test)]\n#[path = \"pdir/p_tests.rs\"]\nmod p;\n\
             #[cfg(test)]\n#[path = \"t.rs\"]\nmod t_again;\n\
             #[path = \"m.rs\"]\nmod m_pathed;\nmod m;\n\
             #[cfg(test)]\n#[path = \"n.rs\"]\nmod n_test;\n",
        ),
        // Inside an inline module of a non-mod-rs file: `a/inner/t.rs`. At
        // the top level of that same file, relative to the file's own
        // directory, not `a/`: `top.rs`, and the inline `inl2`'s `c` at
        // `e/c.rs`.
        (
            "a.rs",
            "mod inner {\n    #[cfg(test)]\n    #[path = \"t.rs\"]\n    mod t;\n}\n\
             #[cfg(test)]\n#[path = \"top.rs\"]\nmod top_t;\n\
             #[cfg(test)]\n#[path = \"e\"]\nmod inl2 { mod c; }\n",
        ),
        ("a/inner/t.rs", "fn t() {}"),
        ("top.rs", "fn t() {}"),
        ("a/top.rs", "fn decoy() {}"),
        ("e/c.rs", "fn c() {}"),
        ("a/e/c.rs", "fn decoy() {}"),
        // Reached by a test edge too (`t_again`), and production all the same.
        ("t.rs", "fn production() {}"),
        // `#[path = "d"]` on the inline `inl` puts its `b` at `d/b.rs`.
        ("d/b.rs", "fn b() {}"),
        ("inl/b.rs", "fn production() {}"),
        ("u.rs", "fn u() {}"),
        ("u_unix.rs", "fn u() {}"),
        // A pathed file is mod-rs: its `mod q;` is `pdir/q.rs`.
        ("pdir/p_tests.rs", "mod q;"),
        ("pdir/q.rs", "fn q() {}"),
        ("pdir/p_tests/q.rs", "fn not_reached() {}"),
        // `m.rs` is two modules: as `m` its `mod n;` is `m/n.rs` (absent),
        // as the pathed `m_pathed` it is `n.rs`, which is production then.
        ("m.rs", "mod n;"),
        ("n.rs", "fn production() {}"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let want: BTreeSet<String> = [
        "a/inner/t.rs",
        "d/b.rs",
        "e/c.rs",
        "pdir/p_tests.rs",
        "pdir/q.rs",
        "top.rs",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(test_only_files(&files), want);
}

/// Every cargo target whose root is under `src/` (the lib, every `[[bin]]`,
/// every autobin) is where [`is_crate_root`] looks, so the walk starts from
/// each of them. A target moved out of that pattern fails here, rather than
/// leaving its module tree unwalked.
#[test]
fn every_cargo_target_is_a_crate_root() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let text = std::fs::read_to_string(manifest_dir.join("Cargo.toml"))
        .unwrap_or_else(|e| panic!("reading Cargo.toml: {e}"));
    let manifest: toml::Table = text
        .parse()
        .unwrap_or_else(|e| panic!("parsing Cargo.toml: {e}"));
    let path_of = |t: &toml::Value| {
        t.get("path")
            .and_then(toml::Value::as_str)
            .map(str::to_string)
    };
    // `[lib] path`, else cargo's default.
    let mut targets = vec![manifest
        .get("lib")
        .and_then(path_of)
        .unwrap_or_else(|| "src/lib.rs".to_string())];
    // A `[[bin]]` with no `path` is found by cargo at a default location,
    // which is one of the autobins below.
    targets.extend(
        manifest
            .get("bin")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(path_of),
    );
    let autobins = manifest
        .get("package")
        .and_then(|p| p.get("autobins"))
        .and_then(toml::Value::as_bool)
        != Some(false);
    if autobins {
        let src = manifest_dir.join("src");
        if src.join("main.rs").is_file() {
            targets.push("src/main.rs".to_string());
        }
        let bin_dir = src.join("bin");
        for entry in std::fs::read_dir(&bin_dir)
            .unwrap_or_else(|e| panic!("reading {}: {e}", bin_dir.display()))
        {
            let path = entry
                .unwrap_or_else(|e| panic!("listing src/bin: {e}"))
                .path();
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if path.is_file() && name.ends_with(".rs") {
                targets.push(format!("src/bin/{name}"));
            } else if path.join("main.rs").is_file() {
                targets.push(format!("src/bin/{name}/main.rs"));
            }
        }
    }
    let mut seen = BTreeSet::new();
    for target in &targets {
        let rel = target.trim_start_matches("./");
        assert!(
            manifest_dir.join(rel).is_file(),
            "cargo target `{target}` names no file"
        );
        let in_src = rel.strip_prefix("src/").unwrap_or_else(|| {
            panic!("cargo target `{target}` is outside src/, where the module walk starts")
        });
        assert!(
            is_crate_root(in_src),
            "cargo target `{target}` is a crate root the module walk does not start from; \
             widen `module_tree::is_crate_root`"
        );
        seen.insert(in_src.to_string());
    }
    // Not vacuous: both roots of this crate, and its bins, were checked.
    for root in ["lib.rs", "main.rs"] {
        assert!(seen.contains(root), "{root} was not among {seen:?}");
    }
    assert!(
        seen.iter().filter(|t| t.starts_with("bin/")).count() >= 10,
        "fewer bins than this manifest declares: {seen:?}"
    );
}
