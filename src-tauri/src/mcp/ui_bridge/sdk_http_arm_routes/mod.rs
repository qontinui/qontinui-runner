//! Every HTTP arm the runner sends to a connected app is a route the ui-bridge
//! SDK serves, and asks the app for what its WebSocket arm asks for.
//!
//! # Why
//!
//! The runner reaches a connected app through a few entry points
//! ([`entry_points::ENTRY_POINTS`]). The two-arm ones (`dispatch_app_request`
//! and its `_typed` / `_action[_typed]` / `_by_id` / `_with` twins,
//! `AppDispatcher::dispatch[_active]`) carry a WebSocket action AND an HTTP
//! `(method, path)`; the HTTP-only ones (`sdk_request`,
//! `AppDispatcher::dispatch_active_http`, exploration's
//! `SdkTransport::sdk_request`) carry the pair alone. The pair is what an
//! HTTP-transport app is asked for, and nothing compared it with what the SDK
//! serves: `/control/wait-for-element`, `/control/batch-action` and
//! `/control/batch` were sent to routes no SDK has until runner 25e0135ca
//! deleted them, and five more senders were found when this test landed.
//! `scripts/validate-ws-actions.mjs` checks the WS action NAMES against
//! ui-bridge's `relay-handlers.ts`; the runner's CI `test` job runs it and its
//! unit tests (ui-bridge's runner-contract workflow runs only its
//! `--check-doc` mode, which compares the generated vocabulary doc and checks
//! no names). This is a cargo test, so the same job runs it with the
//! ui-bridge sibling checked out.
//!
//! # What is compared
//!
//! The URL is `app.url + base_path + http_path` (`app_dispatch.rs`: `dispatch`
//! and `http_dispatch_inner`), and an SDK server strips its own mount before
//! matching (`standalone.ts`: `basePath`, then `findRoute`). So the runner's
//! `http_path` is compared with an entry's `path` as both stand: neither side
//! carries a prefix. Matching is `findRoute`'s ([`sdk_route_for`]): same
//! method, same segment count, an SDK `:param` takes any NON-EMPTY segment
//! (`findRoute` compiles it to `([^/]+)`) and every other segment is equal,
//! and the FIRST entry in table order wins. A runner placeholder (`{}`,
//! `{id}`) matches only an SDK `:param`, and is taken to fill exactly one
//! segment. A `?query` is dropped.
//!
//! A site that names a WS action must name the `handler` of the entry its HTTP
//! path hits, so both arms ask for the same thing: the class of the old
//! `getElementReactState`-over-WS / `/control/element/{id}/state`-over-HTTP
//! split in `handle_element_state`.
//!
//! # How a site is read
//!
//! Every `.rs` file under `src/` that names an entry point in any spelling
//! (a free one anywhere, a method one after `.` or `::`; [`prefilter`]) is
//! parsed with `syn` ([`reader`], with [`templates`] for `format!` paths and
//! queries, [`mutations`] for a `let mut` local's later changes and
//! [`syntax`] for the shared tree helpers; what a site is lives in
//! [`site`]). `#[cfg(test)]`
//! items (a `use` included), test fns, `#![cfg(test)]` files and files only a
//! test build compiles (reached from the crate roots through a
//! `#[cfg(test)] mod x;` and through no other edge, `#[path]` resolved as
//! rustc does; [`module_tree`]) are skipped; everything else is read,
//! whichever file it is in, a file whose module edge cannot be placed with
//! certainty included.
//!
//! The files are read from disk when the test runs, not with `include_str!`
//! as `sdk_contract_pins` does: the reader walks every file under `src/`,
//! which no fixed list of `include_str!`s can. So it checks the tree on disk,
//! which in CI is the tree under test; locally, an edit made after the build is
//! read by the next run.
//!
//! A SITE is a call whose callee name, call shape (free fn or method) and
//! argument count match an entry point; the compiler fixes those for the real
//! callees, so none is missed, and a same-shaped call of something else is
//! read and fails loudly rather than passing, until
//! [`exceptions::OTHER_TYPES_DISPATCH`] names
//! it by its receiver (`RelayRegistry::dispatch` shares `AppDispatcher::
//! dispatch`'s five arguments). A free entry point is read by its name or
//! through a module path (`super::sdk_request(…)`). A method entry point
//! called by path (`AppDispatcher::dispatch(&d, …)`,
//! `<T as Tr>::dispatch_active(…)`: its arity plus the receiver), one named
//! by a qualified path without being called (`.map(Self::sdk_request)`), a
//! free one used as a value, and a free one imported under another name
//! (`use … as`) are unreadable sites, never skipped. Its method must be a
//! `Method::<VERB>` and its action a string literal. Its path must be one of:
//!
//! - a string literal, through `&`, `.to_string()`, `.to_owned()`, `.into()`,
//!   `.as_str()`, `.clone()` or `String::from(…)` if at all;
//! - a `format!` whose template starts with `/` and, before any `?`, has only
//!   literal segments and whole-segment placeholders (`/x/{}/y`; each `{…}`
//!   fills one segment, so an argument that is empty or starts a query, or
//!   whose known text holds a `/`, is unreadable). A placeholder glued to the
//!   END of the path is read only when its argument STARTS a query (`""`,
//!   `String::new()`, a `?…` literal or `format!`, or an `if`/`match`/local
//!   that is one of these; an `&…` value only continues a query, so glued to a
//!   path with no `?` it changes the last segment), and the path is then the
//!   text before it; otherwise `/x/{}{}`, `/x/a{}`, and always `/x/{}.json` and
//!   any other mixed segment, are unreadable. A template with a `.*`
//!   precision (`{:.*}` takes two arguments) is unreadable ([`templates`]);
//! - a `format!` whose template is a placeholder followed by nothing or a
//!   `?…` query, whose argument is then read as a path: a named argument
//!   (`p = …`) first, then a positional one (`{0}`, `{}`), else the local the
//!   template captures;
//! - a call of an [`exceptions::QUERY_ONLY_WRAPPERS`] fn, whose first argument
//!   is read;
//! - an `if` / `else` or `match` each of whose branches is one of these;
//! - a local bound by `let` in an enclosing scope, read from its initializer.
//!   Scopes and shadowing are followed, including `if let`, `while let`,
//!   `match`-arm, closure and `for` patterns (a name bound by a pattern is
//!   unreadable). A `let mut` local's later mutations are read too: a
//!   reassignment must itself be readable where it stands, so a name it uses
//!   that was rebound after the `let` (a later `let`, an `if let` binding, …)
//!   makes it unreadable; a `+=` or `push_str` may only append a `?…` query,
//!   or an `&…` one to a local never reassigned whose initializer holds a
//!   `?`; and anything else that can change it makes it unreadable: `&mut`
//!   of it or of a place rooted at it (`&mut *x`, `&mut x[..]`), an `=` or
//!   `+=` through such a place, any method call on such a place outside an
//!   allowlist of reading methods (`write_str`, `clone_from`, `as_mut_str`,
//!   `x[..].make_ascii_lowercase()` included), `write!(x, …)`, `x` as a bare
//!   argument of a macro outside an allowlist of reading macros, a
//!   destructuring assignment naming it, and a `ref mut` binding of it. In a
//!   macro body that does not parse as expressions (`tokio::select!`) the
//!   same shapes are looked for in the tokens, and `x` as the whole first
//!   argument of any macro nested there counts as a change.
//!
//! A value that is a parameter of the enclosing fn makes the site a FORWARDER.
//! The enclosing fn must then be an entry point itself, whose
//! [`entry_points::Arg`] for that value is exactly that parameter's position,
//! and whose `Fixed` values are exactly the ones the site passes
//! ([`checks::forwarder_problems`]). So a forwarder's callers are sites of
//! their own, read at positions checked against the code.
//!
//! Anything else is UNREADABLE and fails `every_dispatch_site_is_read` by
//! `file:line`, unless [`exceptions::hand_resolved`] states what that site
//! sends (each statement tied to the code it describes). An entry-point call
//! inside a macro is read when the macro's body parses as comma-separated
//! expressions, and is unreadable when it does not; an entry point named
//! anywhere but a call is unreadable. Nothing is skipped silently.
//!
//! # Reach, stated so it is not trusted past it
//!
//! - **Only what safe Rust can do to a local path, in syntax it can see.**
//!   The mutations read are those ordinary safe code makes to a local
//!   `String` or `&str` path binding. An `unsafe` write, a raw pointer,
//!   interior mutability (a `RefCell<String>`, a `Mutex<String>`) and a
//!   macro's expansion changing a local it was not passed by name are out of
//!   scope.
//! - **WS-only dispatches are not sites.** `try_ws_dispatch` and
//!   `AppDispatcher::dispatch_websocket[_pinned]` have no HTTP arm. A
//!   `try_ws_dispatch` caller that falls through to HTTP does so through a
//!   separate HTTP-only site, which is read and route-checked but carries no
//!   action, so the WS-action check does not apply to it, and must not: five of
//!   those callers (`handle_elements`, `handle_components`, `handle_component`,
//!   `handle_workflows`, `handle_state_snapshot`) synthesize their answer from
//!   a WS `getControlSnapshot`, while their HTTP fallthrough asks the route
//!   that answers directly, so the two arms differ by design. The clipboard
//!   handlers fall through to the system clipboard, not to HTTP. The test
//!   prints how many `try_ws_dispatch` calls it saw and holds a floor under
//!   that count.
//! - **A request built without an entry point is not read.** The
//!   `SdkTransport` impl in `sdk_client.rs` formats its own URL; it is reached
//!   through `.sdk_request` calls, which are read, but a hand-built `reqwest`
//!   call to an app URL is invisible here.

