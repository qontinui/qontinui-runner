//! `format!` templates read as paths, and values read as queries.
//!
//! A query is appended to a path in one of two places: where the path has no
//! `?` yet, the value must START the query (`""`, `String::new()`, `?…`);
//! only after an existing `?` may it CONTINUE one (`&…`). An `&…` value
//! appended to a path with no `?` changes its last segment
//! (`/control/snapshot&a=1`), so the reader never takes it for a query there.

use super::reader::{literal_path, Reader, CONVERSIONS};
use super::site::Comp;
use super::syntax::{let_patterns, macro_name, peel};
use syn::punctuated::Punctuated;
use syn::{Expr, ExprLit, Lit, Stmt, Token};

/// A piece of a `format!` template.
#[derive(Debug, PartialEq, Eq)]
enum Piece {
    /// Literal text, `{{` / `}}` escapes unescaped.
    Text(String),
    /// A placeholder: what names its argument (`""`, `"0"`, `"name"`), and
    /// the format spec after its `:` (empty when there is none).
    Placeholder { arg: String, spec: String },
}

/// Where a placeholder's value comes from.
enum FormatArg<'a> {
    Expr(&'a Expr),
    /// An inline-captured local (`{path}` with no `path = …` argument).
    Captured(String),
    Missing(String),
}

/// What a value appended to a `let mut` local (`push_str`, `+=`) does to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Append {
    /// `?…`: starts the query, or adds to one; the path is unchanged either
    /// way.
    StartsQuery,
    /// `&…`: continues a query, so it leaves the path unchanged only when
    /// the local holds a `?` already.
    ContinuesQuery,
}

/// What appending `e` does, when its leading text is known: a string
/// literal, or a `format!` whose literal template starts with `?` / `&`.
pub(super) fn append_kind(e: &Expr) -> Option<Append> {
    let text = leading_text(peel(e))?;
    if text.starts_with('?') {
        Some(Append::StartsQuery)
    } else if text.starts_with('&') {
        Some(Append::ContinuesQuery)
    } else {
        None
    }
}

/// Whether `e` is known to hold a `?`: a string literal, `String::from` of
/// one, or a `format!` whose template's own text has one, through `&` and
/// the no-argument conversions.
pub(super) fn has_query_mark(e: &Expr) -> bool {
    match peel(e) {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => s.value().contains('?'),
        Expr::MethodCall(m)
            if m.args.is_empty() && CONVERSIONS.contains(&m.method.to_string().as_str()) =>
        {
            has_query_mark(&m.receiver)
        }
        Expr::Call(c) => string_from(c).is_some_and(has_query_mark),
        Expr::Macro(m) if macro_name(&m.mac) == "format" => {
            format_template(&m.mac).is_some_and(|(t, _)| {
                template_pieces(&t)
                    .iter()
                    .any(|p| matches!(p, Piece::Text(text) if text.contains('?')))
            })
        }
        _ => false,
    }
}

