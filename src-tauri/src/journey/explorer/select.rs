//! Which frontier entry the explorer goes to next, and how it gets there:
//! plan D4's frontier-first selection over the observed graph. Pure: no clock
//! and no I/O, but its cost grows with the ledger, so the explorer runs it off
//! the async worker.
//!
//! One selection searches the graph once per node it measures FROM, not once
//! per candidate ([`Distances`]), and searches for a path only for the entry it
//! chose.

use std::collections::BTreeSet;
use std::sync::Arc;

use qontinui_types::ir::IrEffect;
use qontinui_types::journey::{
    build_graph, reachable_from, steps_to, FrontierEntry, FrontierReason, JourneyEdgeObservation,
    JourneyFilter, JourneyGraph, JourneyGraphEdge, JourneyLedgerHealth, JourneyReachable,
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
    #[cfg(test)]
    work::note(|w| w.graphs += 1);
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

/// The graph a run plans over: every observed step but the `broken` ones. With
/// it, the nodes only a broken step leads to from `start_key`.
pub(super) fn graph_around(
    edges: &[JourneyEdgeObservation],
    frontier: &[FrontierEntry],
    ledger: &JourneyLedgerHealth,
    broken: &BTreeSet<StepKey>,
    start_key: Option<&str>,
) -> (JourneyGraph, BTreeSet<String>) {
    let whole = routing_graph(edges, frontier, ledger);
    let (false, Some(start)) = (broken.is_empty(), start_key) else {
        return (whole, BTreeSet::new());
    };
    let graph = routing_graph(&without_broken(edges, broken), frontier, ledger);
    let (before, now) = (
        Distances::from(&whole, start),
        Distances::from(&graph, start),
    );
    let cut_off = whole
        .nodes
        .iter()
        .map(|n| &n.key)
        .filter(|k| {
            before.to(k).is_some()
                && now.to(k).is_none()
                && !crate::journey::node::p2_mutant("NOCUT")
        })
        .cloned()
        .collect();
    (graph, cut_off)
}

/// How many steps every node is from one node, over the graph's navigation
/// edges: one search, however many nodes are then asked about.
pub(super) struct Distances<'a> {
    from: &'a str,
    reached: JourneyReachable,
}

impl<'a> Distances<'a> {
    pub(super) fn from(graph: &JourneyGraph, from: &'a str) -> Self {
        #[cfg(test)]
        work::note(|w| w.distance_maps += 1);
        Self {
            from,
            reached: reachable_from(graph, from),
        }
    }

    /// Steps to `key`; `None` when no observed path leads there. A node is 0
    /// steps from itself also when the graph has never seen it, in which case
    /// the search reached nothing.
    pub(super) fn to(&self, key: &str) -> Option<u32> {
        if key == self.from && !crate::journey::node::p2_mutant("NOSELF") {
            return Some(0);
        }
        self.reached.steps_to(key).map(|n| n as u32)
    }
}

/// One shortest path from `from` to `to`; empty when they are the same node.
fn path_between(graph: &JourneyGraph, from: &str, to: &str) -> Vec<JourneyGraphEdge> {
    #[cfg(test)]
    work::note(|w| w.paths += 1);
    steps_to(graph, from, to).path
}

/// The graph work done on the CURRENT thread, so a test can count it and can
/// tell that none of it ran on the async worker.
#[cfg(test)]
pub(super) mod work {
    use std::cell::Cell;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub(crate) struct Work {
        pub graphs: u32,
        pub distance_maps: u32,
        pub paths: u32,
    }

    thread_local! {
        static DONE: Cell<Work> = const {
            Cell::new(Work { graphs: 0, distance_maps: 0, paths: 0 })
        };
    }

    pub(super) fn note(add: impl FnOnce(&mut Work)) {
        DONE.with(|d| {
            let mut w = d.get();
            add(&mut w);
            d.set(w);
        });
    }

    /// What was counted since the last call.
    pub(crate) fn take() -> Work {
        DONE.with(Cell::take)
    }
}

/// Everything one selection reads, owned, so that it can run on another thread.
#[derive(Debug, Clone)]
pub(crate) struct SelectInput {
    pub graph: Arc<JourneyGraph>,
    /// The node depth is counted from.
    pub start_key: String,
    /// The node the start URL last landed on (`None` = the run has no start
    /// URL). A route through the URL is planned from THERE, because an app may
    /// redirect it.
    pub url_lands_on: Option<String>,
    pub current_key: String,
    pub max_depth: u32,
    pub actions_left: u32,
    pub attempted: BTreeSet<EntryKey>,
    /// Nodes whose entries are counted even with no route to them.
    pub visited: BTreeSet<String>,
    /// Entries the run saw live as undeclared menu items.
    pub live_menu_items: BTreeSet<EntryKey>,
}

