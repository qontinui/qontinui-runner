//! The template scrub executed on PostgreSQL, through [`run_scrub_statements`]
//! and [`scrub_pass`].
//!
//! It deletes and rewrites rows and cannot be undone, so these tests pin what
//! it must NOT touch as closely as what it must. Each runs on a fresh database
//! of its own (`PgDb::new_for_test`) that carries the full canonical schema.

use std::sync::Arc;

use deadpool_postgres::Object;
use serde_json::{json, Value};

use super::*;

const APP: &str = "scrub-app";

/// A concrete path, and the label a page named after it gets.
const LEAK: &str = "/search/jp2sentinel";
const LEAK_LABEL: &str = "search-jp2sentinel";

/// Ages on the two sides of the cutoff [`started`] sets.
const BEFORE: &str = "1 hour";
const AFTER: &str = "1 minute";

/// A loop that started ten minutes ago.
fn started() -> ScrubStart {
    ScrubStart {
        at: chrono::Utc::now() - chrono::Duration::minutes(10),
        mono: Instant::now(),
    }
}

async fn database() -> (Arc<PgDb>, Object) {
    let pg = PgDb::new_for_test().await;
    let conn = pg.pool().get().await.expect("a test connection");
    (pg, conn)
}

fn unmodelled(template: Option<&str>, label: Option<&str>) -> Value {
    json!({
        "specId": null, "stateIds": [], "modelled": false,
        "pathnameTemplate": template, "pageLabel": label
    })
}

fn modelled(template: Option<&str>, label: Option<&str>) -> Value {
    json!({
        "specId": "search", "stateIds": ["open"], "modelled": true,
        "pathnameTemplate": template, "pageLabel": label
    })
}

/// Insert an edge observed `age` ago; its id.
async fn seed_edge(
    conn: &Object,
    app: &str,
    age: &str,
    from: &Value,
    to: Option<&Value>,
) -> String {
    let outcome = match to {
        Some(_) => "changed",
        None => "to_node_unobserved",
    };
    let trigger = json!({
        "actionType": "navigate", "navigationTrigger": "push", "chokePoint": "navigation"
    });
    conn.query_one(
        "INSERT INTO project.journey_edge_observations \
         (app_id, observed_at, runner_build_id, runner_instance, run_kind, \
          from_node, to_node, trigger, outcome) \
         VALUES ($1, now() - $2::text::interval, 'test', 'test', 'agent_action', $3, $4, $5, $6) \
         RETURNING id::text",
        &[&app, &age, from, &to, &trigger, &outcome],
    )
    .await
    .and_then(|row| row.try_get(0))
    .expect("seed an edge")
}

/// An edge's `(from_node, to_node, invalidation_token)`.
async fn edge(conn: &Object, id: &str) -> (Value, Option<Value>, Option<String>) {
    let row = conn
        .query_one(
            "SELECT from_node, to_node, invalidation_token \
             FROM project.journey_edge_observations WHERE id::text = $1",
            &[&id],
        )
        .await
        .expect("an edge is withdrawn, never deleted");
    (
        row.try_get(0).expect("from_node"),
        row.try_get(1).expect("to_node"),
        row.try_get(2).expect("invalidation_token"),
    )
}

async fn seed_frontier(conn: &Object, app: &str, age: &str, key: &str, node: &Value) {
    conn.execute(
        "INSERT INTO project.journey_frontier \
         (app_id, node_key, node, affordance_fingerprint, reason, last_seen_at) \
         VALUES ($1, $2, $3, 'fp', 'not_yet_activated', now() - $4::text::interval)",
        &[&app, &key, node, &age],
    )
    .await
    .expect("seed a frontier row");
}

async fn frontier(conn: &Object, app: &str, key: &str) -> Option<Value> {
    conn.query_opt(
        "SELECT node FROM project.journey_frontier WHERE app_id = $1 AND node_key = $2",
        &[&app, &key],
    )
    .await
    .expect("read a frontier row")
    .map(|row| row.try_get(0).expect("node"))
}

