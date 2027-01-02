//! Selection against the one it replaced: [`oracle`] searches the graph again
//! for every candidate, [`select_next`] measures each distance once, and the
//! two must answer the same. Also how much graph work a selection does, and on
//! which thread.

use super::*;
use crate::journey::explorer::select::{
    work::{self, Work},
    Route,
};
use crate::journey::node::is_menu_item;
use crate::journey::test_fixtures::key;

// ---------------------------------------------------------------------------
// The oracle
// ---------------------------------------------------------------------------

fn oracle(input: &SelectInput) -> Selection {
    let graph = input.graph.as_ref();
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
        .filter(|e| {
            input.visited.contains(&e.node_key)
                || hops(graph, &input.start_key, &e.node_key).is_some()
        })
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
        .filter(|e| !input.attempted.contains(&entry_key(e)))
        .filter(not_unsafe)
        .collect();
    let retry = |e: &FrontierEntry| e.reason == FrontierReason::ActivationFailed;
    candidates.sort_by_key(|e| {
        (
            retry(e),
            e.first_seen_at.clone(),
            e.node_key.clone(),
            e.affordance_fingerprint.clone(),
        )
    });

    let mut chosen: Option<(Box<FrontierEntry>, u32, Route)> = None;
    let mut routable_but_too_costly = false;
    let mut menu_items = 0;
    for entry in candidates {
        let from_start = hops(graph, &input.start_key, &entry.node_key);
        let stood_there = input.visited.contains(&entry.node_key);
        if entry.affordance_fingerprint.starts_with("component:") {
            if from_start.is_some() || stood_there {
                skipped.component_actions += 1;
            }
            continue;
        }
        let menu_item_by_role = entry.affordance_role.as_deref().is_some_and(is_menu_item)
            && entry.declared_effect != Some(IrEffect::Read);
        if menu_item_by_role || input.live_menu_items.contains(&entry_key(entry)) {
            if from_start.is_some() || stood_there {
                menu_items += 1;
            }
            continue;
        }
        let Some((depth, _)) = from_start else {
            if stood_there {
                skipped.unroutable += 1;
            }
            continue;
        };
        if depth > input.max_depth {
            skipped.beyond_depth += 1;
            budget_left.insert(entry_key(entry));
            continue;
        }
        let from_here = hops(graph, &input.current_key, &entry.node_key).map(|(_, path)| Route {
            via_start_url: false,
            path,
        });
        let Some(route) = from_here.or_else(|| {
            let landing = input.url_lands_on.as_deref()?;
            let (_, path) = hops(graph, landing, &entry.node_key)?;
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
        let cost = u32::from(route.via_start_url) + route.path.len() as u32 + 1;
        if cost > input.actions_left {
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

/// The nodes `whole` leads to from `start` and `graph` does not.
fn oracle_cut_off(whole: &JourneyGraph, graph: &JourneyGraph, start: &str) -> BTreeSet<String> {
    whole
        .nodes
        .iter()
        .map(|n| &n.key)
        .filter(|k| hops(whole, start, k).is_some() && hops(graph, start, k).is_none())
        .cloned()
        .collect()
}

/// What `input` selects, which must be what the oracle selects.
fn agreed(input: &SelectInput) -> Selection {
    let selection = select_next(input);
    assert_eq!(selection, oracle(input), "{input:#?}");
    selection
}

// ---------------------------------------------------------------------------
// Ledgers
// ---------------------------------------------------------------------------

/// A small deterministic generator (xorshift64*), so that a failure repeats.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        ((self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize) % n
    }

    /// True once in `n`.
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// An observed step `from -> to` over the control `fp`.
fn step(id: usize, from: &str, to: &str, fp: &str) -> JourneyEdgeObservation {
    let mut edge = observed("explorer", None, Some("link"));
    edge.id = format!("00000000-0000-4000-8000-{id:012}");
    edge.from_node = page_node(from);
    edge.to_node = Some(page_node(to));
    edge.trigger.target_fingerprint = Some(fp.into());
    edge
}

/// `n` nodes `n0…`, with steps and frontier rows of every kind a selection
/// tells apart. First-seen times collide on purpose.
fn random_ledger(rng: &mut Rng, n: usize) -> (Vec<JourneyEdgeObservation>, Vec<FrontierEntry>) {
    let name = |i: usize| format!("n{i}");
    let edges = (0..n + rng.below(n + 1))
        .map(|i| {
            let from = rng.below(n);
            let to = (from + 1 + rng.below(n - 1)) % n;
            let fp = format!("fp{}", rng.below(3));
            step(i, &name(from), &name(to), &fp)
        })
        .collect();
    let frontier = (0..rng.below(3 * n))
        .map(|i| {
            let fp = if rng.one_in(8) {
                format!("component:c:{i}")
            } else {
                format!("e{i}")
            };
            let seen = format!("2026-10-28T10:00:{:02}.000000Z", rng.below(10));
            let effect = match rng.below(8) {
                0 => Some("write"),
                1 => Some("destructive"),
                2..=4 => Some("read"),
                _ => None,
            };
            let mut row = entry(&name(rng.below(n)), &fp, &seen, effect);
            row.reason = match rng.below(8) {
                0 | 1 => FrontierReason::ActivationFailed,
                2 => FrontierReason::EffectUndeclared,
                _ => FrontierReason::NotYetActivated,
            };
            if rng.one_in(6) {
                row.affordance_role = Some("menuitem".into());
            }
            row
        })
        .collect();
    (edges, frontier)
}

#[test]
fn selection_answers_what_a_search_per_candidate_answered_on_generated_graphs() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    // How often each case came up: an agreement over none of them proves little.
    let mut seen: BTreeMap<&str, u32> = BTreeMap::new();
    for _ in 0..2000 {
        let n = 2 + rng.below(6);
        let (edges, frontier) = random_ledger(&mut rng, n);
        // Now and then a node the ledger never saw.
        let some_key = |rng: &mut Rng| {
            let i = if rng.one_in(10) { n } else { rng.below(n) };
            key(&format!("n{i}"))
        };
        let start_key = some_key(&mut rng);

        let broken: BTreeSet<StepKey> = edges
            .iter()
            .filter(|_| rng.one_in(4))
            .map(|e| {
                (
                    e.from_node.key(),
                    e.to_node.as_ref().expect("a destination").key(),
                    e.trigger.target_fingerprint.clone().unwrap(),
                    e.trigger.action_type.clone(),
                )
            })
            .collect();
        let (graph, cut_off) =
            graph_around(&edges, &frontier, &writing(), &broken, Some(&start_key));
        let whole = routing_graph(&edges, &frontier, &writing());
        let left = routing_graph(&without_broken(&edges, &broken), &frontier, &writing());
        assert_eq!(graph, left);
        assert_eq!(cut_off, oracle_cut_off(&whole, &left, &start_key));

        let input = SelectInput {
            graph: Arc::new(graph),
            url_lands_on: match rng.below(4) {
                0 => None,
                1 => Some(start_key.clone()),
                _ => Some(some_key(&mut rng)),
            },
            start_key,
            current_key: some_key(&mut rng),
            max_depth: rng.below(5) as u32,
            actions_left: rng.below(8) as u32,
            attempted: frontier
                .iter()
                .filter(|_| rng.one_in(5))
                .map(entry_key)
                .collect(),
            visited: (0..n)
                .filter(|_| rng.one_in(4))
                .map(|i| key(&format!("n{i}")))
                .collect(),
            live_menu_items: frontier
                .iter()
                .filter(|_| rng.one_in(8))
                .map(entry_key)
                .collect(),
        };
        let selection = agreed(&input);

        let mut note = |what, came_up: bool| *seen.entry(what).or_default() += u32::from(came_up);
        note("a step cut a node off", !cut_off.is_empty());
        note("unroutable", selection.skipped.unroutable > 0);
        note("component action", selection.skipped.component_actions > 0);
        note("menu item", selection.menu_items > 0);
        note("open failure", selection.failed_open > 0);
        match &selection.choice {
            Choice::Next { depth, route, .. } => {
                let far = route.path.len() > 1;
                note("a path of several steps", far && !route.via_start_url);
                let redirected = input.url_lands_on.as_ref() != Some(&input.start_key);
                note(
                    "a path from where the URL redirects",
                    route.via_start_url && redirected && !route.path.is_empty(),
                );
                note(
                    "a depth that is not the path's length",
                    *depth != route.path.len() as u32,
                );
            }
            Choice::Stop(reason) => note(reason.as_str(), true),
        }
    }
    let expected = [
        "a step cut a node off",
        "unroutable",
        "component action",
        "menu item",
        "open failure",
        "a path of several steps",
        "a path from where the URL redirects",
        "a depth that is not the path's length",
        "budget_actions",
        "budget_depth",
        "frontier_exhausted",
    ];
    for what in expected {
        assert!(seen.get(what).is_some_and(|n| *n > 0), "{what}: {seen:?}");
    }
}

/// The ledgers the simulated sites leave after every number of actions, asked
/// from and to every node.
#[tokio::test]
async fn selection_answers_what_a_search_per_candidate_answered_on_the_simulated_sites() {
    let mut chosen = 0;
    for site in [SimApp::site, site_with_unrouted_page] {
        for actions in 1..=8 {
            let mut app = site();
            run(&mut app, &request(home(), actions, 5, 60)).await;
            let graph = Arc::new(routing_graph(&app.edges, &app.frontier, &writing()));
            let keys: Vec<String> = graph.nodes.iter().map(|n| n.key.clone()).collect();
            for start_key in &keys {
                for current_key in &keys {
                    for url_lands_on in std::iter::once(None).chain(keys.iter().map(Some)) {
                        let selection = agreed(&SelectInput {
                            url_lands_on: url_lands_on.cloned(),
                            current_key: current_key.clone(),
                            max_depth: 5,
                            visited: keys.iter().take(1).cloned().collect(),
                            ..select_at(&graph, start_key)
                        });
                        chosen += u32::from(matches!(selection.choice, Choice::Next { .. }));
                    }
                }
            }
        }
    }
    assert!(chosen > 0);
}

// ---------------------------------------------------------------------------
// The cost
// ---------------------------------------------------------------------------

/// However many entries there are to choose from: one distance map from the
/// start, one from the current node, one more only while the start URL lands
/// elsewhere, and a path for the chosen entry alone.
#[test]
fn a_selection_searches_the_graph_a_fixed_number_of_times() {
    let edges = [
        step(1, "home", "A", "fp1"),
        step(2, "A", "B", "fp2"),
        step(3, "R", "home", "fp3"),
    ];
    for candidates in [1, 50] {
        let rows: Vec<FrontierEntry> = (0..candidates)
            .map(|i| {
                let at = ["home", "A", "B"][i % 3];
                let mut row = entry(at, &format!("e{i}"), "2026-10-28T10:00:00.000000Z", None);
                if i % 2 == 1 {
                    row.reason = FrontierReason::ActivationFailed;
                }
                row
            })
            .collect();
        let graph = routing_graph(&edges, &rows, &writing());
        let input = SelectInput {
            url_lands_on: Some(key("home")),
            current_key: key("B"),
            max_depth: 5,
            ..select_at(&graph, &key("home"))
        };
        work::take();
        assert!(matches!(select_next(&input).choice, Choice::Next { .. }));
        let two = Work {
            graphs: 0,
            distance_maps: 2,
            paths: 1,
        };
        assert_eq!(work::take(), two, "{candidates} candidate(s)");

        select_next(&SelectInput {
            url_lands_on: Some(key("R")),
            ..input.clone()
        });
        let redirected = Work {
            distance_maps: 3,
            ..two
        };
        assert_eq!(work::take(), redirected, "{candidates} candidate(s)");

        select_next(&SelectInput {
            actions_left: 0,
            ..input
        });
        let none_chosen = Work { paths: 0, ..two };
        assert_eq!(work::take(), none_chosen, "{candidates} candidate(s)");
    }

    let broken: BTreeSet<StepKey> =
        BTreeSet::from([(key("home"), key("A"), "fp1".into(), "click".into())]);
    let (_, cut_off) = graph_around(&edges, &[], &writing(), &broken, Some(&key("home")));
    assert_eq!(cut_off, BTreeSet::from([key("A"), key("B")]));
    let around_a_broken_step = Work {
        graphs: 2,
        distance_maps: 2,
        paths: 0,
    };
    assert_eq!(work::take(), around_a_broken_step);
}

#[test]
fn a_node_the_graph_never_saw_is_no_step_from_itself() {
    let graph = routing_graph(&[step(1, "home", "A", "fp")], &[], &writing());
    let gone = key("gone");
    let from_gone = Distances::from(&graph, &gone);
    assert_eq!(from_gone.to(&gone), Some(0));
    assert_eq!(from_gone.to(&key("A")), None);
    let home = key("home");
    let from_home = Distances::from(&graph, &home);
    assert_eq!(from_home.to(&key("A")), Some(1));
    assert_eq!(from_home.to(&gone), None);
}

/// The test's runtime has one thread, this one, and the counters are per thread.
#[tokio::test]
async fn no_graph_work_runs_on_the_async_worker() {
    let mut app = SimApp::site();
    work::take();
    run(&mut app, &request(home(), 60, 5, 60)).await;
    assert!(!app.activations.is_empty(), "something was selected");
    // A node start builds and searches a graph of its own.
    app.current = Some("home".into());
    let at_home = ExploreStart::Node(page_node("home").key());
    run(&mut app, &request(at_home, 60, 5, 60)).await;
    assert_eq!(work::take(), Work::default());
}

#[tokio::test]
async fn graph_work_that_panics_is_an_error_and_not_a_panic_of_the_run() {
    let failed = off_worker::<()>("selecting", || panic!("no such node")).await;
    let why = failed.expect_err("the task panicked");
    assert!(why.starts_with("selecting failed"), "{why}");
    assert_eq!(off_worker("selecting", || 7).await, Ok(7));
}
