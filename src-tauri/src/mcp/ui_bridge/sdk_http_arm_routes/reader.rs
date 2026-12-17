//! Reads every entry-point call in a source file off its `syn` tree, by the
//! grammar in the parent module's "How a site is read".

use super::compared_path;
use super::entry_points::{Arg, EntryPoint, ENTRY_POINTS, WS_ONLY};
use super::exceptions::QUERY_ONLY_WRAPPERS;
use super::mutations::MutationScan;
use super::site::{outcome_of, Comp, FileRead, Outcome, Site};
use super::syntax::{
    is_test_item, item_attrs, let_patterns, macro_name, mentions_entry, pattern_idents, peel,
    simple_binding, source_of,
};
use super::templates::has_query_mark;
use std::collections::BTreeSet;
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Expr, ExprLit, Lit, Pat, Stmt, Token};

/// Every site in `src`, a file labelled `file`.
pub(super) fn read_source(file: &str, src: &str) -> syn::Result<FileRead> {
    let ast = syn::parse_file(src)?;
    let mut reader = Reader {
        file,
        fns: Vec::new(),
        scopes: Vec::new(),
        out: FileRead::default(),
    };
    if !is_test_item(&ast.attrs) {
        reader.visit_file(&ast);
    }
    reader.out.sites.sort_by_key(|s| s.line);
    Ok(reader.out)
}

// ---------------------------------------------------------------------------
// The reader
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Binding {
    /// A `let` local: its initializer read as a path, its mutations applied;
    /// and whether it reads as a query (see [`Reader::reads_as_query`]).
    Local(Comp, bool),
    /// Bound by a pattern (`if let`, a `match` arm, a closure, …), or by
    /// anything between a `let mut` and a reassignment of it.
    Pattern,
}

struct FnCtx {
    name: String,
    method: bool,
    /// Every name its parameters bind, the receiver excluded.
    params: Vec<String>,
}

pub(super) struct Reader<'f> {
    file: &'f str,
    fns: Vec<FnCtx>,
    /// Innermost last. A fn starts from none: a nested fn sees no outer local.
    scopes: Vec<Vec<(String, Binding)>>,
    out: FileRead,
}

/// Methods that turn a path into the same path.
pub(super) const CONVERSIONS: &[&str] = &["to_string", "to_owned", "into", "as_str", "clone"];

