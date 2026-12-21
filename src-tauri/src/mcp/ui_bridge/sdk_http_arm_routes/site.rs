//! What a site is: the three values read off it, and what it sends.

use super::{http_call, HttpCall};
use std::collections::BTreeSet;

// ---------------------------------------------------------------------------
// What a site reads
// ---------------------------------------------------------------------------

/// One of a site's three values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Comp {
    /// Read: every value it can take (a path's in compared form).
    Values(Vec<String>),
    /// A parameter of the enclosing fn, by name.
    Param(String),
    /// The entry point carries none.
    Absent,
    Unreadable(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Sends(Vec<HttpCall>),
    /// At least one value is a parameter of the enclosing fn.
    Forwarder,
    Unreadable(String),
}

#[derive(Debug, Clone)]
pub(super) struct Site {
    /// Relative to `src/`.
    pub(super) file: String,
    pub(super) line: usize,
    /// The enclosing fn, empty outside any.
    pub(super) func: String,
    /// The enclosing fn takes `self`.
    pub(super) in_method: bool,
    pub(super) callee: &'static str,
    /// A method call's receiver, whitespace removed; empty for a free call.
    pub(super) receiver: String,
    /// The path argument's source, empty where the entry point fixes the path.
    pub(super) path_arg: String,
    pub(super) action: Comp,
    pub(super) method: Comp,
    pub(super) path: Comp,
    pub(super) outcome: Outcome,
    /// The outcome is [`super::exceptions::hand_resolved`]'s.
    pub(super) hand: bool,
}

impl Site {
    pub(super) fn at(&self) -> String {
        let func = if self.func.is_empty() {
            "<outside any fn>"
        } else {
            self.func.as_str()
        };
        format!("{}:{} {func} ({}(…))", self.file, self.line, self.callee)
    }
}

pub(super) fn outcome_of(action: &Comp, method: &Comp, path: &Comp) -> Outcome {
    let comps = [("action", action), ("method", method), ("path", path)];
    let unreadable: Vec<String> = comps
        .iter()
        .filter_map(|(what, c)| match c {
            Comp::Unreadable(why) => Some(format!("{what}: {why}")),
            _ => None,
        })
        .collect();
    if !unreadable.is_empty() {
        return Outcome::Unreadable(unreadable.join("; "));
    }
    if comps.iter().any(|(_, c)| matches!(c, Comp::Param(_))) {
        return Outcome::Forwarder;
    }
    let first = |c: &Comp| match c {
        Comp::Values(v) => v.first().cloned(),
        _ => None,
    };
    let (Comp::Values(paths), Some(method)) = (path, first(method)) else {
        return Outcome::Unreadable("no method or no path".to_string());
    };
    let action = first(action);
    let sends: BTreeSet<HttpCall> = paths
        .iter()
        .map(|p| http_call(&method, p, action.as_deref()))
        .collect();
    Outcome::Sends(sends.into_iter().collect())
}

/// What the reader found in one file.
#[derive(Debug, Default)]
pub(super) struct FileRead {
    pub(super) sites: Vec<Site>,
    /// `file:line fn` of each WS-only `try_ws_dispatch` call.
    pub(super) ws_only: Vec<String>,
}