#![cfg(test)]

mod checks;
mod entry_points;
mod exceptions;
mod module_tree;
mod module_tree_tests;
mod mutations;
mod reader;
mod reader_tests;
mod site;
mod syntax;
mod templates;

use super::sdk_route_table::{canonicalise_path, SdkRoute};
use regex::Regex;
use site::{FileRead, Outcome, Site};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use syntax::FnDef;

/// One HTTP request a site makes, in compared form: the query dropped and
/// every whole-segment placeholder spelled `{}`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HttpCall {
    method: String,
    path: String,
    action: Option<String>,
}

fn http_call(method: &str, path: &str, action: Option<&str>) -> HttpCall {
    HttpCall {
        method: method.to_string(),
        path: compared_path(path),
        action: action.map(str::to_string),
    }
}

/// `path` as it is compared: the query dropped, placeholders `{}`.
fn compared_path(path: &str) -> String {
    canonicalise_path(path.split('?').next().unwrap_or_default())
}

/// The entry `findRoute` (`standalone.ts`) would pick for `method` + `path`:
/// the first in table order with the same method and segment count whose
/// every segment is equal, or a `:param` facing a non-empty segment
/// (`findRoute`'s `([^/]+)`: `/x/` is not `/x/:id`). A runner `{}`
/// placeholder therefore matches only a `:param`.
fn sdk_route_for<'a>(routes: &'a [SdkRoute], method: &str, path: &str) -> Option<&'a SdkRoute> {
    let want: Vec<&str> = path.split('/').collect();
    routes.iter().find(|r| {
        let have: Vec<&str> = r.path.split('/').collect();
        r.method == method
            && have.len() == want.len()
            && have
                .iter()
                .zip(&want)
                .all(|(h, w)| (h.starts_with(':') && !w.is_empty()) || h == w)
    })
}

