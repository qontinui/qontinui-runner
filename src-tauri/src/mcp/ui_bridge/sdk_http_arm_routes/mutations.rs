//! The changes a `let mut` local can undergo after its `let`, found in the
//! statements that follow it.

use super::syntax::{
    appends_query, binds, is_compound_assign, let_patterns, macro_name, peel_parens,
};
use proc_macro2::{Spacing, TokenStream, TokenTree};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{BinOp, Expr, Stmt, Token};

/// `String` methods that change it in place.
const MUTATING: &[&str] = &[
    "push_str",
    "push",
    "insert",
    "insert_str",
    "clear",
    "truncate",
    "replace_range",
    "extend",
    "drain",
    "retain",
    "remove",
    "pop",
    "split_off",
    "make_ascii_lowercase",
    "make_ascii_uppercase",
];

pub(super) struct MutationScan<'n, 'ast> {
    pub(super) name: &'n str,
    /// Right-hand sides of `name = …`.
    pub(super) assigned: Vec<&'ast Expr>,
    pub(super) problems: Vec<String>,
}

impl<'ast> MutationScan<'_, 'ast> {
    /// Scans `stmts` in order, stopping after a `let` that rebinds the name:
    /// what follows it names the new binding.
    pub(super) fn stmts(&mut self, stmts: &'ast [Stmt]) {
        for stmt in stmts {
            if let Stmt::Local(l) = stmt {
                if let Some(init) = &l.init {
                    self.visit_expr(&init.expr);
                    if let Some((_, diverge)) = &init.diverge {
                        self.visit_expr(diverge);
                    }
                }
                if binds(&l.pat, self.name) {
                    return;
                }
                continue;
            }
            self.visit_stmt(stmt);
        }
    }

    fn is_name(&self, e: &Expr) -> bool {
        matches!(peel_parens(e), Expr::Path(p) if p.path.is_ident(self.name))
    }
}

impl<'ast> Visit<'ast> for MutationScan<'_, 'ast> {
    fn visit_item(&mut self, _: &'ast syn::Item) {}

    fn visit_block(&mut self, b: &'ast syn::Block) {
        self.stmts(&b.stmts);
    }

    fn visit_expr_closure(&mut self, c: &'ast syn::ExprClosure) {
        if !c.inputs.iter().any(|p| binds(p, self.name)) {
            visit::visit_expr_closure(self, c);
        }
    }

    fn visit_arm(&mut self, a: &'ast syn::Arm) {
        if !binds(&a.pat, self.name) {
            visit::visit_arm(self, a);
        }
    }

    fn visit_expr_if(&mut self, i: &'ast syn::ExprIf) {
        self.visit_expr(&i.cond);
        if !let_patterns(&i.cond).iter().any(|p| binds(p, self.name)) {
            self.visit_block(&i.then_branch);
        }
        if let Some((_, other)) = &i.else_branch {
            self.visit_expr(other);
        }
    }

    fn visit_expr_while(&mut self, w: &'ast syn::ExprWhile) {
        self.visit_expr(&w.cond);
        if !let_patterns(&w.cond).iter().any(|p| binds(p, self.name)) {
            self.visit_block(&w.body);
        }
    }

    fn visit_expr_for_loop(&mut self, f: &'ast syn::ExprForLoop) {
        self.visit_expr(&f.expr);
        if !binds(&f.pat, self.name) {
            self.visit_block(&f.body);
        }
    }

    fn visit_expr_assign(&mut self, a: &'ast syn::ExprAssign) {
        if self.is_name(&a.left) {
            self.assigned.push(&a.right);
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
        if self.is_name(&m.receiver) && MUTATING.contains(&method.as_str()) {
            let query = method == "push_str" && m.args.first().is_some_and(appends_query);
            if !query {
                self.problems.push(format!("`{}.{method}(…)`", self.name));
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
                let mut inner = MutationScan {
                    name: self.name,
                    assigned: Vec::new(),
                    problems: Vec::new(),
                };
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

/// A mutation of `name` spelled in raw tokens: `&mut name`, `name.<mutating>`,
/// or `name =` / `name +=`.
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
                if MUTATING.contains(&m.to_string().as_str()) {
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
