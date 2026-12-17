//! Syntax-tree helpers shared by the reader, the mutation scan and the
//! definition lookup.

use super::entry_points::ENTRY_POINTS;
use proc_macro2::{TokenStream, TokenTree};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{BinOp, Expr, ExprLit, Lit, Meta, Pat, Token};

/// The first entry point a macro's tokens name: a free callee by name, a
/// method callee after a `.` or a `::`.
pub(super) fn mentions_entry(tokens: TokenStream) -> Option<&'static str> {
    let mut after_sep = false;
    let mut colon = false;
    for tree in tokens {
        match tree {
            TokenTree::Group(g) => {
                if let Some(found) = mentions_entry(g.stream()) {
                    return Some(found);
                }
                after_sep = false;
                colon = false;
            }
            TokenTree::Ident(id) => {
                let s = id.to_string();
                if let Some(ep) = ENTRY_POINTS
                    .iter()
                    .find(|e| e.callee == s && (!e.method_call || after_sep))
                {
                    return Some(ep.callee);
                }
                after_sep = false;
                colon = false;
            }
            TokenTree::Punct(p) => {
                let c = p.as_char();
                after_sep = c == '.' || (c == ':' && colon);
                colon = c == ':';
            }
            TokenTree::Literal(_) => {
                after_sep = false;
                colon = false;
            }
        }
    }
    None
}

/// `e` without `&`, parentheses and a no-argument `.clone()`.
pub(super) fn peel(e: &Expr) -> &Expr {
    match e {
        Expr::Reference(r) if r.mutability.is_none() => peel(&r.expr),
        Expr::Paren(p) => peel(&p.expr),
        Expr::Group(g) => peel(&g.expr),
        Expr::MethodCall(m) if m.args.is_empty() && m.method == "clone" => peel(&m.receiver),
        other => other,
    }
}

pub(super) fn peel_parens(e: &Expr) -> &Expr {
    match e {
        Expr::Paren(p) => peel_parens(&p.expr),
        Expr::Group(g) => peel_parens(&g.expr),
        other => other,
    }
}

pub(super) fn is_compound_assign(op: &BinOp) -> bool {
    matches!(
        op,
        BinOp::AddAssign(_)
            | BinOp::SubAssign(_)
            | BinOp::MulAssign(_)
            | BinOp::DivAssign(_)
            | BinOp::RemAssign(_)
            | BinOp::BitXorAssign(_)
            | BinOp::BitAndAssign(_)
            | BinOp::BitOrAssign(_)
            | BinOp::ShlAssign(_)
            | BinOp::ShrAssign(_)
    )
}

/// A string literal, or a `format!` with a literal template, that starts with
/// `?` or `&`.
pub(super) fn appends_query(e: &Expr) -> bool {
    let starts_query = |s: &str| s.starts_with('?') || s.starts_with('&');
    match peel(e) {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => starts_query(&s.value()),
        Expr::Macro(m) if macro_name(&m.mac) == "format" => m
            .mac
            .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
            .ok()
            .and_then(|args| match args.first() {
                Some(Expr::Lit(ExprLit {
                    lit: Lit::Str(s), ..
                })) => Some(starts_query(&s.value())),
                _ => None,
            })
            .unwrap_or(false),
        _ => false,
    }
}

/// Every name `pat` binds.
pub(super) fn pattern_idents(pat: &Pat) -> Vec<String> {
    struct Idents(Vec<String>);
    impl<'ast> Visit<'ast> for Idents {
        fn visit_pat_ident(&mut self, p: &'ast syn::PatIdent) {
            self.0.push(p.ident.to_string());
            visit::visit_pat_ident(self, p);
        }
    }
    let mut idents = Idents(Vec::new());
    idents.visit_pat(pat);
    idents.0
}

pub(super) fn binds(pat: &Pat, name: &str) -> bool {
    pattern_idents(pat).iter().any(|n| n == name)
}

/// `(name, mutable)` for `x`, `mut x` and `x: T` patterns.
pub(super) fn simple_binding(pat: &Pat) -> Option<(String, bool)> {
    match pat {
        Pat::Ident(p) if p.by_ref.is_none() && p.subpat.is_none() => {
            Some((p.ident.to_string(), p.mutability.is_some()))
        }
        Pat::Type(t) => simple_binding(&t.pat),
        _ => None,
    }
}

