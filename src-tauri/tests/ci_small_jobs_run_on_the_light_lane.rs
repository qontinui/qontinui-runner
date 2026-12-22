//! Regression gate: **three small hosted-only jobs run on the light
//! self-hosted lane, and nothing in them needs what a light host does not
//! promise.**
//!
//! Plan `2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests`
//! (qontinui-dev-notes), Phase 7b-7d. The
//! jobs are `bot-owned-paths-selftest.yml#selftest`,
//! `bot-owned-paths.yml#bot-owned-paths` and
//! `gen-events-hook-suites.yml#suites`. Each queued 10-90 min on the hosted
//! pool for a sub-minute or few-minute job; on the light lane they start at
//! once.
//!
//! # What is pinned
//!
//! * Each job's `runs-on` is BYTE-EQUAL to `seam-gate`'s in ci.yml, the light
//!   lane's `ram-2g` expression. Copying the expression (rather than pinning a
//!   literal here) keeps one spelling: a lane change to `seam-gate` that these
//!   three miss goes red here. The expression's fork-PR clause is asserted
//!   separately, so a fork PR never runs on a self-hosted host.
//! * No step of the three runs `sudo`, `apt-get` or `cargo install`, or uses a
//!   Rust-toolchain-installing action (`setup-node` into the runner's tool
//!   cache is allowed; gen-events uses it). The one toolchain source allowed
//!   is qontinui-schemas' rust-toolchain-store pinned at a full sha: its
//!   entries are sealed and no job runs rustup against them. Those are the criteria plan
//!   `2026-12-01-move-small-hosted-only-runner-ci-jobs-to-the-light-lane` used
//!   to keep `design-guide` and `holder-crates` on hosted: a light host is a
//!   persistent, shared box, so a job must bring nothing it would install.
//! * The selftest's `pull_request` `paths:` filter is EXACTLY its ci-targets
//!   `observes` list, and `push` carries no filter (a host-caused red on main
//!   must re-run on the next push, not wait for one of three files to change).
//! * `gen-events hook suites` refuses push-range-test's cargo-arm skips on any
//!   runner that is not positively GitHub-hosted and names the runner when cargo is missing, so lost
//!   coverage on a light host is a red rather than a green.

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("src-tauri always has a parent")
        .to_path_buf()
}

fn workflow(stem: &str) -> serde_yaml::Value {
    let path = repo_root()
        .join(".github")
        .join("workflows")
        .join(format!("{stem}.yml"));
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn job<'a>(doc: &'a serde_yaml::Value, stem: &str, job: &str) -> &'a serde_yaml::Value {
    doc.get("jobs")
        .and_then(|j| j.get(job))
        .unwrap_or_else(|| panic!("{stem}.yml has no job `{job}`"))
}

fn runs_on(doc: &serde_yaml::Value, stem: &str, name: &str) -> String {
    job(doc, stem, name)
        .get("runs-on")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("{stem}.yml#{name} must carry a `runs-on` expression string"))
        .to_string()
}

/// The jobs this file moves, as (workflow stem, job key).
const MOVED: [(&str, &str); 3] = [
    ("bot-owned-paths-selftest", "selftest"),
    ("bot-owned-paths", "bot-owned-paths"),
    ("gen-events-hook-suites", "suites"),
];

/// The light lane's `ram-2g` expression, read from its reference job.
fn light_lane_ram_2g() -> String {
    let ci = workflow("ci");
    let expr = runs_on(&ci, "ci", "seam-gate");
    assert!(
        expr.contains("vars.RUNNER_CI_LANE_CI || vars.RUNNER_CI_LIGHT_LANE")
            && expr.contains("\"ram-2g\"")
            && expr.contains("'\"ubuntu-latest\"'"),
        "ci.yml#seam-gate is no longer the light lane's ram-2g expression this test copies \
         from; pick the new reference job. Got: {expr}"
    );
    expr
}