impl Reader<'_> {
    pub(super) fn eval_format(&mut self, mac: &syn::Macro) -> Comp {
        let Some((template, args)) = format_template(mac) else {
            return Comp::Unreadable(
                "a format! whose arguments do not parse or whose template is not a literal"
                    .to_string(),
            );
        };
        let pieces = template_pieces(&template);
        // `{:.*}` takes TWO arguments (precision, then value), so the n-th
        // `{}` is no longer the n-th argument.
        if pieces
            .iter()
            .any(|p| matches!(p, Piece::Placeholder { spec, .. } if spec.contains(".*")))
        {
            return Comp::Unreadable(format!(
                "format! template `{template}` has a `.*` precision, which takes two \
                 arguments, so which argument each placeholder takes is not read"
            ));
        }
        if template.starts_with('/') {
            return self.eval_path_template(&template, &pieces, &args);
        }
        // A placeholder followed by a query: the query is appended to a path
        // that is that placeholder's argument. That argument is read as a
        // path with its own query dropped, so whether it holds a `?` is not
        // known: only a `?…` query may follow it. A format spec (`{:?}`,
        // `{:>9}`) changes the text, so the argument is no longer the path.
        if let [Piece::Placeholder { arg, spec }, rest @ ..] = pieces.as_slice() {
            let query = match rest {
                [] => true,
                [Piece::Text(t), ..] => t.starts_with('?'),
                [Piece::Placeholder { .. }, ..] => false,
            };
            if query && !spec.is_empty() {
                return Comp::Unreadable(format!(
                    "format! template `{template}` formats its path with a spec, so the text \
                     sent is not the argument"
                ));
            }
            if query {
                return match format_arg(arg, 0, &args) {
                    FormatArg::Expr(e) => self.eval_path(e),
                    FormatArg::Captured(name) => self.lookup(&name),
                    FormatArg::Missing(why) => Comp::Unreadable(why),
                };
            }
        }
        Comp::Unreadable(format!(
            "format! template `{template}` does not start with `/`, and is not a path \
             placeholder followed by nothing or a `?…` query"
        ))
    }

    /// A `format!` path template (it starts with `/`). Before any `?`, each
    /// segment must be literal text or one whole placeholder, which is taken to
    /// fill that one segment. The one other shape read is a placeholder glued
    /// to the END of the path whose argument starts a query
    /// (`"/control/snapshot{}"`, `qs`): the path is then the text before it.
    /// Any other placeholder glued to text (`/x/{}{}`, `/x/a{}`,
    /// `/x/{}.json`) is unreadable, since a value glued into a segment can
    /// carry `/` and change which route matches; so is a whole-segment one
    /// whose argument does not fill exactly one segment
    /// ([`Reader::segment_fill_problem`]).
    fn eval_path_template(
        &mut self,
        template: &str,
        pieces: &[Piece],
        args: &Punctuated<Expr, Token![,]>,
    ) -> Comp {
        let whole = shape(pieces);
        let Some(seg) = mixed_segment(&whole) else {
            if let Some(why) = self.segment_fill_problem(pieces, args) {
                return Comp::Unreadable(format!("format! template `{template}`: {why}"));
            }
            return literal_path(&whole, "format! template");
        };
        // The trailing-query shape: a placeholder ending the template, glued to
        // text, with no `?` before it.
        if let [head @ .., Piece::Placeholder { arg: last, spec }] = pieces {
            let path = shape(head);
            if !path.contains('?') && !path.ends_with('/') && mixed_segment(&path).is_none() {
                let implicit = pieces
                    .iter()
                    .filter(|p| matches!(p, Piece::Placeholder { arg, .. } if arg.is_empty()))
                    .count()
                    .saturating_sub(1);
                if let Some(why) = self.segment_fill_problem(head, args) {
                    return Comp::Unreadable(format!("format! template `{template}`: {why}"));
                }
                // A spec (`{:?}` quotes a string) changes the text appended.
                let query = spec.is_empty()
                    && match format_arg(last, implicit, args) {
                        FormatArg::Expr(e) => self.reads_as_query(e),
                        FormatArg::Captured(name) => self.local_is_query(&name),
                        FormatArg::Missing(_) => false,
                    };
                if query {
                    return literal_path(&path, "format! template");
                }
                return Comp::Unreadable(format!(
                    "format! template `{template}` glues a placeholder to the end of a path \
                     with no `?`, and its argument does not start a query (`\"\"`, \
                     `String::new()`, `?…`)"
                ));
            }
        }
        Comp::Unreadable(format!(
            "format! template `{template}`: segment `{seg}` mixes a placeholder with text or \
             another placeholder, so the path's segments are not known"
        ))
    }

    /// Why a whole-segment placeholder before the first `?` of `pieces` does
    /// not fill exactly one segment, if one does not: its argument reads as
    /// a query (`""`, `String::new()`, `?…`), which leaves the segment EMPTY
    /// (`findRoute`'s `:param` is `([^/]+)`, so no route takes it), or its
    /// known text holds a `/`, which fills more than one.
    fn segment_fill_problem(
        &mut self,
        pieces: &[Piece],
        args: &Punctuated<Expr, Token![,]>,
    ) -> Option<String> {
        let mut implicit = 0;
        for piece in pieces {
            let arg = match piece {
                Piece::Text(t) if t.contains('?') => return None,
                Piece::Text(_) => continue,
                Piece::Placeholder { arg, .. } => arg,
            };
            let index = implicit;
            if arg.is_empty() {
                implicit += 1;
            }
            let (empty, slash) = match format_arg(arg, index, args) {
                FormatArg::Expr(e) => (
                    self.reads_as_query(e),
                    leading_text(peel(e)).is_some_and(|t| t.contains('/')),
                ),
                FormatArg::Captured(name) => (self.local_is_query(&name), false),
                FormatArg::Missing(_) => (false, false),
            };
            if empty {
                return Some(
                    "a whole-segment placeholder's argument is empty or starts a query, so \
                     the segment it fills is empty"
                        .to_string(),
                );
            }
            if slash {
                return Some(
                    "a whole-segment placeholder's argument holds a `/`, so it fills more \
                     than one segment"
                        .to_string(),
                );
            }
        }
        None
    }

    /// Whether `e` STARTS a query, so it may be appended to a path with no `?`
    /// yet: `""` or `?…` as a literal or `format!` template, `String::new()`,
    /// an `if`/`else` or `match` all of whose branches do, or a `let` local
    /// that does. An `&…` value does not: it only continues a query.
    pub(super) fn reads_as_query(&mut self, e: &Expr) -> bool {
        match e {
            Expr::Reference(r) if r.mutability.is_none() => self.reads_as_query(&r.expr),
            Expr::Paren(p) => self.reads_as_query(&p.expr),
            Expr::Group(g) => self.reads_as_query(&g.expr),
            Expr::MethodCall(m)
                if m.args.is_empty() && CONVERSIONS.contains(&m.method.to_string().as_str()) =>
            {
                self.reads_as_query(&m.receiver)
            }
            Expr::Call(c) if is_string_new(c) => true,
            Expr::Call(c) => string_from(c).is_some_and(|a| self.reads_as_query(a)),
            Expr::If(i) => self.if_reads_as_query(i),
            Expr::Block(b) => match b.block.stmts.as_slice() {
                [Stmt::Expr(tail, None)] => self.reads_as_query(tail),
                _ => false,
            },
            Expr::Match(m) => m.arms.iter().all(|arm| {
                self.push_patterns([&arm.pat]);
                let q = self.reads_as_query(&arm.body);
                self.pop_scope();
                q
            }),
            Expr::Path(p) => p
                .path
                .get_ident()
                .is_some_and(|id| self.local_is_query(&id.to_string())),
            other => leading_text(other).is_some_and(|t| t.is_empty() || t.starts_with('?')),
        }
    }

    fn if_reads_as_query(&mut self, i: &syn::ExprIf) -> bool {
        let Some((_, other)) = &i.else_branch else {
            return false;
        };
        let then = match i.then_branch.stmts.as_slice() {
            [Stmt::Expr(tail, None)] => {
                self.push_patterns(let_patterns(&i.cond));
                let q = self.reads_as_query(tail);
                self.pop_scope();
                q
            }
            _ => false,
        };
        then && self.reads_as_query(other)
    }
}

