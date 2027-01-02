//! What the explorer clicks: the guard between a look and the action it chose,
//! the menu items it never fires, and a start URL that lands elsewhere. Driven
//! through [`explore`] against the simulated app, whose `clicked` records the
//! control each activation really reached, not the id it named.

use super::*;
use crate::journey::capture::snapshot_query_is_filtered;
use crate::mcp::sdk_client::snapshot_forward;

/// A link whose fingerprint does not depend on its id.
fn nav(id: &str, label: &str) -> Value {
    json!({ "id": id, "type": "link", "role": "link", "label": label, "parent": "bar",
            "actions": ["click"] })
}

fn delete(id: &str) -> Value {
    json!({ "id": id, "type": "button", "role": "button", "label": "Delete", "parent": "bar",
            "actions": ["click"] })
}

fn fingerprint(element: &Value) -> String {
    crate::journey::node::journey_element_fingerprint(element)
}

/// The labels of the controls the run's activations reached, in order.
fn clicked(app: &SimApp) -> Vec<&str> {
    app.clicked
        .iter()
        .map(|e| e["label"].as_str().expect("a label"))
        .collect()
}

/// `home`, showing `elements`, where ids `x1` and `x2` both lead to `A`, a dead
/// end.
fn one_page(elements: Vec<Value>) -> SimApp {
    let mut app = SimApp::empty();
    app.page("home", page_node("home"), elements);
    app.page("A", page_node("A"), vec![]);
    app.go("home", "x1", "A");
    app.go("home", "x2", "A");
    app.urls.insert("/home".into(), "home".into());
    app
}

/// `home --Go--> A`, whose links all lead to dead ends: after each, `A` is only
/// reached again through the start URL and a replay of `Go`.
fn behind_go(links: &[&str]) -> SimApp {
    let mut app = SimApp::empty();
    app.page("home", page_node("home"), vec![nav("go", "Go")]);
    app.go("home", "go", "A");
    app.page(
        "A",
        page_node("A"),
        links.iter().map(|l| nav(l, l)).collect(),
    );
    for l in links {
        let end = format!("end-{l}");
        app.page(&end, page_node(&end), vec![]);
        app.go("A", l, &end);
    }
    app.urls.insert("/home".into(), "home".into());
    app
}

// ---------------------------------------------------------------------------
// The click guard
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_id_that_now_names_an_unsafe_control_is_not_clicked() {
    let mut app = one_page(vec![nav("x1", "Open")]);
    app.after_snapshot
        .insert(1, Change::Elements("home".into(), vec![delete("x1")]));
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert_eq!(clicked(&app), Vec::<&str>::new());
    assert_eq!(o.spent_actions, 1, "the refusal spent no action");
    assert_eq!(o.unsettled.attempts_failed, 1, "{:?}", o.unsettled);
    assert_eq!(by_reason(&o)["not_yet_activated"], 1, "it keeps its reason");
    assert_eq!(o.stopped_because, StopReason::FrontierUnsettled);
    nothing_vanishes(&o, &app);
}

/// The two ids swap controls: the page shows the same SET of fingerprints, so
/// its mark is unchanged. The chosen control is found under its new id.
#[tokio::test]
async fn ids_that_swapped_controls_under_an_equal_mark_never_click_the_unsafe_one() {
    let before = vec![nav("x1", "Open"), delete("x2")];
    let after = vec![delete("x1"), nav("x2", "Open")];
    let mark = |elements: &Vec<Value>| Peeked::of(&json!({ "elements": elements })).mark;
    assert_eq!(mark(&before), mark(&after), "the mark cannot tell");

    let mut app = one_page(before);
    app.after_snapshot
        .insert(1, Change::Elements("home".into(), after));
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert_eq!(clicked(&app), ["Open"]);
    assert_eq!(app.activations, [("x2".to_string(), "click".to_string())]);
    assert_eq!(o.unsettled.attempts_failed, 0);
    nothing_vanishes(&o, &app);
}