#[test]
fn the_moved_jobs_run_on_the_light_lane_expression() {
    let expected = light_lane_ram_2g();
    // A fork PR must never reach a self-hosted host.
    assert!(
        expected.contains(
            "github.event_name != 'pull_request' || \
             github.event.pull_request.head.repo.full_name == github.repository"
        ),
        "the light-lane expression lost its fork-PR clause: {expected}"
    );
    let mut wrong = Vec::new();
    for (stem, name) in MOVED {
        let got = runs_on(&workflow(stem), stem, name);
        if got != expected {
            wrong.push(format!("{stem}.yml#{name}: {got}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "these jobs must run on ci.yml#seam-gate's light-lane expression, byte for byte \
         ({expected}):\n  {}",
        wrong.join("\n  ")
    );
}

/// Every string a step carries in `run:` or `uses:`.
fn step_texts(doc: &serde_yaml::Value, stem: &str, name: &str) -> Vec<String> {
    job(doc, stem, name)
        .get("steps")
        .and_then(|s| s.as_sequence())
        .unwrap_or_else(|| panic!("{stem}.yml#{name} has no `steps:` sequence"))
        .iter()
        .flat_map(|step| {
            ["run", "uses"]
                .into_iter()
                .filter_map(|k| step.get(k).and_then(|v| v.as_str()).map(str::to_string))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The `uses:` of qontinui-schemas' rust-toolchain-store action at a full
/// 40-hex commit. It hands the job a sealed, keyed toolchain entry and runs no
/// `rustup` against a home another job can reach (its README), so it is the
/// toolchain source a persistent shared host may use (plan
/// `2026-12-19-ci-jobs-request-an-os-and-a-size-never-a-repo-or-a-host-pool`
/// D4). Any other spelling, a moving ref included, is still refused.
fn is_pinned_toolchain_store(text: &str) -> bool {
    text.strip_prefix("qontinui/qontinui-schemas/.github/actions/rust-toolchain-store@")
        .is_some_and(|sha| sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[test]
fn the_moved_jobs_install_nothing_on_the_host() {
    const FORBIDDEN: [&str; 6] = [
        "sudo",
        "apt-get",
        "cargo install",
        "rust-toolchain",
        "rustup",
        "setup-rust",
    ];
    let mut hits = Vec::new();
    for (stem, name) in MOVED {
        let doc = workflow(stem);
        let texts = step_texts(&doc, stem, name);
        assert!(!texts.is_empty(), "{stem}.yml#{name}: read no step text");
        for text in texts {
            // The one sanctioned toolchain source on a shared host: a sealed,
            // keyed store entry no job runs rustup against, pinned by full sha.
            if is_pinned_toolchain_store(&text) {
                continue;
            }
            for word in FORBIDDEN {
                if text.contains(word) {
                    hits.push(format!("{stem}.yml#{name}: `{word}` in a step"));
                }
            }
        }
    }
    assert!(
        hits.is_empty(),
        "a light-lane job may not install or escalate on its persistent host (plan \
         2026-12-01-move-small-hosted-only-runner-ci-jobs-to-the-light-lane's criteria); \
         move it back to ubuntu-latest or drop the step:\n  {}",
        hits.join("\n  ")
    );
}

#[test]
fn the_selftest_pr_filter_is_exactly_its_observes_and_push_is_unfiltered() {
    let doc = workflow("bot-owned-paths-selftest");
    let on = doc
        .get("on")
        .or_else(|| doc.get(serde_yaml::Value::Bool(true)))
        .expect("bot-owned-paths-selftest.yml has no `on:`");
    let mut paths: Vec<String> = on
        .get("pull_request")
        .and_then(|t| t.get("paths"))
        .and_then(|p| p.as_sequence())
        .expect("`pull_request` carries no `paths:` filter")
        .iter()
        .filter_map(|p| p.as_str().map(str::to_owned))
        .collect();
    paths.sort();

    let targets_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".qontinui")
        .join("ci-targets.toml");
    let targets: toml::Table = std::fs::read_to_string(&targets_path)
        .expect("read .qontinui/ci-targets.toml")
        .parse()
        .expect("parse .qontinui/ci-targets.toml");
    let mut observes: Vec<String> = targets
        .get("targets")
        .and_then(|t| t.as_array())
        .and_then(|ts| {
            ts.iter().find(|t| {
                t.get("name").and_then(|n| n.as_str()) == Some("bot-owned-paths-selftest")
            })
        })
        .and_then(|t| t.get("observes"))
        .and_then(|o| o.as_array())
        .expect("ci-targets.toml has no `observes` for bot-owned-paths-selftest")
        .iter()
        .filter_map(|p| p.as_str().map(str::to_owned))
        .collect();
    observes.sort();
    assert_eq!(
        paths, observes,
        "the selftest's `pull_request.paths` must be exactly its ci-targets `observes`"
    );
    assert!(
        paths
            .iter()
            .any(|p| p == ".github/workflows/bot-owned-paths-selftest.yml"),
        "the filter must list the workflow's own file"
    );
    assert!(
        on.get("push").and_then(|t| t.get("paths")).is_none(),
        "`push` must stay unfiltered: on the self-hosted lane a host-caused red on main \
         would otherwise stand until one of the filtered files changes"
    );
}

#[test]
fn gen_events_refuses_a_cargo_skip_unless_positively_github_hosted() {
    let doc = workflow("gen-events-hook-suites");
    let step = job(&doc, "gen-events-hook-suites", "suites")
        .get("steps")
        .and_then(|s| s.as_sequence())
        .and_then(|steps| {
            steps.iter().find(|s| {
                s.get("name").and_then(|n| n.as_str())
                    == Some("Run the suites, refusing a vacuous pass")
            })
        })
        .expect("gen-events hook suites has no `Run the suites, refusing a vacuous pass` step");
    assert_eq!(
        step.get("env")
            .and_then(|e| e.get("LANE_ENVIRONMENT"))
            .and_then(|v| v.as_str()),
        Some("${{ runner.environment }}"),
        "the step must read the runner's environment to know it is on the light lane"
    );
    let run = step.get("run").and_then(|r| r.as_str()).unwrap_or_default();
    for needle in [
        "if [ \"$LANE_ENVIRONMENT\" != github-hosted ]; then",
        "push_range_may_skip=no",
        "if ! cargo --version >/dev/null 2>&1; then",
        "${RUNNER_NAME:-unknown}",
        "\"push-range-test.sh|${push_range_may_skip}\"",
    ] {
        assert!(
            run.contains(needle),
            "the suites step lost its self-hosted cargo guard (`{needle}` is gone): on a \
             light host without cargo, push-range-test.sh would skip its two real-cargo \
             arms and the job would stay green"
        );
    }
}