async fn seed_exploration(
    conn: &Object,
    run: &str,
    app: &str,
    age: &str,
    start: &Value,
    stop_node: Option<&Value>,
) {
    conn.execute(
        "INSERT INTO project.journey_explorations \
         (run_id, app_id, runner_build_id, runner_instance, started_at, start, \
          budget_max_actions, budget_max_depth, budget_max_wall_clock_s, \
          spent_actions, spent_depth, spent_wall_clock_ms, stopped_because, stop_node, \
          edges_added, frontier_remaining_by_reason) \
         VALUES ($1, $2, 'test', 'test', now() - $3::text::interval, $4, \
                 5, 1, 60, 1, 0, 10, 'budget_time', $5, 1, '{}'::jsonb)",
        &[&run, &app, &age, start, &stop_node],
    )
    .await
    .expect("seed an exploration");
}

/// An exploration's `(start, stop_node)`.
async fn exploration(conn: &Object, run: &str) -> (Value, Option<Value>) {
    let row = conn
        .query_one(
            "SELECT start, stop_node FROM project.journey_explorations WHERE run_id = $1",
            &[&run],
        )
        .await
        .expect("read an exploration");
    (
        row.try_get(0).expect("start"),
        row.try_get(1).expect("stop_node"),
    )
}

async fn scrub(conn: &mut Object) -> ScrubOutcome {
    run_scrub_statements(conn, &started())
        .await
        .expect("the scrub ran")
        .expect("a fresh database holds no marker")
}