#[tokio::test]
async fn a_change_elsewhere_on_the_page_does_not_keep_the_control_from_being_clicked() {
    let mut app = one_page(vec![nav("x1", "Open")]);
    app.after_snapshot.insert(
        1,
        Change::Elements("home".into(), vec![nav("x1", "Open"), refresh()]),
    );
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert_eq!(clicked(&app)[0], "Open");
    assert_eq!(o.unsettled.attempts_failed, 0, "{:?}", o.unsettled);
    nothing_vanishes(&o, &app);
}

/// A panel opened: the same page by its identity, another node by its states,
/// and the same link on both.
#[tokio::test]
async fn a_control_of_the_same_fingerprint_on_another_node_is_not_clicked() {
    let mut app = one_page(vec![nav("x1", "Open")]);
    let open = JourneyNode::new(
        Some("home".into()),
        ["panel".to_string(), "s".to_string()],
        None,
        None,
    );
    app.page("home-open", open, vec![nav("x1", "Open"), delete("x3")]);
    app.routes.insert("home-open".into(), "/home".into());
    app.after_snapshot
        .insert(1, Change::Current("home-open".into()));
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert_eq!(clicked(&app), Vec::<&str>::new());
    assert_eq!(o.unsettled.attempts_failed, 1, "{:?}", o.unsettled);
    nothing_vanishes(&o, &app);
}

/// The page moves on between the fresh look and the peek after it, to one that
/// shows the very same link.
#[tokio::test]
async fn a_page_that_moves_on_after_the_fresh_look_is_not_clicked() {
    let mut app = one_page(vec![nav("x1", "Open")]);
    app.page("other", page_node("other"), vec![nav("x1", "Open")]);
    app.after_snapshot.insert(
        1,
        Change::Elements("home".into(), vec![nav("x1", "Open"), delete("x3")]),
    );
    app.after_snapshot
        .insert(2, Change::Current("other".into()));
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert_eq!(clicked(&app), Vec::<&str>::new());
    assert_eq!(o.unsettled.attempts_failed, 1, "{:?}", o.unsettled);
}

/// After a refusal because the page moved on, the run carries on from where the
/// app is now, not from the look that the last peek contradicted.
#[tokio::test]
async fn a_page_that_moved_on_after_the_fresh_look_is_looked_at_again() {
    let mut app = one_page(vec![nav("x1", "Open")]);
    app.page("other", page_node("other"), vec![nav("y1", "More")]);
    app.go("other", "y1", "A");
    // An observed way from home to `other`, so that it is in the run's reach.
    let mut edge = observed("explorer", None, Some("link"));
    edge.id = "00000000-0000-4000-9000-000000000001".into();
    edge.to_node = Some(page_node("other"));
    app.edges.push(edge);
    app.after_snapshot.insert(
        1,
        Change::Elements("home".into(), vec![nav("x1", "Open"), delete("x3")]),
    );
    app.after_snapshot
        .insert(2, Change::Current("other".into()));
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert_eq!(clicked(&app), ["More"]);
    assert_eq!(o.unsettled.attempts_failed, 1, "{:?}", o.unsettled);
    nothing_vanishes(&o, &app);
}

/// A toast that changes between the fresh look and the click changes what the
/// page offers, not which page it is: the wait still holds out for the route.
#[tokio::test]
async fn a_toast_that_changes_around_the_click_is_not_taken_for_its_slow_route_change() {
    let mut app = one_page(vec![nav("x1", "Open")]);
    let with = |toast: &str| {
        let toast = json!({ "id": "toast", "type": "button", "role": "button", "label": toast,
                            "actions": ["click"] });
        Change::Elements("home".into(), vec![nav("x1", "Open"), toast])
    };
    app.after_snapshot.insert(1, with("Saving"));
    app.after_snapshot.insert(2, with("Saved"));
    app.page("elsewhere", page_node("elsewhere"), vec![]);
    app.current = Some("elsewhere".into());
    app.transition_delay = ACTION_SETTLE + CHANGE_POLL;
    run(&mut app, &request(home(), 60, 5, 60)).await;
    let clicks: Vec<_> = app
        .edges
        .iter()
        .filter(|e| e.trigger.action_type == "click")
        .map(|e| (e.outcome, e.to_node.as_ref().map(|n| n.key())))
        .collect();
    assert_eq!(clicks, [(EdgeOutcome::Changed, Some(page_node("A").key()))]);
}