/// What the reader found in the crate's production source.
struct Production {
    /// Every site, [`exceptions::hand_resolved`] applied, in file then line order.
    sites: Vec<Site>,
    /// The calls [`exceptions::OTHER_TYPES_DISPATCH`] says are not sites.
    other_types: Vec<Site>,
    /// `file:line fn` of each WS-only `try_ws_dispatch` call.
    ws_only: Vec<String>,
    /// How many files under `src/` only a test build compiles (not read).
    test_only: usize,
    /// The fns of every parsed file, by file (relative to `src/`).
    defs: BTreeMap<String, Vec<FnDef>>,
}

/// The crate's production source, read once per test binary.
fn production() -> &'static Production {
    static PRODUCTION: OnceLock<Production> = OnceLock::new();
    PRODUCTION.get_or_init(read_production)
}

/// Which files are parsed: those naming an entry point in ANY spelling, so
/// a file that calls one, or names one as a value, is never left out. A free
/// callee (and the WS-only one) is matched anywhere it appears, a `use … as`
/// included; a method-only callee can be named only after `.` or `::`, which
/// keeps `dispatch` from matching every file that says the word. A false hit
/// only costs a parse.
fn prefilter() -> Regex {
    let mut alternatives: Vec<String> = Vec::new();
    for ep in entry_points::ENTRY_POINTS {
        let free = entry_points::ENTRY_POINTS
            .iter()
            .any(|e| e.callee == ep.callee && !e.method_call);
        let alt = if free {
            regex::escape(ep.callee)
        } else {
            format!(r"(?:\.|::)\s*{}\b", regex::escape(ep.callee))
        };
        if !alternatives.contains(&alt) {
            alternatives.push(alt);
        }
    }
    alternatives.push(regex::escape(entry_points::WS_ONLY));
    Regex::new(&alternatives.join("|")).expect("the prefilter regex compiles")
}

