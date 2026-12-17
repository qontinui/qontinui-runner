//! The changes a `let mut` local can undergo after its `let`, found in the
//! statements that follow it.

use super::syntax::{
    binds, is_compound_assign, let_patterns, macro_name, pattern_idents, peel_parens,
};
use super::templates::{append_kind, Append};
use proc_macro2::{Spacing, TokenStream, TokenTree};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{BinOp, Expr, Stmt, Token};

/// Methods that read a `String` (or the `str` it derefs to) and leave it as
/// it was. An ALLOWLIST, so it fails closed: any other method called on the
/// binding is taken to change it (`write_str`, `clone_from`, `as_mut_str`, …),
/// and a reading method missing here costs a loud "unreadable", never a
/// silent misread. `push_str` of a `?…` / `&…` query is allowed separately
/// (an `&…` only where the local already holds a `?`; see
/// [`MutationScan::continues`]).
const NON_MUTATING: &[&str] = &[
    "as_bytes",
    "as_ref",
    "as_str",
    "bytes",
    "char_indices",
    "chars",
    "clone",
    "contains",
    "ends_with",
    "eq",
    "find",
    "get",
    "into",
    "is_empty",
    "len",
    "lines",
    "ne",
    "parse",
    "replace",
    "rfind",
    "rsplit",
    "rsplit_once",
    "split",
    "split_once",
    "splitn",
    "starts_with",
    "strip_prefix",
    "strip_suffix",
    "to_lowercase",
    "to_owned",
    "to_string",
    "to_uppercase",
    "trim",
    "trim_end",
    "trim_start",
];

/// One `name = rhs` after the `let`.
pub(super) struct Assignment<'ast> {
    pub(super) rhs: &'ast Expr,
    /// Every name bound between the `let` and this assignment, on the way to
    /// it: a `let` (or a block item) after the `let`, an `if let` / `while let`
    /// / `match`-arm / closure / `for` pattern. The right-hand side sees these,
    /// not what the same names meant at the `let`.
    pub(super) shadowed: Vec<String>,
}

pub(super) struct MutationScan<'n, 'ast> {
    pub(super) name: &'n str,
    pub(super) assigned: Vec<Assignment<'ast>>,
    pub(super) problems: Vec<String>,
    /// Each `push_str` / `+=` of an `&…` value: it continues a query, so it
    /// leaves the path alone only if the local holds a `?` already, which
    /// the caller decides from the initializer.
    pub(super) continues: Vec<String>,
    /// The names bound on the way to the node being scanned; see
    /// [`Assignment::shadowed`].
    pub(super) bound: Vec<String>,
}

impl<'n, 'ast> MutationScan<'n, 'ast> {
    pub(super) fn new(name: &'n str) -> Self {
        MutationScan {
            name,
            assigned: Vec::new(),
            problems: Vec::new(),
            continues: Vec::new(),
            bound: Vec::new(),
        }
    }

    /// Scans `stmts` in order, stopping after a `let` that rebinds the name:
    /// what follows it names the new binding.
    pub(super) fn stmts(&mut self, stmts: &'ast [Stmt]) {
        let mark = self.bound.len();
        // A block's items are in scope throughout it.
        for stmt in stmts {
            if let Stmt::Item(item) = stmt {
                if let Some(ident) = item_ident(item) {
                    self.bound.push(ident);
                }
            }
        }
        for stmt in stmts {
            if let Stmt::Local(l) = stmt {
                if let Some(init) = &l.init {
                    self.ref_mut_of_name(&l.pat, &init.expr);
                    self.visit_expr(&init.expr);
                    if let Some((_, diverge)) = &init.diverge {
                        self.visit_expr(diverge);
                    }
                }
                if binds(&l.pat, self.name) {
                    break;
                }
                self.bound.extend(pattern_idents(&l.pat));
                continue;
            }
            self.visit_stmt(stmt);
        }
        self.bound.truncate(mark);
    }

    /// Scans `node` with the names `pats` bind in scope.
    fn with_bound<'p>(
        &mut self,
        pats: impl IntoIterator<Item = &'p syn::Pat>,
        scan: impl FnOnce(&mut Self),
    ) {
        let mark = self.bound.len();
        for p in pats {
            self.bound.extend(pattern_idents(p));
        }
        scan(self);
        self.bound.truncate(mark);
    }

    fn is_name(&self, e: &Expr) -> bool {
        matches!(peel_parens(e), Expr::Path(p) if p.path.is_ident(self.name))
    }

    /// `pat` binding the local itself by `ref mut` (`let ref mut r = name;`,
    /// `match name { ref mut r => … }`): a write through `r` is unseen.
    fn ref_mut_of_name(&mut self, pat: &syn::Pat, scrutinee: &Expr) {
        if self.is_name(scrutinee) && binds_ref_mut(pat) {
            self.problems
                .push(format!("a `ref mut` binding of `{}`", self.name));
        }
    }

    /// An append (`push_str` / `+=`) of `value`: a `?…` query leaves the
    /// path alone; an `&…` one only where a `?` is there already; anything
    /// else is a change.
    fn append(&mut self, value: Option<&Expr>, what: &str) {
        match value.and_then(append_kind) {
            Some(Append::StartsQuery) => {}
            Some(Append::ContinuesQuery) => self.continues.push(what.to_string()),
            None => self.problems.push(what.to_string()),
        }
    }
}