#[tokio::test]
async fn an_edge_with_a_template_is_withdrawn_and_loses_both_nodes_template_and_label() {
    let (_pg, mut conn) = database().await;
    let leaked = unmodelled(Some(LEAK), Some(LEAK_LABEL));
    let named = unmodelled(None, Some("settings"));
    let clean = unmodelled(None, None);
    let from = seed_edge(&conn, APP, BEFORE, &leaked, Some(&named)).await;
    let to = seed_edge(&conn, APP, BEFORE, &named, Some(&leaked)).await;
    let unobserved = seed_edge(&conn, APP, BEFORE, &leaked, None).await;
    let earlier = seed_edge(&conn, APP, BEFORE, &leaked, Some(&leaked)).await;
    conn.execute(
        "UPDATE project.journey_edge_observations \
         SET invalidated_at = '2026-01-01T00:00:00Z', invalidated_reason = 'earlier reason', \
             invalidated_by = 'operator', invalidation_token = 'earlier-token' \
         WHERE id::text = $1",
        &[&earlier],
    )
    .await
    .expect("withdraw an edge earlier");

    let out = scrub(&mut conn).await;
    assert_eq!(out.edges_scrubbed, 4);
    assert_eq!(out.label_only_edges, 0, "a scrubbed edge keeps no label");
    let withdrawn = Some(TEMPLATE_SCRUB_VERSION.to_string());
    for id in [&from, &to] {
        assert_eq!(
            edge(&conn, id).await,
            (clean.clone(), Some(clean.clone()), withdrawn.clone())
        );
    }
    assert_eq!(
        edge(&conn, &unobserved).await,
        (clean.clone(), None, withdrawn),
        "an unobserved destination stays SQL NULL"
    );
    assert_eq!(
        edge(&conn, &earlier).await,
        (
            clean.clone(),
            Some(clean),
            Some("earlier-token".to_string())
        ),
        "redacted, with the earlier withdrawal kept"
    );
    let (reason, by): (String, String) = conn
        .query_one(
            "SELECT invalidated_reason, invalidated_by \
             FROM project.journey_edge_observations \
             WHERE id::text = $1 AND invalidated_at = '2026-01-01T00:00:00Z'",
            &[&earlier],
        )
        .await
        .and_then(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .expect("the earlier withdrawal keeps its time");
    assert_eq!(
        (reason.as_str(), by.as_str()),
        ("earlier reason", "operator")
    );
}

#[tokio::test]
async fn a_frontier_row_is_deleted_when_its_key_is_the_path_and_redacted_otherwise() {
    let (_pg, mut conn) = database().await;
    let path_key = format!("unmodelled:{LEAK}");
    // A path with no leading slash, and a path key whose node is already clean.
    for (key, node) in [
        (path_key.as_str(), unmodelled(Some(LEAK), None)),
        ("unmodelled:search/x", unmodelled(Some("search/x"), None)),
        ("unmodelled:/bare", unmodelled(None, None)),
        ("search#open", modelled(Some(LEAK), Some(LEAK_LABEL))),
    ] {
        seed_frontier(&conn, APP, BEFORE, key, &node).await;
    }
    let out = scrub(&mut conn).await;
    assert_eq!((out.frontier_deleted, out.frontier_redacted), (3, 1));
    for key in [path_key.as_str(), "unmodelled:search/x", "unmodelled:/bare"] {
        assert_eq!(frontier(&conn, APP, key).await, None, "{key}");
    }
    assert_eq!(
        frontier(&conn, APP, "search#open").await,
        Some(modelled(None, None))
    );
}

#[tokio::test]
async fn an_exploration_loses_its_path_and_keeps_the_callers_url() {
    let (_pg, mut conn) = database().await;
    let url = json!({ "url": "/search/asked-for" });
    let path_start = json!({ "node": format!("unmodelled:{LEAK}") });
    let bare_start = json!({ "node": "unmodelled:search/secret" });
    let named_start = json!({ "node": "unmodelled:settings" });
    let leaked = unmodelled(Some(LEAK), Some(LEAK_LABEL));
    let named = unmodelled(None, Some("settings"));
    seed_exploration(&conn, "stop", APP, BEFORE, &url, Some(&leaked)).await;
    seed_exploration(&conn, "start", APP, BEFORE, &path_start, Some(&named)).await;
    seed_exploration(&conn, "start-only", APP, BEFORE, &path_start, None).await;
    seed_exploration(&conn, "start-bare", APP, BEFORE, &bare_start, None).await;
    seed_exploration(&conn, "clean", APP, BEFORE, &named_start, Some(&named)).await;
    seed_exploration(&conn, "later", APP, AFTER, &path_start, Some(&leaked)).await;
    seed_exploration(
        &conn,
        "runner",
        RUNNER_APP_ID,
        BEFORE,
        &path_start,
        Some(&leaked),
    )
    .await;

    assert_eq!(scrub(&mut conn).await.explorations_redacted, Some(4));
    let unknown = json!({ "node": "unmodelled:unknown" });
    for (run, expected) in [
        ("stop", (url, Some(unmodelled(None, None)))),
        ("start", (unknown.clone(), Some(named.clone()))),
        ("start-only", (unknown.clone(), None)),
        ("start-bare", (unknown, None)),
        ("clean", (named_start, Some(named))),
        ("later", (path_start.clone(), Some(leaked.clone()))),
        ("runner", (path_start, Some(leaked))),
    ] {
        assert_eq!(exploration(&conn, run).await, expected, "{run}");
    }
}

/// The exemptions: the runner's own rows, rows after the cutoff, and rows with
/// a label and no template, which are counted.
#[tokio::test]
async fn exempt_rows_are_unchanged_and_label_only_rows_are_counted() {
    let (_pg, mut conn) = database().await;
    let leaked = unmodelled(Some(LEAK), None);
    let labelled = unmodelled(None, Some(LEAK_LABEL));
    let labelled_modelled = modelled(None, Some("settings"));
    let clean = unmodelled(None, None);
    let path_key = format!("unmodelled:{LEAK}");
    let label_key = format!("unmodelled:{LEAK_LABEL}");

    let mut edges = Vec::new();
    for (app, age, node, to) in [
        (RUNNER_APP_ID, BEFORE, &leaked, Some(&labelled)),
        (RUNNER_APP_ID, BEFORE, &labelled, Some(&labelled)),
        (APP, AFTER, &leaked, Some(&leaked)),
        (APP, AFTER, &labelled, Some(&labelled)),
        // Counted: a label on either side, an unobserved destination included.
        (APP, BEFORE, &labelled, Some(&clean)),
        (APP, BEFORE, &clean, Some(&labelled)),
        (APP, BEFORE, &labelled, None),
        // No label and no template: not counted.
        (APP, BEFORE, &clean, Some(&clean)),
    ] {
        let id = seed_edge(&conn, app, age, node, to).await;
        edges.push((id, node, to));
    }
    let rows = [
        (RUNNER_APP_ID, BEFORE, path_key.as_str(), &leaked),
        (RUNNER_APP_ID, BEFORE, label_key.as_str(), &labelled),
        (APP, AFTER, path_key.as_str(), &leaked),
        (APP, AFTER, "unmodelled:later", &labelled),
        // Counted.
        (APP, BEFORE, label_key.as_str(), &labelled),
        (APP, BEFORE, "search#open", &labelled_modelled),
    ];
    for (app, age, key, node) in rows {
        seed_frontier(&conn, app, age, key, node).await;
    }

    assert_eq!(
        scrub(&mut conn).await,
        ScrubOutcome {
            edges_scrubbed: 0,
            frontier_deleted: 0,
            frontier_redacted: 0,
            explorations_redacted: Some(0),
            label_only_edges: 3,
            label_only_frontier: 2,
        }
    );
    for (id, from, to) in &edges {
        assert_eq!(
            edge(&conn, id).await,
            ((*from).clone(), to.cloned(), None),
            "unchanged and live"
        );
    }
    for (app, _, key, node) in rows {
        assert_eq!(
            frontier(&conn, app, key).await.as_ref(),
            Some(node),
            "{app} {key}"
        );
    }
}

#[tokio::test]
async fn a_database_without_explorations_is_scrubbed_and_the_summary_says_so() {
    let (pg, conn) = database().await;
    conn.execute("DROP TABLE project.journey_explorations", &[])
        .await
        .expect("drop the table");
    let id = seed_edge(&conn, APP, BEFORE, &unmodelled(Some(LEAK), None), None).await;
    let pass = scrub_pass(&pg, &started(), &owner()).await;
    assert!(pass.settled, "{}", pass.summary);
    assert!(
        pass.summary.contains("skipped explorations"),
        "{}",
        pass.summary
    );
    assert!(!pass.summary.contains(LEAK), "{}", pass.summary);
    assert_eq!(edge(&conn, &id).await.0, unmodelled(None, None));
}

/// The facts of a primary, which owns its database.
fn owner() -> ScopeInputs {
    ScopeInputs {
        owns_shared_root_state: true,
        instance_root: None,
        db_arm: crate::embedded_pg::DbArm::EmbeddedOwned,
        embedded_data_root: None,
    }
}

/// The marker keeps a second start from withdrawing what a router-asserting
/// build wrote after the first.
#[tokio::test]
async fn the_scrub_runs_once_per_database() {
    let (pg, mut conn) = database().await;
    let first = scrub_pass(&pg, &started(), &owner()).await;
    assert!(first.summary.starts_with("applied"), "{}", first.summary);
    let asserted = unmodelled(Some("/runs/[id]"), None);
    let id = seed_edge(&conn, APP, BEFORE, &asserted, None).await;
    let second = scrub_pass(&pg, &started(), &owner()).await;
    assert!(
        second.summary.starts_with("already applied"),
        "{}",
        second.summary
    );
    // The claim inside the transaction holds even for a caller that read no
    // marker first.
    assert_eq!(run_scrub_statements(&mut conn, &started()).await, Ok(None));
    assert_eq!(edge(&conn, &id).await, (asserted, None, None));
}

/// A failed action moves a frontier row past the cutoff, out of the scrub's
/// reach, so the write itself must replace the node an older build stored.
#[tokio::test]
async fn an_error_edge_replaces_the_node_an_older_build_stored() {
    use crate::journey::capture::{EDGE_WRITE_BINDS, EDGE_WRITE_SQL};
    let (_pg, conn) = database().await;
    seed_frontier(
        &conn,
        APP,
        BEFORE,
        "search#open",
        &modelled(Some(LEAK), None),
    )
    .await;
    let current = modelled(None, None);
    let trigger = json!({
        "actionType": "click", "targetFingerprint": "fp", "chokePoint": "element_action"
    });
    let id = uuid::Uuid::new_v4().to_string();
    let observed_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
    let none: Option<String> = None;
    let no_timeline: Option<Value> = None;
    let to_node = Some(current.clone());
    let fingerprint = Some("fp".to_string());
    let (build, kind, outcome, key) = ("test", "agent_action", "error", "search#open");
    let params: [&(dyn tokio_postgres::types::ToSql + Sync); EDGE_WRITE_BINDS] = [
        &id,
        &observed_at,
        &APP,
        &none,
        &build,
        &build,
        &none,
        &kind,
        &current,
        &to_node,
        &trigger,
        &outcome,
        &key,
        &fingerprint,
        &none,
        &none,
        &no_timeline,
    ];
    conn.query_one(EDGE_WRITE_SQL, &params)
        .await
        .expect("write the error edge");
    assert_eq!(frontier(&conn, APP, key).await, Some(current));
}

/// A backup that carried the marker would stop the database it is restored
/// into from being scrubbed.
#[tokio::test]
async fn the_settings_export_leaves_the_marker_out() {
    let (pg, conn) = database().await;
    scrub_pass(&pg, &started(), &owner()).await;
    conn.execute(
        "INSERT INTO project.settings (key, value) VALUES ('scrub-test-setting', '1')",
        &[],
    )
    .await
    .expect("seed a setting");
    let marked = conn
        .query_opt(SCRUB_MARKER_READ_SQL, &[&TEMPLATE_SCRUB_VERSION])
        .await
        .expect("read the marker");
    assert!(marked.is_some(), "the scrub left no marker");
    let exported = pg.export_all_settings().await.expect("export");
    let has = |key: &str| exported.iter().any(|s| s["key"] == key);
    assert!(has("scrub-test-setting"));
    assert!(!has(TEMPLATE_SCRUB_VERSION));
}

/// A backup made before the export left the marker out still carries it.
#[tokio::test]
async fn a_settings_import_skips_the_marker() {
    use crate::commands::backup::{export_all_data_impl, import_all_data_impl, ImportOptions};
    let (pg, conn) = database().await;
    let mut backup = export_all_data_impl(&pg, None).await.expect("export");
    backup.settings = vec![
        json!({ "key": TEMPLATE_SCRUB_VERSION, "value": "2027-01-01T00:00:00Z" }),
        json!({ "key": "scrub-test-setting", "value": "1" }),
    ];
    for conflict_mode in ["skip", "overwrite"] {
        let options = ImportOptions {
            conflict_mode: conflict_mode.to_string(),
            settings: true,
            ..Default::default()
        };
        import_all_data_impl(&pg, backup.clone(), Some(options))
            .await
            .expect("import");
        let marker = conn
            .query_opt(SCRUB_MARKER_READ_SQL, &[&TEMPLATE_SCRUB_VERSION])
            .await
            .expect("read the marker");
        assert!(marker.is_none(), "{conflict_mode}: the marker was imported");
    }
    let setting = conn
        .query_opt(SCRUB_MARKER_READ_SQL, &[&"scrub-test-setting"])
        .await
        .expect("read the setting");
    assert!(setting.is_some(), "the import wrote no setting at all");
}