impl Reader<'_> {
    fn in_fn(&mut self, sig: &syn::Signature, body: &syn::Block) {
        let params = sig
            .inputs
            .iter()
            .filter_map(|a| match a {
                syn::FnArg::Typed(t) => Some(&*t.pat),
                syn::FnArg::Receiver(_) => None,
            })
            .flat_map(pattern_idents)
            .collect();
        self.fns.push(FnCtx {
            name: sig.ident.to_string(),
            method: sig.receiver().is_some(),
            params,
        });
        let outer = std::mem::take(&mut self.scopes);
        self.visit_block(body);
        self.scopes = outer;
        self.fns.pop();
    }

    pub(super) fn push_patterns<'p>(&mut self, pats: impl IntoIterator<Item = &'p Pat>) {
        let frame = pats
            .into_iter()
            .flat_map(pattern_idents)
            .map(|n| (n, Binding::Pattern))
            .collect();
        self.scopes.push(frame);
    }

    pub(super) fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    pub(super) fn lookup(&self, name: &str) -> Comp {
        for frame in self.scopes.iter().rev() {
            if let Some((_, binding)) = frame.iter().rev().find(|(n, _)| n == name) {
                return match binding {
                    Binding::Local(c, _) => c.clone(),
                    Binding::Pattern => Comp::Unreadable(format!(
                        "`{name}` is bound by a pattern, or rebound before it is read"
                    )),
                };
            }
        }
        if self
            .fns
            .last()
            .is_some_and(|f| f.params.iter().any(|p| p == name))
        {
            return Comp::Param(name.to_string());
        }
        Comp::Unreadable(format!(
            "`{name}` is neither a `let` local nor a parameter of the enclosing fn"
        ))
    }

    /// Whether `name` is a `let` local that reads as a query.
    pub(super) fn local_is_query(&self, name: &str) -> bool {
        for frame in self.scopes.iter().rev() {
            if let Some((_, binding)) = frame.iter().rev().find(|(n, _)| n == name) {
                return matches!(binding, Binding::Local(_, true));
            }
        }
        false
    }

    /// A method or action named by a bare identifier: only a parameter reads.
    fn param_or_unreadable(&self, name: &str, what: &str) -> Comp {
        match self.lookup(name) {
            Comp::Param(p) => Comp::Param(p),
            _ => Comp::Unreadable(format!("the {what} is `{name}`, which is not a parameter")),
        }
    }

    // -- sites --------------------------------------------------------------

    fn record(&mut self, ep: &'static EntryPoint, line: usize, receiver: String, args: &[&Expr]) {
        let mut site = self.blank_site(ep.callee, line);
        site.receiver = receiver;
        site.action = self.component(ep.action, args, false, Self::eval_action);
        site.method = self.component(ep.method, args, false, Self::eval_method);
        site.path = self.component(ep.path, args, true, Self::eval_path);
        if let Arg::At(i) = ep.path {
            site.path_arg = args.get(i).map(|e| source_of(*e)).unwrap_or_default();
        }
        site.outcome = outcome_of(&site.action, &site.method, &site.path);
        self.out.sites.push(site);
    }

    fn record_unreadable(&mut self, callee: &'static str, line: usize, why: String) {
        let mut site = self.blank_site(callee, line);
        site.action = Comp::Unreadable(why.clone());
        site.method = site.action.clone();
        site.path = site.action.clone();
        site.outcome = Outcome::Unreadable(why);
        self.out.sites.push(site);
    }

    /// A site at `line` in the current fn, with nothing read yet.
    fn blank_site(&self, callee: &'static str, line: usize) -> Site {
        let (func, in_method) = self
            .fns
            .last()
            .map_or((String::new(), false), |f| (f.name.clone(), f.method));
        Site {
            file: self.file.to_string(),
            line,
            func,
            in_method,
            callee,
            receiver: String::new(),
            path_arg: String::new(),
            action: Comp::Absent,
            method: Comp::Absent,
            path: Comp::Absent,
            outcome: Outcome::Unreadable("not read".to_string()),
            hand: false,
        }
    }

    fn component(
        &mut self,
        spec: Arg,
        args: &[&Expr],
        is_path: bool,
        eval: fn(&mut Self, &Expr) -> Comp,
    ) -> Comp {
        match spec {
            Arg::Absent => Comp::Absent,
            Arg::Fixed(v) if is_path => Comp::Values(vec![compared_path(v)]),
            Arg::Fixed(v) => Comp::Values(vec![v.to_string()]),
            Arg::At(i) => match args.get(i) {
                Some(e) => eval(self, e),
                None => Comp::Unreadable(format!("no argument {i}")),
            },
        }
    }

    /// Records the site a call by path makes, if it names an entry point.
    fn read_path_call(&mut self, p: &syn::ExprPath, name: &str, line: usize, args: &[&Expr]) {
        let free: Vec<&'static EntryPoint> = ENTRY_POINTS
            .iter()
            .filter(|e| !e.method_call && e.callee == name)
            .collect();
        // A free entry point called by name or through a module path
        // (`super::sdk_request(…)`) is that free fn. It is matched before the
        // by-path method reading below, because a method entry point of the
        // same name takes one argument fewer (its receiver), so a free call
        // and a method called by path can have the same argument count.
        if names_free_fn(p) {
            if let Some(ep) = free.iter().find(|e| e.arity == args.len()) {
                self.record(ep, line, String::new(), args);
                return;
            }
        }
        // `Type::method(recv, …)` / `<T as Trait>::method(recv, …)`: a method
        // entry point (matched as a method call is, by name and arity) whose
        // receiver became argument 0, so ENTRY_POINTS' positions do not hold.
        let by_path = ENTRY_POINTS.iter().find(|e| {
            e.method_call && e.callee == name && e.arity + 1 == args.len() && qualified(p)
        });
        if let Some(ep) = by_path {
            let why = format!(
                "`{}(…)` calls a method entry point by path, so its receiver is an argument \
                 and ENTRY_POINTS' positions do not apply; call it as `receiver.{name}(…)`",
                source_of(p)
            );
            self.record_unreadable(ep.callee, line, why);
        } else if let Some(first) = free.first() {
            let why = if free.iter().any(|e| e.arity == args.len()) {
                format!(
                    "`{}(…)` names a free entry point through a type, so it is not that fn",
                    source_of(p)
                )
            } else {
                format!(
                    "called with {} arguments; ENTRY_POINTS says {}",
                    args.len(),
                    first.arity
                )
            };
            self.record_unreadable(first.callee, line, why);
        }
    }

    // -- values -------------------------------------------------------------

    fn eval_method(&mut self, e: &Expr) -> Comp {
        if let Expr::Path(p) = peel(e) {
            let segs: Vec<String> = p
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            match segs.as_slice() {
                [one] => return self.param_or_unreadable(one, "method"),
                [.., ty, verb] if ty == "Method" && is_verb(verb) => {
                    return Comp::Values(vec![verb.clone()])
                }
                _ => {}
            }
        }
        Comp::Unreadable(format!("`{}` is not a `Method::<VERB>`", source_of(e)))
    }

    fn eval_action(&mut self, e: &Expr) -> Comp {
        match peel(e) {
            Expr::Lit(ExprLit {
                lit: Lit::Str(s), ..
            }) => Comp::Values(vec![s.value()]),
            Expr::Path(p) if p.path.get_ident().is_some() => {
                let name = p
                    .path
                    .get_ident()
                    .map(ToString::to_string)
                    .unwrap_or_default();
                self.param_or_unreadable(&name, "WS action")
            }
            _ => Comp::Unreadable(format!(
                "WS action `{}` is not a string literal",
                source_of(e)
            )),
        }
    }

    pub(super) fn eval_path(&mut self, e: &Expr) -> Comp {
        match e {
            Expr::Lit(ExprLit {
                lit: Lit::Str(s), ..
            }) => literal_path(&s.value(), "string literal"),
            Expr::Reference(r) if r.mutability.is_none() => self.eval_path(&r.expr),
            Expr::Paren(p) => self.eval_path(&p.expr),
            Expr::Group(g) => self.eval_path(&g.expr),
            Expr::MethodCall(m)
                if m.args.is_empty() && CONVERSIONS.contains(&m.method.to_string().as_str()) =>
            {
                self.eval_path(&m.receiver)
            }
            Expr::Call(c) => self.eval_path_call(c),
            Expr::Macro(m) if macro_name(&m.mac) == "format" => self.eval_format(&m.mac),
            Expr::Path(p) => match p.path.get_ident() {
                Some(id) => self.lookup(&id.to_string()),
                None => Comp::Unreadable(format!(
                    "`{}` is a constant or a qualified path",
                    source_of(e)
                )),
            },
            Expr::If(i) => self.eval_if(i),
            Expr::Match(m) => {
                let parts = m
                    .arms
                    .iter()
                    .map(|arm| {
                        self.push_patterns([&arm.pat]);
                        let c = self.eval_path(&arm.body);
                        self.scopes.pop();
                        c
                    })
                    .collect();
                union(parts)
            }
            Expr::Block(b) => self.eval_block(&b.block),
            _ => Comp::Unreadable(format!("{} is not a path the reader reads", describe(e))),
        }
    }

    fn eval_path_call(&mut self, c: &syn::ExprCall) -> Comp {
        let Expr::Path(p) = &*c.func else {
            return Comp::Unreadable("a call of a computed callee".to_string());
        };
        let segs: Vec<String> = p
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let name = segs.last().cloned().unwrap_or_default();
        let first = c.args.first();
        if segs == ["String", "from"] {
            if let Some(a) = first {
                return self.eval_path(a);
            }
        }
        let file = self.file;
        if QUERY_ONLY_WRAPPERS
            .iter()
            .any(|w| w.name == name && w.file == file && segs.len() == 1)
        {
            if let Some(a) = first {
                return self.eval_path(a);
            }
        }
        Comp::Unreadable(format!(
            "`{name}(…)` is not read: a fn that only appends a query belongs in \
             QUERY_ONLY_WRAPPERS; any other is inlined or hand-resolved"
        ))
    }

    fn eval_if(&mut self, i: &syn::ExprIf) -> Comp {
        let Some((_, other)) = &i.else_branch else {
            return Comp::Unreadable("an `if` with no `else`".to_string());
        };
        self.push_patterns(let_patterns(&i.cond));
        let then = self.eval_block(&i.then_branch);
        self.scopes.pop();
        let other = self.eval_path(other);
        union(vec![then, other])
    }

    /// A block's tail, read with the block's own `let`s in scope.
    fn eval_block(&mut self, b: &syn::Block) -> Comp {
        self.scopes.push(Vec::new());
        for (i, stmt) in b.stmts.iter().enumerate() {
            if let Stmt::Local(l) = stmt {
                self.bind_local(l, b.stmts.get(i + 1..).unwrap_or_default());
            }
        }
        let c = match b.stmts.last() {
            Some(Stmt::Expr(e, None)) => self.eval_path(e),
            _ => Comp::Unreadable("a block with no tail expression".to_string()),
        };
        self.scopes.pop();
        c
    }

    // -- locals -------------------------------------------------------------

    /// Binds the names `l` binds in the innermost scope; `rest` is what follows
    /// `l` in its block, where a `let mut` local's mutations are looked for.
    fn bind_local(&mut self, l: &syn::Local, rest: &[Stmt]) {
        let simple = simple_binding(&l.pat);
        let init = l
            .init
            .as_ref()
            .filter(|i| i.diverge.is_none())
            .map(|i| &*i.expr);
        let entries = match (simple, init) {
            (Some((name, mutable)), Some(init)) => {
                let mut value = (self.eval_path(init), self.reads_as_query(init));
                if mutable {
                    value = self.after_mutations(&name, init, value, rest);
                }
                vec![(name, Binding::Local(value.0, value.1))]
            }
            _ => pattern_idents(&l.pat)
                .into_iter()
                .map(|n| (n, Binding::Pattern))
                .collect(),
        };
        match self.scopes.last_mut() {
            Some(frame) => frame.extend(entries),
            None => self.scopes.push(entries),
        }
    }

    /// A `let mut` local's value, read from `init_expr` (already read as
    /// `init`) and every reassignment, each read where it stands; the bool is
    /// whether every value starts a query. When anything else changes the
    /// local it is `(Comp::Unreadable(..), false)`, and so it is when an
    /// `&…` is appended to a local not known to hold a `?` already: only an
    /// unreassigned local whose initializer has one (see [`has_query_mark`]).
    fn after_mutations(
        &mut self,
        name: &str,
        init_expr: &Expr,
        init: (Comp, bool),
        rest: &[Stmt],
    ) -> (Comp, bool) {
        let mut scan = MutationScan::new(name);
        scan.stmts(rest);
        // An `&…` append leaves the path alone only after a `?` that is
        // certainly there: in an initializer no reassignment replaces.
        let continues_a_query =
            scan.continues.is_empty() || (scan.assigned.is_empty() && has_query_mark(init_expr));
        if !continues_a_query {
            scan.problems.push(format!(
                "{}, which continues a query, while `{name}` is not known to hold a `?` before it",
                scan.continues.join(", ")
            ));
        }
        if !scan.problems.is_empty() {
            return (
                Comp::Unreadable(format!(
                    "`{name}` is changed after its `let`: {}",
                    scan.problems.join(", ")
                )),
                false,
            );
        }
        if scan.assigned.is_empty() {
            return init;
        }
        let (init_comp, init_query) = init;
        let mut parts = vec![init_comp.clone()];
        let mut query = init_query;
        for a in scan.assigned {
            // `name` stands for what it held at the `let`; every name bound
            // between the `let` and the assignment is unreadable, so the
            // right-hand side never reads a name as it was at the `let` when
            // the assignment sees another binding of it.
            self.scopes.push(vec![(
                name.to_string(),
                Binding::Local(init_comp.clone(), init_query),
            )]);
            self.scopes.push(
                a.shadowed
                    .into_iter()
                    .map(|n| (n, Binding::Pattern))
                    .collect(),
            );
            parts.push(self.eval_path(a.rhs));
            query &= self.reads_as_query(a.rhs);
            self.scopes.pop();
            self.scopes.pop();
        }
        (union(parts), query)
    }
}

