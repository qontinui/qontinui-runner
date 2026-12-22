//! Which files under `src/` only a test build compiles, read off the module
//! tree.
//!
//! The walk starts at the crate roots (`main.rs`, `lib.rs`, `bin/*.rs`,
//! `bin/*/main.rs`) and follows every out-of-line `mod x;`. A file is
//! TEST-ONLY when a test-scoped edge reaches it (a `mod x;` under a
//! `#[cfg(test)]` that holds only under `test`, or any `mod x;` inside a
//! test-only module or file) and no non-test edge does. Every other file is
//! read, a file the walk never reaches included.
//!
//! `#[path]` is resolved as rustc resolves it, by the rules
//! `env_test_lock_hierarchy_guard` already ports (its doc, "Module-tree
//! scoping"): at the top level of a file it is relative to that file's own
//! directory, even for a non-mod-rs file; inside an inline `mod a { … }` it
//! is relative to that inline module's directory (`<file-stem>/a/` for a
//! non-mod-rs file); on an inline module it moves where that module's own
//! children are; and a file named by a `path` is mod-rs for its children.
//! That guard is not shared, because it errs the other way: it reaches MORE
//! files as test scope, counts `any(test, …)` as test and follows every
//! `cfg_attr` path. Here the safe direction is reading a file, so an edge
//! whose location is not certain (a `cfg_attr(…, path = …)` on it or on an
//! enclosing inline module) marks nothing test-only, while as a production
//! edge it reaches every place it could name. Not followed, so read: a
//! `mod x;` in a fn body, and one a macro expands to.
//!
//! Two other resolvers of `#[path]` live in this crate and are deliberately
//! not this one: `env_test_lock_hierarchy_guard` errs toward reaching files
//! as TEST scope (see above), and `crate_roots_ratchet` reads lines as text
//! and keeps EVERY candidate location, because it fails when any of them is
//! a file the lib owns.

use super::syntax::is_test_item;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use syn::{Expr, ExprLit, Lit, Meta};

/// One out-of-line `mod x;`.
struct Decl {
    /// Its file, `src/`-relative: the first of these that exists.
    cands: Vec<String>,
    /// Declared in test scope.
    test: bool,
    /// Its location is certain: no `cfg_attr` path decides it.
    certain: bool,
    /// Named by a `path`, which makes the file mod-rs for its children.
    via_path: bool,
}

/// Every file in `files` (`src/`-relative, `/`-separated) that only a test
/// build compiles; see the module doc.
pub(super) fn test_only_files(files: &BTreeMap<String, String>) -> BTreeSet<String> {
    let declares =
        Regex::new(r"\bmod\s+(?:r#)?[A-Za-z_][A-Za-z0-9_]*\s*;").expect("the mod regex compiles");
    let mut reached: [BTreeSet<String>; 2] = Default::default();
    // (file, in test scope, mod-rs): a file reached both by a `path` and by
    // its default name is walked both ways, its children differing.
    let mut seen: BTreeSet<(String, bool, bool)> = BTreeSet::new();
    let mut work: Vec<(String, bool, bool)> = files
        .keys()
        .filter(|f| is_crate_root(f))
        .map(|f| (f.clone(), false, true))
        .collect();
    while let Some((file, test, mod_rs)) = work.pop() {
        if !seen.insert((file.clone(), test, mod_rs)) {
            continue;
        }
        reached[usize::from(test)].insert(file.clone());
        let Some(src) = files.get(&file).filter(|s| declares.is_match(s)) else {
            continue;
        };
        for d in decls(&file, src, mod_rs) {
            let child_test = test || d.test;
            if child_test && !d.certain {
                continue;
            }
            for c in d.cands.iter().filter(|c| files.contains_key(*c)).take(1) {
                work.push((c.clone(), child_test, d.via_path));
            }
        }
    }
    let [production, test] = reached;
    test.difference(&production).cloned().collect()
}

/// Whether `f` (`src/`-relative) is where a crate root may be: `main.rs`,
/// `lib.rs`, `bin/<name>.rs` or `bin/<name>/main.rs`. Held to the manifest
/// by `module_tree_tests::every_cargo_target_is_a_crate_root`.
pub(super) fn is_crate_root(f: &str) -> bool {
    matches!(f, "main.rs" | "lib.rs")
        || f.strip_prefix("bin/").is_some_and(|rest| {
            !rest.contains('/')
                || rest
                    .strip_suffix("/main.rs")
                    .is_some_and(|d| !d.contains('/'))
        })
}

