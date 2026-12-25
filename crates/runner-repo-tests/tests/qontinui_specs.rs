//! spec-multi-app Stream E.9 tests #6 + #7 — `qontinui-specs` CLI
//! `--app` filter behavior.
//!
//! These exercise the compiled binary as a subprocess (the canonical
//! integration-test pattern for a separate `[[bin]]` target). Both are
//! PG-backed: the CLI opens its own short-lived connection, so each test
//! takes a fresh database from the lib's test harness
//! (`qontinui_runner_lib::embedded_pg::test_harness`) and hands its URL to the
//! spawned binary as `RUNNER_DATABASE_URL`, with `QONTINUI_HOME` pointed at an
//! empty temp dir so no real `profiles.json` can override it.
//!
//! - `coverage_rejects_an_unregistered_app_filter` — `--app <unknown id>`
//!   exits 2 and says the id is not registered.
//! - `coverage_without_app_filter_reports_why_the_canonical_schema_cannot_answer`
//!   — on the canonical schema (whose `state_discovery_artifacts` holds an
//!   `artifact` jsonb, and which has no `project.cached_specs`) both metrics
//!   are `unavailable` and each carries its reason.
//! - `coverage_counts_specced_pages_when_cached_specs_can_answer` — once a
//!   `project.cached_specs` with `page_id` exists, `pages_specced` is the
//!   real distinct-page count.
//! - `coverage_reports_a_ratio_when_both_sides_answer_and_says_why_when_none_observed`
//!   — with per-page observation rows, `coverage_pct` is the real ratio, and
//!   with none in the window it is null with `coverage_pct_reason`.
//!
//! Run locally (the tests start their own embedded Postgres):
//!   cargo build -p qontinui-runner --bin mock_claude_cli --bin qontinui-pr --bin qontinui_specs
//!   cargo test -p runner-repo-tests --test qontinui_specs

mod common;

use std::process::Command;

/// The `qontinui_specs` runner bin, resolved by the package's one helper
/// (`common::runner_bin`), which PANICS when it is missing or not a build of
/// this tree's current source, naming the command that builds it. These tests
/// run on every PR (each takes an embedded test database), so CI pre-builds
/// this bin with the test binaries, like `mock_claude_cli` and `qontinui-pr`.
/// `CARGO_BIN_EXE_*`
/// is set only for a test's own package, and this test left the
/// `qontinui-runner` package (plan
/// 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase 4).
fn binary_path() -> String {
    common::runner_bin("qontinui_specs")
        .to_string_lossy()
        .into_owned()
}

/// Run the CLI against `db` with a hermetic profile/DSN environment.
fn run_cli(
    bin: &str,
    db: &qontinui_runner_lib::embedded_pg::test_harness::TestDatabase,
    args: &[&str],
) -> std::process::Output {
    let home = tempfile::tempdir().expect("temp QONTINUI_HOME");
    Command::new(bin)
        .args(args)
        .env("QONTINUI_HOME", home.path())
        .env("RUNNER_DATABASE_URL", db.url())
        .env_remove("QONTINUI_ENV")
        .env_remove("DATABASE_URL")
        .output()
        .expect("spawn qontinui-specs")
}

#[test]
fn coverage_rejects_an_unregistered_app_filter() {
    let bin = binary_path();
    let db = qontinui_runner_lib::embedded_pg::test_harness::fresh_database_blocking();
    let app_id = format!(
        "e9-cli-filter-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );

    // Register a temp app via psql is over the wire; for this test we
    // just pass a typo'd id and assert exit code 2. The full "register
    // then run" path is exercised by the unit tests inside
    // `database/pg/apps.rs::tests`.
    let out = run_cli(
        &bin,
        &db,
        &["coverage", "--app", &app_id, "--format", "json"],
    );

    // Validation rejects an unregistered id with exit 2 + a usable error
    // message listing valid app_ids.
    let code = out.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        code, 2,
        "expected exit 2 on unregistered --app filter; stderr={}",
        stderr
    );
    assert!(
        stderr.contains(&app_id) && stderr.contains("not registered"),
        "stderr must explain the rejection: {}",
        stderr
    );
}

