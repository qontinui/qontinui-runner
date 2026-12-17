//! The checks over the crate's production source.

use super::entry_points::{Arg, EntryPoint, ENTRY_POINTS};
use super::exceptions::{
    hand_resolved, HTTP_BINDING_ALIASES, NOT_SDK_ROUTES, OTHER_TYPES_DISPATCH, QUERY_ONLY_WRAPPERS,
};
use super::site::{Comp, Outcome, Site};
use super::syntax::FnDef;
use super::{compact, compared_path, production, sdk_route_for};
use crate::mcp::ui_bridge::sdk_route_table::read_sdk_routes;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;

/// Ratchet floors under what the reader finds, at the counts
/// `the_reader_finds_at_least_its_floors` printed when they were set: a reader
/// that silently stops matching fails here. Raise them when the test says the
/// tree has more; lower them only with the change that removes the sites.
///
/// One-sided on purpose, never `==`: two pull requests that each add a site
/// are each green against a floor, and would combine into a red main against
/// an exact pin.
const MIN_SITES: usize = 173;
const MIN_SENDS: usize = 162;
/// WS-only `try_ws_dispatch` calls (not sites; see the module doc's "Reach").
const MIN_WS_ONLY: usize = 7;

/// `ep`'s definition among `defs` (fns by file).
pub(super) fn def_of<'d>(
    defs: &'d BTreeMap<String, Vec<FnDef>>,
    ep: &EntryPoint,
) -> Result<&'d FnDef, String> {
    let found: Vec<&FnDef> = defs
        .get(ep.defined_in)
        .map(|fns| {
            fns.iter()
                .filter(|f| f.name == ep.callee && f.method == ep.method_call)
                .collect()
        })
        .unwrap_or_default();
    match found.as_slice() {
        [one] => Ok(one),
        _ => Err(format!(
            "{}: {} definitions in src/{} (a {}), expected 1",
            ep.callee,
            found.len(),
            ep.defined_in,
            if ep.method_call { "method" } else { "free fn" }
        )),
    }
}

/// Every forwarder sits in an entry point whose positions and fixed values are
/// exactly what the forwarder passes on, and every non-root entry point
/// forwards somewhere, so its positions are checked this way at least once.
pub(super) fn forwarder_problems(
    sites: &[Site],
    defs: &BTreeMap<String, Vec<FnDef>>,
    entry_points: &[EntryPoint],
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut forwarding = BTreeSet::new();
    for site in sites.iter().filter(|s| s.outcome == Outcome::Forwarder) {
        let Some(ep) = entry_points.iter().find(|e| {
            e.callee == site.func && e.method_call == site.in_method && e.defined_in == site.file
        }) else {
            problems.push(format!(
                "{}: passes a parameter of `{}` on, but `{}` is not in ENTRY_POINTS, so the \
                 values its callers give it are never read. Add it (or inline the value)",
                site.at(),
                site.func,
                site.func
            ));
            continue;
        };
        forwarding.insert(ep.callee);
        let def = match def_of(defs, ep) {
            Ok(def) => def,
            Err(e) => {
                problems.push(e);
                continue;
            }
        };
        for (what, comp, spec) in [
            ("action", &site.action, ep.action),
            ("method", &site.method, ep.method),
            ("path", &site.path, ep.path),
        ] {
            let agrees = match (comp, spec) {
                (Comp::Param(p), Arg::At(j)) => def.params.get(j) == Some(p),
                (Comp::Values(v), Arg::Fixed(f)) => {
                    let f = if what == "path" {
                        compared_path(f)
                    } else {
                        f.to_string()
                    };
                    v.as_slice() == [f]
                }
                (Comp::Absent, Arg::Absent) => true,
                _ => false,
            };
            if !agrees {
                problems.push(format!(
                    "{}: passes {what} {comp:?} on, but ENTRY_POINTS has `{}` take its {what} \
                     as {spec:?} (its parameters: {})",
                    site.at(),
                    ep.callee,
                    def.params.join(", ")
                ));
            }
        }
    }
    for ep in entry_points
        .iter()
        .filter(|e| !e.root && !forwarding.contains(e.callee))
    {
        problems.push(format!(
            "{} is a non-root entry point, but no site inside it forwards a parameter, so \
             its ENTRY_POINTS positions are not checked against its body",
            ep.callee
        ));
    }
    problems
}

/// Every entry-point call in the crate is read: none is unreadable. Needs no
/// ui-bridge checkout.
#[test]
fn every_dispatch_site_is_read() {
    let unreadable: Vec<String> = production()
        .sites
        .iter()
        .filter_map(|s| match &s.outcome {
            Outcome::Unreadable(why) => Some(format!("{}: {why}", s.at())),
            _ => None,
        })
        .collect();
    assert!(
        unreadable.is_empty(),
        "{} dispatch site(s) whose HTTP arm cannot be read from source, so it cannot be \
         checked against UI_BRIDGE_ROUTES. Write the value in a form the reader reads (see \
         mcp/ui_bridge/sdk_http_arm_routes/mod.rs), or add the site to hand_resolved() in \
         sdk_http_arm_routes/exceptions.rs with what it sends:\n  {}",
        unreadable.len(),
        unreadable.join("\n  ")
    );
}

