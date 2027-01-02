//! Which frontier entry the explorer goes to next, and how it gets there:
//! plan D4's frontier-first selection over the observed graph. Pure: no clock
//! and no I/O.

use std::collections::BTreeSet;

use qontinui_types::ir::IrEffect;
use qontinui_types::journey::{
    build_graph, steps_to, FrontierEntry, FrontierReason, JourneyEdgeObservation, JourneyFilter,
    JourneyGraph, JourneyGraphEdge, JourneyLedgerHealth,
};
use serde::Serialize;

use super::{replayable, StopReason};
use crate::journey::node::is_menu_item;

/// How to get from the current node to an entry's node.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Route {
    /// Navigate to the start URL first (the entry's node is not reachable
    /// from where the app is, but is from the start).
    pub via_start_url: bool,
    /// The observed, D4-safe edges to replay, in order.
    pub path: Vec<JourneyGraphEdge>,
}

impl Route {
    /// Actions the route plus the activation itself spends.
    pub(crate) fn cost(&self) -> u32 {
        u32::from(self.via_start_url) + self.path.len() as u32 + 1
    }
}

/// Entries the selection passed over, by why (reported, never hidden).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotActivated {
    /// Activatable, but at a node deeper than `max_depth` from the start.
    pub beyond_depth: u32,
    /// Activatable and within depth, but with no observed D4-safe route from
    /// the app's node (nor via the start URL).
    pub unroutable: u32,
    /// D4-safe component actions (`not_yet_activated`) in the start's
    /// component or at a node the run stood on: never activated by this
    /// explorer (it drives elements through the element-action handler only).
    pub component_actions: u32,
}

/// The selection's answer.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Choice {
    Next {
        entry: Box<FrontierEntry>,
        depth: u32,
        route: Route,
    },
    /// No candidate the budget allows: `budget_actions` (one is routable but
    /// does not fit), `budget_depth` (only deeper ones are left), or
    /// `frontier_exhausted` — which [`super::settle_stop`] still checks.
    Stop(StopReason),
}

/// A selection and what it saw.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Selection {
    pub choice: Choice,
    pub skipped: NotActivated,
    /// Activatable entries only the BUDGET kept from this run: routable ones
    /// within depth (the chosen one included) and ones beyond `max_depth`.
    /// Exactly these — no unroutable or component entry — are reported
    /// `budget_exhausted` when a budget stops the run.
    pub budget_left: BTreeSet<EntryKey>,
    /// `activation_failed` rows in the start's component or at a node the run
    /// stood on, attempted this run or not ([`super::Unsettled::activation_failed_open`]).
    pub failed_open: u32,
    /// Undeclared menu items in the start's component or at a `visited` node:
    /// never candidates ([`super::Unsettled::undrivable`]).
    pub menu_items: u32,
}

/// `(node_key, affordance_fingerprint)` — a frontier row's identity.
pub(crate) type EntryKey = (String, String);

/// `(from_key, to_key, fingerprint, action type)` — an observed step.
pub(crate) type StepKey = (String, String, String, String);

pub(super) fn entry_key(e: &FrontierEntry) -> EntryKey {
    (e.node_key.clone(), e.affordance_fingerprint.clone())
}

/// The routing graph: the ledger's edges whose trigger is D4-replayable
/// ([`replayable`]), with every frontier row. Depths and routes are computed
/// over it only, so no route ever replays an unsafe activation.
pub(crate) fn routing_graph(
    edges: &[JourneyEdgeObservation],
    frontier: &[FrontierEntry],
    ledger: &JourneyLedgerHealth,
) -> JourneyGraph {
    let safe: Vec<JourneyEdgeObservation> =
        edges.iter().filter(|e| replayable(e)).cloned().collect();
    build_graph(&safe, frontier, ledger, &JourneyFilter::default())
}

/// The edges without the `broken` steps, those this run replayed without
/// arriving: one that no longer holds must not shadow another way to the same
/// node.
pub(crate) fn without_broken(
    edges: &[JourneyEdgeObservation],
    broken: &BTreeSet<StepKey>,
) -> Vec<JourneyEdgeObservation> {
    edges
        .iter()
        .filter(|e| {
            !broken.contains(&(
                e.from_node.key(),
                e.to_node.as_ref().map(|n| n.key()).unwrap_or_default(),
                e.trigger.target_fingerprint.clone().unwrap_or_default(),
                e.trigger.action_type.clone(),
            ))
        })
        .cloned()
        .collect()
}

/// Hop count from `from` to `to` over the graph's navigation edges, with the
/// path; `Some((0, []))` when they are the same node.
pub(super) fn hops(
    graph: &JourneyGraph,
    from: &str,
    to: &str,
) -> Option<(u32, Vec<JourneyGraphEdge>)> {
    if from == to {
        return Some((0, Vec::new()));
    }
    let s = steps_to(graph, from, to);
    s.steps.map(|n| (n as u32, s.path))
}