/// Whether `pat` has a `ref mut` binding anywhere in it.
fn binds_ref_mut(pat: &syn::Pat) -> bool {
    struct RefMut(bool);
    impl<'ast> Visit<'ast> for RefMut {
        fn visit_pat_ident(&mut self, p: &'ast syn::PatIdent) {
            self.0 |= p.by_ref.is_some() && p.mutability.is_some();
            visit::visit_pat_ident(self, p);
        }
    }
    let mut v = RefMut(false);
    v.visit_pat(pat);
    v.0
}

/// Whether `e` mentions the bare name `name` anywhere.
fn mentions_name(e: &Expr, name: &str) -> bool {
    struct Mention<'a>(&'a str, bool);
    impl<'ast> Visit<'ast> for Mention<'_> {
        fn visit_expr_path(&mut self, p: &'ast syn::ExprPath) {
            self.1 |= p.path.is_ident(self.0);
            visit::visit_expr_path(self, p);
        }
    }
    let mut v = Mention(name, false);
    v.visit_expr(e);
    v.1
}

/// The value-namespace name a block item declares, if any.
fn item_ident(item: &syn::Item) -> Option<String> {
    match item {
        syn::Item::Const(c) => Some(c.ident.to_string()),
        syn::Item::Static(s) => Some(s.ident.to_string()),
        syn::Item::Fn(f) => Some(f.sig.ident.to_string()),
        _ => None,
    }
}

impl<'ast> Visit<'ast> for MutationScan<'_, 'ast> {
    fn visit_item(&mut self, _: &'ast syn::Item) {}

    fn visit_block(&mut self, b: &'ast syn::Block) {
        self.stmts(&b.stmts);
    }

    fn visit_expr_closure(&mut self, c: &'ast syn::ExprClosure) {
        if !c.inputs.iter().any(|p| binds(p, self.name)) {
            self.with_bound(&c.inputs, |s| s.visit_expr(&c.body));
        }
    }

    fn visit_arm(&mut self, a: &'ast syn::Arm) {
        if !binds(&a.pat, self.name) {
            self.with_bound([&a.pat], |s| {
                if let Some((_, guard)) = &a.guard {
                    s.visit_expr(guard);
                }
                s.visit_expr(&a.body);
            });
        }
    }

    fn visit_expr_if(&mut self, i: &'ast syn::ExprIf) {
        self.visit_expr(&i.cond);
        let pats = let_patterns(&i.cond);
        if !pats.iter().any(|p| binds(p, self.name)) {
            self.with_bound(pats, |s| s.visit_block(&i.then_branch));
        }
        if let Some((_, other)) = &i.else_branch {
            self.visit_expr(other);
        }
    }

    fn visit_expr_while(&mut self, w: &'ast syn::ExprWhile) {
        self.visit_expr(&w.cond);
        let pats = let_patterns(&w.cond);
        if !pats.iter().any(|p| binds(p, self.name)) {
            self.with_bound(pats, |s| s.visit_block(&w.body));
        }
    }

    fn visit_expr_for_loop(&mut self, f: &'ast syn::ExprForLoop) {
        self.visit_expr(&f.expr);
        if !binds(&f.pat, self.name) {
            self.with_bound([&*f.pat], |s| s.visit_block(&f.body));
        }
    }

    fn visit_expr_assign(&mut self, a: &'ast syn::ExprAssign) {
        if self.is_name(&a.left) {
            self.assigned.push(Assignment {
                rhs: &a.right,
                shadowed: self.bound.clone(),
            });
        } else if mentions_name(&a.left, self.name) {
            // `(name, n) = …`, `[name] = …`, `S { f: name } = …`: a
            // destructuring assignment whose value for `name` is not read.
            self.problems.push(format!(
                "`{}` on the left of `=` other than alone",
                self.name
            ));
        }
        visit::visit_expr_assign(self, a);
    }

    fn visit_expr_match(&mut self, m: &'ast syn::ExprMatch) {
        for arm in &m.arms {
            self.ref_mut_of_name(&arm.pat, &m.expr);
        }
        visit::visit_expr_match(self, m);
    }

    fn visit_expr_let(&mut self, l: &'ast syn::ExprLet) {
        self.ref_mut_of_name(&l.pat, &l.expr);
        visit::visit_expr_let(self, l);
    }

    fn visit_expr_binary(&mut self, b: &'ast syn::ExprBinary) {
        if self.is_name(&b.left) && is_compound_assign(&b.op) {
            let what = format!("a compound assignment to `{}`", self.name);
            let value = matches!(b.op, BinOp::AddAssign(_)).then_some(&*b.right);
            self.append(value, &what);
        }
        visit::visit_expr_binary(self, b);
    }

    fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
        let method = m.method.to_string();
        if self.is_name(&m.receiver) && !NON_MUTATING.contains(&method.as_str()) {
            let what = format!(
                "`{}.{method}(…)`, which is not a method known to leave it as it was, or an \
                 append of a `?…` / `&…` query",
                self.name
            );
            let value = if method == "push_str" {
                m.args.first()
            } else {
                None
            };
            self.append(value, &what);
        }
        visit::visit_expr_method_call(self, m);
    }

