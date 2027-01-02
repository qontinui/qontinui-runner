//! When the look that closes an edge is taken, by what the page does after a
//! click: where the edge lands, and how long after the click. Driven through
//! [`explore`] on a paused clock. The page is peeked at [`ACTION_SETTLE`] after
//! the click and every [`CHANGE_POLL`] from then on, [`CHANGE_WAIT`] at most.

use super::*;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A control the explorer never fires: what a page shows while it is busy.
fn busy(label: &str) -> Value {
    json!({ "id": label, "type": "button", "role": "button", "label": label,
            "actions": ["click"] })
}

fn elements(page: &str, elements: Vec<Value>) -> Change {
    Change::Elements(page.into(), elements)
}

fn current(page: &str) -> Change {
    Change::Current(page.into())
}

/// One click on `home`, after which the app makes `changes`, each at its time
/// since the click: how the click's edge closed, on which node, and how long
/// after the click its look was taken.
async fn closes(changes: Vec<(Duration, Change)>) -> (EdgeOutcome, String, Duration) {
    let mut app = SimApp::empty();
    app.page("home", page_node("home"), vec![link("x")]);
    app.page("through", page_node("through"), vec![]);
    app.page("A", page_node("A"), vec![]);
    app.urls.insert("/home".into(), "home".into());
    app.after_click.insert("x".into(), changes);
    app.tick = Duration::ZERO;
    app.on_tokio_clock();
    let started = tokio::time::Instant::now();
    // The start navigation and the click: no later action waits.
    run(&mut app, &request(home(), 2, 5, 60)).await;
    let waited = started.elapsed() - ACTION_SETTLE;
    let clicks: Vec<_> = app
        .edges
        .iter()
        .filter(|e| e.trigger.action_type == "click")
        .collect();
    assert_eq!(clicks.len(), 1);
    let to = clicks[0].to_node.as_ref().expect("an observed destination");
    (clicks[0].outcome, to.key(), waited)
}

fn changed_to(page: &str, after: Duration) -> (EdgeOutcome, String, Duration) {
    (EdgeOutcome::Changed, page_node(page).key(), after)
}

#[tokio::test(start_paused = true)]
async fn a_skeleton_before_the_route_change_is_not_where_the_edge_lands() {
    // The skeleton is peeked at three times (1.0, 1.5 and 2.0 s), then the page
    // behind it twice.
    let closed = closes(vec![
        (ms(1000), elements("home", vec![busy("Loading")])),
        (ms(2500), current("A")),
    ])
    .await;
    assert_eq!(closed, changed_to("A", ms(3000)));
}

#[tokio::test(start_paused = true)]
async fn a_toast_that_comes_and_goes_before_the_route_change_is_not_the_change() {
    let closed = closes(vec![
        (ms(500), elements("home", vec![link("x"), busy("Saved")])),
        (ms(2500), elements("home", vec![link("x")])),
        (ms(3000), current("A")),
    ])
    .await;
    assert_eq!(closed, changed_to("A", ms(3500)));
}