/// Every forwarder is exactly an entry point ([`forwarder_problems`]).
#[test]
fn every_forwarder_is_exactly_an_entry_point() {
    let prod = production();
    let problems = forwarder_problems(&prod.sites, &prod.defs, ENTRY_POINTS);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// Every exception still applies: each [`hand_resolved`] entry matches a site
/// and its evidence still holds, each [`OTHER_TYPES_DISPATCH`] entry matches a
/// call, each [`QUERY_ONLY_WRAPPERS`] fn exists.
#[test]
fn every_exception_still_applies() {
    let prod = production();
    let sites = &prod.sites;
    let mut stale = Vec::new();
    for h in hand_resolved() {
        let used = sites.iter().any(|s| {
            s.hand && s.file == h.file && s.func == h.func && compact(&s.path_arg) == h.path_arg
        });
        if !used {
            stale.push(format!(
                "hand_resolved {} {} `{}` ({}) matches no unreadable site",
                h.file, h.func, h.path_arg, h.why
            ));
        }
        for (file, func, needle) in &h.evidence {
            let holds = prod
                .defs
                .get(*file)
                .into_iter()
                .flatten()
                .any(|d| d.name == *func && d.compact.contains(needle));
            if !holds {
                stale.push(format!(
                    "hand_resolved {}: `{func}` in src/{file} no longer contains `{needle}`, \
                     so what the entry says it sends is unverified",
                    h.func
                ));
            }
        }
    }
    for o in OTHER_TYPES_DISPATCH {
        let matched = prod
            .other_types
            .iter()
            .any(|s| s.file == o.file && s.func == o.func && s.receiver == o.receiver);
        if !matched {
            stale.push(format!(
                "OTHER_TYPES_DISPATCH {} {} `{}` ({}) matches no call",
                o.file, o.func, o.receiver, o.why
            ));
        }
    }
    for w in QUERY_ONLY_WRAPPERS {
        let defined = prod
            .defs
            .get(w.file)
            .into_iter()
            .flatten()
            .any(|d| d.name == w.name && !d.method);
        if !defined {
            stale.push(format!(
                "QUERY_ONLY_WRAPPERS {} ({}): no such fn in src/{}",
                w.name, w.why, w.file
            ));
        }
    }
    assert!(stale.is_empty(), "{}", stale.join("\n"));
}

/// The reader finds at least the floors, and says so when the tree has more.
/// Prints what it read either way.
#[test]
fn the_reader_finds_at_least_its_floors() {
    let prod = production();
    let sites = &prod.sites;
    let sends = sites
        .iter()
        .filter(|s| matches!(s.outcome, Outcome::Sends(_)))
        .count();
    let forwarders = sites
        .iter()
        .filter(|s| s.outcome == Outcome::Forwarder)
        .count();
    let hand = sites.iter().filter(|s| s.hand).count();
    let ws_only = prod.ws_only.len();
    let mut by_file: BTreeMap<&str, usize> = BTreeMap::new();
    for s in sites {
        *by_file.entry(s.file.as_str()).or_default() += 1;
    }
    eprintln!(
        "sdk_http_arm_routes: {} dispatch sites: {sends} read as sends ({hand} of them \
         hand-resolved), {forwarders} forwarders; by file: {by_file:?}; {ws_only} WS-only \
         try_ws_dispatch calls and {} other types' dispatch calls (not sites); {} test-only \
         files not read",
        sites.len(),
        prod.other_types.len(),
        prod.test_only
    );
    assert!(
        sites.len() >= MIN_SITES && sends >= MIN_SENDS && ws_only >= MIN_WS_ONLY,
        "only {} dispatch sites ({sends} read as sends, {ws_only} WS-only calls) found, under \
         the floors {MIN_SITES} ({MIN_SENDS}, {MIN_WS_ONLY}): the reader is likely broken",
        sites.len()
    );
    if sites.len() > MIN_SITES || sends > MIN_SENDS || ws_only > MIN_WS_ONLY {
        // Past libtest's capture, as `read_sdk_routes` writes its skip, so a
        // green run still shows it.
        let _ = writeln!(
            std::io::stderr(),
            "sdk_http_arm_routes: the tree has more than the floors; raise MIN_SITES to {}, \
             MIN_SENDS to {sends} and MIN_WS_ONLY to {ws_only} in \
             src/mcp/ui_bridge/sdk_http_arm_routes/checks.rs",
            sites.len()
        );
    }
}

/// [`ENTRY_POINTS`]' arity and positions are the definitions' own: the action
/// parameter is named `action`, the method one `*method`, the path one `*path`.
/// (A forwarding entry point's positions are also checked exactly, by
/// [`forwarder_problems`].)
#[test]
fn entry_point_argument_positions_match_their_definitions() {
    let defs = &production().defs;
    let mut wrong = Vec::new();
    for ep in ENTRY_POINTS {
        let def = match def_of(defs, ep) {
            Ok(def) => def,
            Err(e) => {
                wrong.push(e);
                continue;
            }
        };
        if def.params.len() != ep.arity {
            wrong.push(format!(
                "{}: arity {} in ENTRY_POINTS, {} in its definition",
                ep.callee,
                ep.arity,
                def.params.len()
            ));
        }
        let named = |i: usize| def.params.get(i).map_or("<none>", String::as_str);
        for (spec, fits, what) in [
            (
                ep.action,
                (|p: &str| p == "action") as fn(&str) -> bool,
                "action",
            ),
            (ep.method, |p: &str| p.ends_with("method"), "method"),
            (ep.path, |p: &str| p.ends_with("path"), "path"),
        ] {
            if let Arg::At(i) = spec {
                if !fits(named(i)) {
                    wrong.push(format!(
                        "{}: its {what} is argument {i}, which is `{}`",
                        ep.callee,
                        named(i)
                    ));
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "ENTRY_POINTS disagrees with the definitions:\n  {}",
        wrong.join("\n  ")
    );
}

/// Every HTTP arm is a `UI_BRIDGE_ROUTES` route, or a [`NOT_SDK_ROUTES`] entry.
#[test]
fn every_sdk_http_arm_is_an_sdk_route() {
    let Some(routes) = read_sdk_routes("every_sdk_http_arm_is_an_sdk_route") else {
        return;
    };
    let mut missing = Vec::new();
    let mut excused = BTreeSet::new();
    for site in &production().sites {
        let Outcome::Sends(sends) = &site.outcome else {
            continue;
        };
        for s in sends {
            if sdk_route_for(&routes, &s.method, &s.path).is_some() {
                continue;
            }
            let known = NOT_SDK_ROUTES.iter().position(|n| {
                n.file == site.file
                    && n.func == site.func
                    && n.method == s.method
                    && n.path == s.path
            });
            match known {
                Some(i) => {
                    excused.insert(i);
                }
                None => missing.push(format!("{}: {} {}", site.at(), s.method, s.path)),
            }
        }
    }
    assert!(
        missing.is_empty(),
        "{} runner HTTP arm(s) ask the app for a path no UI_BRIDGE_ROUTES entry serves \
         (ui-bridge/packages/ui-bridge/src/server/types.ts); an HTTP-transport app answers \
         404. Point each at the SDK route that serves its action, or, if none \
         unambiguously does, list it in NOT_SDK_ROUTES with the reason:\n  {}",
        missing.len(),
        missing.join("\n  ")
    );
    let stale: Vec<String> = NOT_SDK_ROUTES
        .iter()
        .enumerate()
        .filter(|(i, _)| !excused.contains(i))
        .map(|(_, n)| format!("{} {} {} {}", n.file, n.func, n.method, n.path))
        .collect();
    assert!(
        stale.is_empty(),
        "NOT_SDK_ROUTES entries that excuse nothing (the sender moved, or the SDK now serves \
         the path); delete them:\n  {}",
        stale.join("\n  ")
    );
}

/// A site's WS action is the `handler` of the SDK route its HTTP path hits, or
/// an [`HTTP_BINDING_ALIASES`] pair. HTTP-only sites carry no action and are
/// not compared (see the module doc's "Reach").
#[test]
fn every_ws_action_is_its_http_routes_handler() {
    let Some(routes) = read_sdk_routes("every_ws_action_is_its_http_routes_handler") else {
        return;
    };
    let mut mismatched = Vec::new();
    let mut aliased = BTreeSet::new();
    for site in &production().sites {
        let Outcome::Sends(sends) = &site.outcome else {
            continue;
        };
        for s in sends {
            let Some(action) = s.action.as_deref() else {
                continue;
            };
            // A path no route serves is every_sdk_http_arm_is_an_sdk_route's to report.
            let Some(route) = sdk_route_for(&routes, &s.method, &s.path) else {
                continue;
            };
            let handler = route.handler.as_deref().unwrap_or("<no handler>");
            if handler == action {
                continue;
            }
            match HTTP_BINDING_ALIASES
                .iter()
                .position(|(a, h, _)| *a == action && *h == handler)
            {
                Some(i) => {
                    aliased.insert(i);
                }
                None => mismatched.push(format!(
                    "{}: WS `{action}` but HTTP {} {} is `{handler}` ({})",
                    site.at(),
                    s.method,
                    s.path,
                    route.path
                )),
            }
        }
    }
    assert!(
        mismatched.is_empty(),
        "{} site(s) ask the two transports for different things: the WS action is not the \
         handler of the SDK route the HTTP arm hits. Make them name one handler, or list a \
         genuine HTTP binding in HTTP_BINDING_ALIASES:\n  {}",
        mismatched.len(),
        mismatched.join("\n  ")
    );
    let stale: Vec<String> = HTTP_BINDING_ALIASES
        .iter()
        .enumerate()
        .filter(|(i, _)| !aliased.contains(i))
        .map(|(_, (a, h, _))| format!("{a} -> {h}"))
        .collect();
    assert!(
        stale.is_empty(),
        "HTTP_BINDING_ALIASES entries no site uses; delete them:\n  {}",
        stale.join("\n  ")
    );
}