/// The patterns an `if` / `while` condition's `let`s bind (let chains included).
pub(super) fn let_patterns(cond: &Expr) -> Vec<&Pat> {
    match cond {
        Expr::Let(l) => vec![&*l.pat],
        Expr::Binary(b) if matches!(b.op, BinOp::And(_)) => {
            let mut pats = let_patterns(&b.left);
            pats.extend(let_patterns(&b.right));
            pats
        }
        Expr::Paren(p) => let_patterns(&p.expr),
        _ => Vec::new(),
    }
}

pub(super) fn macro_name(mac: &syn::Macro) -> String {
    mac.path
        .segments
        .last()
        .map(|s| s.ident.to_string())
        .unwrap_or_default()
}

/// The source text of a (small) node.
pub(super) fn source_of(node: &impl Spanned) -> String {
    node.span().source_text().unwrap_or_default()
}

pub(super) fn is_test_item(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        let path = a.path();
        if path.is_ident("cfg") {
            return a.parse_args::<Meta>().is_ok_and(|m| requires_test(&m));
        }
        path.segments.last().is_some_and(|s| s.ident == "test")
    })
}

/// A `cfg` predicate that holds only under `test`.
pub(super) fn requires_test(m: &Meta) -> bool {
    let children = |l: &syn::MetaList| {
        l.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .map(|ms| ms.into_iter().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    match m {
        Meta::Path(p) => p.is_ident("test"),
        Meta::List(l) if l.path.is_ident("all") => children(l).iter().any(requires_test),
        Meta::List(l) if l.path.is_ident("any") => {
            let c = children(l);
            !c.is_empty() && c.iter().all(requires_test)
        }
        _ => false,
    }
}

pub(super) fn item_attrs(i: &syn::Item) -> &[syn::Attribute] {
    match i {
        syn::Item::Fn(x) => &x.attrs,
        syn::Item::Mod(x) => &x.attrs,
        syn::Item::Impl(x) => &x.attrs,
        syn::Item::Trait(x) => &x.attrs,
        syn::Item::Const(x) => &x.attrs,
        syn::Item::Static(x) => &x.attrs,
        syn::Item::Macro(x) => &x.attrs,
        _ => &[],
    }
}

// ---------------------------------------------------------------------------
// Definitions
// ---------------------------------------------------------------------------

/// A production fn as defined.
#[derive(Debug, Clone)]
pub(super) struct FnDef {
    pub(super) name: String,
    /// Takes `self`.
    pub(super) method: bool,
    /// Each parameter's name (`<pattern>` for a destructuring one), the
    /// receiver excluded.
    pub(super) params: Vec<String>,
    /// Its source with whitespace removed.
    pub(super) compact: String,
}

/// Every production fn in `src`: free fns, impl and trait fns.
pub(super) fn fn_defs(src: &str) -> syn::Result<Vec<FnDef>> {
    struct Defs(Vec<FnDef>);
    impl Defs {
        fn add(&mut self, sig: &syn::Signature, node: &impl Spanned) {
            let params = sig
                .inputs
                .iter()
                .filter_map(|a| match a {
                    syn::FnArg::Typed(t) => {
                        Some(simple_binding(&t.pat).map_or("<pattern>".to_string(), |(n, _)| n))
                    }
                    syn::FnArg::Receiver(_) => None,
                })
                .collect();
            self.0.push(FnDef {
                name: sig.ident.to_string(),
                method: sig.receiver().is_some(),
                params,
                compact: super::compact(&source_of(node)),
            });
        }
    }
    impl<'ast> Visit<'ast> for Defs {
        fn visit_item(&mut self, i: &'ast syn::Item) {
            if !is_test_item(item_attrs(i)) {
                visit::visit_item(self, i);
            }
        }
        fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
            self.add(&f.sig, f);
        }
        fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
            if !is_test_item(&f.attrs) {
                self.add(&f.sig, f);
            }
        }
        fn visit_trait_item_fn(&mut self, f: &'ast syn::TraitItemFn) {
            if !is_test_item(&f.attrs) {
                self.add(&f.sig, f);
            }
        }
    }
    let ast = syn::parse_file(src)?;
    let mut defs = Defs(Vec::new());
    if !is_test_item(&ast.attrs) {
        defs.visit_file(&ast);
    }
    Ok(defs.0)
}