/// Two peeks in a row must show the same new page: one alone, or two with
/// anything else between them, is a page passed through.
#[tokio::test(start_paused = true)]
async fn a_page_passed_through_is_not_where_the_edge_lands() {
    for (what, changes, looked_at) in [
        (
            "seen once",
            vec![(ms(1000), current("through")), (ms(1500), current("A"))],
            ms(2000),
        ),
        (
            "unreadable in between",
            vec![
                (ms(1000), current("through")),
                (ms(1500), Change::Blackout(CHANGE_POLL)),
                (ms(2500), current("A")),
            ],
            ms(3000),
        ),
        (
            "back where it was in between",
            vec![
                (ms(1000), current("through")),
                (ms(1500), current("home")),
                (ms(2000), current("through")),
                (ms(2500), current("A")),
            ],
            ms(3000),
        ),
    ] {
        assert_eq!(closes(changes).await, changed_to("A", looked_at), "{what}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_change_that_stays_on_its_page_is_looked_at_exactly_at_the_bound() {
    let closed = closes(vec![(
        ms(500),
        elements("home", vec![link("x"), busy("Panel")]),
    )])
    .await;
    // The simulated ledger tells nodes apart, not what one node offers.
    let same_node = (EdgeOutcome::NoChange, page_node("home").key());
    assert_eq!((closed.0, closed.1), same_node);
    assert_eq!(closed.2, ACTION_SETTLE + CHANGE_WAIT);
}

#[tokio::test(start_paused = true)]
async fn a_page_that_never_holds_still_is_looked_at_exactly_at_the_bound() {
    let mut changes = vec![(ms(500), current("A"))];
    // Another ticker at every peek but the first, and past the bound.
    for i in 0..8 {
        let ticker = busy(&format!("Ticker {i}"));
        changes.push((ms(1500 + 500 * i), elements("A", vec![ticker])));
    }
    let closed = closes(changes).await;
    assert_eq!(closed, changed_to("A", ACTION_SETTLE + CHANGE_WAIT));
}

/// Runs the tests once per mutation in child processes and always fails, so that the table reaches
/// the log.
#[cfg(target_os = "linux")]
#[test]
fn zz_mutation_table() {
    let p1 = [
        "OLDACT",
        "MARKONLY",
        "STRICT",
        "NOKEY",
        "NOSAME",
        "UNBOUNDED",
        "BREAKS",
        "OLDMENU",
        "NOLIVE",
        "OLDURL",
        "UNFILTERED",
        "FWD",
    ];
    let p2 = [
        "NONE",
        "OLDWAIT",
        "ONEPEEK",
        "ANYPAGE",
        "KEEPPAIR",
        "DEPTHHERE",
        "NOLANDING",
        "PATHHERE",
        "NOCUT",
        "PERCANDIDATE",
        "NOSELF",
        "INLINE",
    ];
    let p3 = [
        "NOWAIT",
        "CLOSINGREADS",
        "SETTLEGONE",
        "SETTLEKEPT",
        "CHANGEGONE",
        "CHANGEKEPT",
        "NOFLAG",
        "CUTACTION",
        "NOACT",
        "NONAV",
        "NOTOP",
        "LATEFLAG",
        "ALWAYSROW",
        "NOCANCEL",
        "STICKY",
        "NOROWFLAG",
        "ROWFLAGALWAYS",
        "EARLYCANCEL",
        "ANYRUN",
        "NOEMPTY",
        "ANYFIELD",
        "ANYID",
        "NOTNAMED",
        "SECONDRUN",
        "NOTANY",
        "NODOOR",
        "OLDMENUITEM",
        "NOTOKENS",
        "STALEFRESH",
        "OLDGRACE",
        "LONGGRACE",
    ];
    let jobs: Vec<(&str, &str)> = p1
        .iter()
        .map(|n| ("P1_MUT", *n))
        .chain(p2.iter().map(|n| ("P2_MUT", *n)))
        .chain(p3.iter().map(|n| ("P3_MUT", *n)))
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let table = std::sync::Mutex::new(std::collections::BTreeMap::new());
    let exe = std::env::current_exe().unwrap();
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let Some((var, name)) = jobs.get(i) else {
                    return;
                };
                let out = std::process::Command::new("timeout")
                    .args(["-k", "5", "240"])
                    .arg(&exe)
                    .args(["journey::explorer::tests", "origin_guard"])
                    .args(["--skip", "zz_mutation_table", "--test-threads", "2"])
                    .env(var, name)
                    .env("RUST_BACKTRACE", "0")
                    .output()
                    .unwrap();
                let text = String::from_utf8_lossy(&out.stdout).into_owned()
                    + &String::from_utf8_lossy(&out.stderr);
                let mut rows = format!("== {var}={name} exit={:?}\n", out.status.code());
                for line in text.lines() {
                    if line.contains("panicked at")
                        || line.ends_with("FAILED")
                        || line.contains("running for over")
                        || line.starts_with("test result")
                    {
                        rows += &format!("RED| {line}\n");
                    }
                }
                table.lock().unwrap().insert(i, rows);
            });
        }
    });
    let table = table.into_inner().unwrap();
    panic!(
        "mutation table\n{}",
        table.into_values().collect::<String>()
    );
}
