//! The ui-bridge SDK's route table, `UI_BRIDGE_ROUTES` in
//! `ui-bridge/packages/ui-bridge/src/server/types.ts`, read for tests.
//!
//! Shared by the two tests that compare the runner with that table, so they
//! cannot disagree about what the SDK serves:
//!
//! * `manifest_drift_tests::sdk_manifest_routes_are_exposed_by_runner`
//!   (`mod.rs`) — every SDK route is exposed by the runner;
//! * `sdk_http_arm_routes` — every HTTP arm the runner's `/sdk/` layer sends
//!   to an app is an SDK route.

#![cfg(test)]

use std::io::Write;
use std::path::PathBuf;

/// Where the SDK's `types.ts` is expected, relative to `src-tauri/`: the
/// ui-bridge checkout beside qontinui-runner (CI checks it out there; see
/// `.github/workflows/ci.yml`). `sdk_contract_pins` spells the same literal
/// on purpose, so a moved path turns one of the two red.
pub(super) const SDK_TYPES_RELATIVE: &str =
    "../../ui-bridge/packages/ui-bridge/src/server/types.ts";

/// One `UI_BRIDGE_ROUTES` entry. `path` is the SDK's own form: relative to
/// the app's ui-bridge mount, with `:param` segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SdkRoute {
    pub method: String,
    pub path: String,
    /// The `UIBridgeServerHandlers` key the route calls; `None` when the
    /// entry names none.
    pub handler: Option<String>,
}

pub(super) fn sdk_types_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(SDK_TYPES_RELATIVE)
}

/// The SDK's routes in table order, or `None` when `types.ts` is unreadable:
/// the sibling checkout is a dev-tree convention, so the calling test skips.
///
/// The skip is written to the process's stderr handle rather than with
/// `eprintln!`, which libtest captures for a passing test and so would hide
/// that the test asserted nothing. Under CI an absent checkout is a failure
/// of its own: `sdk_contract_pins::sdk_sibling_checkout_is_present_and_parseable`.
pub(super) fn read_sdk_routes(test_name: &str) -> Option<Vec<SdkRoute>> {
    let path = sdk_types_path();
    match std::fs::read_to_string(&path) {
        Ok(src) => Some(parse_sdk_routes(&src)),
        Err(e) => {
            let _ = writeln!(
                std::io::stderr(),
                "skip {test_name}: {} unreadable ({e}); nothing was checked",
                path.display()
            );
            None
        }
    }
}

/// Parse `UI_BRIDGE_ROUTES` out of `types.ts` source, in table order. Panics
/// when the array is absent or unbalanced: a readable file that cannot answer
/// is a broken parse, never a skip.
pub(super) fn parse_sdk_routes(src: &str) -> Vec<SdkRoute> {
    // Bracket-balanced extraction of the UI_BRIDGE_ROUTES = [ ... ];
    // block. A simple regex on the whole file would fight the nested
    // object braces; restricting subsequent entry-scanning to the array
    // body avoids accidentally matching unrelated `{ method: ... }`
    // shapes elsewhere in the file (e.g. example snippets in JSDoc).
    let array_start_re =
        regex::Regex::new(r"export\s+const\s+UI_BRIDGE_ROUTES[^=]*=\s*\[").unwrap();
    let body_start = array_start_re
        .find(src)
        .expect("UI_BRIDGE_ROUTES = [ … ] not found in SDK types.ts")
        .end();
    let mut depth = 1usize;
    let mut body_end = None;
    for (i, b) in src.bytes().enumerate().skip(body_start) {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    body_end = Some(i);
                    break;
                }
            }
            _ => {}
        }
    }
    let array_body = body_end
        .and_then(|end| src.get(body_start..end))
        .expect("UI_BRIDGE_ROUTES array body not balanced — regex/scan logic bug");

    // Within the array body, scrape each entry's method and path. Entries
    // can span multiple lines (multiline `{ method: …, path: …, … }`) so
    // match each field independently per `{ … }` chunk rather than insisting
    // on a same-line pair. A chunk without a method or a path is not a route.
    let entry_re = regex::Regex::new(r"(?s)\{[^{}]*\}").unwrap();
    let method_re = regex::Regex::new(r#"method:\s*'([A-Z]+)'"#).unwrap();
    let path_re = regex::Regex::new(r#"path:\s*'([^']+)'"#).unwrap();
    let handler_re = regex::Regex::new(r#"handler:\s*'([^']+)'"#).unwrap();
    entry_re
        .find_iter(array_body)
        .filter_map(|entry| {
            let chunk = entry.as_str();
            Some(SdkRoute {
                method: method_re.captures(chunk)?[1].to_string(),
                path: path_re.captures(chunk)?[1].to_string(),
                handler: handler_re.captures(chunk).map(|c| c[1].to_string()),
            })
        })
        .collect()
}

/// Canonicalise a path so SDK `:id` and runner `{id}` placeholders compare
/// equal. Strip the placeholder *name* too — axum routes by position, not
/// by binding name, so `{run_id}` vs `{runId}` are the same route
/// structurally and would otherwise generate spurious "drift" entries.
pub(super) fn canonicalise_path(path: &str) -> String {
    path.split('/')
        .map(|seg| {
            let is_axum = seg.starts_with('{') && seg.ends_with('}') && seg.len() >= 2;
            let is_express = seg.starts_with(':');
            if is_axum || is_express {
                "{}".to_string()
            } else {
                seg.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[test]
fn parse_keeps_table_order_and_reads_each_field() {
    let src = r#"
        // { method: 'GET', path: '/not-in-the-array', handler: 'decoy' }
        export const UI_BRIDGE_ROUTES: RouteDefinition[] = [
          { method: 'GET', path: '/control/element/:id/state', handler: 'getElementState' },
          {
            method: 'POST',
            path: '/control/find',
            params: ['id'],
            handler: 'find',
          },
          { method: 'GET', path: '/no-handler' },
          { path: '/no-method', handler: 'x' },
        ];
    "#;
    let routes = parse_sdk_routes(src);
    let got: Vec<(&str, &str, Option<&str>)> = routes
        .iter()
        .map(|r| (r.method.as_str(), r.path.as_str(), r.handler.as_deref()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("GET", "/control/element/:id/state", Some("getElementState")),
            ("POST", "/control/find", Some("find")),
            ("GET", "/no-handler", None),
        ]
    );
}