/// A `format!`'s literal template and all its arguments, template included.
fn format_template(mac: &syn::Macro) -> Option<(String, Punctuated<Expr, Token![,]>)> {
    let args = mac
        .parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
        .ok()?;
    let Some(Expr::Lit(ExprLit {
        lit: Lit::Str(template),
        ..
    })) = args.first()
    else {
        return None;
    };
    Some((template.value(), args))
}

/// The text `e` is known to start with: a string literal's whole value, or a
/// literal `format!` template's (placeholders included, so only a leading
/// `?` / `&` / emptiness is meaningful).
fn leading_text(e: &Expr) -> Option<String> {
    match e {
        Expr::Lit(ExprLit {
            lit: Lit::Str(s), ..
        }) => Some(s.value()),
        Expr::Macro(m) if macro_name(&m.mac) == "format" => format_template(&m.mac).map(|(t, _)| t),
        _ => None,
    }
}

/// `String::new()`.
fn is_string_new(c: &syn::ExprCall) -> bool {
    c.args.is_empty() && call_path_is(c, "new")
}

/// The argument of `String::from(…)`.
fn string_from(c: &syn::ExprCall) -> Option<&Expr> {
    match c.args.first() {
        Some(a) if c.args.len() == 1 && call_path_is(c, "from") => Some(a),
        _ => None,
    }
}