/// Pick the next entry to activate — deterministic, no clock, no I/O.
///
/// Candidates are frontier rows `not_yet_activated` — or `activation_failed`,
/// a RETRY — not yet attempted this run, not declared `write` /
/// `destructive` (fail-closed even if a row's reason disagrees), not a
/// component action, at a node in the start's component within `max_depth`
/// hops. Fresh entries come before retries; within each, OLDEST first
/// (`firstSeenAt`, then node key, then fingerprint); the first whose route
/// fits the remaining action budget is chosen. A retry is an ordinary
/// activation: it costs budget like any other and is re-checked against D4
/// on the live element.
///
/// Every `activation_failed` row in the start's component or at a `visited`
/// node is also COUNTED ([`Selection::failed_open`]), retried or not: an
/// observation never moves a row out of `activation_failed`, so while one
/// stays, the frontier is not exhausted.
///
/// What is passed over is COUNTED, never dropped: a component action in the
/// start's component or at a `visited` node (`component_actions`), and an
/// entry with no route — in the component but unreachable from where the app
/// is, or at a `visited` node the routing graph cannot reach from the start
/// (`unroutable`). An entry at a node outside the start's component that the
/// run never stood on is not counted: no observed D4-safe path leads there
/// from the start, so it is not this run's frontier, and `frontier_exhausted`
/// claims nothing about it — the claim, and any later `not_reachable`, is
/// about the explored component only.
///
/// An undeclared menu item is not a candidate either: [`super::live_activation`]
/// would refuse it, so no action is spent on the way to one and no budget is
/// what kept it from the run. It is counted ([`Selection::menu_items`]). The
/// row's role says so, or `live_menu_items` does: the entries the run saw live
/// as undeclared menu items, whose type the row does not record.
///
/// `url_lands_on` is the node the start URL last landed on (`None` = the run has
/// no start URL). A route through the URL is planned from THERE, because an app
/// may redirect it; depth is still counted from `start_key`.
///
/// No candidate fits → `budget_actions`; none routable but some too deep →
/// `budget_depth`; otherwise `frontier_exhausted` (unsettled by
/// [`super::settle_stop`] when anything was skipped or unseen).
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_next(
    graph: &JourneyGraph,
    start_key: &str,
    url_lands_on: Option<&str>,
    current_key: &str,
    max_depth: u32,
    actions_left: u32,
    attempted: &BTreeSet<EntryKey>,
    visited: &BTreeSet<String>,
    live_menu_items: &BTreeSet<EntryKey>,
) -> Selection {
    let mut skipped = NotActivated::default();
    let mut budget_left = BTreeSet::new();
    let not_unsafe = |e: &&FrontierEntry| {
        !matches!(
            e.declared_effect,
            Some(IrEffect::Write | IrEffect::Destructive)
        )
    };
    let failed_open = graph
        .nodes
        .iter()
        .flat_map(|n| n.frontier.iter())
        .filter(|e| e.reason == FrontierReason::ActivationFailed)
        .filter(not_unsafe)
        .filter(|e| visited.contains(&e.node_key) || hops(graph, start_key, &e.node_key).is_some())
        .count() as u32;
    let mut candidates: Vec<&FrontierEntry> = graph
        .nodes
        .iter()
        .flat_map(|n| n.frontier.iter())
        .filter(|e| {
            matches!(
                e.reason,
                FrontierReason::NotYetActivated | FrontierReason::ActivationFailed
            )
        })
        .filter(|e| !attempted.contains(&entry_key(e)))
        .filter(not_unsafe)
        .collect();
    let retry = |e: &FrontierEntry| e.reason == FrontierReason::ActivationFailed;
    candidates.sort_by(|a, b| {
        (
            retry(a),
            &a.first_seen_at,
            &a.node_key,
            &a.affordance_fingerprint,
        )
            .cmp(&(
                retry(b),
                &b.first_seen_at,
                &b.node_key,
                &b.affordance_fingerprint,
            ))
    });

    let mut chosen: Option<(Box<FrontierEntry>, u32, Route)> = None;
    let mut routable_but_too_costly = false;
    let mut menu_items = 0;
    for entry in candidates {
        let from_start = hops(graph, start_key, &entry.node_key);
        let stood_there = visited.contains(&entry.node_key);
        if entry.affordance_fingerprint.starts_with("component:") {
            if from_start.is_some() || stood_there {
                skipped.component_actions += 1;
            }
            continue;
        }
        let menu_item_by_role = entry.affordance_role.as_deref().is_some_and(is_menu_item)
            && entry.declared_effect != Some(IrEffect::Read);
        if menu_item_by_role || live_menu_items.contains(&entry_key(entry)) {
            if from_start.is_some() || stood_there {
                menu_items += 1;
            }
            continue;
        }
        let Some((depth, _)) = from_start else {
            if stood_there {
                // The run stood here, yet its routing graph has no safe path
                // from the start (it arrived some way the ledger cannot
                // replay): activatable work it cannot do.
                skipped.unroutable += 1;
            }
            continue;
        };
        if depth > max_depth {
            skipped.beyond_depth += 1;
            budget_left.insert(entry_key(entry));
            continue;
        }
        let from_here = hops(graph, current_key, &entry.node_key).map(|(_, path)| Route {
            via_start_url: false,
            path,
        });
        let Some(route) = from_here.or_else(|| {
            let (_, path) = hops(graph, url_lands_on?, &entry.node_key)?;
            Some(Route {
                via_start_url: true,
                path,
            })
        }) else {
            skipped.unroutable += 1;
            continue;
        };
        budget_left.insert(entry_key(entry));
        if chosen.is_some() {
            continue;
        }
        if route.cost() > actions_left {
            routable_but_too_costly = true;
            continue;
        }
        chosen = Some((Box::new(entry.clone()), depth, route));
    }
    let choice = match chosen {
        Some((entry, depth, route)) => Choice::Next {
            entry,
            depth,
            route,
        },
        None if routable_but_too_costly => Choice::Stop(StopReason::BudgetActions),
        None if skipped.beyond_depth > 0 => Choice::Stop(StopReason::BudgetDepth),
        None => Choice::Stop(StopReason::FrontierExhausted),
    };
    Selection {
        choice,
        skipped,
        budget_left,
        failed_open,
        menu_items,
    }
}