impl<'ast> Visit<'ast> for Reader<'_> {
    fn visit_item(&mut self, i: &'ast syn::Item) {
        if !is_test_item(item_attrs(i)) {
            visit::visit_item(self, i);
        }
    }

    fn visit_item_fn(&mut self, f: &'ast syn::ItemFn) {
        self.in_fn(&f.sig, &f.block);
    }

    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        if !is_test_item(&f.attrs) {
            self.in_fn(&f.sig, &f.block);
        }
    }

    fn visit_trait_item_fn(&mut self, f: &'ast syn::TraitItemFn) {
        if let (Some(body), false) = (&f.default, is_test_item(&f.attrs)) {
            self.in_fn(&f.sig, body);
        }
    }

    fn visit_block(&mut self, b: &'ast syn::Block) {
        self.scopes.push(Vec::new());
        for (i, stmt) in b.stmts.iter().enumerate() {
            if let Stmt::Local(l) = stmt {
                // The initializer sees the scope before the binding.
                if let Some(init) = &l.init {
                    self.visit_expr(&init.expr);
                    if let Some((_, diverge)) = &init.diverge {
                        self.visit_expr(diverge);
                    }
                }
                self.bind_local(l, b.stmts.get(i + 1..).unwrap_or_default());
            } else {
                self.visit_stmt(stmt);
            }
        }
        self.scopes.pop();
    }

    fn visit_expr_closure(&mut self, c: &'ast syn::ExprClosure) {
        self.push_patterns(&c.inputs);
        self.visit_expr(&c.body);
        self.scopes.pop();
    }

    fn visit_arm(&mut self, a: &'ast syn::Arm) {
        self.push_patterns([&a.pat]);
        if let Some((_, guard)) = &a.guard {
            self.visit_expr(guard);
        }
        self.visit_expr(&a.body);
        self.scopes.pop();
    }

    fn visit_expr_if(&mut self, i: &'ast syn::ExprIf) {
        self.visit_expr(&i.cond);
        self.push_patterns(let_patterns(&i.cond));
        self.visit_block(&i.then_branch);
        self.scopes.pop();
        if let Some((_, other)) = &i.else_branch {
            self.visit_expr(other);
        }
    }

    fn visit_expr_while(&mut self, w: &'ast syn::ExprWhile) {
        self.visit_expr(&w.cond);
        self.push_patterns(let_patterns(&w.cond));
        self.visit_block(&w.body);
        self.scopes.pop();
    }

    fn visit_expr_for_loop(&mut self, f: &'ast syn::ExprForLoop) {
        self.visit_expr(&f.expr);
        self.push_patterns([&*f.pat]);
        self.visit_block(&f.body);
        self.scopes.pop();
    }

    fn visit_expr_call(&mut self, c: &'ast syn::ExprCall) {
        let Expr::Path(p) = &*c.func else {
            visit::visit_expr_call(self, c);
            return;
        };
        if let Some(last) = p.path.segments.last() {
            let name = last.ident.to_string();
            let line = last.ident.span().start().line;
            if name == WS_ONLY {
                let func = self.fns.last().map_or("", |f| f.name.as_str());
                self.out
                    .ws_only
                    .push(format!("{}:{line} {func}", self.file));
            }
            let args: Vec<&Expr> = c.args.iter().collect();
            self.read_path_call(p, &name, line, &args);
        }
        // The callee path is consumed here, so `visit_expr_path` sees only a
        // path that is NOT called; the arguments are still looked into.
        for a in &c.args {
            self.visit_expr(a);
        }
    }

    fn visit_expr_method_call(&mut self, m: &'ast syn::ExprMethodCall) {
        let name = m.method.to_string();
        if let Some(ep) = ENTRY_POINTS
            .iter()
            .find(|e| e.method_call && e.callee == name && e.arity == m.args.len())
        {
            let args: Vec<&Expr> = m.args.iter().collect();
            let receiver = super::compact(&source_of(&*m.receiver));
            self.record(ep, m.method.span().start().line, receiver, &args);
        }
        visit::visit_expr_method_call(self, m);
    }

    fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
        let mut renames = Vec::new();
        use_renames(&u.tree, &mut renames);
        for (ident, alias) in renames {
            if let Some(ep) = ENTRY_POINTS
                .iter()
                .find(|e| !e.method_call && ident == e.callee)
            {
                self.record_unreadable(
                    ep.callee,
                    alias.span().start().line,
                    format!(
                        "`{}` is imported as `{alias}`, and a call through the alias is not \
                         read; import it under its own name",
                        ep.callee
                    ),
                );
            }
        }
    }

    fn visit_expr_path(&mut self, p: &'ast syn::ExprPath) {
        // Reached only where a path is NOT called: a call's callee is consumed
        // by `visit_expr_call`. A free entry point by any path, or a method one
        // by a qualified path (`Self::sdk_request`, `AppDispatcher::dispatch`),
        // used as a value is a call made elsewhere with arguments never seen.
        if let Some(last) = p.path.segments.last() {
            let name = last.ident.to_string();
            if let Some(ep) = ENTRY_POINTS
                .iter()
                .find(|e| e.callee == name && (!e.method_call || qualified(p)))
            {
                self.record_unreadable(
                    ep.callee,
                    last.ident.span().start().line,
                    format!(
                        "`{}` names an entry point as a value, so its arguments are never seen",
                        source_of(p)
                    ),
                );
            }
        }
        visit::visit_expr_path(self, p);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        let Some(callee) = mentions_entry(mac.tokens.clone()) else {
            return;
        };
        match mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated) {
            Ok(exprs) => {
                for e in &exprs {
                    Visit::visit_expr(self, e);
                }
            }
            Err(_) => {
                let line = mac
                    .path
                    .segments
                    .last()
                    .map_or(0, |s| s.ident.span().start().line);
                self.record_unreadable(
                    callee,
                    line,
                    format!(
                        "an entry-point call inside `{}!`, whose body does not parse as \
                         expressions",
                        macro_name(mac)
                    ),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------

/// A path with a qualifier: `a::f`, `Type::f`, `<T as Tr>::f`.
fn qualified(p: &syn::ExprPath) -> bool {
    p.qself.is_some() || p.path.segments.len() >= 2
}

/// A path that names a free fn: one segment, or a module path (`crate::f`,
/// `super::f`, `self::f`, `module::f`); not `Type::f`, `Self::f` or
/// `<T as Tr>::f`. A type is told from a module by case, as Rust's naming
/// lints spell them.
fn names_free_fn(p: &syn::ExprPath) -> bool {
    if p.qself.is_some() {
        return false;
    }
    match p.path.segments.iter().rev().nth(1) {
        None => true,
        // `crate`, `super`, `self` and every module name are lowercase.
        Some(q) => q
            .ident
            .to_string()
            .starts_with(|c: char| c.is_ascii_lowercase() || c == '_'),
    }
}

/// Every `name as alias` in a `use` tree.
fn use_renames(tree: &syn::UseTree, out: &mut Vec<(String, syn::Ident)>) {
    match tree {
        syn::UseTree::Path(p) => use_renames(&p.tree, out),
        syn::UseTree::Group(g) => {
            for t in &g.items {
                use_renames(t, out);
            }
        }
        syn::UseTree::Rename(r) => out.push((r.ident.to_string(), r.rename.clone())),
        syn::UseTree::Name(_) | syn::UseTree::Glob(_) => {}
    }
}

fn is_verb(s: &str) -> bool {
    matches!(
        s,
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS"
    )
}

/// A path read from a literal or a `format!` template: it must start with `/`.
pub(super) fn literal_path(text: &str, what: &str) -> Comp {
    if text.starts_with('/') {
        Comp::Values(vec![compared_path(text)])
    } else {
        Comp::Unreadable(format!("{what} `{text}` does not start with `/`"))
    }
}

/// Every part must read; the values are their union.
fn union(parts: Vec<Comp>) -> Comp {
    let mut values = BTreeSet::new();
    let mut why = Vec::new();
    for part in parts {
        match part {
            Comp::Values(v) => values.extend(v),
            Comp::Param(p) => why.push(format!("the parameter `{p}` in one branch")),
            Comp::Absent => why.push("no value in one branch".to_string()),
            Comp::Unreadable(w) => why.push(w),
        }
    }
    if why.is_empty() {
        Comp::Values(values.into_iter().collect())
    } else {
        Comp::Unreadable(why.join("; "))
    }
}

/// A short name for an expression's shape, cheap even for a large one.
fn describe(e: &Expr) -> String {
    match e {
        Expr::Call(c) => match &*c.func {
            Expr::Path(p) => format!(
                "a call of `{}`",
                p.path
                    .segments
                    .last()
                    .map(|s| s.ident.to_string())
                    .unwrap_or_default()
            ),
            _ => "a call".to_string(),
        },
        Expr::MethodCall(m) => format!("a `.{}(…)` call", m.method),
        Expr::Macro(m) => format!("a `{}!`", macro_name(&m.mac)),
        Expr::Field(_) => "a field".to_string(),
        Expr::Reference(_) => "a `&mut`".to_string(),
        Expr::Lit(_) => "a non-string literal".to_string(),
        _ => "an expression".to_string(),
    }
}