/// Pick the next entry to activate (deterministic).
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
/// row's role says so, or `live_menu_items` does: the row does not record the
/// type.
///
/// No candidate fits → `budget_actions`; none routable but some too deep →
/// `budget_depth`; otherwise `frontier_exhausted` (unsettled by
/// [`super::settle_stop`] when anything was skipped or unseen).
pub(crate) fn select_next(input: &SelectInput) -> Selection {
    let SelectInput {
        graph,
        start_key,
        url_lands_on,
        current_key,
        max_depth,
        actions_left,
        attempted,
        visited,
        live_menu_items,
    } = input;
    let from_start = Distances::from(graph, start_key);
    let from_here = Distances::from(graph, current_key);
    // The URL lands on the start node unless the app redirects it.
    let redirected = url_lands_on
        .as_deref()
        .filter(|k| k != start_key)
        .map(|k| Distances::from(graph, k));
    let from_url = url_lands_on.as_ref().map(|_| {
        redirected
            .as_ref()
            .filter(|_| !crate::journey::node::p2_mutant("NOLANDING"))
            .unwrap_or(&from_start)
    });
    let url_lands_on = if crate::journey::node::mutant("OLDURL") {
        url_lands_on.as_ref().map(|_| start_key)
    } else {
        url_lands_on.as_ref()
    };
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
        .filter(|e| visited.contains(&e.node_key) || from_start.to(&e.node_key).is_some())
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

    // The entry, its depth, and whether its route goes through the start URL.
    let mut chosen: Option<(&FrontierEntry, u32, bool)> = None;
    let mut routable_but_too_costly = false;
    let mut menu_items = 0;
    for entry in candidates {
        let depth = if crate::journey::node::p2_mutant("PERCANDIDATE") {
            Distances::from(graph, start_key).to(&entry.node_key)
        } else if crate::journey::node::p2_mutant("DEPTHHERE") {
            from_here.to(&entry.node_key)
        } else {
            from_start.to(&entry.node_key)
        };
        let stood_there = visited.contains(&entry.node_key);
        if entry.affordance_fingerprint.starts_with("component:") {
            if depth.is_some() || stood_there {
                skipped.component_actions += 1;
            }
            continue;
        }
        let menu_item_by_role = entry.affordance_role.as_deref().is_some_and(is_menu_item)
            && entry.declared_effect != Some(IrEffect::Read);
        if menu_item_by_role
            || (!crate::journey::node::mutant("NOLIVE")
                && live_menu_items.contains(&entry_key(entry)))
        {
            if depth.is_some() || stood_there {
                menu_items += 1;
            }
            continue;
        }
        let Some(depth) = depth else {
            if stood_there {
                // The run stood here, yet its routing graph has no safe path
                // from the start (it arrived some way the ledger cannot
                // replay): activatable work it cannot do.
                skipped.unroutable += 1;
            }
            continue;
        };
        if depth > *max_depth {
            skipped.beyond_depth += 1;
            budget_left.insert(entry_key(entry));
            continue;
        }
        let direct = from_here.to(&entry.node_key).map(|steps| (false, steps));
        let Some((via_start_url, steps)) =
            direct.or_else(|| Some((true, from_url?.to(&entry.node_key)?)))
        else {
            skipped.unroutable += 1;
            continue;
        };
        budget_left.insert(entry_key(entry));
        if chosen.is_some() {
            continue;
        }
        // The navigation, the steps, and the activation itself.
        if u32::from(via_start_url) + steps + 1 > *actions_left {
            routable_but_too_costly = true;
            continue;
        }
        chosen = Some((entry, depth, via_start_url));
    }
    let choice = match chosen {
        Some((entry, depth, via_start_url)) => {
            let from = match url_lands_on {
                Some(landing) if via_start_url && !crate::journey::node::p2_mutant("PATHHERE") => {
                    landing
                }
                _ => current_key,
            };
            Choice::Next {
                entry: Box::new(entry.clone()),
                depth,
                route: Route {
                    via_start_url,
                    path: path_between(graph, from, &entry.node_key),
                },
            }
        }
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