    fn visit_expr_reference(&mut self, r: &'ast syn::ExprReference) {
        if r.mutability.is_some() && self.is_name(&r.expr) {
            self.problems.push(format!("`&mut {}`", self.name));
        }
        visit::visit_expr_reference(self, r);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let name = macro_name(mac);
        if name == "write" || name == "writeln" {
            let first: Vec<TokenTree> = mac.tokens.clone().into_iter().take(3).collect();
            let target = match first.as_slice() {
                [TokenTree::Ident(n), ..] => n == self.name,
                [TokenTree::Punct(p), TokenTree::Ident(m), TokenTree::Ident(n)] => {
                    p.as_char() == '&' && m == "mut" && n == self.name
                }
                _ => false,
            };
            if target {
                self.problems.push(format!("`{name}!({}, …)`", self.name));
            }
        }
        match mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated) {
            Ok(exprs) => {
                // A top-level `x = e` in a macro's arguments is a named format
                // argument, not an assignment: only its value is looked into.
                let mut inner = MutationScan::new(self.name);
                for e in &exprs {
                    match e {
                        Expr::Assign(a) => Visit::visit_expr(&mut inner, &a.right),
                        other => Visit::visit_expr(&mut inner, other),
                    }
                }
                if !inner.assigned.is_empty() {
                    inner
                        .problems
                        .push(format!("`{}` reassigned inside `{name}!`", self.name));
                }
                self.problems.extend(inner.problems);
                self.continues.extend(inner.continues);
            }
            Err(_) => {
                if let Some(shape) = token_mutation(mac.tokens.clone(), self.name) {
                    self.problems.push(format!("{shape} inside `{name}!`"));
                }
            }
        }
    }
}

/// A mutation of `name` spelled in raw tokens: `&mut name`, `name.<m>` for any
/// `m` not in [`NON_MUTATING`] (`push_str` included: its argument is not
/// read here), or `name =` / `name +=`.
fn token_mutation(tokens: TokenStream, name: &str) -> Option<String> {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let is_punct =
        |t: Option<&TokenTree>, c: char| matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c);
    let is_ident =
        |t: Option<&TokenTree>, s: &str| matches!(t, Some(TokenTree::Ident(id)) if id == s);
    let names = |ts: &[TokenTree]| ts.iter().any(|t| is_ident(Some(t), name));
    for (i, tree) in trees.iter().enumerate() {
        let at = |k: usize| trees.get(i + k);
        // `= ` alone, not `==` / `=>`.
        let assign_at = |k: usize| match at(k) {
            Some(TokenTree::Punct(p)) if p.as_char() == '=' => {
                p.spacing() == Spacing::Alone
                    || !(is_punct(at(k + 1), '=') || is_punct(at(k + 1), '>'))
            }
            _ => false,
        };
        if let TokenTree::Group(g) = tree {
            let inner: Vec<TokenTree> = g.stream().into_iter().collect();
            if assign_at(1) && names(&inner) {
                return Some(format!("`{name}` in a destructuring assignment"));
            }
            if let Some(found) = token_mutation(g.stream(), name) {
                return Some(found);
            }
            continue;
        }
        if is_ident(at(0), "ref") && is_ident(at(1), "mut") && names(&trees) {
            return Some(format!("a `ref mut` binding beside `{name}`"));
        }
        if is_punct(at(0), '&') && is_ident(at(1), "mut") && is_ident(at(2), name) {
            return Some(format!("`&mut {name}`"));
        }
        if !is_ident(at(0), name) {
            continue;
        }
        if is_punct(at(1), '.') {
            if let Some(TokenTree::Ident(m)) = at(2) {
                if !NON_MUTATING.contains(&m.to_string().as_str()) {
                    return Some(format!("`{name}.{m}(…)`"));
                }
            }
        }
        let assigns = match at(1) {
            Some(TokenTree::Punct(p)) if p.as_char() == '=' => {
                p.spacing() == Spacing::Alone || !is_punct(at(2), '=')
            }
            Some(TokenTree::Punct(p)) if p.as_char() == '+' => is_punct(at(2), '='),
            _ => false,
        };
        if assigns {
            return Some(format!("an assignment to `{name}`"));
        }
    }
    None
}