fn read_production() -> Production {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let names = prefilter();
    let mut files = BTreeMap::new();
    for entry in walkdir::WalkDir::new(&root).sort_by_file_name() {
        let entry = entry.unwrap_or_else(|e| panic!("walking {}: {e}", root.display()));
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let src = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path)
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        files.insert(rel, src);
    }
    let test_only = module_tree::test_only_files(&files);
    let mut sites = Vec::new();
    let mut ws_only = Vec::new();
    let mut defs = BTreeMap::new();
    for (rel, src) in &files {
        if test_only.contains(rel) || !names.is_match(src) {
            continue;
        }
        let FileRead {
            sites: file_sites,
            ws_only: file_ws_only,
        } = reader::read_source(rel, src).unwrap_or_else(|e| {
            panic!("src/{rel} does not parse with syn, so its sites cannot be read: {e}")
        });
        sites.extend(file_sites);
        ws_only.extend(file_ws_only);
        let file_defs = syntax::fn_defs(src)
            .unwrap_or_else(|e| panic!("src/{rel} does not parse with syn: {e}"));
        defs.insert(rel.clone(), file_defs);
    }
    let (other_types, mut sites): (Vec<Site>, Vec<Site>) = sites.into_iter().partition(|s| {
        exceptions::OTHER_TYPES_DISPATCH.iter().any(|o| {
            s.callee == "dispatch"
                && o.file == s.file
                && o.func == s.func
                && o.receiver == s.receiver
        })
    });
    let hand = exceptions::hand_resolved();
    for site in &mut sites {
        if !matches!(site.outcome, Outcome::Unreadable(_)) {
            continue;
        }
        let arg = compact(&site.path_arg);
        if let Some(h) = hand
            .iter()
            .find(|h| h.file == site.file && h.func == site.func && h.path_arg == arg)
        {
            site.outcome = Outcome::Sends(h.sends.clone());
            site.hand = true;
        }
    }
    Production {
        sites,
        other_types,
        ws_only,
        test_only: test_only.len(),
        defs,
    }
}

/// `s` with every whitespace character removed.
fn compact(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}