#[tokio::test]
async fn a_page_that_cannot_be_read_before_the_click_is_not_acted_on() {
    let mut app = one_page(vec![nav("x1", "Open")]);
    app.peeks_unreadable = true;
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert!(app.activations.is_empty(), "{:?}", app.activations);
    assert_eq!(o.spent_actions, 1);
    assert_eq!(o.unsettled.attempts_failed, 1, "{:?}", o.unsettled);
    nothing_vanishes(&o, &app);
}

#[tokio::test(start_paused = true)]
async fn a_slow_peek_before_the_click_never_overruns_the_time_budget() {
    let mut app = one_page(vec![nav("x1", "Open")]);
    app.tick = Duration::ZERO;
    app.peek_delay = Duration::from_secs(600);
    app.on_tokio_clock();
    let started = tokio::time::Instant::now();
    let o = run(&mut app, &request(home(), 60, 5, 5)).await;
    assert_eq!(o.stopped_because, StopReason::BudgetTime);
    assert!(app.activations.is_empty());
    assert!(
        started.elapsed() <= Duration::from_secs(5) + POST_STOP_GRACE,
        "{:?}",
        started.elapsed()
    );
}

/// A replay the guard refuses says nothing about the edge: the next entry behind
/// it is still reached over it.
#[tokio::test]
async fn a_refused_replay_does_not_break_its_edge() {
    let mut app = behind_go(&["x", "y", "z"]);
    app.page("other", page_node("other"), vec![nav("go", "Go")]);
    // Snapshots: home, A, a dead end, then home again with `Go` to replay.
    app.after_snapshot
        .insert(4, Change::Current("other".into()));
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert_eq!(o.unsettled.attempts_failed, 1, "{:?}", o.unsettled);
    assert_eq!(app.navigations, 3);
    // The first link, the one whose replay was refused, and the third.
    let clicks = clicked(&app);
    assert_eq!(clicks.len(), 4, "{clicks:?}");
    assert_eq!((clicks[0], clicks[2]), ("Go", "Go"));
    nothing_vanishes(&o, &app);
}

// ---------------------------------------------------------------------------
// Menu items
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_undeclared_stateful_menu_item_is_never_clicked_even_as_a_link() {
    for role in ["menuitemcheckbox", "menuitemradio", " MenuItemRadio "] {
        let mut app = one_page(vec![json!({
            "id": "x1", "type": "link", "role": role, "label": "Item", "actions": ["click"]
        })]);
        let o = run(&mut app, &request(home(), 60, 5, 60)).await;
        assert!(app.activations.is_empty(), "{role}");
        assert_eq!(o.unsettled.undrivable, 1, "{role}: {:?}", o.unsettled);
        assert_eq!(o.stopped_because, StopReason::FrontierUnsettled, "{role}");
        nothing_vanishes(&o, &app);
        assert!(
            !replayable(&observed("explorer", None, Some(role))),
            "{role}"
        );

        let mut app = one_page(vec![json!({
            "id": "x1", "type": "link", "role": role, "label": "Item",
            "customActions": [{ "id": "show", "effect": "read" }]
        })]);
        run(&mut app, &request(home(), 60, 5, 60)).await;
        assert_eq!(
            app.activations,
            [("x1".to_string(), "show".to_string())],
            "{role}: a declared read is activated"
        );
    }
}

