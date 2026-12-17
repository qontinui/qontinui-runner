//! The changes a `let mut` local can undergo after its `let`, found in the
//! statements that follow it.

use super::syntax::{
    appends_query, binds, is_compound_assign, let_patterns, macro_name, pattern_idents, peel_parens,
};
use proc_macro2::{Spacing, TokenStream, TokenTree};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{BinOp, Expr, Stmt, Token};

/// Methods that read a `String` (or the `str` it derefs to) and leave it as
/// it was. An ALLOWLIST, so it fails closed: any other method called on the
/// binding is taken to change it (`write_str`, `clone_from`, `as_mut_str`, …),
/// and a reading method missing here costs a loud "unreadable", never a
/// silent misread. `push_str` of a `?…` / `&…` query is allowed separately.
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
        }
        visit::visit_expr_assign(self, a);
    }

    fn visit_expr_binary(&mut self, b: &'ast syn::ExprBinary) {
        if self.is_name(&b.left) && is_compound_assign(&b.op) {
            let query = matches!(b.op, BinOp::AddAssign(_)) && appends_query(&b.right);
            if !query {
                self.problems
                    .push(format!("a compound assignment to `{}`", self.name));
            }
        }
        visit::visit_expr_binary(self, b);
    }

    fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
        let method = m.method.to_string();
        if self.is_name(&m.receiver) && !NON_MUTATING.contains(&method.as_str()) {
            let query = method == "push_str" && m.args.first().is_some_and(appends_query);
            if !query {
                self.problems.push(format!(
                    "`{}.{method}(…)`, which is not a method known to leave it as it was",
                    self.name
                ));
            }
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
    for (i, tree) in trees.iter().enumerate() {
        if let TokenTree::Group(g) = tree {
            if let Some(found) = token_mutation(g.stream(), name) {
                return Some(found);
            }
            continue;
        }
        let at = |k: usize| trees.get(i + k);
        let is_punct = |t: Option<&TokenTree>, c: char| matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c);
        let is_ident =
            |t: Option<&TokenTree>, s: &str| matches!(t, Some(TokenTree::Ident(id)) if id == s);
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
