//! The changes a `let mut` local can undergo after its `let`, found in the
//! statements that follow it.

use super::syntax::{
    binds, is_compound_assign, let_patterns, macro_name, pattern_idents, peel_parens,
};
use super::templates::{append_kind, Append};
use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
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

/// Macros known to READ their arguments: the format, print, log and assert
/// families, and a few that only quote or collect. A bare `name` argument of
/// any other macro (`append_q!(name, "&a=1")`) may be changed by its
/// expansion, so it makes the local unreadable. An ALLOWLIST, so it fails
/// closed. `write!` / `writeln!` are here because their target is checked on
/// its own.
const ARG_READING_MACROS: &[&str] = &[
    "assert",
    "assert_eq",
    "assert_ne",
    "concat",
    "debug",
    "debug_assert",
    "debug_assert_eq",
    "debug_assert_ne",
    "debug_span",
    "eprint",
    "eprintln",
    "error",
    "error_span",
    "event",
    "format",
    "format_args",
    "info",
    "info_span",
    "json",
    "log",
    "matches",
    "print",
    "println",
    "span",
    "stringify",
    "trace",
    "trace_span",
    "vec",
    "warn",
    "warn_span",
    "write",
    "writeln",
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

    /// Whether `e` is a place ROOTED at the local: the name, or a place
    /// reached from it through `*`, `[…]`, `.field` and parentheses
    /// (`*name`, `name[..]`, `(*name).f`). Writing through one changes the
    /// local (`&mut name[..]`, `name[..].make_ascii_lowercase()`).
    fn is_rooted(&self, e: &Expr) -> bool {
        match e {
            Expr::Paren(p) => self.is_rooted(&p.expr),
            Expr::Group(g) => self.is_rooted(&g.expr),
            Expr::Unary(u) if matches!(u.op, syn::UnOp::Deref(_)) => self.is_rooted(&u.expr),
            Expr::Index(i) => self.is_rooted(&i.expr),
            Expr::Field(f) => self.is_rooted(&f.base),
            Expr::Path(p) => p.path.is_ident(self.name),
            _ => false,
        }
    }

    /// Whether the left side of an `=` writes to the local other than as a
    /// whole: a place rooted at it (`*name = …`), or the local in a
    /// destructuring position (`(name, n) = …`, `[name] = …`,
    /// `S { f: name } = …`, `T(name) = …`). A left side that only MENTIONS
    /// it (`*map.entry(name.clone()).or_default() = …`) writes elsewhere; a
    /// method called on it there is scanned on its own.
    fn assigns_into(&self, e: &Expr) -> bool {
        match e {
            Expr::Tuple(t) => t.elems.iter().any(|x| self.assigns_into(x)),
            Expr::Array(a) => a.elems.iter().any(|x| self.assigns_into(x)),
            Expr::Struct(st) => st.fields.iter().any(|f| self.assigns_into(&f.expr)),
            Expr::Call(c) => c.args.iter().any(|x| self.assigns_into(x)),
            Expr::Paren(p) => self.assigns_into(&p.expr),
            Expr::Group(g) => self.assigns_into(&g.expr),
            Expr::Reference(r) => self.assigns_into(&r.expr),
            other => self.is_rooted(other),
        }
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
        } else if self.assigns_into(&a.left) {
            // `(name, n) = …`, `*name = …`: the value written is not read.
            self.problems.push(format!(
                "`{}` written by an `=` other than as a whole (destructured, or through \
                 a place in it)",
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
        if self.is_rooted(&b.left) && is_compound_assign(&b.op) {
            let what = format!("a compound assignment to `{}`", self.name);
            let value = matches!(b.op, BinOp::AddAssign(_)).then_some(&*b.right);
            self.append(value, &what);
        }
        visit::visit_expr_binary(self, b);
    }

    fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
        let method = m.method.to_string();
        if self.is_rooted(&m.receiver) && !NON_MUTATING.contains(&method.as_str()) {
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
        if r.mutability.is_some() && self.is_rooted(&r.expr) {
            self.problems
                .push(format!("`&mut` of `{}` or a place in it", self.name));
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
                if !ARG_READING_MACROS.contains(&name.as_str())
                    && exprs.iter().any(|e| match e {
                        Expr::Assign(a) => self.is_name(&a.right),
                        other => self.is_name(other),
                    })
                {
                    inner.problems.push(format!(
                        "`{}` passed to `{name}!`, which is not a macro known to only read it",
                        self.name
                    ));
                }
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

/// A mutation of `name` spelled in raw tokens. A PLACE rooted at it is the
/// name, `*`s before it, `[…]`s after it, or a `( … )` holding one
/// (`name`, `name[..]`, `(*name)`). Flagged: `&mut` of such a place, a
/// method on one not in [`NON_MUTATING`] (`push_str` included: its argument
/// is not read here), an `=` / `+=` to one, `name` as the whole first
/// argument of a nested macro (`write!(name, …)`), a group naming it before
/// an `=` (destructuring), and `ref mut` beside it.
fn token_mutation(tokens: TokenStream, name: &str) -> Option<String> {
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    let is_punct =
        |t: Option<&TokenTree>, c: char| matches!(t, Some(TokenTree::Punct(p)) if p.as_char() == c);
    let is_ident =
        |t: Option<&TokenTree>, s: &str| matches!(t, Some(TokenTree::Ident(id)) if id == s);
    let names = |ts: &[TokenTree]| ts.iter().any(|t| is_ident(Some(t), name));
    for (i, tree) in trees.iter().enumerate() {
        let at = |k: usize| trees.get(i + k);
        // `=` alone, not `==` / `=>`.
        let assign_at = |k: usize| match at(k) {
            Some(TokenTree::Punct(p)) if p.as_char() == '=' => {
                p.spacing() == Spacing::Alone
                    || !(is_punct(at(k + 1), '=') || is_punct(at(k + 1), '>'))
            }
            _ => false,
        };
        // A `( … )` right after a callee (`f(name)`, `m!(name)`, `x[0](name)`)
        // is an argument list, not a place: `f(name).m()` calls `m` on
        // what `f` returns.
        let arguments = matches!(tree, TokenTree::Group(_))
            && i.checked_sub(1)
                .and_then(|j| trees.get(j))
                .is_some_and(|t| match t {
                    TokenTree::Ident(_) | TokenTree::Group(_) => true,
                    TokenTree::Punct(p) => p.as_char() == '!',
                    TokenTree::Literal(_) => false,
                });
        let place = if arguments {
            None
        } else {
            rooted_place(&trees[i..], name)
        };
        if let Some(end) = place {
            if is_punct(at(end), '.') {
                if let Some(TokenTree::Ident(m)) = at(end + 1) {
                    if !NON_MUTATING.contains(&m.to_string().as_str()) {
                        return Some(format!("`{name}….{m}(…)`"));
                    }
                }
            }
            if assign_at(end) {
                return Some(format!("an assignment to `{name}`"));
            }
            if is_punct(at(end), '+') && is_punct(at(end + 1), '=') {
                return Some(format!("a `+=` to `{name}`"));
            }
        }
        if is_punct(at(0), '&')
            && is_ident(at(1), "mut")
            && rooted_place(&trees[i + 2..], name).is_some()
        {
            return Some(format!("`&mut` of `{name}` or a place in it"));
        }
        if is_ident(at(0), "ref") && is_ident(at(1), "mut") && names(&trees) {
            return Some(format!("a `ref mut` binding beside `{name}`"));
        }
        if let TokenTree::Group(g) = tree {
            let inner: Vec<TokenTree> = g.stream().into_iter().collect();
            if assign_at(1) && names(&inner) {
                return Some(format!("`{name}` in a destructuring assignment"));
            }
            if let Some(mac) = invoked_macro(&trees[..i]) {
                if first_argument_is(&inner, name) {
                    return Some(format!("`{name}` as the first argument of `{mac}!`"));
                }
            }
            if let Some(found) = token_mutation(g.stream(), name) {
                return Some(found);
            }
        }
    }
    None
}

/// The length of the place rooted at `name` that `trees` starts with, if it
/// starts with one: `*`s, then `name` or a parenthesized place, then any
/// `[…]`s.
fn rooted_place(trees: &[TokenTree], name: &str) -> Option<usize> {
    let derefs = trees
        .iter()
        .take_while(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == '*'))
        .count();
    let base = match trees.get(derefs)? {
        TokenTree::Ident(id) if id == name => true,
        TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis => {
            let inner: Vec<TokenTree> = g.stream().into_iter().collect();
            rooted_place(&inner, name) == Some(inner.len())
        }
        _ => false,
    };
    if !base {
        return None;
    }
    let indexes = trees[derefs + 1..]
        .iter()
        .take_while(|t| matches!(t, TokenTree::Group(g) if g.delimiter() == Delimiter::Bracket))
        .count();
    Some(derefs + 1 + indexes)
}

/// The macro a group right after `before` is the body of: `before` ends
/// with `ident !`. (A negating `if !(…)` matches too, but its group is never
/// a bare `String` local, which is all [`first_argument_is`] flags.)
fn invoked_macro(before: &[TokenTree]) -> Option<String> {
    match before {
        [.., TokenTree::Ident(m), TokenTree::Punct(bang)] if bang.as_char() == '!' => {
            Some(m.to_string())
        }
        _ => None,
    }
}

/// Whether a macro body's first comma-separated argument is `name` alone
/// (`write!(name, …)`). `&mut name` there is caught as a `&mut` when the
/// body is scanned.
fn first_argument_is(body: &[TokenTree], name: &str) -> bool {
    matches!(
        body,
        [TokenTree::Ident(id), rest @ ..]
            if id == name
                && rest
                    .first()
                    .is_none_or(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ','))
    )
}