/// `extract_role` answers with the first place that holds a string, which may be
/// empty or plainer than the next. Every place counts, and every token of it.
#[tokio::test]
async fn a_menu_item_named_in_any_place_or_token_is_never_clicked() {
    for places in [
        json!({ "role": "", "accessibility": { "role": "menuitem" } }),
        json!({ "role": "link", "accessibility": { "role": "menuitemradio" } }),
        json!({ "role": "link", "attributes": { "role": "menuitem" } }),
        json!({ "role": "link", "accessibility": { "role": "link" },
                "attributes": { "role": "MenuItemCheckbox" } }),
        json!({ "role": "link", "tagName": "MENUITEM" }),
        json!({ "role": "none menuitem" }),
        json!({ "role": "link", "attributes": { "role": "presentation\tmenuitem" } }),
    ] {
        let element = |offers: Value| {
            let mut e = json!({ "id": "x1", "type": "link", "label": "Item" });
            for more in [&places, &offers] {
                for (k, v) in more.as_object().unwrap() {
                    e[k] = v.clone();
                }
            }
            e
        };
        let mut app = one_page(vec![element(json!({ "actions": ["click"] }))]);
        let o = run(&mut app, &request(home(), 60, 5, 60)).await;
        assert!(app.activations.is_empty(), "{places}");
        assert_eq!(o.unsettled.undrivable, 1, "{places}: {:?}", o.unsettled);
        assert_eq!(o.stopped_because, StopReason::FrontierUnsettled, "{places}");
        nothing_vanishes(&o, &app);

        let read = json!({ "customActions": [{ "id": "show", "effect": "read" }] });
        let mut app = one_page(vec![element(read)]);
        run(&mut app, &request(home(), 60, 5, 60)).await;
        assert_eq!(
            app.activations,
            [("x1".to_string(), "show".to_string())],
            "{places}: a declared read is activated"
        );
    }
}

/// What the ledger says of a menu item, without the live element.
#[test]
fn a_recorded_role_that_lists_a_menu_item_is_no_candidate_and_no_route() {
    let role = "link menuitem";
    assert!(!replayable(&observed("explorer", None, Some(role))));
    assert!(replayable(&observed("explorer", Some("read"), Some(role))));

    let mut row = entry("home", "fp-item", "2026-10-28T10:00:00.000000Z", None);
    row.affordance_role = Some(role.into());
    let home = row.node_key.clone();
    let graph = routing_graph(&[], &[row], &writing());
    let selection = select_next(&select_at(&graph, &home));
    assert_eq!(
        selection.choice,
        Choice::Stop(StopReason::FrontierExhausted)
    );
    assert_eq!(selection.menu_items, 1);
}

/// Its frontier row records no role, so only what the run saw live says that it
/// is a menu item: no second trip to `A` is spent on it.
#[tokio::test]
async fn a_type_only_menu_item_already_seen_live_costs_no_action() {
    let item = |label: &str| {
        json!({ "id": "item", "type": "menuitem", "label": label, "parent": "bar",
                "actions": ["click"] })
    };
    let mut app = behind_go(&["x"]);
    // Rows of one snapshot are ordered by fingerprint; the link must come first,
    // so that the run is away from `A` when the item's turn comes.
    let item = [
        "Archive", "Close", "Print", "Quit", "Rename", "Undo", "Zoom",
    ]
    .into_iter()
    .map(item)
    .find(|i| fingerprint(i) > fingerprint(&nav("x", "x")))
    .expect("a label that sorts after the link");
    app.pages.get_mut("A").unwrap().elements.push(item);
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    assert_eq!(clicked(&app), ["Go", "x"]);
    assert_eq!(app.navigations, 1, "nothing was spent going back to it");
    assert_eq!(o.unsettled.undrivable, 1, "{:?}", o.unsettled);
    nothing_vanishes(&o, &app);
}

// ---------------------------------------------------------------------------
// A start URL that lands elsewhere
// ---------------------------------------------------------------------------

/// `behind_go`, whose start URL leads to `R` from its second use on. `R` shows
/// the same `Go` link as home, and leads nowhere from it.
fn redirecting(links: &[&str]) -> SimApp {
    let mut app = behind_go(links);
    app.page("R", page_node("R"), vec![nav("go", "Go")]);
    app.after_snapshot
        .insert(1, Change::Url("/home".into(), "R".into()));
    app
}