/// Run `coverage --format json` with no `--app` and return the single
/// `(aggregate)` section (a fresh database registers no apps).
fn aggregate_coverage(
    bin: &str,
    db: &qontinui_runner_lib::embedded_pg::test_harness::TestDatabase,
) -> serde_json::Value {
    let out = run_cli(bin, db, &["coverage", "--format", "json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "expected exit 0 with no --app filter; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("--format json output must parse as JSON");
    let sections = parsed.as_object().expect("top-level per-app object map");
    assert_eq!(
        sections.keys().collect::<Vec<_>>(),
        vec!["(aggregate)"],
        "no app is registered, so the one section is the aggregate: {parsed}"
    );
    sections["(aggregate)"].clone()
}

#[test]
fn coverage_without_app_filter_reports_why_the_canonical_schema_cannot_answer() {
    let bin = binary_path();
    let db = qontinui_runner_lib::embedded_pg::test_harness::fresh_database_blocking();
    let section = aggregate_coverage(&bin, &db);

    assert_eq!(section["pages_observed"], "unavailable", "{section}");
    assert_eq!(section["pages_specced"], "unavailable", "{section}");
    assert!(section["coverage_pct"].is_null(), "{section}");
    let observed = section["pages_observed_reason"].as_str().unwrap_or("");
    assert!(
        observed.contains("project.state_discovery_artifacts has no pathname/captured_at")
            && observed.contains("`artifact` jsonb"),
        "pages_observed must say why the canonical table cannot answer: {section}"
    );
    assert_eq!(
        section["pages_specced_reason"], "project.cached_specs is not present",
        "{section}"
    );
    assert_eq!(section["window_days"], 90, "{section}");
    assert_eq!(section["backlog"], serde_json::json!([]), "{section}");
}

#[test]
fn coverage_counts_specced_pages_when_cached_specs_can_answer() {
    let bin = binary_path();
    let db = qontinui_runner_lib::embedded_pg::test_harness::fresh_database_blocking();
    exec_sql(
        &db,
        "CREATE TABLE project.cached_specs (page_id text NOT NULL); \
         INSERT INTO project.cached_specs VALUES ('/a'), ('/a'), ('/b');",
    );

    let section = aggregate_coverage(&bin, &db);
    assert_eq!(section["pages_specced"], 2, "distinct page_ids: {section}");
    assert!(section.get("pages_specced_reason").is_none(), "{section}");
    // The observed side is still unanswerable on this schema, so there is no
    // ratio to report.
    assert_eq!(section["pages_observed"], "unavailable", "{section}");
    assert!(section["coverage_pct"].is_null(), "{section}");
    assert!(
        section.get("coverage_pct_reason").is_none(),
        "the unavailable side's own reason explains the null: {section}"
    );
}

/// Run `sql` against `db` on a throwaway runtime.
fn exec_sql(db: &qontinui_runner_lib::embedded_pg::test_harness::TestDatabase, sql: &str) {
    // Built through `Builder` so the owned runtime type is never named:
    // clippy's `disallowed-types` refuses `tokio::runtime::Runtime` crate-wide.
    // This test thread is synchronous, so dropping the runtime here is safe.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let (client, conn) = tokio_postgres::connect(db.url(), tokio_postgres::NoTls)
            .await
            .expect("connect to the test database");
        tokio::spawn(conn);
        client.batch_execute(sql).await.expect("run the seed SQL");
    });
}

#[test]
fn coverage_reports_a_ratio_when_both_sides_answer_and_says_why_when_none_observed() {
    let bin = binary_path();
    let db = qontinui_runner_lib::embedded_pg::test_harness::fresh_database_blocking();
    // Give the observed side the per-page shape the query reads.
    exec_sql(
        &db,
        "ALTER TABLE project.state_discovery_artifacts \
             ADD COLUMN pathname text, ADD COLUMN captured_at timestamptz; \
         CREATE TABLE project.cached_specs (page_id text NOT NULL); \
         INSERT INTO project.cached_specs VALUES ('/a'), ('/b');",
    );

    let empty = aggregate_coverage(&bin, &db);
    assert_eq!(empty["pages_specced"], 2, "{empty}");
    assert_eq!(empty["pages_observed"], 0, "{empty}");
    assert!(empty["coverage_pct"].is_null(), "{empty}");
    assert_eq!(
        empty["coverage_pct_reason"], "no pages observed in window",
        "{empty}"
    );
    assert!(empty.get("pages_observed_reason").is_none(), "{empty}");

    // Four observed pages, two of them specced; one observation is outside
    // the 90-day window and does not count.
    exec_sql(
        &db,
        "INSERT INTO project.state_discovery_artifacts \
             (id, window_days, artifact, pathname, captured_at) VALUES \
           (gen_random_uuid(), 7, '{}', '/a', now()), \
           (gen_random_uuid(), 7, '{}', '/b', now()), \
           (gen_random_uuid(), 7, '{}', '/c', now()), \
           (gen_random_uuid(), 7, '{}', '/c', now()), \
           (gen_random_uuid(), 7, '{}', '/d', now()), \
           (gen_random_uuid(), 7, '{}', '/old', now() - interval '200 days');",
    );
    let full = aggregate_coverage(&bin, &db);
    assert_eq!(full["pages_observed"], 4, "{full}");
    assert_eq!(full["coverage_pct"], 50.0, "2 specced / 4 observed: {full}");
    assert!(full.get("coverage_pct_reason").is_none(), "{full}");
    assert_eq!(
        full["backlog"],
        serde_json::json!(["/c", "/d"]),
        "observed but unspecced, most-observed first: {full}"
    );
}