fn call_path_is(c: &syn::ExprCall, f: &str) -> bool {
    let Expr::Path(p) = &*c.func else {
        return false;
    };
    let segs: Vec<String> = p
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    matches!(segs.as_slice(), [ty, name] if ty == "String" && name == f)
}

/// A template's text with every placeholder spelled `{}`.
fn shape(pieces: &[Piece]) -> String {
    pieces
        .iter()
        .map(|p| match p {
            Piece::Text(t) => t.as_str(),
            Piece::Placeholder { .. } => "{}",
        })
        .collect()
}

/// The first segment before any `?` that holds a placeholder but is not
/// exactly one.
fn mixed_segment(path: &str) -> Option<String> {
    let before_query = path.split('?').next().unwrap_or_default();
    before_query
        .split('/')
        .find(|seg| seg.contains('{') && *seg != "{}")
        .map(str::to_string)
}

/// `template` split into text and placeholders, adjacent text merged.
fn template_pieces(template: &str) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' if chars.peek() == Some(&'{') => {
                chars.next();
                text.push('{');
            }
            '}' if chars.peek() == Some(&'}') => {
                chars.next();
                text.push('}');
            }
            '{' => {
                let mut inner = String::new();
                for ch in chars.by_ref() {
                    if ch == '}' {
                        break;
                    }
                    inner.push(ch);
                }
                if !text.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut text)));
                }
                let (arg, spec) = inner.split_once(':').unwrap_or((inner.as_str(), ""));
                pieces.push(Piece::Placeholder {
                    arg: arg.trim().to_string(),
                    spec: spec.to_string(),
                });
            }
            other => text.push(other),
        }
    }
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    pieces
}

/// The argument a placeholder named `head` takes: a named argument
/// (`head = …`) first, then a position (`{0}`, or the `implicit`-th `{}`),
/// else the local `head` the template captures.
fn format_arg<'a>(
    head: &str,
    implicit: usize,
    args: &'a Punctuated<Expr, Token![,]>,
) -> FormatArg<'a> {
    let rest = || args.iter().skip(1);
    if !head.is_empty() {
        let named = rest().find_map(|a| match a {
            Expr::Assign(a) if matches!(&*a.left, Expr::Path(p) if p.path.is_ident(head)) => {
                Some(&*a.right)
            }
            _ => None,
        });
        if let Some(e) = named {
            return FormatArg::Expr(e);
        }
    }
    let index = if head.is_empty() {
        Some(implicit)
    } else {
        head.parse::<usize>().ok()
    };
    match index {
        Some(i) => match rest().filter(|a| !matches!(a, Expr::Assign(_))).nth(i) {
            Some(e) => FormatArg::Expr(e),
            None => FormatArg::Missing(format!("a format! with no positional argument {i}")),
        },
        None => FormatArg::Captured(head.to_string()),
    }
}