// ---------------------------------------------------------------------------
// Files only a test build compiles
// ---------------------------------------------------------------------------

/// A module only a test build compiles, declared out of line.
enum TestRoot {
    /// `mod x;` resolved by name: `<path>.rs`, `<path>/mod.rs` and every file
    /// under `<path>/`.
    Module(String),
    /// `#[path = "…"] mod x;`: that file.
    File(String),
}

impl TestRoot {
    fn covers(&self, file: &str) -> bool {
        match self {
            TestRoot::Module(m) => {
                file.strip_suffix(".rs") == Some(m.as_str())
                    || file
                        .strip_prefix(m.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
            TestRoot::File(f) => file == f,
        }
    }
}

/// Every file in `files` (paths relative to `src/`, `/`-separated) that only a
/// test build compiles: a module declared out of line under `#[cfg(test)]`
/// (`#[cfg(test)] mod tests;`, or any `mod x;` inside a test-only module or
/// file), and every file under it. Only files that declare an out-of-line
/// module are parsed.
pub(super) fn test_only_files(files: &BTreeMap<String, String>) -> BTreeSet<String> {
    let declares =
        Regex::new(r"\bmod\s+[A-Za-z_][A-Za-z0-9_]*\s*;").expect("the mod regex compiles");
    let mut roots = Vec::new();
    for (rel, src) in files {
        if !src.contains("test") || !declares.is_match(src) {
            continue;
        }
        let ast = syn::parse_file(src).unwrap_or_else(|e| {
            panic!("src/{rel} does not parse with syn, so its test modules are unknown: {e}")
        });
        let file_dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
        test_modules(
            &ast.items,
            &child_dir(rel),
            file_dir,
            is_test_item(&ast.attrs),
            &mut roots,
        );
    }
    files
        .keys()
        .filter(|f| roots.iter().any(|r| r.covers(f)))
        .cloned()
        .collect()
}

/// Where `rel`'s `mod x;` declarations are looked for: beside it for a
/// `mod.rs` or a crate root, else in the directory named after it.
fn child_dir(rel: &str) -> String {
    let (dir, file) = rel.rsplit_once('/').unwrap_or(("", rel));
    let owner = file == "mod.rs"
        || dir == "bin"
        || (dir.is_empty() && (file == "main.rs" || file == "lib.rs"));
    if owner {
        dir.to_string()
    } else {
        join(dir, file.strip_suffix(".rs").unwrap_or(file))
    }
}

fn test_modules(
    items: &[syn::Item],
    base: &str,
    file_dir: &str,
    in_test: bool,
    out: &mut Vec<TestRoot>,
) {
    for item in items {
        let syn::Item::Mod(m) = item else {
            continue;
        };
        let test = in_test || is_test_item(&m.attrs);
        let name = m.ident.to_string();
        match &m.content {
            Some((_, inner)) => test_modules(inner, &join(base, &name), file_dir, test, out),
            None if test => out.push(match path_attr(&m.attrs) {
                Some(p) => TestRoot::File(join(file_dir, &p)),
                None => TestRoot::Module(join(base, &name)),
            }),
            None => {}
        }
    }
}

/// The value of a `#[path = "…"]` attribute.
fn path_attr(attrs: &[syn::Attribute]) -> Option<String> {
    attrs.iter().find_map(|a| match &a.meta {
        Meta::NameValue(nv) if nv.path.is_ident("path") => match &nv.value {
            Expr::Lit(ExprLit {
                lit: Lit::Str(s), ..
            }) => Some(s.value()),
            _ => None,
        },
        _ => None,
    })
}

/// `dir` and `rel` joined with `/`, `.` and `..` resolved.
fn join(dir: &str, rel: &str) -> String {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for p in rel.split('/') {
        match p {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}