#[tokio::test]
async fn a_start_url_that_redirects_where_no_path_leads_spends_one_navigation_and_no_replay() {
    let mut app = redirecting(&["x", "y", "z"]);
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    let clicks = clicked(&app);
    assert_eq!(clicks.len(), 2, "home's Go and one link of A: {clicks:?}");
    assert_eq!(app.navigations, 2, "the start, and the one that redirected");
    // A's two other links, and R's own Go, which home does not lead to.
    assert_eq!(o.unsettled.unroutable, 3, "{:?}", o.unsettled);
    assert_eq!(o.stopped_because, StopReason::FrontierUnsettled);
    nothing_vanishes(&o, &app);
}

/// The observed way from where the URL now lands is used, and it runs over the
/// `Go` edge the redirect did not break.
#[tokio::test]
async fn a_start_url_that_redirects_is_routed_from_where_it_lands() {
    let mut app = redirecting(&["x", "y", "z"]);
    let back = nav("back", "Back");
    let mut edge = observed("explorer", None, Some("link"));
    edge.id = "00000000-0000-4000-9000-000000000001".into();
    edge.from_node = page_node("R");
    edge.to_node = Some(page_node("home"));
    edge.trigger.target_fingerprint = Some(fingerprint(&back));
    app.edges.push(edge);
    app.pages.get_mut("R").unwrap().elements.push(back);
    app.go("R", "back", "home");
    let o = run(&mut app, &request(home(), 60, 5, 60)).await;
    let reached: BTreeSet<&str> = clicked(&app).into_iter().collect();
    assert_eq!(reached, BTreeSet::from(["Back", "Go", "x", "y", "z"]));
    assert_eq!(app.navigations, 3, "one per dead end");
    assert_eq!(o.unsettled.attempts_failed, 0, "{:?}", o.unsettled);
    nothing_vanishes(&o, &app);
}

#[tokio::test]
async fn an_edge_is_replayed_from_its_own_node_only() {
    let mut app = redirecting(&["x"]);
    app.after_snapshot.clear();
    let mut edge = observed("explorer", None, Some("link"));
    edge.trigger.target_fingerprint = Some(fingerprint(&nav("go", "Go")));
    let graph = routing_graph(&[edge], &[], &writing());
    let (_, path) = hops(&graph, &page_node("home").key(), &page_node("A").key()).unwrap();
    for (at, expected, actions) in [("R", Replayed::NotThere, 0), ("home", Replayed::Arrived, 1)] {
        app.current = Some(at.into());
        let mut run = Run::new(
            &mut app,
            request(home(), 60, 5, 60).budget,
            CancellationToken::new(),
        );
        let Ok(_) = run.look().await else {
            panic!("no look at {at}")
        };
        let Ok(replayed) = run.replay(&path[0]).await else {
            panic!("the replay at {at} halted the run")
        };
        assert_eq!(replayed, expected, "at {at}");
        assert_eq!(app.activations.len(), actions, "at {at}");
    }
}

// ---------------------------------------------------------------------------
// The peek's request
// ---------------------------------------------------------------------------

#[test]
fn a_peek_is_ignored_by_the_ledger_and_asks_the_app_what_a_look_asks() {
    let (look, peek) = (look_query("app"), peek_query("app"));
    assert!(!snapshot_query_is_filtered(&look));
    assert!(
        snapshot_query_is_filtered(&peek),
        "a peek must write no ledger row"
    );
    assert_eq!(snapshot_forward(&peek), snapshot_forward(&look));
    // What the app is sent does depend on the query.
    let mut narrowed = look;
    narrowed.insert("with_disabled_only".into(), "1".into());
    narrowed.insert("recency".into(), "5 s".into());
    narrowed.insert("targetTabId".into(), " t1 ".into());
    assert_eq!(
        snapshot_forward(&narrowed),
        (
            json!({ "recency": "5 s", "withDisabledOnly": true, "targetTabId": "t1" }),
            "/control/snapshot?recency=5%20s&withDisabledOnly=true&tabId=t1".to_string()
        )
    );
}