/// The out-of-line module declarations of `file`. A file that does not parse
/// declares none here, so what it would declare is read.
fn decls(file: &str, src: &str, mod_rs: bool) -> Vec<Decl> {
    let Ok(ast) = syn::parse_file(src) else {
        return Vec::new();
    };
    let (file_dir, name) = file.rsplit_once('/').unwrap_or(("", file));
    let base = if mod_rs || name == "mod.rs" {
        file_dir.to_string()
    } else {
        join(file_dir, name.strip_suffix(".rs").unwrap_or(name)).unwrap_or_default()
    };
    let mut out = Vec::new();
    let scope = Scope {
        file_dir,
        dir: base,
        top: true,
        test: is_test_item(&ast.attrs),
        certain: true,
    };
    walk(&ast.items, &scope, &mut out);
    out
}

/// Where `mod x;` resolves at one inline-module depth.
struct Scope<'a> {
    file_dir: &'a str,
    /// Where a `mod x;` here finds `x.rs` / `x/mod.rs`.
    dir: String,
    /// At the top level of the file, where a `path` is relative to the
    /// file's own directory rather than to `dir`.
    top: bool,
    test: bool,
    certain: bool,
}

fn walk(items: &[syn::Item], scope: &Scope, out: &mut Vec<Decl>) {
    for item in items {
        let syn::Item::Mod(m) = item else {
            continue;
        };
        let test = scope.test || is_test_item(&m.attrs);
        let name = m.ident.to_string();
        let path_base = if scope.top {
            scope.file_dir
        } else {
            scope.dir.as_str()
        };
        let (plain, conditional) = path_attrs(&m.attrs);
        let certain = scope.certain && conditional.is_empty();
        // An unconditional `path` is the one location; else the default name.
        // Every conditional `path` is another place it may be.
        let mut places: Vec<(String, bool)> = match &plain {
            Some(p) => join(path_base, p).into_iter().map(|f| (f, true)).collect(),
            None => vec![(join(&scope.dir, &name).unwrap_or_default(), false)],
        };
        places.extend(
            conditional
                .iter()
                .filter_map(|p| join(path_base, p))
                .map(|f| (f, true)),
        );
        match &m.content {
            None => {
                for (place, via_path) in places {
                    let cands = if via_path {
                        vec![place]
                    } else {
                        vec![format!("{place}.rs"), format!("{place}/mod.rs")]
                    };
                    out.push(Decl {
                        cands,
                        test,
                        certain,
                        via_path,
                    });
                }
            }
            // `#[path = "d"] mod a { mod b; }` puts `b` at `<base>/d/b.rs`.
            Some((_, inner)) => {
                for (dir, _) in places {
                    let nested = Scope {
                        file_dir: scope.file_dir,
                        dir,
                        top: false,
                        test,
                        certain,
                    };
                    walk(inner, &nested, out);
                }
            }
        }
    }
}

/// A module's unconditional `#[path = "…"]`, and every `path` inside a
/// `#[cfg_attr(…, path = "…")]` (nested `cfg_attr` included).
fn path_attrs(attrs: &[syn::Attribute]) -> (Option<String>, Vec<String>) {
    fn path_value(meta: &Meta) -> Option<String> {
        match meta {
            Meta::NameValue(nv) if nv.path.is_ident("path") => match &nv.value {
                Expr::Lit(ExprLit {
                    lit: Lit::Str(s), ..
                }) => Some(s.value()),
                _ => None,
            },
            _ => None,
        }
    }
    fn cfg_attr_paths(meta: &Meta, out: &mut Vec<String>) {
        let Meta::List(list) = meta else {
            return;
        };
        if !list.path.is_ident("cfg_attr") {
            return;
        }
        let Ok(nested) = list
            .parse_args_with(syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated)
        else {
            // Unparseable: some path may be in it, so the location is not
            // certain.
            out.push(String::new());
            return;
        };
        for m in nested.iter().skip(1) {
            match path_value(m) {
                Some(p) => out.push(p),
                None => cfg_attr_paths(m, out),
            }
        }
    }
    let plain = attrs.iter().find_map(|a| path_value(&a.meta));
    let mut conditional = Vec::new();
    for a in attrs {
        cfg_attr_paths(&a.meta, &mut conditional);
    }
    (plain, conditional)
}

/// `dir` and `rel` joined with `/`, `.` and `..` folded; `None` when a `..`
/// climbs out of `src/`.
fn join(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for p in rel.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}
