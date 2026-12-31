//! Regression gate: **the Rust test job builds and runs under SEPARATE,
//! separately-bounded steps, and the RUN step owns the ingest's log.**
//!
//! Plan `2026-09-17-the-windows-test-gate-is-a-90-minute-build-wearing-a-test-shaped-bound`,
//! Phases 1 and 3.
//!
//! # What went wrong, and why a shape test is the right gate
//!
//! `ci.yml`'s job `test` used to run one `cargo test --verbose` under one
//! `timeout-minutes: 90`. `cargo test` compiles *and* executes, so that single
//! bound covered (dependency compile + workspace codegen + test-binary link +
//! test execution) — while the step's own documenting comment reasoned almost
//! entirely about **test** durations and test **hangs**. Measured across both
//! attempts of run `35043646051` (windows leg): the whole test RUN phase is
//! **5m26s**, while compilation is ~37 min on a healthy attempt and 86m07s on
//! the bad one. The bound was named for the 5 minutes and spent on the rest.
//!
//! On attempt 1 the step expired at exactly 90 minutes, **mid-suite**. Be
//! precise about that, because the obvious reading is wrong and this file
//! carried it for one revision: the `test result: ok. 1354 passed` line two
//! minutes before the kill is **one binary of 29**, not the suite. The largest
//! binary (9905 tests) started at 02:58:22, was still emitting `ok` lines at
//! 03:00:25, and never reported at all — the run was ~62% complete, and 7112
//! of the suite's 11,486 tests reached coord. Nothing about that run says the
//! tests passed.
//!
//! A bound sized against the wrong quantity cannot be tuned correctly and
//! cannot attribute its own expiry. Measured on that same attempt, the split
//! would have held: build 86m07s under a 90-minute build bound (3m53s of
//! slack), run 5m26s under a 20-minute one.
//!
//! The remedy is structural rather than numeric, which is exactly the kind of
//! property a workflow-shape test can hold and a comment cannot: two steps, two
//! bounds, the run bound strictly smaller. Merge them back and the attribution
//! is gone again with nothing to notice.
//!
//! # The log-ownership assertion is not decoration
//!
//! `scripts/ci-test-results-ingest.mjs` parses `cargo-test-output.log`, and its
//! recognition gate (`hasCargoTestOutput` in `scripts/ci-flake-analyze.mjs`)
//! keys ONLY on run-phase lines — `test result:`, `running N tests`,
//! `test … ... ok|FAILED|ignored`. A `--no-run` log carries none of them. So if
//! the BUILD step were ever the one writing that filename, every ingest would
//! parse as `unparsed` and coord's flakiness history for this repo would
//! silently stop being written. The run step owning that name is a contract.
//!
//! # Scope
//!
//! This asserts the SHAPE of job `test`, never the numbers themselves beyond
//! their ordering. Re-sizing either bound against a re-measured window is the
//! plan's Phase 5 and is deliberately left free — what is pinned is that both
//! bounds EXIST and that the run bound stays the smaller of the two.
//!
//! Sibling precedent, and the file to copy when adding another of these:
//! `crates/runner-repo-tests/tests/repo_lints/workflow_paths_self_inclusion.rs`.

use crate::common;

use std::path::PathBuf;

/// The checkout root (holds `.github/`, `Cargo.lock`, `package.json`),
/// from the package's one path helper.
fn repo_root() -> PathBuf {
    common::repo_root()
}

fn ci_workflow() -> serde_yaml::Value {
    let path = repo_root().join(".github").join("workflows").join("ci.yml");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

/// The `steps:` sequence of one job.
fn job_steps(doc: &serde_yaml::Value, job: &str) -> Vec<serde_yaml::Value> {
    doc.get("jobs")
        .and_then(|j| j.get(job))
        .and_then(|j| j.get("steps"))
        .and_then(|s| s.as_sequence())
        .unwrap_or_else(|| panic!("job `{job}` has no `steps:` sequence in ci.yml"))
        .clone()
}

fn step_name(step: &serde_yaml::Value) -> Option<&str> {
    step.get("name").and_then(|n| n.as_str())
}

fn find_step<'a>(steps: &'a [serde_yaml::Value], name: &str) -> &'a serde_yaml::Value {
    steps
        .iter()
        .find(|s| step_name(s) == Some(name))
        .unwrap_or_else(|| {
            let present: Vec<&str> = steps.iter().filter_map(step_name).collect();
            panic!("ci.yml job has no step named `{name}`. Present: {present:?}")
        })
}

fn position(steps: &[serde_yaml::Value], name: &str) -> usize {
    steps
        .iter()
        .position(|s| step_name(s) == Some(name))
        .unwrap_or_else(|| panic!("no step named `{name}`"))
}

/// `timeout-minutes` as an integer. A step that carries none fails loudly
/// rather than defaulting — an unbounded step is the condition this whole test
/// exists over.
fn timeout_minutes(step: &serde_yaml::Value, name: &str) -> u64 {
    step.get("timeout-minutes")
        .unwrap_or_else(|| {
            panic!(
                "step `{name}` carries no `timeout-minutes`. Both halves of the \
                 build/run split must be bounded — an unbounded half re-creates \
                 the composite bound this split removed, one step over."
            )
        })
        .as_u64()
        .unwrap_or_else(|| {
            panic!(
                "step `{name}`'s `timeout-minutes` is not a plain integer. GitHub \
                 accepts an expression here, but this job's bounds are read by \
                 humans sizing them against a measured distribution, so keep them \
                 literal."
            )
        })
}

/// A mapping's keys, sorted, with a non-string key rendered rather than
/// dropped (so it fails a comparison instead of vanishing from it). A value
/// that is not a mapping has no keys.
fn sorted_keys(v: &serde_yaml::Value) -> Vec<String> {
    let mut keys: Vec<String> = v
        .as_mapping()
        .map(|m| {
            m.keys()
                .map(|k| k.as_str().map_or_else(|| format!("{k:?}"), str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    keys.sort();
    keys
}

fn run_body(step: &serde_yaml::Value, name: &str) -> String {
    step.get("run")
        .and_then(|r| r.as_str())
        .unwrap_or_else(|| panic!("step `{name}` has no `run:` body"))
        .to_string()
}

/// A `run:` body with its shell COMMENT lines removed.
///
/// This distinction is load-bearing and was found by this very test failing on
/// its first run: the build step's body carries a comment explaining that it
/// deliberately does **not** write `cargo-test-output.log`, and a naive
/// `body.contains("cargo-test-output.log")` matched that explanation and
/// declared the contract broken. A shape test that cannot tell a command from a
/// comment about the command produces exactly the confident-wrong answer it
/// exists to prevent — so every assertion about what a step *does* reads this,
/// and only prose assertions may read the raw body.
///
/// Whole-line comments only: a trailing `#` inside a command can be quoted, and
/// this file is not in the business of re-implementing shell lexing.
fn command_lines(step: &serde_yaml::Value, name: &str) -> String {
    run_body(step, name)
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A real cargo INVOCATION, as opposed to the word "cargo" inside a log
/// filename (`cargo-test-build.log`) or a sentence. Anchored on a cargo
/// subcommand so `cargo-test-output.log` cannot match.
/// Catches a toolchain selector (`cargo +1.95.0 test`), leading flags
/// (`cargo --offline test`) and a path-qualified binary
/// (`~/.cargo/bin/cargo test`). It cannot catch an indirected `$CARGO test`;
/// no regex on the spelling can, and that is a deliberate bound rather than an
/// oversight.
///
/// The toolchain-selector arm guards a form this repo does NOT currently spell
/// anywhere — `git grep 'cargo +'` finds no invocation — and an earlier version
/// of this comment claimed it did, which was false. It is kept because
/// `rust-toolchain.toml` pins `channel = "1.95.0"` and `+1.95.0` is the natural
/// edit the next person reaches for; the pattern should not have to be widened
/// in the same commit that reintroduces the defect.
static CARGO_INVOCATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?m)(^|[|;&(]\s*|\s|/)cargo(\s+\+\S+)?(\s+--?\S+)*\s+(test|build|run|check|clippy|nextest)\b",
    )
    .expect("the cargo-invocation pattern compiles")
});

const BUILD: &str = "Build Rust tests";
const RUN: &str = "Run Rust tests";

#[test]
fn rust_tests_are_built_and_run_in_separate_bounded_steps() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");

    let build = find_step(&steps, BUILD);
    let run = find_step(&steps, RUN);

    // Order matters: a run step that precedes its build step would execute
    // against whatever the previous job left behind.
    assert!(
        position(&steps, BUILD) < position(&steps, RUN),
        "`{BUILD}` must come before `{RUN}`"
    );

    // The `id:`s are pinned HERE and not merely referenced elsewhere. Three
    // later steps read `${{ steps.<id>.outcome }}`; a renamed or deleted `id`
    // makes every one of those expressions expand to the EMPTY STRING in CI —
    // silently, since a GitHub expression referencing an unknown step is not an
    // error. The substring assertion on the ingest's `run:` body below would
    // still pass, because it never looks at these steps. This was the one
    // assertion in this file that would have passed against a broken workflow.
    assert_eq!(
        build.get("id").and_then(|v| v.as_str()),
        Some("build_rust_tests"),
        "`{BUILD}` must keep `id: build_rust_tests` — the expiry summariser and \
         the memory sampler both read `steps.build_rust_tests.outcome`, and an \
         unknown step id expands to the empty string rather than erroring"
    );
    assert_eq!(
        run.get("id").and_then(|v| v.as_str()),
        Some("run_rust_tests"),
        "`{RUN}` must keep `id: run_rust_tests` — the expiry summariser, the \
         memory sampler and the coord ingest's `--gating-outcome` all read \
         `steps.run_rust_tests.outcome`"
    );

    let build_bound = timeout_minutes(build, BUILD);
    let run_bound = timeout_minutes(run, RUN);

    // The ordering — not the values — is the invariant. It is what encodes
    // "this bound is a TEST bound and that one is a BUILD bound"; equal bounds
    // would mean the split had been made and then un-made in effect.
    assert!(
        run_bound < build_bound,
        "the run bound ({run_bound}) must be strictly smaller than the build \
         bound ({build_bound}). This assertion pins the ORDERING only — the \
         numbers are Phase 5's to re-size. What the ordering encodes is that one \
         of these is a compile clock and the other is a test clock: measured on \
         run 35043646051 attempt 2, the build phase is ~37 min and the whole run \
         phase is 5m26s."
    );

    let build_run = command_lines(build, BUILD);
    let run_run = command_lines(run, RUN);

    // The build half BUILDS the tests and runs none: `cargo build --tests`
    // (plan 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests,
    // Phase 4 review A1 — it replaced `cargo test --no-run` so the runner bins
    // the moved tests execute ride in the SAME invocation). Either way, a
    // build half that ran the suite would make the split measure nothing.
    assert!(
        build_run
            .lines()
            .any(|l| l.trim_start().starts_with(TEST_BUILD_PREFIX)),
        "`{BUILD}` must build the tests with `{TEST_BUILD_PREFIX} …` and run none. \
         Body was:\n{build_run}"
    );
    assert!(
        !build_run
            .lines()
            .any(|l| l.trim_start().starts_with("cargo test") && !l.contains("--no-run")),
        "`{BUILD}` must not RUN tests; both steps would run the suite and the \
         split would measure nothing"
    );

    // The session-lifecycle kernel crate (plan
    // 2026-10-28-one-session-lifecycle-authority, Phase 37) is a separate
    // workspace member: a bare `cargo test --no-run` from `src-tauri` builds
    // only `qontinui-runner`'s tests, so the kernel's would never run in the
    // required job nor reach the ingest. So is the interim host CLI built on
    // it (same plan, Phase 40), and so is the spec-check crate (plan
    // 2026-11-06-no-verification-instrument-reads-an-absence-as-a-pass,
    // Phase 1c), whose verdict tests ran in no CI job before it was named.
    // Every package is named, each as a whole token: `-p session-lifecycle`
    // is a prefix of `-p session-lifecycle-cli`, so a substring test would
    // let the kernel's name go missing unnoticed.
    let build_tokens: Vec<&str> = build_run.split_whitespace().collect();
    // `-p runner-repo-tests` holds the runner's integration tests (plan
    // 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase
    // 4), `coord_schema_authorship` among them: a policy-named invariant.
    for package in [
        "-p qontinui-runner",
        "-p session-lifecycle",
        "-p session-lifecycle-cli",
        "-p runner-repo-tests",
        "-p qontinui-spec-check",
    ] {
        let name = package.trim_start_matches("-p ");
        assert!(
            build_tokens.windows(2).any(|w| w == ["-p", name]),
            "`{BUILD}` must build `{package}`'s tests: the required job runs \
             only the binaries the build half printed, so a package it does \
             not name has no tests in CI at all"
        );
    }

    // THE assertion this file exists for after run 35477464051. A second cargo
    // invocation re-checks freshness, and `tauri::generate_context!()` writes
    // its codegen assets into OUT_DIR ~4 s AFTER the fingerprint cargo recorded
    // for the very compilation that produced them — so the package is an input
    // to itself and every later invocation rebuilds it. Both legs expired at 20
    // minutes COMPILING, with rustc still running at the kill. The run half
    // must therefore execute the binaries the build half already produced, and
    // must never reach for cargo again.
    assert!(
        !CARGO_INVOCATION.is_match(&run_run),
        "`{RUN}` must NOT invoke cargo. A second cargo invocation re-checks \
         freshness, and this crate is permanently Dirty across invocations \
         (tauri-codegen writes into OUT_DIR after the fingerprint), so it \
         rebuilds the whole package inside the TEST clock — which is exactly \
         what the split exists to prevent. Run the `Executable` paths the \
         build half printed instead. Body was:\n{run_run}"
    );
    assert!(
        run_run.contains("cargo-test-build.log"),
        "`{RUN}` must recover the test-binary paths from the build half's log \
         (`cargo-test-build.log`), where scripts/ci/cargo-test-executables.mjs \
         wrote one `Executable `<path>`` line per test target"
    );
    assert!(
        run_run.contains("Running `%s`") || run_run.contains("Running `"),
        "`{RUN}` must emit cargo's own ``Running `<path>``` announcement before \
         each binary: `binaryIdFromAnnouncementLine` in \
         scripts/ci-flake-analyze.mjs reads it to attribute each `test … ok` \
         line to its binary, so dropping it silently strips the coord ingest's \
         binary attribution"
    );
    // ⚠️ THE ASSERTION THAT WOULD HAVE CAUGHT THE WORST BUG IN THIS FILE'S
    // HISTORY. A rewrite of the run step dropped its `shell: bash` line, and
    // nothing here noticed: five review rounds and a mutation-proof pass went
    // by, while this file's own comments REASONED FROM `shell: bash` being
    // present. These steps also run as `test-windows` (one shared step list,
    // pinned identical below), on windows-latest, where GitHub's default
    // shell is PowerShell, and this workflow declares no `defaults:`
    // block — so a bash body with no `shell:` is dot-sourced into pwsh and dies
    // at parse, on a branch-protection-required check.
    for name in [BUILD, RUN] {
        assert_eq!(
            find_step(&steps, name)
                .get("shell")
                .and_then(|v| v.as_str()),
            Some("bash"),
            "step `{name}` must declare `shell: bash`. The same steps run as \
             `test-windows` on windows-latest, where the default shell is PowerShell and \
             this bash body would fail to parse; the workflow carries no \
             `defaults:` block to inherit from."
        );
    }

    // cargo runs a test binary with cwd = the package manifest dir. Every path
    // the run step recovers is absolute, so this `cd` looks removable — and a
    // fixture read by relative path would then fail as if the TEST were broken.
    assert!(
        run_run.contains("cd src-tauri"),
        "`{RUN}` must `cd src-tauri` before executing the binaries: cargo set \
         that cwd for them, and this step is now the only thing reproducing it"
    );

    // Windows paths from cargo carry no forward slash, and bash PATH-searches a
    // command word without one instead of exec'ing it (`absolute_program()`) —
    // so the raw path dies `command not found` (127) on the windows leg.
    assert!(
        run_run.contains(r#"${b//\\//}"#),
        "`{RUN}` must normalise backslashes before exec: cargo prints \
         `D:\\a\\...\\foo.exe`, which contains no `/`, and bash looks such a \
         word up in $PATH rather than executing it"
    );

    assert!(
        run_run.contains("Refusing to report a pass over zero binaries"),
        "`{RUN}` must refuse when it recovers zero binaries. A green step over \
         an empty binary list is a vacuous pass, which is the defect class this \
         whole change is about"
    );

    // `set -o pipefail` before every `| tee`: without it `tee`'s exit code
    // (always 0) is the step's, silently turning every red green. The step's
    // own comment has recorded this since before the split; it is load-bearing
    // on BOTH halves now.
    // `shell: bash` already runs as `bash --noprofile --norc -eo pipefail {0}`,
    // so this is defence in depth rather than the mechanism — the claim that
    // "without it every red goes green" is NOT true of these steps as spelled.
    // What it guards is the shell being respelled later (`shell: sh`, an
    // explicit `bash {0}`, a `bash -c` wrapper), after which `cargo test | tee`
    // really would report tee's always-zero exit code.
    for (name, body) in [(BUILD, &build_run), (RUN, &run_run)] {
        assert!(
            body.contains("set -o pipefail"),
            "step `{name}` pipes cargo into `tee` and must `set -o pipefail` \
             first. GitHub's own `shell: bash` invocation already sets it, so \
             this is defence in depth against the shell being respelled — but \
             it is cheap and the failure it prevents is every red reading green"
        );
    }
}

#[test]
fn the_run_step_is_the_one_that_writes_the_coord_ingest_log() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");

    let build_run = command_lines(find_step(&steps, BUILD), BUILD);
    let run_run = command_lines(find_step(&steps, RUN), RUN);

    assert!(
        run_run.contains("cargo-test-output.log"),
        "`{RUN}` must write `cargo-test-output.log` — that is the file \
         `scripts/ci-test-results-ingest.mjs` parses, and its recognition gate \
         (`hasCargoTestOutput`) keys only on run-phase lines"
    );
    assert!(
        !build_run.contains("cargo-test-output.log"),
        "`{BUILD}` must NOT write `cargo-test-output.log`. A `--no-run` log \
         carries no `test result:` / `running N tests` / `test … ... ok` line, \
         so the ingest would parse every run as `unparsed` and coord's \
         flakiness history for this repo would silently stop being written."
    );

    // The ingest itself must be told the gating step's outcome (Phase 4a), or a
    // timed-out job's rows land in coord.test_results unqualified — the #1545
    // shape, where 7112 rows of a suite that was only ~62% through were
    // recorded against a `failure` job with nothing marking either fact.
    let ingest = find_step(&steps, "Report test results to coord (best-effort)");
    let ingest_run = command_lines(ingest, "Report test results to coord (best-effort)");
    assert!(
        ingest_run.contains("--gating-outcome"),
        "the coord ingest must be passed `--gating-outcome`, or an ingest \
         written after a non-success gating step is indistinguishable from a \
         clean one"
    );
    assert!(
        ingest_run.contains("steps.run_rust_tests.outcome"),
        "`--gating-outcome` must be fed from the RUN step's own `outcome`, not \
         from a literal or from the job status"
    );
}

#[test]
fn every_consumer_of_a_step_outcome_names_an_id_that_exists() {
    // Pinning the `id:` DEFINITIONS (above) is half the contract. The other
    // half is that nothing references an id that is not defined: a GitHub
    // expression naming an unknown step is not an error, it expands to the
    // EMPTY STRING — so a typo in a CONSUMER is silent, and every downstream
    // arm then reads UNKNOWN forever while every other test in this file stays
    // green.
    //
    // EVERY string value of every step, recursively — not just `run:` and
    // `if:`. GitHub evaluates the `steps` context in `env:`, `with:`, `name:`
    // and `continue-on-error:` too, and a review demonstrated the gap by
    // moving a typo'd reference into a step-level `env:` value, where a
    // two-key scan found nothing. A comment promising to cover "a fourth
    // consumer added later" has to actually cover one.
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");

    let defined: Vec<String> = steps
        .iter()
        .filter_map(|s| s.get("id").and_then(|v| v.as_str()).map(str::to_string))
        .collect();

    // `${{ steps.<id>.outcome }}` / `.conclusion` / `.outputs.…`
    let re = regex::Regex::new(r"steps\.([A-Za-z_][A-Za-z0-9_-]*)\.")
        .expect("the reference pattern compiles");

    /// Every string leaf of a YAML value, with `run:` bodies stripped of their
    /// shell comment lines — the same command-vs-comment distinction
    /// `command_lines` exists for, so a comment naming a retired id cannot red
    /// the build for no reason.
    fn string_leaves(value: &serde_yaml::Value, key: Option<&str>, out: &mut Vec<String>) {
        match value {
            serde_yaml::Value::String(text) => {
                if key == Some("run") {
                    out.push(
                        text.lines()
                            .filter(|l| !l.trim_start().starts_with('#'))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                } else {
                    out.push(text.clone());
                }
            }
            serde_yaml::Value::Sequence(items) => {
                for item in items {
                    string_leaves(item, None, out);
                }
            }
            serde_yaml::Value::Mapping(map) => {
                for (k, v) in map {
                    string_leaves(v, k.as_str(), out);
                }
            }
            _ => {}
        }
    }

    let mut referenced: Vec<String> = Vec::new();
    for step in &steps {
        let mut leaves = Vec::new();
        string_leaves(step, None, &mut leaves);
        for text in &leaves {
            for cap in re.captures_iter(text) {
                referenced.push(cap[1].to_string());
            }
        }
    }

    // A COUNT, not merely non-emptiness. `!is_empty()` would not notice the
    // scan silently dropping four of the five references it should see, which
    // is exactly the failure a two-key scan had.
    assert!(
        referenced.len() >= 5,
        "expected at least the 5 `steps.<id>.` references the split introduces \
         (summariser x2, sampler x2, ingest x1) — found {}: {referenced:?}. A \
         scan that silently stops seeing them is vacuous in the way this test \
         exists to prevent.",
        referenced.len()
    );
    for id in ["build_rust_tests", "run_rust_tests"] {
        assert!(
            referenced.iter().any(|r| r == id),
            "the scan must see at least one `steps.{id}.` reference; it found {referenced:?}"
        );
    }

    for id in &referenced {
        assert!(
            defined.contains(id),
            "job `test` references `steps.{id}.` but no step carries `id: {id}`. \
             GitHub expands an unknown step reference to the EMPTY STRING rather \
             than failing, so this typo is silent in CI. Defined ids: {defined:?}"
        );
    }
}

#[test]
fn an_expiry_is_explained_and_the_memory_peak_is_sampled() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");

    // Phase 2: the expiry summariser. It must be conditioned on `failure()`,
    // because a default `success()` would never run on the one state it exists
    // to explain.
    let explain = find_step(&steps, "Explain which Rust test phase the bound expired in");
    let explain_if = explain
        .get("if")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("the expiry summariser must carry an `if:` condition"));
    assert!(
        explain_if.contains("failure()"),
        "the expiry summariser's `if:` must include `failure()`, got `{explain_if}` \
         — a step that only runs on success cannot explain a failure"
    );

    // Phase 3 step 1: the post-step memory sampler. `if: always()` is the whole
    // point — the runs whose peak matters are the ones that EXPIRED, and a
    // sampler gated on success measures exactly the population that did not
    // need measuring.
    let sampler = find_step(&steps, "Windows memory peak after the Rust test steps");
    let sampler_if = sampler
        .get("if")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("the memory sampler must carry an `if:` condition"));
    assert!(
        sampler_if.contains("always()"),
        "the memory sampler's `if:` must include `always()`, got `{sampler_if}` \
         — without it an expired step reports no peak, and the expired runs are \
         precisely the ones the CARGO_BUILD_JOBS retune is gated on"
    );

    // Phase 3 step 1b: the reading must reach the job LOG, not only the job
    // summary. No API exposes a job summary (`check-runs/<id>` returns
    // `output.summary: ""`), so a summary-only sampler produces a peak nobody
    // can collect and the soak it exists for never completes. `tee -a` keeps
    // the summary AND writes the log; `MEMPEAK` is the line the soak greps.
    let sampler_body = command_lines(sampler, "Windows memory peak after the Rust test steps");
    assert!(
        sampler_body.contains("MEMPEAK name=") && sampler_body.contains("peak_mb="),
        "the memory sampler must emit one greppable `MEMPEAK name=… peak_mb=…` \
         line per pagefile — that line is what the CARGO_BUILD_JOBS soak reads \
         back out of `gh api …/actions/jobs/<id>/logs`"
    );
    assert!(
        sampler_body.contains("MEMPEAK unknown=1"),
        "a sampler that read no pagefile must say `MEMPEAK unknown=1`, never \
         print nothing (an absent line reads as \"no data\", a zero as \"no peak\")"
    );
    assert!(
        sampler_body.contains("tee -a \"$GITHUB_STEP_SUMMARY\""),
        "the memory sampler must write the summary through `tee -a \
         \"$GITHUB_STEP_SUMMARY\"` so the same lines land in the job log"
    );
    // Every OTHER mention of the summary is a write that bypasses the log
    // (`>>`, `>>"$…"`, `> $…`, any spelling): with the one `tee -a` removed,
    // nothing in the commands may name the summary file at all.
    let without_tee = sampler_body.replace("tee -a \"$GITHUB_STEP_SUMMARY\"", "");
    assert!(
        !without_tee.contains("GITHUB_STEP_SUMMARY"),
        "the memory sampler must reach $GITHUB_STEP_SUMMARY ONLY through `tee -a` \
         — any other write sends the reading to the summary alone, which no API \
         exposes"
    );

    // Neither diagnostic may become a second way to fail the job.
    for (name, step) in [
        (
            "Explain which Rust test phase the bound expired in",
            explain,
        ),
        ("Windows memory peak after the Rust test steps", sampler),
    ] {
        assert_eq!(
            step.get("continue-on-error").and_then(|v| v.as_bool()),
            Some(true),
            "step `{name}` is a diagnostic and must carry `continue-on-error: true`"
        );
        assert!(
            step.get("timeout-minutes").is_none(),
            "step `{name}` must NOT carry a step-level `timeout-minutes`: paired \
             with `continue-on-error` a trip cancels the whole JOB, not the step \
             (the mechanism that broke the reverted nextest shadow)"
        );
    }
}

#[test]
fn the_compile_throttle_is_on_the_build_half_and_the_keychain_guard_on_both() {
    // Phase 3 step 2 will move the `CARGO_BUILD_JOBS` value once a soak window
    // of peaks exists. What must not happen meanwhile is the expression being
    // flattened to a single literal, which silently retunes the ubuntu leg too.
    //
    // ⚠️ `CARGO_BUILD_JOBS` is asserted on the BUILD half ONLY, and that
    // narrowing is the point rather than an oversight. An earlier cut required
    // it on both, back when the run half invoked `cargo test`. The run half now
    // executes already-built binaries and compiles nothing, so a compile
    // throttle there would be cargo-cult — and pinning one would actively
    // mislead the next reader into thinking something still compiles.
    //
    // `QONTINUI_DISABLE_KEYCHAIN` goes the other way and IS required on both:
    // it short-circuits `keychain_enabled()` in src-tauri/src/auth.rs, the
    // macOS keychain hang is a RUNTIME hang, and the run half is where tests
    // execute. macOS is out of the matrix today, which is exactly why dropping
    // it would go unnoticed until it is re-added.
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");

    let build_env = find_step(&steps, BUILD)
        .get("env")
        .unwrap_or_else(|| panic!("step `{BUILD}` must carry an `env:` mapping"));
    let jobs = build_env
        .get("CARGO_BUILD_JOBS")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("step `{BUILD}` must carry a `CARGO_BUILD_JOBS` env entry"));
    assert!(
        jobs.contains("matrix.platform") && jobs.contains("windows-latest"),
        "`{BUILD}`'s `CARGO_BUILD_JOBS` must stay a per-platform expression, got \
         `{jobs}` — the windows and ubuntu legs are throttled for different \
         reasons (pagefile commit headroom vs the OOM killer) and a single \
         literal retunes both at once"
    );

    for name in [BUILD, RUN] {
        let env = find_step(&steps, name)
            .get("env")
            .unwrap_or_else(|| panic!("step `{name}` must carry an `env:` mapping"));
        assert_eq!(
            env.get("QONTINUI_DISABLE_KEYCHAIN")
                .and_then(|v| v.as_str()),
            Some("1"),
            "step `{name}` must keep `QONTINUI_DISABLE_KEYCHAIN: \"1\"` — the \
             macOS keychain hang is a runtime hang and eats the whole bound"
        );
    }
}

#[test]
fn the_memory_sampler_is_gated_to_the_windows_leg() {
    // Without the platform gate the step runs on ubuntu, `powershell` is not
    // found, `bash -e` aborts the group, and `continue-on-error: true` swallows
    // it — a diagnostic that reports nothing and says nothing about reporting
    // nothing. Asserted separately from the `always()` check so a failure names
    // which half broke.
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let sampler = find_step(&steps, "Windows memory peak after the Rust test steps");
    let cond = sampler
        .get("if")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("the memory sampler must carry an `if:` condition"));

    // The full `== 'windows-latest'` substring, not just the platform name: a
    // `!=` would satisfy a bare `contains("windows-latest")` while inverting
    // the gate and running powershell on ubuntu only.
    assert!(
        cond.contains("matrix.platform == 'windows-latest'"),
        "the memory sampler's `if:` must gate on \
         `matrix.platform == 'windows-latest'`, got `{cond}`"
    );
}

/// Plan 2026-12-21-runner-ubuntu-test-reruns-fall-to-a-hosted-floor-that-cannot-build-the-test-binary,
/// Phase 2. `flake-escalation.yml`'s census and `test-timings.yml`'s ubuntu leg
/// compile the same `qontinui_runner` bin test target on the same hosted VM, so
/// a swapfile raised in one workflow only leaves the others exposed to the
/// deaths it was raised for.
#[test]
fn the_hosted_swapfile_is_the_same_size_wherever_the_bin_test_target_is_built() {
    const SWAP: &str = "Add swapfile (Ubuntu \u{2014} guard against link-time OOM)";
    let size = |file: &str, job: &str| -> String {
        let path = repo_root().join(".github").join("workflows").join(file);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let doc: serde_yaml::Value =
            serde_yaml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
        let steps = job_steps(&doc, job);
        let body = command_lines(find_step(&steps, SWAP), SWAP);
        body.lines()
            .find_map(|l| {
                l.trim()
                    .strip_prefix("sudo fallocate -l ")?
                    .strip_suffix(" /swapfile")
            })
            .unwrap_or_else(|| panic!("{file}: `{SWAP}` allocates no /swapfile:\n{body}"))
            .to_string()
    };
    let ci = size("ci.yml", "test");
    for (file, job) in [
        ("flake-escalation.yml", "census"),
        ("test-timings.yml", "timings"),
    ] {
        assert_eq!(
            ci,
            size(file, job),
            "{file} `{job}` compiles the bin test target ci.yml `test` compiles, \
             on the same hosted VM, so their swapfiles must match"
        );
    }
}

/// Same plan and phase. The heartbeat is the only memory evidence a hosted job
/// that dies with its machine can leave, so it must run in the build step itself,
/// start before cargo does, stop with the step, and stay out of the build log
/// later steps parse. It must not start on the pool or on another OS.
#[test]
fn the_build_half_prints_a_memory_heartbeat_on_hosted_linux_only() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let body = command_lines(find_step(&steps, BUILD), BUILD);

    let (before_guard, after_guard) = body
        .split_once(
            r#"if [ "$RUNNER_OS" = "Linux" ] && [ "$RUNNER_ENVIRONMENT" = "github-hosted" ]; then"#,
        )
        .unwrap_or_else(|| panic!("`{BUILD}` has no hosted-Linux-only guard:\n{body}"));
    let (block, _) = after_guard
        .split_once("\nfi")
        .expect("the guard's `if` closes");
    assert!(
        block
            .lines()
            .any(|l| l.trim() == "bash scripts/ci/mem-heartbeat.sh 30 &"),
        "the hosted-Linux guard must start the heartbeat in the background:\n{block}"
    );
    assert!(
        block
            .lines()
            .any(|l| l.trim() == r#"trap 'kill "$mem_heartbeat_pid" 2>/dev/null || true' EXIT"#),
        "an EXIT trap must stop the heartbeat, or the step waits on it:\n{block}"
    );
    // Bash keeps one EXIT trap per shell, so a second one in the step's own shell
    // replaces the heartbeat's kill. Every `trap` counts, not only those spelled
    // `EXIT`: `0`, `SIGEXIT` and a handler spanning lines set the same trap. That
    // is stricter than needed: a trap inside a subshell would be harmless.
    assert_eq!(
        regex::Regex::new(r"\btrap\b")
            .expect("the trap pattern compiles")
            .find_iter(&body)
            .count(),
        1,
        "`{BUILD}` must set no `trap` but the heartbeat's: a later EXIT trap \
         replaces it and leaves the heartbeat holding the step open:\n{body}"
    );
    assert_eq!(
        body.matches("mem-heartbeat.sh").count(),
        1,
        "the heartbeat must start only inside the hosted-Linux guard:\n{body}"
    );
    assert!(
        CARGO_INVOCATION.is_match(after_guard),
        "the build half invokes cargo after the guard"
    );
    assert!(
        !CARGO_INVOCATION.is_match(before_guard),
        "the heartbeat must start before the first cargo invocation"
    );
    assert!(
        repo_root().join("scripts/ci/mem-heartbeat.sh").is_file(),
        "`{BUILD}` names scripts/ci/mem-heartbeat.sh, which does not exist"
    );
}

/// Phase 5a of 2026-09-17-the-windows-test-gate-is-a-90-minute-build-wearing-a-test-shaped-bound:
/// the JOB cap must contain the two Rust step bounds plus the measured time
/// outside them (max 143.7 min over 30 self-hosted Linux jobs, 2026-12-26..27;
/// it was 49.0 over 881 hosted windows jobs, 2026-09-24..10-07).
/// Otherwise a build that runs to its own bound becomes a job timeout, which
/// GitHub concludes `cancelled`, and the `if: failure()` expiry summariser
/// never runs — the attribution the build/run split exists to provide is
/// erased one level up. 150 failed this: 90 + 20 + 49 = 159, and 215 cancelled
/// job 161275828125, whose build and tests had passed.
///
/// Nothing is added for the Unix-extractor and provisioning-e2e steps: they are
/// inside the 143.7 minutes, or run on hosted machines only, where 49 minutes
/// plus their 18 stay below it. A step added later, or one whose bound is raised, is not
/// inside that figure: add its bound to the floor, or measure again.
#[test]
fn the_job_cap_contains_both_rust_step_bounds_plus_measured_overhead() {
    const MEASURED_OVERHEAD_MAX_MINUTES: u64 = 144; // 143.7 measured, rounded up
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let build_bound = timeout_minutes(find_step(&steps, BUILD), BUILD);
    let run_bound = timeout_minutes(find_step(&steps, RUN), RUN);
    let floor = build_bound + run_bound + MEASURED_OVERHEAD_MAX_MINUTES;
    // Both legs run these steps, so both carry the cap.
    for job in ["test", "test-windows"] {
        let job_cap = doc
            .get("jobs")
            .and_then(|j| j.get(job))
            .and_then(|j| j.get("timeout-minutes"))
            .and_then(|v| v.as_u64())
            .unwrap_or_else(|| {
                panic!("job `{job}` must carry an integer job-level `timeout-minutes`")
            });
        assert!(
            job_cap >= floor,
            "job `{job}` timeout-minutes ({job_cap}) must be >= `{BUILD}` ({build_bound}) \
             + `{RUN}` ({run_bound}) + measured time outside them \
             ({MEASURED_OVERHEAD_MAX_MINUTES}) = {floor}. A smaller \
             cap turns a build-bound expiry into a job-level `cancelled`, which the \
             `if: failure()` expiry summariser never explains."
        );
    }
}

const UNIX_EXTRACTOR_SENTINEL: &str = "Unix extractor tests ran (ubuntu)";
const PROVISIONING_E2E_UNKNOWN: &str = "Provisioning env e2e UNKNOWN (self-hosted)";
const PROVISIONING_E2E_SETUP: &str = "Setup Python (provisioning env e2e)";
const PROVISIONING_E2E: &str = "Provisioning env e2e";

/// Plan `2026-11-06-ci-node-provisioning-children-inherit-only-an-allowlisted-environment`,
/// Phase 4: the ubuntu leg fails unless the three Unix-discriminating
/// extractor tests printed `... ok` in the run half's log. Pinned here because
/// every way this step can rot is silent: a lost name, a lost `if:`, or a
/// `continue-on-error` all leave the job green.
#[test]
fn the_ubuntu_leg_proves_the_unix_extractor_tests_ran() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let sentinel = find_step(&steps, UNIX_EXTRACTOR_SENTINEL);
    assert!(
        position(&steps, RUN) < position(&steps, UNIX_EXTRACTOR_SENTINEL),
        "`{UNIX_EXTRACTOR_SENTINEL}` must read the log `{RUN}` writes, so it runs after it"
    );
    assert_eq!(
        sentinel.get("if").and_then(|v| v.as_str()),
        Some("matrix.platform == 'ubuntu-22.04'"),
        "`{UNIX_EXTRACTOR_SENTINEL}` belongs to the ubuntu leg, the one that runs the Unix arms"
    );
    assert!(
        sentinel.get("continue-on-error").is_none(),
        "`{UNIX_EXTRACTOR_SENTINEL}` is gating"
    );
    timeout_minutes(sentinel, UNIX_EXTRACTOR_SENTINEL);
    let body = command_lines(sentinel, UNIX_EXTRACTOR_SENTINEL);
    assert!(
        body.contains("cargo-test-output.log"),
        "`{UNIX_EXTRACTOR_SENTINEL}` must read the run half's log"
    );
    for name in [
        "ci_node::tools::tests::two_link_chain_cannot_escape_the_extraction_root",
        "ci_node::tools::tests::no_symlink_is_ever_created_under_the_destination",
        "ci_node::tools::tests::a_contained_link_chain_materialises",
    ] {
        assert!(
            body.contains(name),
            "`{UNIX_EXTRACTOR_SENTINEL}` must name {name} as a literal"
        );
    }
    assert!(
        body.contains(r#""test $name ... ok""#),
        "`{UNIX_EXTRACTOR_SENTINEL}` must require each name's `... ok` line"
    );
}

/// Plan `2026-11-06-ci-node-provisioning-children-inherit-only-an-allowlisted-environment`,
/// 2.6: the provisioning-env e2e runs on both hosted legs, after every step
/// that runs Python (`setup-python` changes what later steps resolve), as a
/// gating step that requires its one pass and carries its two canaries.
#[test]
fn the_provisioning_env_e2e_gates_both_hosted_legs() {
    const TEST: &str =
        "ci_node::child_env::tests::provisioning_children_see_only_allowlisted_names";
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let setup = find_step(&steps, PROVISIONING_E2E_SETUP);
    let e2e = find_step(&steps, PROVISIONING_E2E);
    let setup_at = position(&steps, PROVISIONING_E2E_SETUP);

    assert_eq!(
        position(&steps, PROVISIONING_E2E),
        setup_at + 1,
        "`{PROVISIONING_E2E_SETUP}` must come right before `{PROVISIONING_E2E}`"
    );
    assert!(
        position(&steps, RUN) < setup_at,
        "`{PROVISIONING_E2E}` runs the binary `{BUILD}` built, after `{RUN}`"
    );
    // Nothing after the setup step may run Python: it would get the
    // setup-python interpreter, PATH and LD_LIBRARY_PATH instead of its own.
    for (i, step) in steps.iter().enumerate().skip(setup_at + 1) {
        let label = step_name(step)
            .map(str::to_string)
            .unwrap_or_else(|| format!("<unnamed step #{i}>"));
        if label == PROVISIONING_E2E || step.get("run").is_none() {
            continue;
        }
        assert!(
            !command_lines(step, &label).contains("python"),
            "`{label}` runs Python after `{PROVISIONING_E2E_SETUP}`; move the setup \
             step and the e2e below it"
        );
    }

    assert!(
        setup
            .get("uses")
            .and_then(|v| v.as_str())
            .is_some_and(|uses| uses.starts_with("actions/setup-python@")),
        "`{PROVISIONING_E2E_SETUP}` must use a pinned `actions/setup-python`"
    );
    for (name, step) in [(PROVISIONING_E2E_SETUP, setup), (PROVISIONING_E2E, e2e)] {
        timeout_minutes(step, name);
        assert!(
            step.get("if")
                .and_then(|v| v.as_str())
                .is_some_and(|cond| cond.contains("runner.environment == 'github-hosted'")),
            "`{name}` must run on the hosted floor of BOTH legs (no platform gate)"
        );
        assert!(
            step.get("continue-on-error").is_none(),
            "`{name}` is gating, never continue-on-error"
        );
    }

    let env = e2e
        .get("env")
        .unwrap_or_else(|| panic!("`{PROVISIONING_E2E}` must set the two canaries"));
    for canary in ["HTTPS_PROXY", "QONTINUI_E2E_CANARY_PASSWORD"] {
        assert!(
            env.get(canary).is_some(),
            "`{PROVISIONING_E2E}` must set the canary {canary}"
        );
    }
    assert_eq!(
        e2e.get("shell").and_then(|v| v.as_str()),
        Some("bash"),
        "`{PROVISIONING_E2E}` runs a bash body on windows-latest too"
    );
    let body = command_lines(e2e, PROVISIONING_E2E);
    for needle in [
        "cargo-test-build.log",
        "cd src-tauri",
        "--ignored --exact",
        TEST,
        r"test result: ok\. 1 passed",
    ] {
        assert!(
            body.contains(needle),
            "`{PROVISIONING_E2E}` must contain `{needle}`"
        );
    }
}

/// The e2e runs on hosted runners only, and the ubuntu leg routes a same-repo
/// pull request to the self-hosted Linux pool when its lane says so — so on
/// such a run the e2e is SKIPPED. That skip must be visible: a bounded step
/// gated on exactly the complement of the e2e's `if:` prints a `::notice`
/// naming it UNKNOWN. Pinned because a skip that says nothing reads as a pass.
#[test]
fn a_self_hosted_run_says_the_provisioning_env_e2e_did_not_run() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let notice = find_step(&steps, PROVISIONING_E2E_UNKNOWN);
    assert_eq!(
        notice.get("if").and_then(|v| v.as_str()),
        Some("runner.environment != 'github-hosted'"),
        "`{PROVISIONING_E2E_UNKNOWN}` must run exactly where `{PROVISIONING_E2E}` does not"
    );
    assert_eq!(
        find_step(&steps, PROVISIONING_E2E)
            .get("if")
            .and_then(|v| v.as_str()),
        Some("runner.environment == 'github-hosted'"),
        "`{PROVISIONING_E2E_UNKNOWN}`'s `if:` is the complement of this one; \
         change both together"
    );
    assert_eq!(
        timeout_minutes(notice, PROVISIONING_E2E_UNKNOWN),
        1,
        "`{PROVISIONING_E2E_UNKNOWN}` only prints, so it is bounded at one minute"
    );
    assert!(
        notice.get("continue-on-error").is_none(),
        "`{PROVISIONING_E2E_UNKNOWN}` prints a notice and cannot fail"
    );
    // Before the setup step: nothing after it may name Python, and the
    // notice names `setup-python`.
    assert!(
        position(&steps, RUN) < position(&steps, PROVISIONING_E2E_UNKNOWN)
            && position(&steps, PROVISIONING_E2E_UNKNOWN)
                < position(&steps, PROVISIONING_E2E_SETUP),
        "`{PROVISIONING_E2E_UNKNOWN}` sits after `{RUN}` and before `{PROVISIONING_E2E_SETUP}`"
    );
    let body = command_lines(notice, PROVISIONING_E2E_UNKNOWN);
    assert!(
        body.contains("::notice title=Provisioning env e2e UNKNOWN::"),
        "`{PROVISIONING_E2E_UNKNOWN}` must emit the UNKNOWN notice: {body}"
    );
}

#[test]
fn no_step_after_the_build_half_invokes_cargo_again() {
    // The run half is not the only place a second cargo invocation pays the
    // full rebuild. The package is an input to itself (see the `Run Rust tests`
    // comment), so ANY later cargo invocation in this job finds it Dirty and
    // recompiles the main crate. That covers `build`, `check` and `clippy` as
    // well as `test`. This test sees only cargo invocations written in a
    // step's `run:` body. `Build Tauri app (development)` runs
    // `pnpm run tauri build`, which calls cargo internally, and no pattern on
    // the step text can see that. So a pass here does not prove the job has
    // no second compile. `Live AI extractor smoke` ran `cargo test` there until
    // this test was added, with no bound of its own and no compile throttle. It stayed
    // dormant only because its secret was unset, and was deleted in plan
    // 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests Phase 3.
    // Later steps run the binaries the build half produced, as the run half does.
    //
    // Unnamed steps are checked too. `step_name` returns `None` for them, and
    // skipping them would let an anonymous `run: cargo test` through.
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let start = position(&steps, BUILD) + 1;
    let mut offenders = Vec::new();
    for (i, step) in steps.iter().enumerate().skip(start) {
        let label = step_name(step)
            .map(str::to_string)
            .unwrap_or_else(|| format!("<unnamed step #{i}>"));
        if step.get("run").is_none() {
            continue;
        }
        let body = command_lines(step, &label);
        for caps in CARGO_INVOCATION.captures_iter(&body) {
            offenders.push(format!(
                "`{label}`: `{}`",
                caps.get(0).unwrap().as_str().trim()
            ));
        }
    }
    assert!(
        offenders.is_empty(),
        "these steps invoke cargo after `{BUILD}`, and each one pays a full \
         recompile of the main crate: {offenders:?}. Recover the binary from \
         `cargo-test-build.log` and run it directly, as `{RUN}` does."
    );
}

/// The session-lifecycle kernel crate (plan
/// `2026-10-28-one-session-lifecycle-authority`, Phase 37) is a separate
/// workspace member, so `cd src-tauri && cargo fmt` and `cargo clippy` reach
/// none of it. Its format check and its clippy run must therefore be named in
/// the REQUIRED `test` job, the clippy one in the ubuntu `Clippy check` step
/// that is that job's blocking clippy, with `--all-targets` (the crate is
/// mostly its tests) and `-D warnings` (its own `[lints]` table's warn tiers
/// are the bar). The Phase 2a review found the clippy run in `holder-crates`,
/// a job nothing requires, where a red would have blocked no merge; it must
/// not drift back there.
#[test]
fn the_session_lifecycle_kernel_is_formatted_and_linted_in_the_required_job() {
    const FMT: &str = "Format Rust code check";
    const CLIPPY: &str = "Clippy check";
    // The kernel and the interim host CLI built on it (plan
    // 2026-10-28-one-session-lifecycle-authority, Phase 40): both are sibling
    // workspace members, both are gated the same way.
    const PACKAGES: [&str; 2] = ["session-lifecycle", "session-lifecycle-cli"];
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");

    let fmt = command_lines(find_step(&steps, FMT), FMT);
    // `runner-repo-tests` (plan
    // 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase
    // 4) is formatted here too; it is not clippy'd in `Clippy check` (that is
    // `clippy-windows`' `--all-targets` pass), so it is not in PACKAGES.
    for package in PACKAGES.iter().copied().chain(["runner-repo-tests"]) {
        let line = format!("cargo fmt -p {package} -- --check");
        assert!(
            fmt.lines().any(|l| l.trim() == line),
            "`{FMT}` must run `{line}`: `cargo fmt` from src-tauri does not reach \
             a sibling workspace member. Body was:\n{fmt}"
        );
    }

    let clippy = find_step(&steps, CLIPPY);
    assert_eq!(
        clippy.get("if").and_then(|v| v.as_str()),
        Some("matrix.platform == 'ubuntu-22.04'"),
        "`{CLIPPY}` is the ubuntu leg's blocking clippy, and its `if:` must stay \
         exactly that gate: widened, it runs on a leg that is not this one; \
         narrowed or made unsatisfiable, the session-lifecycle lint runs nowhere"
    );

    // A required check that cannot fail requires nothing: `continue-on-error`
    // on either step, or on the job, would let a red lint or an unformatted
    // file pass `test` green.
    let job = doc
        .get("jobs")
        .and_then(|j| j.get("test"))
        .expect("ci.yml has a `test` job");
    for (what, carrier) in [
        ("job `test`", job),
        (FMT, find_step(&steps, FMT)),
        (CLIPPY, clippy),
    ] {
        assert!(
            carrier.get("continue-on-error").is_none(),
            "{what} must not carry `continue-on-error`: the session-lifecycle \
             fmt and clippy runs are only gates while a failure fails `test`"
        );
    }

    let body = command_lines(clippy, CLIPPY);
    for package in PACKAGES {
        let line = format!("cargo clippy -p {package} --all-targets -- -D warnings");
        assert!(
            body.lines().any(|l| l.trim() == line),
            "`{CLIPPY}` in the required `test` job must run `{line}`. Body \
             was:\n{body}"
        );
    }

    let elsewhere: Vec<String> = ["holder-crates", "clippy-windows"]
        .into_iter()
        .flat_map(|job| {
            job_steps(&doc, job)
                .into_iter()
                .filter(|s| s.get("run").is_some())
                .filter_map(move |s| {
                    let label = step_name(&s).unwrap_or("<unnamed>").to_string();
                    command_lines(&s, &label)
                        .contains("-p session-lifecycle")
                        .then(|| format!("{job}: {label}"))
                })
        })
        .collect();
    assert!(
        elsewhere.is_empty(),
        "the session-lifecycle crate is linted in the required `test` job; a \
         second copy elsewhere is how it ended up gated by a job nothing \
         requires: {elsewhere:?}"
    );
}

/// Plan `2026-10-27-coord-routes-ci-jobs-by-runner-capability` Phase 1: an
/// out-of-memory Rust test step is annotated as CAPACITY, in the title coord
/// reads as "not a verdict on this PR". The matching itself is fixture-tested
/// by `scripts/tests/test_oom_signature.sh`; this pins the WIRING, whose
/// failure modes are all silent — an emitter that never runs, reads the wrong
/// log, or drops the build-phase suffix still leaves every job green-or-red
/// exactly as before.
#[test]
fn an_out_of_memory_rust_test_step_is_annotated_as_capacity() {
    const EMITTER: &str = "Annotate an out-of-memory Rust test step";
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let emitter = find_step(&steps, EMITTER);

    let cond = emitter
        .get("if")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("`{EMITTER}` must carry an `if:` condition"));
    assert!(
        cond.contains("failure()"),
        "`{EMITTER}`'s `if:` must include `failure()`, got `{cond}` — a default \
         `success()` never runs on the one state it exists to explain"
    );
    // ...and on EITHER Rust half failing: an `if:` that names only one half
    // never annotates the other half's OOM.
    for half in [
        "steps.build_rust_tests.outcome == 'failure'",
        "steps.run_rust_tests.outcome == 'failure'",
    ] {
        assert!(
            cond.contains(half),
            "`{EMITTER}`'s `if:` must include `{half}`, got `{cond}`"
        );
    }
    assert_eq!(
        emitter.get("continue-on-error").and_then(|v| v.as_bool()),
        Some(true),
        "`{EMITTER}` is a diagnostic and must carry `continue-on-error: true`"
    );
    assert!(
        emitter.get("timeout-minutes").is_none(),
        "`{EMITTER}` must NOT carry a step-level `timeout-minutes` (see the \
         other two diagnostics)"
    );
    assert!(
        position(&steps, RUN) < position(&steps, EMITTER),
        "`{EMITTER}` must run after `{RUN}`, whose log it reads"
    );

    let body = command_lines(emitter, EMITTER);
    assert!(
        body.contains("scripts/ci/oom-signature.sh"),
        "`{EMITTER}` must call scripts/ci/oom-signature.sh, the fixture-tested matcher"
    );
    // The BRANCH, not just the presence of two calls: `build outcome ==
    // failure` must select the BUILD call and every other case (the run half
    // failed) the RUN call. Swapping the arms leaves both calls present and
    // annotates a build OOM as run-phase (kept red) and a run OOM as
    // build-killed (write-skipped on main, hiding a possible real assertion).
    const BUILD_BRANCH: &str =
        "if [ \"${{ steps.build_rust_tests.outcome }}\" = \"failure\" ]; then";
    let (_, after_branch) = body
        .split_once(BUILD_BRANCH)
        .unwrap_or_else(|| panic!("`{EMITTER}` must branch on `{BUILD_BRANCH}`; body:\n{body}"));
    let lines: Vec<&str> = after_branch.lines().map(str::trim).collect();
    let else_at = lines
        .iter()
        .position(|l| *l == "else")
        .unwrap_or_else(|| panic!("`{EMITTER}`'s build-outcome branch has no `else`"));
    let fi_at = lines
        .iter()
        .position(|l| *l == "fi")
        .unwrap_or_else(|| panic!("`{EMITTER}`'s build-outcome branch has no `fi`"));
    assert!(else_at < fi_at, "`else` must come before `fi`");
    let build_call = lines[..else_at].join("\n");
    let run_call = lines[else_at + 1..fi_at].join("\n");
    for (call, which) in [(&build_call, "then"), (&run_call, "else")] {
        assert_eq!(
            call.matches("bash scripts/ci/oom-signature.sh").count(),
            1,
            "the `{which}` arm must make exactly one emitter call: {call}"
        );
        // The cgroup evidence: without `--memory-events` and a baseline the
        // SIGKILL / `Killed` arms can never fire.
        assert!(
            call.contains("--memory-events \"$memory_events\""),
            "the `{which}` arm must pass `--memory-events \"$memory_events\"`: {call}"
        );
    }
    // `then` arm: the BUILD log, `--build-phase` (the `killed IN THE BUILD`
    // suffix coord write-skips), and the baseline taken before the BUILD half.
    assert!(
        build_call.contains(&format!("--step \"{BUILD}\""))
            && build_call.contains("--build-phase")
            && build_call.contains("cargo-test-build.log")
            && !build_call.contains("cargo-test-output.log"),
        "the build-failure arm must call the emitter for `{BUILD}` with \
         `--build-phase` and the build log: {build_call}"
    );
    assert!(
        build_call
            .contains("--oom-kill-baseline \"${{ steps.oom_kill_before_build.outputs.count }}\""),
        "the build-failure arm must pass the oom_kill count recorded before \
         `{BUILD}`: {build_call}"
    );
    // `else` arm: the RUN log without `--build-phase` (tests may have run, so
    // it must stay red and be re-run), and the baseline taken before the RUN
    // half.
    assert!(
        run_call.contains(&format!("--step \"{RUN}\""))
            && !run_call.contains("--build-phase")
            && run_call.contains("cargo-test-output.log")
            && !run_call.contains("cargo-test-build.log"),
        "the else arm must call the emitter for `{RUN}` with the run log and \
         WITHOUT `--build-phase`: {run_call}"
    );
    assert!(
        run_call.contains("--oom-kill-baseline \"${{ steps.oom_kill_before_run.outputs.count }}\""),
        "the else arm must pass the oom_kill count recorded before `{RUN}`: {run_call}"
    );

    // The two baselines: `oom_kill` is cumulative per cgroup, so each is read
    // immediately before the half it baselines, Linux-only and best-effort.
    for (id, half) in [
        ("oom_kill_before_build", BUILD),
        ("oom_kill_before_run", RUN),
    ] {
        let (at, step) = steps
            .iter()
            .enumerate()
            .find(|(_, s)| s.get("id").and_then(|v| v.as_str()) == Some(id))
            .unwrap_or_else(|| panic!("no step carries `id: {id}`"));
        assert!(
            at < position(&steps, half),
            "`{id}` must run BEFORE `{half}`, whose oom_kill rise it baselines"
        );
        assert_eq!(
            step.get("if").and_then(|v| v.as_str()),
            Some("runner.os == 'Linux'"),
            "`{id}` reads a cgroup and must be Linux-only"
        );
        assert_eq!(
            step.get("continue-on-error").and_then(|v| v.as_bool()),
            Some(true),
            "`{id}` is best-effort and must never fail the job"
        );
        let body = command_lines(step, id);
        assert!(
            body.contains("memory.events")
                && body.contains("count=")
                && body.contains("GITHUB_OUTPUT"),
            "`{id}` must write the `oom_kill` count from memory.events as output `count`: {body}"
        );
    }
    assert!(
        position(&steps, BUILD)
            < steps
                .iter()
                .position(|s| s.get("id").and_then(|v| v.as_str()) == Some("oom_kill_before_run"))
                .unwrap(),
        "`oom_kill_before_run` must come AFTER `{BUILD}`, or a build-phase kill \
         is inside the run half's baseline window"
    );
    // A saturated pagefile is NOT OOM evidence (plan Phase 0: hosted Windows
    // peaks at 32767 of 32768 MB on jobs that failed in tests, and near it on
    // green ones), so the emitter must not be handed a MEMPEAK reading.
    assert!(
        !body.contains("MEMPEAK") && !body.contains("mempeak"),
        "`{EMITTER}` must not read a MEMPEAK/pagefile reading as an OOM signature"
    );
}

/// Plan `2026-10-27-coord-routes-ci-jobs-by-runner-capability` Phase 2: every
/// heavy Rust job emits ONE `qontinui-resource-report` annotation. The
/// emitter's content is fixture-tested by `scripts/tests/test_resource_report.sh`;
/// this pins the WIRING, whose failure modes are all silent — a report gated
/// to one leg, skipped on the failed/expired runs that matter most, fed a
/// baseline output nothing writes (GitHub expands an unknown output to ""),
/// placed above a heavy step whose peak and disk floor it then misses, or
/// able to fail the job.
#[test]
fn every_heavy_rust_job_emits_one_resource_report() {
    const REPORT: &str = "Report this job's resources";
    const EMITTER: &str = "bash scripts/ci/resource-report.sh";
    let doc = ci_workflow();

    // (job, the step whose outcome is `build_outcome`, that step's id)
    for (job, build_step, build_id) in [
        ("test", BUILD, "build_rust_tests"),
        ("clippy-windows", "Clippy check", "clippy"),
    ] {
        let steps = job_steps(&doc, job);
        let report = find_step(&steps, REPORT);

        // Exactly one emitter per job: two reports would make the job's
        // requirement ambiguous for coord's reader. A call that only STARTS
        // the anon sampler (`--start-anon-sampler`) prints no report line.
        let emitting: Vec<String> = steps
            .iter()
            .filter(|s| s.get("run").is_some())
            .filter(|s| {
                let label = step_name(s).unwrap_or("<unnamed>");
                command_lines(s, label)
                    .split(EMITTER)
                    .skip(1)
                    .any(|rest| !rest.trim_start().starts_with("--start-anon-sampler"))
            })
            .map(|s| step_name(s).unwrap_or("<unnamed>").to_string())
            .collect();
        assert_eq!(
            emitting,
            vec![REPORT.to_string()],
            "job `{job}` must call `{EMITTER}` from exactly one step, `{REPORT}`"
        );

        // `always()` and NOTHING ELSE: a platform gate drops a whole leg's
        // capability, and a default `success()` drops the failed and expired
        // runs — the ones whose requirement is the point.
        assert_eq!(
            report.get("if").and_then(|v| v.as_str()),
            Some("always()"),
            "`{REPORT}` in job `{job}` must carry exactly `if: always()`"
        );
        assert_eq!(
            report.get("continue-on-error").and_then(|v| v.as_bool()),
            Some(true),
            "`{REPORT}` in job `{job}` must carry `continue-on-error: true`"
        );
        assert!(
            report.get("timeout-minutes").is_none(),
            "`{REPORT}` in job `{job}` must NOT carry a step-level `timeout-minutes` \
             (paired with `continue-on-error` a trip cancels the whole JOB)"
        );
        assert_eq!(
            report.get("shell").and_then(|v| v.as_str()),
            Some("bash"),
            "`{REPORT}` in job `{job}` must run under bash (Git Bash on Windows; \
             the default there is pwsh, which cannot run the script)"
        );
        assert!(
            position(&steps, build_step) < position(&steps, REPORT),
            "`{REPORT}` in job `{job}` must run after `{build_step}`, whose peak it reports"
        );
        // The LAST step: the anon sampler runs until this step stops it, and
        // disk free is read now, so any heavy step after it (the `test` job's
        // Tauri debug build once was) is missing from the peak and the floor.
        assert_eq!(
            steps.last().and_then(step_name),
            Some(REPORT),
            "`{REPORT}` must be the LAST step of job `{job}` so it covers every heavy step"
        );
        assert_eq!(
            find_step(&steps, build_step)
                .get("id")
                .and_then(|v| v.as_str()),
            Some(build_id),
            "`{build_step}` in job `{job}` must carry `id: {build_id}`"
        );
        let body = command_lines(report, REPORT);
        assert!(
            body.contains(&format!(
                "--build-outcome \"${{{{ steps.{build_id}.outcome }}}}\""
            )),
            "`{REPORT}` in job `{job}` must pass `--build-outcome` from `steps.{build_id}`: {body}"
        );
    }

    // The `test` job reuses Phase 1's pre-build step rather than adding one:
    // it writes the oom_kill baseline and starts the anon sampler, and the
    // report must read exactly what that step writes (an unwritten output, or
    // a different state dir, silently loses the reading).
    let steps = job_steps(&doc, "test");
    let body = command_lines(find_step(&steps, REPORT), REPORT);
    let (baseline_at, baseline) = steps
        .iter()
        .enumerate()
        .find(|(_, s)| s.get("id").and_then(|v| v.as_str()) == Some("oom_kill_before_build"))
        .expect("no step carries `id: oom_kill_before_build`");
    let baseline_body = command_lines(baseline, "oom_kill_before_build");
    assert!(
        body.contains(
            "--oom-kill-baseline \"${{ steps.oom_kill_before_build.outputs.count }}\""
        ),
        "`{REPORT}` must pass `--oom-kill-baseline` from `oom_kill_before_build` output `count`: {body}"
    );
    assert!(
        baseline_body.contains("echo \"count=$") && baseline_body.contains("GITHUB_OUTPUT"),
        "`oom_kill_before_build` must write output `count`: {baseline_body}"
    );
    // build_outcome is the outcome of the job's heavy compile+test work, so
    // the `test` job passes BOTH Rust halves (a run-half failure is a failed
    // job even when the build half succeeded).
    assert!(
        body.contains("--build-outcome \"${{ steps.run_rust_tests.outcome }}\""),
        "`{REPORT}` in job `test` must also pass the run half's outcome: {body}"
    );
    // ... and the Tauri debug build, a third full compile+link (ubuntu leg only
    // since Phase 6; `skipped` on the windows leg).
    const TAURI_BUILD: &str = "Build Tauri app (development)";
    assert_eq!(
        find_step(&steps, TAURI_BUILD)
            .get("id")
            .and_then(|v| v.as_str()),
        Some("tauri_build"),
        "`{TAURI_BUILD}` must carry `id: tauri_build`"
    );
    assert!(
        body.contains("--build-outcome \"${{ steps.tauri_build.outcome }}\""),
        "`{REPORT}` in job `test` must also pass the Tauri build's outcome: {body}"
    );
    // `clippy-windows` carries the windows Tauri debug build since plan
    // 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests Phase 6,
    // so its report combines that build's outcome with the clippy check's
    // (the generic loop above already pins that the report is its last step).
    let clippy_steps = job_steps(&doc, "clippy-windows");
    assert_eq!(
        find_step(&clippy_steps, TAURI_BUILD)
            .get("id")
            .and_then(|v| v.as_str()),
        Some("tauri_build"),
        "`{TAURI_BUILD}` in `clippy-windows` must carry `id: tauri_build`"
    );
    let clippy_report = command_lines(find_step(&clippy_steps, REPORT), REPORT);
    assert!(
        clippy_report.contains("--build-outcome \"${{ steps.tauri_build.outcome }}\""),
        "`{REPORT}` in job `clippy-windows` must also pass the Tauri build's outcome: {clippy_report}"
    );

    // peak_rss_mb is anonymous memory from the sampler the pre-build step
    // starts; the report must stop/read the SAME state dir.
    const STATE_DIR: &str = "\"$RUNNER_TEMP/qontinui-resource-report\"";
    assert!(
        baseline_body.contains("scripts/ci/resource-report.sh --start-anon-sampler")
            && baseline_body.contains(&format!("--state-dir {STATE_DIR}")),
        "`oom_kill_before_build` must start the anon sampler into {STATE_DIR}: {baseline_body}"
    );
    assert!(
        body.contains(&format!("--anon-state-dir {STATE_DIR}")),
        "`{REPORT}` must read the anon sampler's state from {STATE_DIR}: {body}"
    );
    // memory.peak is the cgroup's whole charge, page cache included: it must
    // not be what either step hands the report.
    assert!(
        !body.contains("memory.peak") && !baseline_body.contains("memory.peak"),
        "neither step may read `memory.peak` for the report (it carries page cache)"
    );
    assert!(
        baseline_at < position(&steps, BUILD),
        "the baselines the report reads must be taken BEFORE `{BUILD}`"
    );
    // MEMPEAK stays for the 2026-09-17 CARGO_BUILD_JOBS soak, but the report
    // must not depend on it: it reads the pagefile itself.
    assert!(
        !body.contains("MEMPEAK"),
        "`{REPORT}` must not parse the MEMPEAK lines; it reads the pagefile itself"
    );
}

/// The self-hosted pool's label set is spelled TWICE: once in `route`'s
/// `--self-hosted-labels` (where the `auto` lane routes the ubuntu leg) and
/// once as the forced `self-hosted` arm of `test`'s `runs-on`. Both spellings
/// stay valid label sets when one of them is edited alone, so nothing else
/// notices the drift: the two lanes would simply send the leg to different
/// pools. This pins them to one set (order-insensitive, as GitHub's label
/// matching is).
#[test]
fn the_pool_label_set_is_the_same_in_route_and_in_the_forced_lane() {
    let doc = ci_workflow();

    let routed = routed_label_set(&doc, "route");

    let runs_on = doc
        .get("jobs")
        .and_then(|j| j.get("test"))
        .and_then(|j| j.get("runs-on"))
        .and_then(|v| v.as_str())
        .expect("job `test` must carry a `runs-on` expression string");
    // The forced arm is the JSON array literal in `runs-on` that names
    // `self-hosted` AND `Linux`; the hosted arm names `ubuntu-22.04`. (The
    // windows leg is `test-windows`, pinned by the Windows twin below.)
    let forced = forced_label_set(runs_on, "Linux", "test");

    assert_eq!(
        routed, forced,
        "the pool label set differs between `route --self-hosted-labels` and \
         `test`'s forced `self-hosted` arm; change both together"
    );
}

/// Every `'[... "self-hosted" ...]'` JSON array literal in a `runs-on`
/// expression that also names `os_label`, as one sorted label set. Exactly one
/// such literal must exist: a second would be a second, unpinned pool.
fn forced_label_set(runs_on: &str, os_label: &str, job: &str) -> Vec<String> {
    let literals: Vec<String> = regex::Regex::new(r#"'\[([^\]]*"self-hosted"[^\]]*)\]'"#)
        .expect("the forced-arm pattern compiles")
        .captures_iter(runs_on)
        .map(|c| c[1].to_string())
        .filter(|lit| lit.contains(&format!("\"{os_label}\"")))
        .collect();
    assert_eq!(
        literals.len(),
        1,
        "`{job}`'s runs-on must carry exactly one forced '[\"self-hosted\", \"{os_label}\", …]' \
         arm, found {}: {runs_on}",
        literals.len()
    );
    let mut set: Vec<String> = literals[0]
        .split(',')
        .map(|label| label.trim().trim_matches('"').to_string())
        .collect();
    set.sort();
    set
}

/// `--self-hosted-labels <set>` of the route-ci-lane.py call in `job`, sorted.
fn routed_label_set(doc: &serde_yaml::Value, job: &str) -> Vec<String> {
    let route_run = job_steps(doc, job)
        .iter()
        .filter_map(|s| s.get("run").and_then(|v| v.as_str()).map(str::to_string))
        .find(|run| run.contains("route-ci-lane.py"))
        .unwrap_or_else(|| panic!("job `{job}` must run .github/scripts/route-ci-lane.py"));
    let mut set: Vec<String> = route_run
        .split_whitespace()
        .skip_while(|word| *word != "--self-hosted-labels")
        .nth(1)
        .unwrap_or_else(|| panic!("`{job}` must pass `--self-hosted-labels <set>`: {route_run}"))
        .split(',')
        .map(str::to_string)
        .collect();
    set.sort();
    set
}

fn job_runs_on(doc: &serde_yaml::Value, job: &str) -> String {
    doc.get("jobs")
        .and_then(|j| j.get(job))
        .and_then(|j| j.get("runs-on"))
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("job `{job}` must carry a `runs-on` expression string"))
        .to_string()
}

/// The Windows twin of the test above (plan
/// `2026-11-03-route-qontinui-runner-windows-ci-legs-to-dell-2020`). The
/// Windows pool's label set is spelled in `route-windows`' `--self-hosted-labels`
/// and in the forced arm of EVERY Windows leg's `runs-on` — `test-windows`,
/// `clippy-windows` and `holder-crates`. A leg edited alone would route
/// its forced lane to a different pool than `auto` does.
#[test]
fn the_windows_pool_label_set_is_the_same_in_route_windows_and_every_forced_windows_arm() {
    let doc = ci_workflow();
    let routed = routed_label_set(&doc, "route-windows");
    assert!(
        routed.iter().any(|l| l == "Windows") && routed.iter().any(|l| l == "self-hosted"),
        "`route-windows` must route to a self-hosted Windows pool: {routed:?}"
    );
    for job in ["test-windows", "clippy-windows", "holder-crates"] {
        let runs_on = job_runs_on(&doc, job);
        assert!(
            runs_on.contains("needs['route-windows'].outputs.labels"),
            "`{job}`'s runs-on must take `route-windows`' labels under `auto`: {runs_on}"
        );
        assert_eq!(
            routed,
            forced_label_set(&runs_on, "Windows", job),
            "the Windows pool label set differs between `route-windows \
             --self-hosted-labels` and `{job}`'s forced arm; change them together"
        );
    }
}

/// A job that `needs` a SKIPPED job is skipped too, and coord counts a skipped
/// required context as passing. `route-windows` is skipped on every pull_request
/// and whenever the Windows lane is not `auto`, so each Windows leg must both wait
/// on it (its `labels` output is read in `runs-on`) and carry `!cancelled()`.
#[test]
fn every_windows_leg_waits_on_route_windows_and_is_never_skipped() {
    let doc = ci_workflow();
    for job in ["test-windows", "clippy-windows", "holder-crates"] {
        let spec = doc
            .get("jobs")
            .and_then(|j| j.get(job))
            .unwrap_or_else(|| panic!("ci.yml has no job `{job}`"));
        let needs: Vec<String> = match spec.get("needs") {
            Some(serde_yaml::Value::String(one)) => vec![one.clone()],
            Some(serde_yaml::Value::Sequence(many)) => many
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Vec::new(),
        };
        assert!(
            needs.iter().any(|n| n == "route-windows"),
            "`{job}` must `needs: route-windows` (its runs-on reads that job's labels), got {needs:?}"
        );
        // EXACTLY this condition: anything added to it (an event filter, say)
        // can skip the job, and coord reads a skipped required check as passing.
        let cond = spec.get("if").and_then(|v| v.as_str()).unwrap_or_default();
        assert_eq!(
            cond, "${{ !cancelled() }}",
            "`{job}` must run under exactly `if: ${{{{ !cancelled() }}}}`, or a skipped \
             route-windows (or an added filter) skips it and coord reads the skipped required \
             check as passing"
        );
    }
}

/// The guards that keep the pool off pull requests and re-runs, pinned where
/// they live: in front of every pool arm of every Windows leg, and on
/// `route-windows` itself. Each arm stays a VALID expression with its guard
/// removed, which is why nothing else would notice one going missing.
#[test]
fn every_windows_pool_arm_carries_its_pull_request_and_rerun_guards() {
    let doc = ci_workflow();
    let route_if = doc
        .get("jobs")
        .and_then(|j| j.get("route-windows"))
        .and_then(|j| j.get("if"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        route_if,
        "${{ github.event_name != 'pull_request' && vars.RUNNER_CI_WINDOWS_LANE == 'auto' }}",
        "`route-windows` must run only for a non-pull_request run on the `auto` lane"
    );
    const FORCED_GUARD: &str = "github.run_attempt == 1 && github.event_name != 'pull_request' \
                                && vars.RUNNER_CI_WINDOWS_LANE == 'self-hosted' && '[";
    const ROUTED: &str = "needs['route-windows'].outputs.labels";
    const ROUTED_GUARD: &str = "github.run_attempt == 1 && ";
    for job in ["test-windows", "clippy-windows", "holder-crates"] {
        let runs_on = job_runs_on(&doc, job);
        let forced_guard = FORCED_GUARD
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let windows_literals: Vec<usize> = runs_on
            .match_indices("'[\"self-hosted\",\"Windows\"")
            .map(|(at, _)| at)
            .collect();
        assert!(
            !windows_literals.is_empty(),
            "`{job}` has no forced Windows pool arm: {runs_on}"
        );
        for at in windows_literals {
            assert!(
                runs_on
                    .get(..at + 2)
                    .is_some_and(|before| before.ends_with(&forced_guard)),
                "`{job}`'s forced Windows arm must be guarded by `{forced_guard}`: {runs_on}"
            );
        }
        let routed: Vec<usize> = runs_on.match_indices(ROUTED).map(|(at, _)| at).collect();
        assert!(
            !routed.is_empty(),
            "`{job}` never reads `{ROUTED}`: {runs_on}"
        );
        for at in routed {
            assert!(
                runs_on
                    .get(..at)
                    .is_some_and(|before| before.ends_with(ROUTED_GUARD)),
                "`{job}`'s routed arm must be guarded by `{ROUTED_GUARD}`: {runs_on}"
            );
        }
    }
}

/// Both leftover-process stops run one script, and it must exist where both call it.
/// Neither call runs on a pull_request run or while the Windows lane is hosted, so no
/// green check would show a wrong path until the lane flips; this pins it instead.
#[test]
fn both_leftover_process_stops_call_the_tracked_script() {
    const SCRIPT: &str = "scripts/ci/stop-leftover-processes.ps1";
    let root = repo_root();
    assert!(
        root.join(SCRIPT).is_file(),
        "`{SCRIPT}` is missing, and both leftover-process stops call it"
    );
    let action_path = root
        .join(".github")
        .join("actions")
        .join("self-hosted-windows-prep")
        .join("action.yml");
    let action_text = std::fs::read_to_string(&action_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", action_path.display()));
    let action: serde_yaml::Value = serde_yaml::from_str(&action_text)
        .unwrap_or_else(|e| panic!("parse {}: {e}", action_path.display()));
    // The CALL, not the path text: a comment, or a line that only names the path,
    // must not satisfy this.
    let prep_calls = action
        .get("runs")
        .and_then(|r| r.get("steps"))
        .and_then(|s| s.as_sequence())
        .unwrap_or_else(|| panic!("{} has no `runs.steps`", action_path.display()))
        .iter()
        .filter_map(|step| step.get("run").and_then(|r| r.as_str()))
        .flat_map(str::lines)
        .filter(|l| !l.trim_start().starts_with('#'))
        .any(|l| l.contains(&format!("& (Join-Path $env:GITHUB_WORKSPACE '{SCRIPT}')")));
    assert!(
        prep_calls,
        "the prep action must call `{SCRIPT}` from the workspace root"
    );
    let doc = ci_workflow();
    // The windows contract smoke, and the stop after it, run in
    // `clippy-windows` since plan
    // 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests Phase 6.
    let steps = job_steps(&doc, "clippy-windows");
    const STOP: &str =
        "Self-hosted Windows: stop the smoke's leftover runner and WebView2 processes";
    let body = command_lines(find_step(&steps, STOP), STOP);
    assert!(
        body.contains(&format!("& ./{SCRIPT} ")),
        "`{STOP}` must call `./{SCRIPT}`: {body}"
    );
}

/// The `always()` cleanups act only on what THEIR job set up: `test`'s Unpoison
/// only when Poison ran, and `clippy-windows`' post-smoke process stop only when
/// that job's Windows prep step accepted the account. Without the gates a job
/// whose prep refused an account (a person's, or one another registration
/// shares) would still delete files and stop processes on it.
///
/// The post-smoke stop moved to `clippy-windows` with the contract smoke (plan
/// 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests Phase 6). A
/// step gated on `steps.windows_prep` in a job whose prep carries no such id
/// would read an EMPTY outcome and never run, so the id is pinned in the SAME
/// job as the gate.
#[test]
fn the_always_cleanups_act_only_on_what_this_job_set_up() {
    const PREP: &str =
        "Self-hosted Windows: sibling cleanup, host preflight, compile caps and the persistent target";
    const STOP: &str =
        "Self-hosted Windows: stop the smoke's leftover runner and WebView2 processes";
    let doc = ci_workflow();
    let cond = |steps: &[serde_yaml::Value], name: &str| {
        find_step(steps, name)
            .get("if")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let id = |steps: &[serde_yaml::Value], name: &str| {
        find_step(steps, name)
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let webview2 = |steps: &[serde_yaml::Value]| {
        find_step(steps, PREP)
            .get("with")
            .and_then(|w| w.get("require-webview2"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    };

    let test = job_steps(&doc, "test");
    assert_eq!(id(&test, "Poison ambient state"), "poison");
    assert_eq!(
        cond(&test, "Unpoison ambient state"),
        "always() && (steps.poison.outcome == 'success' || steps.poison.outcome == 'failure')"
    );
    assert_eq!(id(&test, PREP), "windows_prep");
    assert_eq!(
        webview2(&test).as_deref(),
        Some("true"),
        "`test`'s Windows prep must pass `require-webview2: \"true\"`"
    );

    let clippy = job_steps(&doc, "clippy-windows");
    assert_eq!(
        id(&clippy, PREP),
        "windows_prep",
        "`clippy-windows`' Windows prep must carry `id: windows_prep`: `{STOP}` is gated on it"
    );
    // The contract smoke renders through WebView2, so the prep must refuse a host
    // without it rather than let the smoke fail as if the PR broke it.
    assert_eq!(
        webview2(&clippy).as_deref(),
        Some("true"),
        "`clippy-windows`' Windows prep must pass `require-webview2: \"true\"`: it runs the contract smoke"
    );
    assert_eq!(
        cond(&clippy, STOP),
        "always() && steps.windows_prep.outcome == 'success'"
    );
}

/// #2543's two self-hosted steps are linux bash (pkg-config webkit,
/// /proc/meminfo, cgroups, `ln -s`), and `runner.environment == 'self-hosted'`
/// is ALSO true on a self-hosted Windows runner — gated on that alone they
/// would run linux-shaped scripts on the Windows pool and fail every leg there.
/// So they carry `runner.os == 'Linux'`, and every job that can land on the
/// Windows pool runs the Windows twin (the shared composite action) instead.
#[test]
fn the_self_hosted_steps_are_split_by_operating_system() {
    let doc = ci_workflow();
    let test_steps = job_steps(&doc, "test");
    for name in [
        "Self-hosted: clear the previous job's sibling checkouts and give the job its own HOME",
        "Self-hosted: system packages, compile caps and the persistent target",
    ] {
        let cond = find_step(&test_steps, name)
            .get("if")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert_eq!(
            cond, "runner.environment == 'self-hosted' && runner.os == 'Linux'",
            "`{name}` is linux bash and must be gated to exactly self-hosted LINUX"
        );
    }
    const PREP: &str =
        "Self-hosted Windows: sibling cleanup, host preflight, compile caps and the persistent target";
    for job in ["test-windows", "clippy-windows", "holder-crates"] {
        let steps = job_steps(&doc, job);
        let prep = find_step(&steps, PREP);
        let cond = prep.get("if").and_then(|v| v.as_str()).unwrap_or_default();
        assert_eq!(
            cond, "runner.environment == 'self-hosted' && runner.os == 'Windows'",
            "`{job}`'s `{PREP}` must be gated to exactly self-hosted WINDOWS"
        );
        assert_eq!(
            prep.get("uses").and_then(|v| v.as_str()),
            Some("./.github/actions/self-hosted-windows-prep"),
            "`{job}`'s `{PREP}` must run the shared composite action"
        );
        // It must come before anything that compiles or checks out a sibling:
        // it clears the previous job's sibling trees and junctions ./target.
        let prep_at = position(&steps, PREP);
        let first_sibling = position(&steps, "Check out sibling qontinui-schemas");
        assert!(
            prep_at < first_sibling,
            "`{job}`: `{PREP}` must run before the sibling checkouts"
        );
    }
}

/// The Linux twin of the Windows guard test above. Same-repo pull requests may
/// use the Linux pool (decision record self-hosted-runners-on-public-repos,
/// 2026-11-04 amendment), but a FORK pull request and every re-run stay on the
/// hosted floor. Both guards sit where removing them still leaves a valid
/// expression, so only a pin like this notices one going missing.
#[test]
fn the_linux_pool_arms_keep_fork_prs_and_reruns_on_the_floor() {
    let doc = ci_workflow();
    const SAME_REPO: &str = "(github.event_name != 'pull_request' || \
                             github.event.pull_request.head.repo.full_name == github.repository)";
    let route_if = doc
        .get("jobs")
        .and_then(|j| j.get("route"))
        .and_then(|j| j.get("if"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        route_if,
        format!("${{{{ vars.RUNNER_CI_LINUX_LANE == 'auto' && {SAME_REPO} }}}}"),
        "`route` must skip a fork pull_request and run only on the `auto` lane"
    );
    let runs_on = job_runs_on(&doc, "test");
    let forced = format!(
        "github.run_attempt == 1 && {SAME_REPO} && vars.RUNNER_CI_LINUX_LANE == 'self-hosted' && '[\"self-hosted\",\"Linux\""
    );
    assert!(
        runs_on.contains(&forced),
        "`test`'s forced Linux arm lost a guard: {runs_on}"
    );
    const ROUTED: &str = "needs.route.outputs.labels";
    let reads: Vec<usize> = runs_on.match_indices(ROUTED).map(|(at, _)| at).collect();
    assert!(
        !reads.is_empty(),
        "`test` never reads `{ROUTED}`: {runs_on}"
    );
    for at in reads {
        assert!(
            runs_on
                .get(..at)
                .is_some_and(|before| before.ends_with("github.run_attempt == 1 && ")),
            "`test` must read `{ROUTED}` on attempt 1 only: {runs_on}"
        );
    }
}

/// `needs:` of one job as a list (a bare string is a one-element list).
fn job_needs(doc: &serde_yaml::Value, job: &str) -> Vec<String> {
    let spec = doc
        .get("jobs")
        .and_then(|j| j.get(job))
        .unwrap_or_else(|| panic!("ci.yml has no job `{job}`"));
    match spec.get("needs") {
        Some(serde_yaml::Value::String(one)) => vec![one.clone()],
        Some(serde_yaml::Value::Sequence(many)) => many
            .iter()
            .map(|v| {
                v.as_str()
                    .unwrap_or_else(|| panic!("`{job}` has a non-string `needs:` entry: {v:?}"))
                    .to_string()
            })
            .collect(),
        None => Vec::new(),
        Some(other) => panic!("`{job}` has an unreadable `needs:`: {other:?}"),
    }
}

/// Asserts `job`'s WHOLE `strategy.matrix` mapping is exactly
/// `{platform: [<platform>]}`. Reading only `matrix.platform` would let an
/// `include:` (or any other matrix key) add a leg unseen.
fn assert_matrix_is_exactly(doc: &serde_yaml::Value, job: &str, platform: &str) {
    let matrix = doc
        .get("jobs")
        .and_then(|j| j.get(job))
        .and_then(|s| s.get("strategy"))
        .and_then(|s| s.get("matrix"))
        .unwrap_or_else(|| panic!("`{job}` must carry strategy.matrix"));
    let want: serde_yaml::Value =
        serde_yaml::from_str(&format!("platform: [{platform}]")).expect("expected matrix parses");
    assert_eq!(
        matrix, &want,
        "`{job}`'s strategy.matrix must be exactly {{platform: [{platform}]}} — no \
         `include:`, `exclude:` or other key, each of which adds or removes a leg"
    );
}

/// Plan `2026-11-25-shard-runner-candidate-ci-after-moving-it-off-the-hosted-queue`,
/// Phase 2. The windows leg of the Rust/Tauri tests is its own job,
/// `test-windows`, so it waits on its own router (`route-windows`) and never on
/// the ubuntu leg's (`route`): one matrix job could not do that, because
/// `needs:` cannot vary per matrix entry. What must hold, on LITERALS:
/// - `test` needs exactly `[route]` and `test-windows` exactly
///   `[route-windows]` (a `route` on the windows job puts the wait back; a
///   missing `route-windows` lets the leg start before its pool is decided);
/// - the WHOLE matrices are exactly `{platform: [ubuntu-22.04]}` and
///   `{platform: [windows-latest]}`, no `include:` (a
///   windows entry left in `test` would run the windows leg twice, the second
///   time behind `route` and with no windows routing);
/// - both are named `test (${{ matrix.platform }})`, so the two required
///   contexts keep their exact spelling;
/// - the two `steps:` lists are IDENTICAL (one YAML anchor in ci.yml; this
///   is what catches someone replacing the alias with a copy that drifts);
/// - every other job-level key is identical, so an `env:`, `defaults:` or
///   `continue-on-error:` on one leg only cannot change what the shared steps
///   do there or make one required context unable to fail.
#[test]
fn the_windows_test_leg_is_its_own_job_waiting_only_on_route_windows() {
    let doc = ci_workflow();

    assert_eq!(
        job_needs(&doc, "test"),
        vec!["route".to_string()],
        "`test` (the ubuntu leg) must need exactly [route]"
    );
    assert_eq!(
        job_needs(&doc, "test-windows"),
        vec!["route-windows".to_string()],
        "`test-windows` must need exactly [route-windows]: waiting on `route` too \
         puts the ubuntu leg's router back in front of the longest required leg"
    );
    assert_matrix_is_exactly(&doc, "test", "ubuntu-22.04");
    assert_matrix_is_exactly(&doc, "test-windows", "windows-latest");

    let job = |name: &str| -> serde_yaml::Value {
        doc.get("jobs")
            .and_then(|j| j.get(name))
            .unwrap_or_else(|| panic!("ci.yml has no job `{name}`"))
            .clone()
    };
    let test = job("test");
    let windows = job("test-windows");
    for (spec, name) in [(&test, "test"), (&windows, "test-windows")] {
        assert_eq!(
            spec.get("name").and_then(|n| n.as_str()),
            Some("test (${{ matrix.platform }})"),
            "`{name}` must be named `test (${{{{ matrix.platform }}}})`, so its required \
             context renders exactly `test (<platform>)`"
        );
        assert!(
            spec.get("continue-on-error").is_none(),
            "`{name}` must carry no job-level `continue-on-error`: it turns a red \
             required context green"
        );
    }

    // Only the keys that ARE the split may differ. `strategy` differs only in
    // its matrix, so compare it with the matrix removed.
    const MAY_DIFFER: [&str; 3] = ["needs", "runs-on", "strategy"];
    let rest = |spec: &serde_yaml::Value| -> serde_yaml::Mapping {
        let mut m = spec.as_mapping().cloned().unwrap_or_default();
        for k in MAY_DIFFER {
            m.remove(k);
        }
        m
    };
    let strategy_sans_matrix = |spec: &serde_yaml::Value| -> serde_yaml::Mapping {
        let mut m = spec
            .get("strategy")
            .and_then(|s| s.as_mapping())
            .cloned()
            .unwrap_or_default();
        m.remove("matrix");
        m
    };
    assert_eq!(
        strategy_sans_matrix(&test),
        strategy_sans_matrix(&windows),
        "`test` and `test-windows` must share their `strategy:` apart from the matrix"
    );
    let (test_rest, windows_rest) = (rest(&test), rest(&windows));
    if test_rest != windows_rest {
        let keys = |m: &serde_yaml::Mapping| -> Vec<String> {
            m.keys()
                .map(|k| k.as_str().unwrap_or("<non-string>").to_string())
                .collect()
        };
        let differing: Vec<String> = keys(&test_rest)
            .into_iter()
            .chain(keys(&windows_rest))
            .filter(|k| test_rest.get(k.as_str()) != windows_rest.get(k.as_str()))
            .collect();
        panic!(
            "`test` and `test-windows` may differ only in {MAY_DIFFER:?}; these differ too: \
             {differing:?}"
        );
    }
    // `steps` is part of `rest` above; restated so the failure names the step.
    let test_steps = job_steps(&doc, "test");
    let windows_steps = job_steps(&doc, "test-windows");
    if test_steps != windows_steps {
        let names = |s: &[serde_yaml::Value]| -> Vec<String> {
            s.iter()
                .map(|st| step_name(st).unwrap_or("<unnamed>").to_string())
                .collect()
        };
        let first_diff = test_steps
            .iter()
            .zip(windows_steps.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(test_steps.len().min(windows_steps.len()));
        panic!(
            "`test` and `test-windows` must run IDENTICAL `steps:` (the `test-steps` anchor). \
             First difference at index {first_diff}: test={:?} test-windows={:?}",
            names(&test_steps).get(first_diff),
            names(&windows_steps).get(first_diff)
        );
    }

    // The ubuntu leg's runs-on carries no windows arm any more, and the
    // windows leg's no Linux arm: each leg reads only its own router.
    let test_runs_on = job_runs_on(&doc, "test");
    assert!(
        !test_runs_on.contains("route-windows") && !test_runs_on.contains("windows-latest"),
        "`test` is the ubuntu leg only; its runs-on must not route a windows leg: {test_runs_on}"
    );
    let windows_runs_on = job_runs_on(&doc, "test-windows");
    assert!(
        !windows_runs_on.contains("needs.route.") && !windows_runs_on.contains("\"Linux\""),
        "`test-windows`' runs-on must not read `route` or name a Linux pool: {windows_runs_on}"
    );
}

/// published-parity.yml restores the windows leg's cache by
/// `shared-key: "test"`, and rust-cache otherwise keys on the job id, which is
/// now `test-windows` for that leg. So the shared step pins the key, and
/// published-parity asserts this exact line exists in ci.yml.
#[test]
fn the_shared_rust_cache_step_saves_under_the_key_published_parity_reads() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let cache = find_step(&steps, "Cache Rust dependencies");
    assert_eq!(
        cache
            .get("with")
            .and_then(|w| w.get("shared-key"))
            .and_then(|k| k.as_str()),
        Some("test"),
        "`Cache Rust dependencies` must pin `shared-key: \"test\"`: the windows leg's \
         job id is `test-windows`, and published-parity.yml restores by `test`"
    );
    let parity_path = repo_root()
        .join(".github")
        .join("workflows")
        .join("published-parity.yml");
    let parity = std::fs::read_to_string(&parity_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", parity_path.display()));
    let ci_text =
        std::fs::read_to_string(repo_root().join(".github").join("workflows").join("ci.yml"))
            .expect("read ci.yml");
    const LINE: &str = "          shared-key: \"test\"";
    assert!(
        ci_text.lines().any(|l| l == LINE),
        "published-parity.yml greps ci.yml for the whole line `{LINE}`; keep it spelled so"
    );
    assert!(
        parity.contains("grep -qE '^          shared-key: \"test\"$' .github/workflows/ci.yml"),
        "published-parity.yml must guard the coupling on ci.yml's shared-key line, not \
         on a job name"
    );
}

/// The light self-hosted lane expression `frontend-tests`, `seam-gate` and
/// `security` use, with the `ubuntu-latest` fallback, at the route jobs' size
/// class.
const LIGHT_LANE_RUNS_ON: &str = "${{ fromJSON(((vars.RUNNER_CI_LANE_CI || vars.RUNNER_CI_LIGHT_LANE) == 'self-hosted' && (github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository)) && '[\"self-hosted\",\"Linux\",\"X64\",\"qontinui\",\"ram-2g\"]' || '\"ubuntu-latest\"') }}";

/// Plan `2026-11-25-shard-runner-candidate-ci-after-moving-it-off-the-hosted-queue`,
/// Phase 1b. Every test leg `needs` a route job, so a route job on the hosted
/// queue puts that queue back in front of a leg routed to the pool. Both route
/// jobs run on the light self-hosted lane with the hosted fallback; their
/// router gets per-event thresholds (pull_request strict, push tolerant) as
/// explicit numbers in both arms; and the re-run floor is still asked for.
#[test]
fn both_route_jobs_run_on_the_light_lane_with_per_event_thresholds() {
    let doc = ci_workflow();
    for (job, prefix) in [
        ("route", "RUNNER_CI_LINUX"),
        ("route-windows", "RUNNER_CI_WINDOWS"),
    ] {
        assert_eq!(
            job_runs_on(&doc, job),
            LIGHT_LANE_RUNS_ON,
            "`{job}` must run on the light self-hosted lane with the ubuntu-latest fallback"
        );
        let step = job_steps(&doc, job)
            .into_iter()
            .find(|s| {
                s.get("run")
                    .and_then(|v| v.as_str())
                    .is_some_and(|r| r.contains("route-ci-lane.py"))
            })
            .unwrap_or_else(|| panic!("`{job}` must run .github/scripts/route-ci-lane.py"));
        let run = step.get("run").and_then(|v| v.as_str()).unwrap_or_default();
        assert!(
            run.split_whitespace().any(|w| w == "--hosted-on-rerun"),
            "`{job}` must still pass `--hosted-on-rerun`: {run}"
        );
        assert!(
            run.split_whitespace()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|w| w == ["--env-prefix", prefix]),
            "`{job}` must read its thresholds under `{prefix}`: {run}"
        );
        let env = step
            .get("env")
            .unwrap_or_else(|| panic!("`{job}`'s route step must carry an `env:` mapping"));
        for (var, strict, tolerant) in
            [("MAX_QUEUE_DEPTH", "1", "8"), ("STALL_MINUTES", "10", "20")]
        {
            let name = format!("{prefix}_{var}");
            assert_eq!(
                env.get(name.as_str()).and_then(|v| v.as_str()),
                Some(
                    format!(
                        "${{{{ github.event_name == 'pull_request' && '{strict}' || '{tolerant}' }}}}"
                    )
                    .as_str()
                ),
                "`{job}` must set `{name}` per event: '{strict}' (strict) on pull_request, \
                 '{tolerant}' (tolerant) on push"
            );
        }
    }
}

/// The sidecar release build runs once per OS on every merge candidate, as its
/// own step (plan
/// `2026-12-13-runner-ci-release-profile-evidence-without-the-sidecar-release-build`
/// Phase 1, after plan
/// `2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests` Phase 1).
///
/// tauri.conf.json's `beforeBuildCommand` is `npm run build && npm run
/// bundle:profile-sidecar`. CI's Tauri dev build EMPTIES it: the frontend
/// rebuild duplicated `Build frontend`, and the sidecar build's
/// `cargo build --release` (ci.yml's only release-profile compile of the runner
/// lib, two CLI bins and the pty holder) moved to an explicit step: on ubuntu in
/// the shared `test` step list (Linux-gated), on windows in `Clippy (windows)`,
/// off `test (windows-latest)`'s critical path.
///
/// That move is not a narrowing only because `clippy-windows` runs whenever
/// `test-windows` does: same `needs` set, same `if`, same `runs-on`, and both
/// are required contexts. Together with
/// `every_windows_leg_waits_on_route_windows_and_is_never_skipped`, this is the
/// union-equality certificate. Each of these reds the test: deleting the
/// `clippy-windows` step, dropping the Linux `if` (windows would run it twice),
/// restoring the old hook, or changing `clippy-windows`' `if`.
///
/// It keeps the previous test's other assertions: the build step passes the CI
/// config and `--no-bundle`; `Build frontend` precedes it, so the embedded
/// `dist/` is real; and a step directly after it proves the build wrote a
/// fresh, non-empty exe, since the Windows contract smoke runs that exe.
#[test]
fn the_release_sidecar_build_runs_once_per_os_on_every_candidate() {
    const TAURI_BUILD: &str = "Build Tauri app (development)";
    const ASSERT_EXE: &str = "Assert the Tauri build wrote the runner exe";
    const CI_CONFIG: &str = "src-tauri/tauri.ci.conf.json";
    const SIDECAR_STEP: &str = "Release-profile build of the sidecar bins";
    const SIDECAR_BUILD: &str = "npm run bundle:profile-sidecar";
    const CLIPPY: &str = "Clippy check";

    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");

    // 1. The hooks: CI's is empty, the release bundle's still builds sidecars.
    let hook_of = |rel: &str| -> String {
        let path = repo_root().join(rel);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let config: serde_json::Value =
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
        config
            .pointer("/build/beforeBuildCommand")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("{rel} sets no string `build.beforeBuildCommand`"))
            .to_string()
    };
    assert_eq!(
        hook_of(CI_CONFIG),
        "",
        "{CI_CONFIG}'s `beforeBuildCommand` must be empty: the sidecar release build runs as \
         its own step (`{SIDECAR_STEP}`), and keeping it in the hook too would run it on the \
         windows test leg's critical path again"
    );
    let full_hook = hook_of("src-tauri/tauri.conf.json");
    assert!(
        full_hook.contains(SIDECAR_BUILD),
        "tauri.conf.json's `beforeBuildCommand` ({full_hook:?}) must still run \
         `{SIDECAR_BUILD}`: release.yml's bundle reads the sidecars it writes"
    );

    // 2. The Tauri build, in BOTH jobs that carry one since plan
    //    2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests
    //    Phase 6 (`test` for ubuntu, `clippy-windows` for windows): it uses the
    //    CI config and does not bundle, `Build frontend` precedes it, and the
    //    exe freshness check directly follows it.
    for job_name in ["test", "clippy-windows"] {
        let steps = job_steps(&doc, job_name);
        let build = command_lines(find_step(&steps, TAURI_BUILD), TAURI_BUILD);
        let invocation = build
            .lines()
            .find(|l| l.contains("tauri build"))
            .unwrap_or_else(|| panic!("`{TAURI_BUILD}` in `{job_name}` runs no `tauri build`"));
        assert!(
            invocation.contains(&format!("--config {CI_CONFIG}")),
            "`{TAURI_BUILD}` must pass `--config {CI_CONFIG}`, or the tauri CLI runs \
         tauri.conf.json's whole `beforeBuildCommand` (a second frontend build and a third \
         copy of the sidecar release build). Got: {invocation}"
        );
        assert!(
            invocation.contains("--no-bundle"),
            "nothing in CI bundles, so nothing reads the sidecars there: `--no-bundle` must stay. \
         Got: {invocation}"
        );

        // Frontend before the build, exe freshness check after it.
        assert!(
            position(&steps, "Build frontend") < position(&steps, TAURI_BUILD),
            "`Build frontend` must run before `{TAURI_BUILD}`: with the hook empty it is the only \
         thing that produces the `dist/` the exe embeds"
        );
        let assert_at = position(&steps, ASSERT_EXE);
        assert_eq!(
            assert_at,
            position(&steps, TAURI_BUILD) + 1,
            "`{ASSERT_EXE}` must directly follow `{TAURI_BUILD}`"
        );
        let check = command_lines(&steps[assert_at], ASSERT_EXE);
        for needle in [
            "target/debug/qontinui-runner",
            "-s \"$exe\"",
            "-nt \"$RUNNER_TEMP/tauri-build-start\"",
        ] {
            assert!(
                check.contains(needle),
                "`{ASSERT_EXE}` must check `{needle}`; got:\n{check}"
            );
        }
        assert!(
            build.contains("touch \"$RUNNER_TEMP/tauri-build-start\""),
            "`{TAURI_BUILD}` must stamp its start time for `{ASSERT_EXE}`'s freshness check"
        );
    }

    // 3. The ubuntu half: once, Linux-gated, before the Tauri build.
    let named = |steps: &[serde_yaml::Value]| {
        steps
            .iter()
            .filter(|s| step_name(s) == Some(SIDECAR_STEP))
            .count()
    };
    assert_eq!(
        named(&steps),
        1,
        "job `test` must carry `{SIDECAR_STEP}` exactly once"
    );
    let ubuntu = find_step(&steps, SIDECAR_STEP);
    assert_eq!(
        ubuntu.get("if").and_then(|v| v.as_str()),
        Some("runner.os == 'Linux'"),
        "`{SIDECAR_STEP}` in the shared `test` step list must be gated exactly \
         `runner.os == 'Linux'`: test-windows reuses that list, and its windows copy runs \
         in `Clippy (windows)`, so an ungated step would build it twice on windows and put \
         it back on the windows leg's critical path"
    );
    assert!(
        command_lines(ubuntu, SIDECAR_STEP).contains(SIDECAR_BUILD),
        "`{SIDECAR_STEP}` in job `test` must run `{SIDECAR_BUILD}`"
    );
    assert!(
        position(&steps, SIDECAR_STEP) < position(&steps, TAURI_BUILD),
        "`{SIDECAR_STEP}` must come before `{TAURI_BUILD}`"
    );

    // 4. The windows half: once, ungated, after clippy and before the Tauri build.
    let clippy_steps = job_steps(&doc, "clippy-windows");
    assert_eq!(
        named(&clippy_steps),
        1,
        "job `clippy-windows` must carry `{SIDECAR_STEP}` exactly once: it is the windows \
         copy of ci.yml's only release-profile compile"
    );
    let windows = find_step(&clippy_steps, SIDECAR_STEP);
    assert!(
        windows.get("if").is_none(),
        "`{SIDECAR_STEP}` in `clippy-windows` must carry no `if`: that job is windows-only, \
         and any condition can skip the only windows release-profile compile"
    );
    assert!(
        command_lines(windows, SIDECAR_STEP).contains(SIDECAR_BUILD),
        "`{SIDECAR_STEP}` in `clippy-windows` must run `{SIDECAR_BUILD}`"
    );
    assert!(
        position(&clippy_steps, CLIPPY) < position(&clippy_steps, SIDECAR_STEP),
        "`{SIDECAR_STEP}` must come after `{CLIPPY}` in `clippy-windows`"
    );
    assert!(
        position(&clippy_steps, SIDECAR_STEP) < position(&clippy_steps, TAURI_BUILD),
        "`{SIDECAR_STEP}` must come before `{TAURI_BUILD}` in `clippy-windows`"
    );

    // 5. clippy-windows runs whenever test-windows does: same needs SET (one
    //    spells it as a list, the other as a string, so normalize as
    //    `every_windows_leg_waits_on_route_windows_and_is_never_skipped` does),
    //    same `if`, byte-identical `runs-on`.
    let job = |name: &str| -> serde_yaml::Value {
        doc.get("jobs")
            .and_then(|j| j.get(name))
            .cloned()
            .unwrap_or_else(|| panic!("ci.yml has no job `{name}`"))
    };
    let needs_set = |name: &str| -> std::collections::BTreeSet<String> {
        match job(name).get("needs") {
            Some(serde_yaml::Value::String(one)) => [one.clone()].into_iter().collect(),
            Some(serde_yaml::Value::Sequence(many)) => many
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect(),
            _ => Default::default(),
        }
    };
    let field = |name: &str, key: &str| -> String {
        job(name)
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("job `{name}` has no string `{key}`"))
            .to_string()
    };
    // Not vacuous: an absent or mapping-shaped `needs` reads as the empty set,
    // which two jobs could otherwise share.
    for name in ["clippy-windows", "test-windows"] {
        assert!(
            needs_set(name).contains("route-windows"),
            "`{name}` must `needs: route-windows` (found {:?})",
            needs_set(name)
        );
    }
    assert_eq!(
        needs_set("clippy-windows"),
        needs_set("test-windows"),
        "`clippy-windows` and `test-windows` must `needs` the same jobs, or one can run \
         without the other and the windows release-profile compile drops off that run"
    );
    assert_eq!(
        field("clippy-windows", "if"),
        field("test-windows", "if"),
        "`clippy-windows` and `test-windows` must carry the same `if`, or one can be skipped \
         while the other runs"
    );
    assert_eq!(
        field("clippy-windows", "runs-on"),
        field("test-windows", "runs-on"),
        "`clippy-windows` and `test-windows` must have byte-identical `runs-on`"
    );

    // 6. Both windows jobs, and the ubuntu leg, are required contexts.
    let contributing =
        std::fs::read_to_string(repo_root().join("CONTRIBUTING.md")).expect("read CONTRIBUTING.md");
    for context in [
        "test (ubuntu-22.04)",
        "test (windows-latest)",
        "Clippy (windows)",
    ] {
        assert!(
            contributing
                .lines()
                .any(|l| l.trim() == format!("- `{context}`")),
            "CONTRIBUTING.md's `main-merge-gates` ruleset list must name `{context}`: the \
             release-profile compile is evidence only in a REQUIRED job"
        );
    }
}

/// Plan `2026-12-01-move-small-hosted-only-runner-ci-jobs-to-the-light-lane`.
/// `holder-changes` is git + python3 only and waited 42 min on the hosted queue
/// for a 1 s job, so it runs on the light lane. Two neighbours are pinned HOSTED
/// on purpose, so a later edit cannot move them without meeting the reason:
/// `design-guide` installs Chromium's system libraries with `sudo apt`, and the
/// ubuntu arm of `holder-crates` spawns processes and binds sockets under the
/// uid-wide `/run/user/<uid>` root.
#[test]
fn holder_changes_runs_on_the_light_lane_and_its_two_hosted_neighbours_stay_hosted() {
    let doc = ci_workflow();
    assert_eq!(
        job_runs_on(&doc, "holder-changes"),
        LIGHT_LANE_RUNS_ON,
        "`holder-changes` (git + python3 only) must run on the light self-hosted lane at \
         ram-2g with the ubuntu-latest fallback"
    );
    let steps = job_steps(&doc, "holder-changes");
    assert!(
        steps
            .iter()
            .all(|s| s.get("run").and_then(|r| r.as_str()).is_none_or(|r| {
                !r.contains("sudo ") && !r.contains("apt-get") && !r.contains("cargo ")
            })),
        "`holder-changes` must stay free of sudo, apt and cargo: the light lane has none of them \
         for a job account"
    );
    assert_eq!(
        job_runs_on(&doc, "design-guide"),
        "ubuntu-latest",
        "`design-guide` runs `playwright install-deps` (sudo apt-get), which a pool job account \
         lacks: it stays hosted until the light hosts carry Chromium's libraries"
    );
    let holder = job_runs_on(&doc, "holder-crates");
    assert!(
        holder.ends_with("|| '[\"ubuntu-latest\"]') }}")
            && !holder.contains("qontinui-host-nawa")
            && !holder.contains("\"Linux\""),
        "`holder-crates`' ubuntu arm stays hosted until its tests are proven safe on a shared \
         light host: {holder}"
    );
}

/// The Linux frontend checks are owned by `frontend-tests` (plan
/// `2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests`
/// Phase 2). The ubuntu `test` leg ran lint, the effect fixture, `tsc` and
/// vitest a second time on Linux, ~4 min behind the cargo critical path. That
/// de-dup is certified only while all of this holds together:
///
/// 1. `frontend-tests` runs lint, the effect fixture, `pnpm run build` (its
///    typecheck) and vitest, and carries no `needs`, `if` or `continue-on-error`
///    (no `needs`/`if` is what makes it run on every event the ubuntu leg runs
///    on; ci.yml has no `paths` filter at workflow level, also pinned here);
/// 2. the shared test steps gate lint, the effect fixture and vitest to the
///    windows leg, and `Build frontend` runs `pnpm run build` there and
///    `pnpm exec vite build` (no `tsc`) on ubuntu;
/// 3. no separate `Typecheck frontend code` step comes back: `pnpm run build`
///    already runs `tsc` in the same job.
#[test]
fn frontend_checks_are_owned_by_frontend_tests() {
    const WINDOWS_ONLY: &str = "matrix.platform == 'windows-latest'";
    const BUILD_FRONTEND: &str = "Build frontend";
    // Step name -> the command it must run in `frontend-tests`.
    const OWNED: [(&str, &str); 4] = [
        ("Lint frontend code", "pnpm run lint"),
        (
            "Verify component-action effect fixture",
            "pnpm run effect:fixture:check",
        ),
        (BUILD_FRONTEND, "pnpm run build"),
        ("Run frontend unit tests", "pnpm test"),
    ];

    let doc = ci_workflow();

    // 1. `frontend-tests` owns all four, in that order, unconditionally.
    let job = doc
        .get("jobs")
        .and_then(|j| j.get("frontend-tests"))
        .expect("ci.yml has a `frontend-tests` job");
    assert_eq!(
        job.get("name").and_then(|v| v.as_str()),
        Some("Frontend unit tests (vitest)"),
        "`frontend-tests` is a required context under this name; renaming it breaks the ruleset"
    );
    for key in ["needs", "if", "continue-on-error"] {
        assert!(
            job.get(key).is_none(),
            "`frontend-tests` must carry no `{key}`: the ubuntu `test` leg dropped \
             its frontend checks only because this job runs, and fails, on every \
             event that leg runs on"
        );
    }
    // `on` may parse as YAML 1.1's boolean `true`; look it up under both, and
    // require it, so a missing or misread block cannot pass this vacuously.
    let on = doc
        .get("on")
        .or_else(|| {
            doc.as_mapping()
                .and_then(|m| m.get(serde_yaml::Value::Bool(true)))
        })
        .expect("ci.yml has an `on:` block");
    assert!(
        on.get("push").is_some() && on.get("pull_request").is_some(),
        "ci.yml `on:` must name `push` and `pull_request` as mappings; got {on:?}"
    );
    for event in ["push", "pull_request", "merge_group"] {
        if let Some(trigger) = on.get(event) {
            assert!(
                trigger.get("paths").is_none() && trigger.get("paths-ignore").is_none(),
                "ci.yml `on.{event}` must not filter on paths: `frontend-tests` and \
                 the `test` leg would then stop running on the same event set"
            );
        }
    }
    let fe_steps = job_steps(&doc, "frontend-tests");
    let mut last: Option<usize> = None;
    for (name, command) in OWNED {
        let step = find_step(&fe_steps, name);
        assert!(
            step.get("if").is_none() && step.get("continue-on-error").is_none(),
            "`frontend-tests` step `{name}` must run unconditionally and gate"
        );
        assert_eq!(
            command_lines(step, name).trim(),
            command,
            "`frontend-tests` step `{name}` must run `{command}`"
        );
        let at = position(&fe_steps, name);
        assert!(
            last.is_none_or(|l| at > l),
            "`frontend-tests` must run lint, effect fixture, build, vitest in that order"
        );
        last = Some(at);
    }

    // 2. The shared heavy-leg steps: windows-only checks, per-leg build.
    let steps = job_steps(&doc, "test");
    for (name, command) in OWNED.iter().filter(|(n, _)| *n != BUILD_FRONTEND) {
        let step = find_step(&steps, name);
        assert_eq!(
            step.get("if").and_then(|v| v.as_str()),
            Some(WINDOWS_ONLY),
            "`{name}` in the shared test steps must run on the windows leg only: \
             `frontend-tests` owns it on Linux, and the windows leg keeps it (D3)"
        );
        assert_eq!(command_lines(step, name).trim(), *command);
    }
    let build = find_step(&steps, BUILD_FRONTEND);
    assert!(
        build.get("if").is_none(),
        "`{BUILD_FRONTEND}` must run on both legs: the Tauri build embeds its `dist/`"
    );
    assert_eq!(
        run_body(build, BUILD_FRONTEND).trim(),
        "${{ matrix.platform == 'windows-latest' && 'pnpm run build' || 'pnpm exec vite build' }}",
        "`{BUILD_FRONTEND}` must run `pnpm run build` (tsc + vite) on windows and \
         `pnpm exec vite build` alone on ubuntu, where `frontend-tests` runs the tsc"
    );

    // 3. No second tsc in the heavy legs.
    assert!(
        steps
            .iter()
            .all(|s| step_name(s) != Some("Typecheck frontend code")),
        "`Typecheck frontend code` ran the `tsc` that `pnpm run build` already runs in \
         the same job; it must not come back"
    );

    // 4. Bounds and CPU evidence (plan
    //    `2026-12-12-runner-light-lane-vitest-job-times-out-and-reddens-whole-candidates`
    //    Phase 2, D4). Every step that runs pnpm carries its own literal
    //    `timeout-minutes`, so an overrun fails naming that step; the job cap
    //    contains their sum plus the measured overhead, so an overrun is never
    //    a job-level `cancelled` first.
    // `pnpm` anywhere in a command line, not only at its start, so
    // `FOO=1 pnpm ...`, `cd x && pnpm ...` and an expression body are caught.
    let pnpm_word = regex::Regex::new(r"\bpnpm\b").expect("the pnpm pattern compiles");
    let pnpm_steps: Vec<&serde_yaml::Value> = fe_steps
        .iter()
        .filter(|s| {
            s.get("run").is_some()
                && pnpm_word.is_match(&command_lines(s, step_name(s).unwrap_or("<unnamed>")))
        })
        .collect();
    assert!(
        pnpm_steps.len() > OWNED.len(),
        "`frontend-tests` must run pnpm in the install step and the four owned steps; \
         found {} pnpm steps",
        pnpm_steps.len()
    );
    for s in &pnpm_steps {
        let name = step_name(s).unwrap_or("<unnamed>");
        assert!(
            s.get("timeout-minutes").is_some(),
            "`frontend-tests` step `{name}` runs pnpm and carries no `timeout-minutes`: \
             every pnpm step needs its own bound, so an overrun fails naming that step \
             rather than reaching the job cap"
        );
    }
    // The floor sums EVERY step bound in the job (the pnpm steps and any
    // other bounded step, such as the CPU-notice self-test), so raising any
    // one of them has to move the cap too.
    let step_bounds: u64 = fe_steps
        .iter()
        .filter(|s| s.get("timeout-minutes").is_some())
        .map(|s| timeout_minutes(s, step_name(s).unwrap_or("<unnamed>")))
        .sum();
    // Job minus its five pnpm steps: max 49 s over the 329 jobs measured
    // 2026-12-12..18, rounded up. Plus one minute for the two CPU-notice
    // steps, whose reads are bounded inside the step rather than by a step
    // `timeout-minutes` (see below).
    const FRONTEND_MEASURED_OVERHEAD_MAX_MINUTES: u64 = 1;
    const CPU_NOTICE_ALLOWANCE_MINUTES: u64 = 1;
    let floor = step_bounds + FRONTEND_MEASURED_OVERHEAD_MAX_MINUTES + CPU_NOTICE_ALLOWANCE_MINUTES;
    let job_cap = job
        .get("timeout-minutes")
        .and_then(|v| v.as_u64())
        .expect("`frontend-tests` must carry an integer job-level `timeout-minutes`");
    assert!(
        job_cap >= floor,
        "`frontend-tests` timeout-minutes ({job_cap}) must be >= the step bounds \
         ({step_bounds}) + measured overhead ({FRONTEND_MEASURED_OVERHEAD_MAX_MINUTES}) + \
         the CPU-notice allowance ({CPU_NOTICE_ALLOWANCE_MINUTES}) = {floor}: a smaller cap \
         cancels the job before a step bound can name the step that overran"
    );

    // The notice script's fixture tests run in this job, gating, so its
    // absent-never-zero contract is checked on the lane that emits it.
    const NOTICE_SELFTEST: &str = "Test the CPU-notice script";
    let selftest = find_step(&fe_steps, NOTICE_SELFTEST);
    assert_eq!(
        command_lines(selftest, NOTICE_SELFTEST).trim(),
        "bash scripts/tests/test_frontend_tests_cpu.sh"
    );
    assert!(
        selftest.get("continue-on-error").is_none() && selftest.get("if").is_none(),
        "`{NOTICE_SELFTEST}` must gate"
    );
    assert!(
        position(&fe_steps, NOTICE_SELFTEST) > position(&fe_steps, "Run frontend unit tests"),
        "`{NOTICE_SELFTEST}` must run after vitest: a fault in the CPU evidence must never \
         keep the frontend check itself from running"
    );

    // The CPU notices: one immediately before vitest, one immediately after
    // it that runs `if: always()`, both unable to fail the job.
    const NOTICE_BEFORE: &str = "Record CPU pressure (before vitest)";
    const NOTICE_AFTER: &str = "Record CPU pressure (after vitest)";
    const VITEST: &str = "Run frontend unit tests";
    let vitest_at = position(&fe_steps, VITEST);
    assert_eq!(
        position(&fe_steps, NOTICE_BEFORE) + 1,
        vitest_at,
        "`{NOTICE_BEFORE}` must directly precede `{VITEST}`"
    );
    assert_eq!(
        position(&fe_steps, NOTICE_AFTER),
        vitest_at + 1,
        "`{NOTICE_AFTER}` must directly follow `{VITEST}`"
    );
    for (name, args) in [
        (NOTICE_BEFORE, "before"),
        (NOTICE_AFTER, "after \"${{ steps.vitest.outcome }}\""),
    ] {
        let step = find_step(&fe_steps, name);
        assert_eq!(
            step.get("continue-on-error").and_then(|v| v.as_bool()),
            Some(true),
            "`{name}` must carry `continue-on-error: true`: CPU evidence may never fail the job"
        );
        assert!(
            step.get("timeout-minutes").is_none(),
            "`{name}` must carry no step `timeout-minutes`: paired with `continue-on-error` \
             it is the combination ci.yml leaves unreconciled (it may cancel the JOB); the \
             script bounds each read with `timeout` instead"
        );
        assert_eq!(
            command_lines(step, name).trim(),
            format!("bash scripts/ci/frontend-tests-cpu.sh {args}"),
            "`{name}` must run the CPU-notice script for its phase"
        );
    }
    assert_eq!(
        find_step(&fe_steps, VITEST)
            .get("id")
            .and_then(|v| v.as_str()),
        Some("vitest"),
        "`{VITEST}` must carry `id: vitest`: the after-notice reports its outcome"
    );
    assert_eq!(
        find_step(&fe_steps, NOTICE_AFTER)
            .get("if")
            .and_then(|v| v.as_str()),
        Some("always()"),
        "`{NOTICE_AFTER}` must run `if: always()`: a failed vitest is the run whose load matters"
    );
    let script = std::fs::read_to_string(repo_root().join("scripts/ci/frontend-tests-cpu.sh"))
        .expect("scripts/ci/frontend-tests-cpu.sh exists");
    assert!(
        script.contains("::notice title=frontend-tests-cpu::")
            && script.trim_end().ends_with("exit 0"),
        "the CPU-notice script must emit `::notice title=frontend-tests-cpu::` and end `exit 0`"
    );
}

/// Plan `2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests`
/// Phase 3: the format check runs first and the zero-evidence steps are gone.
///
/// 1. `Format Rust code check` directly follows `Setup Rust`, ahead of apt,
///    the caches, the frontend and the Rust build: it compiles nothing, so an
///    unformatted file should red the leg in seconds.
/// 2. `Live AI extractor smoke` does not come back. Its secret is unset, so it
///    exited 0 before running anything (main run 47376960996 logs "secret not
///    set — skipping", and run 48949460451 spent 0 s in it); it was
///    `continue-on-error` besides.
/// 3. `security` runs exactly one `pnpm audit`, the `pnpm audit gate` step, and
///    it gates: it runs the gate script's unit tests and then the gate, with
///    no `|| true` and no `continue-on-error`. The old step ran
///    `pnpm audit --audit-level=moderate || true` and so could never fail
///    (plan `2026-11-02-only-cargo-lock-is-gated-by-a-dependency-audit`, PR B).
#[test]
fn fmt_runs_first_and_the_zero_evidence_steps_are_gone() {
    const FMT: &str = "Format Rust code check";
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    assert_eq!(
        position(&steps, FMT),
        position(&steps, "Setup Rust") + 1,
        "`{FMT}` must directly follow `Setup Rust`"
    );
    assert!(
        steps
            .iter()
            .all(|s| step_name(s) != Some("Live AI extractor smoke")),
        "`Live AI extractor smoke` exited before running anything (its secret is unset); it must not come back"
    );
    const GATE: &str = "pnpm audit gate";
    let security = job_steps(&doc, "security");
    let gate = find_step(&security, GATE);
    // The RAW body (comment lines included: the runner expands `${{ }}` inside
    // a shell comment too) is matched EXACTLY, as the shared heavy-leg steps
    // are above. Every other spelling can hand the step a status that is not
    // the gate's: a `||` fallback or `set +e` (the old step's `|| true` made it
    // zero evidence), a trailing `; true`, a pipe (the step runs under
    // `bash -e` with no pipefail, so `| tee` reports tee's status), a
    // backgrounded `&`, an `exit`, a `trap` or a function shadowing `node`. A
    // list of forbidden tokens cannot name them all; an exact match closes
    // every spelling of the body at once.
    assert_eq!(
        run_body(gate, GATE).trim(),
        "node --test scripts/__tests__/ci-pnpm-audit-gate.test.mjs && node scripts/ci-pnpm-audit-gate.mjs",
        "`{GATE}` must run exactly the gate's own tests and then the gate, so the \
         gate's exit status is the step's (no fallback, pipe, background, `exit`, \
         `trap` or wrapper)"
    );
    // The body is not the only thing that decides the step's status: a
    // `shell:` (say `true {0}`), an env such as NODE_OPTIONS at the step, the
    // job or the workflow, a job `if:` or `container:`, or a
    // `defaults.run.shell` can too. So the step's keys, its env, the
    // `security` job's keys and the workflow's env keys are pinned as well,
    // order-independently. Out of reach of any shape pin: what an EARLIER step
    // of the job writes to $GITHUB_ENV or $GITHUB_PATH.
    assert_eq!(
        sorted_keys(gate),
        ["env", "if", "name", "run"],
        "`{GATE}` must carry only `name`, `if`, `env` and `run` (a `shell:` or \
         `continue-on-error` changes what its status means)"
    );
    // The npm half of the job runs even when the cargo audit gate is red,
    // so a Rust advisory can never skip the npm verdict; `!cancelled()` and
    // nothing looser, so the steps still stop on a cancel; and only after
    // this job's own checkout succeeded, so the gate never judges a tree the
    // job did not check out (a persistent self-hosted runner keeps the
    // previous job's).
    const NPM_HALF_IF: &str = "${{ !cancelled() && steps.checkout.outcome == 'success' }}";
    for name in ["Setup Node.js", "Setup pnpm", GATE] {
        assert_eq!(
            find_step(&security, name)
                .get("if")
                .and_then(|v| v.as_str()),
            Some(NPM_HALF_IF),
            "`{name}` must carry exactly `if: {NPM_HALF_IF}`, so a red cargo audit gate \
             does not skip the npm verdict and a failed checkout does"
        );
    }
    let checkout_ids: Vec<&str> = security
        .iter()
        .filter(|s| {
            s.get("uses")
                .and_then(|v| v.as_str())
                .is_some_and(|u| u.starts_with("actions/checkout@"))
        })
        .map(|s| s.get("id").and_then(|v| v.as_str()).unwrap_or("<no id>"))
        .collect();
    assert_eq!(
        checkout_ids,
        ["checkout"],
        "`security` must check out once, as step id `checkout`, which the npm half's \
         `if:` reads (an unknown step id expands to the empty string, so the npm half \
         would never run)"
    );
    let expected_env: serde_yaml::Value = serde_yaml::from_str(
        "PR_BASE_SHA: ${{ github.event.pull_request.base.sha }}\n\
         PUSH_BEFORE: ${{ github.event.before }}\n",
    )
    .expect("the expected env parses");
    assert_eq!(
        gate["env"], expected_env,
        "`{GATE}` env must be exactly the two BASE inputs; anything else (NODE_OPTIONS, \
         a pnpm or npm setting) can change what the gate runs"
    );
    assert_eq!(
        sorted_keys(&doc["jobs"]["security"]),
        ["runs-on", "steps", "timeout-minutes"],
        "the `security` job must carry no `env`, `if`, `container`, `defaults` or \
         `continue-on-error`: each changes what `{GATE}`'s status means"
    );
    assert_eq!(
        sorted_keys(&doc["env"]),
        ["CARGO_TERM_COLOR", "GITHUB_TOKEN"],
        "a workflow-level env reaches `{GATE}` too (NODE_OPTIONS would run code inside \
         it); review any new key against the gate, then add it here"
    );
    assert!(
        doc.get("defaults").is_none(),
        "the workflow may not set `defaults`: a `defaults.run.shell` changes how \
         `{GATE}`'s body runs"
    );
    assert!(
        gate.get("continue-on-error").is_none(),
        "`{GATE}` must not carry `continue-on-error`; a gate that cannot fail the \
         job is zero evidence"
    );
    assert!(
        doc["jobs"]["security"].get("continue-on-error").is_none(),
        "the `security` job must not carry `continue-on-error`; it would make `{GATE}` advisory"
    );
    // Any other step that audits npm is the non-gating shape coming back.
    let other_audits: Vec<String> = security
        .iter()
        .filter(|s| s.get("run").is_some() && step_name(s) != Some(GATE))
        .filter_map(|s| {
            let label = step_name(s).unwrap_or("<unnamed>").to_string();
            let cmds = command_lines(s, &label);
            (cmds.contains("pnpm audit") || cmds.contains("ci-pnpm-audit")).then_some(label)
        })
        .collect();
    assert!(
        other_audits.is_empty(),
        "`security` audits npm only through `{GATE}`: {other_audits:?}"
    );
}

/// The start of the build half's one cargo invocation: every test target
/// (`--tests`) in test mode, as `cargo test --no-run` selects them, without
/// running any.
const TEST_BUILD_PREFIX: &str = "cargo build --tests";

/// The runner bins `runner-repo-tests` executes on every PR. `CARGO_BIN_EXE_*`
/// is set only for a test's own package, so once the integration tests left
/// `qontinui-runner` (plan
/// 2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests, Phase 4)
/// nothing builds these bins for them unless a step names them.
/// `qontinui_specs` is among them since its tests stopped being `#[ignore]`d
/// (each takes an embedded test database), so they run on every PR.
const TEST_BINS: [&str; 3] = [
    "--bin mock_claude_cli",
    "--bin qontinui-pr",
    "--bin qontinui_specs",
];

/// Plan 2026-12-02 Phase 4, review A1: the build half builds the test binaries
/// AND the runner bins the moved tests execute in ONE cargo invocation. A
/// separate `cargo build --bin …` resolves features without the
/// dev-dependencies (src-tauri's dev-dep tokio adds `test-util`), so it
/// compiled the runner lib a second time under another hash; and cargo's
/// `build` prints no `Executable` lines, so its JSON must go through the
/// filter that writes them, or the run half finds no binaries. It also
/// exports `QONTINUI_TEST_BIN_DIR` for the run half: without it the tests fall
/// back to `<workspace>/target/debug`, right today only because
/// `CARGO_TARGET_DIR` is unset in this job.
#[test]
fn the_build_half_builds_the_tests_and_the_runner_bins_in_one_invocation() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    let build = command_lines(find_step(&steps, BUILD), BUILD);
    let lines: Vec<&str> = build.lines().map(str::trim).collect();

    let cargo_lines: Vec<&&str> = lines
        .iter()
        .filter(|l| CARGO_INVOCATION.is_match(l))
        // `echo "=== … before cargo test ==="` banners name cargo, run none.
        .filter(|l| !l.starts_with("echo "))
        .filter(|l| !l.contains("-p qontinui-pty-holder"))
        .collect();
    assert_eq!(
        cargo_lines.len(),
        1,
        "`{BUILD}` must build the runner's tests and bins in exactly ONE cargo \
         invocation (the pty-holder build aside): a second one resolves features \
         differently and compiles the runner lib twice. Cargo lines: {cargo_lines:?}"
    );
    let line = cargo_lines[0];
    assert!(line.starts_with(TEST_BUILD_PREFIX), "{line}");
    for bin in TEST_BINS {
        assert!(
            line.contains(bin),
            "`{BUILD}`'s one cargo invocation must build `{bin}`: {line}"
        );
    }
    // The plain runner bin stays out: `--bins` (or `--bin qontinui-runner`)
    // would compile and link the very binary the move took out of this step.
    let tokens: Vec<&str> = line.split_whitespace().collect();
    assert!(
        !tokens.contains(&"--bins")
            && !tokens.contains(&"--all-targets")
            && !tokens.windows(2).any(|w| w == ["--bin", "qontinui-runner"]),
        "`{BUILD}` must not build the plain `qontinui-runner` bin: {line}"
    );
    assert!(
        line.contains("--message-format=json-render-diagnostics")
            && line.contains("scripts/ci/cargo-test-executables.mjs")
            && line.contains("cargo-test-build.log"),
        "`{BUILD}` must pipe cargo's JSON through scripts/ci/cargo-test-executables.mjs \
         into cargo-test-build.log: `cargo build` prints no `Executable` lines, and \
         the run half, `Provisioning env e2e`, the expiry summariser and the OOM \
         annotator all read that log. Line: {line}"
    );
    assert!(
        lines.iter().any(|l| *l
            == r#"echo "QONTINUI_TEST_BIN_DIR=$GITHUB_WORKSPACE/target/debug" >> "$GITHUB_ENV""#),
        "`{BUILD}` must export QONTINUI_TEST_BIN_DIR (the directory \
         crates/runner-repo-tests/tests/common/mod.rs resolves the bins from) \
         through $GITHUB_ENV for the run half. Body was:\n{build}"
    );

    // The run half executes `runner-repo-tests`' binaries from `src-tauri`,
    // not from that package's dir; the step must say so, next to its `cd`.
    let run_raw = run_body(find_step(&steps, RUN), RUN);
    assert!(
        run_raw.contains("runner-repo-tests") && run_raw.contains("cd src-tauri"),
        "`{RUN}` must state that `runner-repo-tests`' binaries also run with cwd \
         `src-tauri` (next to the KEEP THIS `cd`)"
    );
}

/// The filter the build half pipes cargo's JSON through is unit-tested in the
/// job that runs the CI-tooling tests; a filter regression would otherwise
/// show up only as "No test binaries" in the run half.
#[test]
fn the_executables_filter_is_unit_tested_in_ci() {
    let doc = ci_workflow();
    let tooling = doc["jobs"]
        .as_mapping()
        .expect("jobs is a mapping")
        .values()
        .flat_map(|job| job["steps"].as_sequence().cloned().unwrap_or_default())
        .filter_map(|step| step["run"].as_str().map(str::to_string))
        .any(|run| {
            run.contains("node --test")
                && run.contains("scripts/__tests__/cargo-test-executables.test.mjs")
        });
    assert!(
        tooling,
        "a ci.yml step must run `node --test scripts/__tests__/cargo-test-executables.test.mjs`"
    );
}

/// The CI-node lane (`.qontinui/ci.toml`) runs ONE `cargo test` from
/// `src-tauri`. A bare `cargo test` there tests only `qontinui-runner`, so
/// after Phase 4 it would silently drop every moved integration test —
/// `coord_schema_authorship` included. It must name both packages, and build
/// the runner bins in a step before it. That step is a PLAIN build, never
/// `--tests`: it is a separate cargo invocation from `rust-test`, and
/// tauri-codegen makes every later invocation see qontinui-runner Dirty, so a
/// `--tests` build there compiles the runner's test units twice; the plain
/// one costs only the lib once more (round-2 review A3). `test-timings.yml`
/// is held to the same shape, for the same reason.
#[test]
fn the_ci_node_lane_tests_the_moved_package_and_builds_its_bins_first() {
    let path = repo_root().join(".qontinui").join("ci.toml");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let doc: toml::Value =
        toml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
    let steps = doc
        .get("steps")
        .and_then(|s| s.as_array())
        .expect(".qontinui/ci.toml has a [[steps]] array");
    let named = |name: &str| -> (usize, Vec<String>) {
        let (i, step) = steps
            .iter()
            .enumerate()
            .find(|(_, s)| s.get("name").and_then(|n| n.as_str()) == Some(name))
            .unwrap_or_else(|| panic!(".qontinui/ci.toml has no step `{name}`"));
        let command = step
            .get("command")
            .and_then(|c| c.as_array())
            .unwrap_or_else(|| panic!("step `{name}` has no command array"))
            .iter()
            .map(|a| a.as_str().expect("command args are strings").to_string())
            .collect();
        (i, command)
    };

    let (bins_at, bins) = named("rust-test-bins");
    assert_eq!(
        bins,
        [
            "cargo",
            "build",
            "-p",
            "qontinui-runner",
            "--bin",
            "mock_claude_cli",
            "--bin",
            "qontinui-pr",
            "--bin",
            "qontinui_specs"
        ],
        "`rust-test-bins` must be a PLAIN build of the runner bins the moved \
         tests run: `--tests` in a separate invocation compiles the runner's \
         test units twice"
    );
    let (test_at, test) = named("rust-test");
    assert_eq!(
        test,
        [
            "cargo",
            "test",
            "-p",
            "qontinui-runner",
            "-p",
            "runner-repo-tests"
        ],
        "`rust-test` must test both the runner package and runner-repo-tests"
    );
    assert!(
        bins_at < test_at,
        "`rust-test-bins` must run before `rust-test`"
    );
    let (_, fmt) = named("rust-fmt");
    assert!(
        fmt.windows(2)
            .any(|w| w[0] == "-p" && w[1] == "runner-repo-tests"),
        "`rust-fmt` must format-check runner-repo-tests: a bare `cargo fmt` from \
         src-tauri reaches only the runner package (got {fmt:?})"
    );

    // test-timings.yml: the bins build is separate from `cargo nextest list`.
    let timings_path = repo_root()
        .join(".github")
        .join("workflows")
        .join("test-timings.yml");
    let timings = std::fs::read_to_string(&timings_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", timings_path.display()));
    let bins_lines: Vec<&str> = timings
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && l.contains("--bin mock_claude_cli"))
        .collect();
    assert_eq!(
        bins_lines,
        ["cargo build -p qontinui-runner --bin mock_claude_cli --bin qontinui-pr --bin qontinui_specs"],
        "test-timings.yml must build the runner bins with ONE plain build (no \
         `--tests`: nextest is a separate invocation)"
    );
}

/// `clippy-windows` is the per-PR `--all-targets` clippy pass over test code.
/// `cd src-tauri && cargo clippy --all-targets` reaches only the
/// `qontinui-runner` package, so after Phase 4 it must name
/// `runner-repo-tests` too or the moved tests go unlinted per PR.
#[test]
fn clippy_windows_lints_the_moved_integration_tests() {
    let doc = ci_workflow();
    let steps = job_steps(&doc, "clippy-windows");
    let body = command_lines(find_step(&steps, "Clippy check"), "Clippy check");
    let clippy_line = body
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("cargo clippy"))
        .unwrap_or_else(|| panic!("`clippy-windows` runs no cargo clippy:\n{body}"));
    let tokens: Vec<&str> = clippy_line.split_whitespace().collect();
    for package in ["qontinui-runner", "runner-repo-tests"] {
        assert!(
            tokens.windows(2).any(|w| w == ["-p", package]),
            "`clippy-windows` must lint `-p {package}`: {clippy_line}"
        );
    }
    assert!(
        tokens.contains(&"--all-targets"),
        "`clippy-windows` must keep `--all-targets` (the moved package is all \
         test targets): {clippy_line}"
    );
}

/// Both crates take their lint tiers from ONE `[workspace.lints]` table, so the
/// runner and its relocated tests cannot drift apart.
#[test]
fn the_runner_and_its_tests_share_the_workspace_lint_table() {
    let read = |rel: &str| -> toml::Value {
        let path = repo_root().join(rel);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        toml::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
    };
    let root = read("Cargo.toml");
    let ws_lints = root
        .get("workspace")
        .and_then(|w| w.get("lints"))
        .expect("root Cargo.toml has [workspace.lints]");
    assert!(
        ws_lints
            .get("clippy")
            .and_then(|c| c.get("correctness"))
            .is_some(),
        "[workspace.lints.clippy] carries the tiers (correctness at least)"
    );
    for member in [
        "src-tauri/Cargo.toml",
        "crates/runner-repo-tests/Cargo.toml",
    ] {
        let manifest = read(member);
        let lints = manifest.get("lints").expect("a [lints] table");
        assert_eq!(
            lints.get("workspace").and_then(|v| v.as_bool()),
            Some(true),
            "{member} must opt into [workspace.lints] with `workspace = true`"
        );
        assert!(
            lints.get("clippy").is_none() && lints.get("rust").is_none(),
            "{member} must not carry its own lint tiers beside the workspace table"
        );
    }
}

/// Plan `2026-12-05-a-newly-published-rustsec-advisory-reds-every-runner-merge-candidate-so-cargo-audit-on-candidates-must-gate-only-what-the-change-introduces`
/// Phase 2: the Rust half of `security` is the cargo audit gate, and it gates.
///
/// 1. `Run security audit on Rust dependencies` runs exactly three commands:
///    the `--locked` cargo-audit install, the gate's own unit tests, then the
///    gate with nothing but `--ignore RUSTSEC-YYYY-NNNN` arguments on ONE line
///    (scripts/ci-audit-ignore-review.mjs reads that line). The step runs
///    under the default `bash -e`, so a failed install or a failed self-test
///    ends it red before the gate runs, and the gate's exit status is the
///    step's. No `|| true`, pipe, `set +e` or trailing command can follow.
/// 2. Its keys are `name`, `env` and `run` only (no `continue-on-error`, no
///    `shell:`, no `if:`), and its env is exactly the two BASE inputs the
///    shared resolveBase reads.
/// 3. It runs after `Setup Node.js`, which it needs.
/// 4. No other `security` step runs `cargo audit` or the gate: a second,
///    non-gating audit (or a raw `cargo audit` whose ignores nobody reviews)
///    is the shape this replaced.
#[test]
fn the_cargo_audit_gate_gates_the_rust_half_of_security() {
    const STEP: &str = "Run security audit on Rust dependencies";
    const GATE: &str = "node scripts/ci-cargo-audit-gate.mjs";
    let doc = ci_workflow();
    let security = job_steps(&doc, "security");
    let step = find_step(&security, STEP);
    let cmds: Vec<String> = command_lines(step, STEP)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    assert_eq!(
        cmds.len(),
        3,
        "`{STEP}` must run exactly the install, the gate's tests and the gate: {cmds:?}"
    );
    const INSTALL: &str = "cargo install cargo-audit --version 0.22.2 --locked";
    assert_eq!(cmds[0], INSTALL);
    // The nightly ignore review reads the same report format, so it installs the
    // same version.
    let nightly =
        std::fs::read_to_string(repo_root().join(".github/workflows/audit-ignore-review.yml"))
            .expect("audit-ignore-review.yml is readable");
    assert!(
        nightly.lines().any(|l| l.trim() == INSTALL),
        "audit-ignore-review.yml must install cargo-audit with `{INSTALL}`, as `{STEP}` does"
    );
    assert_eq!(
        cmds[1],
        "node --test scripts/__tests__/ci-cargo-audit-gate.test.mjs"
    );
    let gate_line = regex::Regex::new(
        r"^node scripts/ci-cargo-audit-gate\.mjs( --ignore RUSTSEC-[0-9]{4}-[0-9]{4})*$",
    )
    .expect("the gate-line pattern compiles");
    assert!(
        gate_line.is_match(&cmds[2]),
        "`{STEP}` must end with the gate, carrying only `--ignore RUSTSEC-YYYY-NNNN` \
         arguments on one line (no fallback, pipe or other flag): {:?}",
        cmds[2]
    );
    assert_eq!(
        sorted_keys(step),
        ["env", "name", "run"],
        "`{STEP}` must carry only `name`, `env` and `run` (a `continue-on-error`, \
         `shell:` or `if:` changes what its status means)"
    );
    assert!(
        step.get("continue-on-error").is_none(),
        "`{STEP}` must not carry `continue-on-error`; a gate that cannot fail the job is zero evidence"
    );
    let expected_env: serde_yaml::Value = serde_yaml::from_str(
        "PR_BASE_SHA: ${{ github.event.pull_request.base.sha }}\n\
         PUSH_BEFORE: ${{ github.event.before }}\n",
    )
    .expect("the expected env parses");
    assert_eq!(
        step["env"], expected_env,
        "`{STEP}` env must be exactly the two BASE inputs"
    );
    assert!(
        position(&security, "Setup Node.js") < position(&security, STEP),
        "`{STEP}` runs node, so it must follow `Setup Node.js`"
    );
    let others: Vec<String> = security
        .iter()
        .filter(|s| s.get("run").is_some() && step_name(s) != Some(STEP))
        .filter_map(|s| {
            let label = step_name(s).unwrap_or("<unnamed>").to_string();
            // An `echo` line prints text, it runs nothing: the host preflight's
            // error names cargo-audit as the reason it needs `cc`.
            let c: String = command_lines(s, &label)
                .lines()
                .filter(|l| !l.trim_start().starts_with("echo "))
                .collect::<Vec<_>>()
                .join("\n");
            (c.contains("cargo audit") || c.contains("cargo-audit") || c.contains(GATE))
                .then_some(label)
        })
        .collect();
    assert!(
        others.is_empty(),
        "`security` audits Cargo.lock only through `{STEP}`: {others:?}"
    );
}

/// Plan `2026-12-06-runner-candidate-ci-runs-its-long-suites-before-its-cheap-checks-so-a-red-candidate-holds-the-lane-longer`
/// D2(a): `CI-integrity guard policy` needs only bash, git, python3 and
/// PyYAML, so it runs directly after `extract_repos Python port agrees on the
/// shared cases`, the step whose comment sets that convention. Per the plan, a
/// red candidate holds the lane until its first red is reported, so a step
/// that compiles nothing must not wait behind the Rust and Tauri builds to
/// report. The step keeps its ubuntu-only `if:` and its two commands.
#[test]
fn the_ci_integrity_guard_runs_right_after_checkout() {
    const GUARD: &str = "CI-integrity guard policy";
    const EXTRACT: &str = "extract_repos Python port agrees on the shared cases";
    let doc = ci_workflow();
    let steps = job_steps(&doc, "test");
    assert_eq!(
        position(&steps, GUARD),
        position(&steps, EXTRACT) + 1,
        "`{GUARD}` must directly follow `{EXTRACT}`"
    );
    assert!(
        position(&steps, GUARD) < position(&steps, "Setup Rust"),
        "`{GUARD}` must run before `Setup Rust` and everything that compiles"
    );
    let guard = find_step(&steps, GUARD);
    assert_eq!(
        guard.get("if").and_then(|v| v.as_str()),
        Some("matrix.platform == 'ubuntu-22.04'"),
        "`{GUARD}` stays ubuntu-only (the shared step list also runs on Windows)"
    );
    let body = run_body(guard, GUARD);
    for line in [
        "bash scripts/tests/ci-integrity/run-scenarios.sh",
        "python3 scripts/tests/ci-integrity/test-surface.py",
    ] {
        assert!(body.contains(line), "`{GUARD}` must still run `{line}`");
    }
    // Running ahead of the self-hosted package check, the guard names a host
    // without PyYAML itself, before its scenarios fail on the import.
    const PROBE: &str = "python3 -c 'import yaml'";
    let probe_at = body.find(PROBE);
    let scenarios_at = body.find("bash scripts/tests/ci-integrity/run-scenarios.sh");
    assert!(
        matches!((probe_at, scenarios_at), (Some(p), Some(s)) if p < s),
        "`{GUARD}` must probe `{PROBE}` before it runs its scenarios"
    );
}

/// R19 Phases 1-2 (plan
/// `2026-12-12-runner-merge-candidates-defer-the-windows-legs-that-already-ran-on-the-pull-request`;
/// served `testing` `a-platform-leg-deferral-is-certified-by-its-paired-lanes`).
/// The deferral selector is SHADOW until the arming PR: it runs only on
/// merge-candidate pushes, nothing `needs` it, and it carries no cargo. The
/// main backstop check runs only on a push to `main`, after both test legs,
/// under `always()` so a red leg still reaches it. Version 1 defers only
/// `test (windows-latest)`: `clippy-windows` and `holder-crates` never wait on
/// the selector.
#[test]
fn the_windows_deferral_selector_is_shadow_and_the_backstop_watches_main() {
    let doc = ci_workflow();
    let scope_if = doc
        .get("jobs")
        .and_then(|j| j.get("windows-scope"))
        .and_then(|j| j.get("if"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        scope_if,
        "${{ github.event_name == 'push' && (startsWith(github.ref, 'refs/heads/merge-candidate/') \
         || startsWith(github.ref, 'refs/heads/merge-candidate-batch/') \
         || startsWith(github.ref, 'refs/heads/merge-candidate-spec/')) }}",
        "`windows-scope` must run on merge-candidate pushes only"
    );
    assert!(
        job_needs(&doc, "windows-scope").is_empty(),
        "`windows-scope` waits on nothing"
    );
    assert_eq!(job_runs_on(&doc, "windows-scope"), LIGHT_LANE_RUNS_ON);
    assert_eq!(
        job_runs_on(&doc, "windows-backstop-check"),
        LIGHT_LANE_RUNS_ON
    );
    assert_eq!(
        job_runs_on(&doc, "windows-deferral-selftest"),
        LIGHT_LANE_RUNS_ON
    );

    // SHADOW: no job reads the selector's decision before the arming PR.
    let jobs = doc
        .get("jobs")
        .and_then(|j| j.as_mapping())
        .expect("ci.yml has a jobs mapping");
    for (id, _) in jobs {
        let id = id.as_str().unwrap_or_default();
        assert!(
            !job_needs(&doc, id).iter().any(|n| n == "windows-scope"),
            "`{id}` needs `windows-scope`: arming is a separate gated PR (plan Phase 3)"
        );
    }

    let mut needs = job_needs(&doc, "windows-backstop-check");
    needs.sort();
    assert_eq!(needs, ["test", "test-windows"]);
    let backstop_if = doc
        .get("jobs")
        .and_then(|j| j.get("windows-backstop-check"))
        .and_then(|j| j.get("if"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    assert_eq!(
        backstop_if,
        "${{ always() && github.event_name == 'push' && github.ref == 'refs/heads/main' }}",
        "`windows-backstop-check` must run on every main push, red legs included"
    );

    for job in [
        "windows-scope",
        "windows-backstop-check",
        "windows-deferral-selftest",
    ] {
        for step in job_steps(&doc, job) {
            if let Some(run) = step.get("run").and_then(|r| r.as_str()) {
                assert!(
                    !run.contains("cargo ") && !run.contains("sudo ") && !run.contains("apt-get"),
                    "`{job}` must stay free of cargo, sudo and apt (light lane): {run}"
                );
            }
        }
    }
    let scope_run: String = job_steps(&doc, "windows-scope")
        .iter()
        .filter_map(|s| s.get("run").and_then(|r| r.as_str()).map(str::to_string))
        .collect();
    for needle in [
        "git show refs/remotes/origin/main:scripts/ci/windows_scope.py",
        "git show refs/remotes/origin/main:scripts/ci/windows-relevance.toml",
        "DEFERRAL_MODE=shadow python3 -I scripts/ci/windows_scope.py",
    ] {
        assert!(
            scope_run.contains(needle),
            "`windows-scope` must judge a candidate with MAIN's selector (or its own in shadow \
             only): missing `{needle}`"
        );
    }
    let selftest: Vec<String> = job_steps(&doc, "windows-deferral-selftest")
        .iter()
        .filter_map(|s| s.get("run").and_then(|r| r.as_str()).map(str::to_string))
        .collect();
    for script in [
        "python3 -I scripts/tests/test_windows_scope.py",
        "python3 -I scripts/tests/test_windows_backstop_check.py",
    ] {
        assert!(
            selftest.iter().any(|r| r.trim() == script),
            "`windows-deferral-selftest` must run `{script}`"
        );
    }
}

/// Plan `2026-12-02-runner-ci-duration-compile-less-and-evaluate-pg-tests`
/// Phase 6: the windows Tauri build and the SDK↔runner contract smoke run in
/// `clippy-windows`, in parallel with `test (windows-latest)`, instead of on
/// that leg (it was the longest required leg; measured 109.4 min with them,
/// ~80.3 without). The ubuntu leg keeps its own Tauri build (D2).
///
/// What would go wrong silently, and what each assertion holds:
///
/// 1. each moved step exists ONCE, in `clippy-windows`, and not in the shared
///    `test-steps` anchor, so the windows leg neither keeps a copy (the minutes
///    stay) nor loses the smoke to a half-done move;
/// 2. the anchor's Tauri build and its exe assert are gated to the ubuntu leg,
///    so the windows leg does not build the exe a second time;
/// 3. nothing in `clippy-windows` reads `matrix.`: it has no matrix, so a
///    `matrix.platform == 'windows-latest'` gate carried over from the anchor
///    would evaluate false and SKIP the smoke, which coord reads as passing;
/// 4. the order: the three cheap PS 5.1 harness checks first (they need no exe,
///    so a broken harness fails before ~1 h of compile and a clippy red cannot
///    skip them), then clippy, the build, the exe assert, the smoke, the
///    self-hosted cleanup, and the report last;
/// 5. the smoke keeps its DB-less boot (`QONTINUI_ALLOW_NO_DB`) and runs the
///    exe this job built;
/// 6. the restore-only `shared-key: "test"` cache precedes the build (without
///    it the build codegens every dependency cold) and never saves;
/// 7. every `steps.<id>.` reference in `clippy-windows` names an id defined in
///    that job (an unknown id expands to the empty string, not an error);
/// 8. `timeout-minutes` stays more than 10 min above the ~94.4 min estimate in
///    ci.yml's sizing comment (the plan's stop rule), so at or above 105;
/// 9. no moved step but the self-hosted cleanup carries an `if:` or
///    `continue-on-error`, either of which would drop its gate silently;
/// 10. the bundled-PostgreSQL purge runs between the cache restore and the
///    first compile, as in `test`: the exe built here embeds that archive.
#[test]
fn the_windows_tauri_build_and_contract_smoke_run_in_clippy_windows() {
    const CLIPPY: &str = "Clippy check";
    const TAURI_BUILD: &str = "Build Tauri app (development)";
    const ASSERT_EXE: &str = "Assert the Tauri build wrote the runner exe";
    const EFFECT: &str = "Contract-smoke effect-probe verdict (PS 5.1)";
    const CAPTURE: &str = "Contract-smoke component-capture verdicts (PS 5.1)";
    const SUMMARY: &str = "Contract-smoke summary invariants (PS 5.1)";
    const SMOKE: &str = "SDK↔runner contract smoke (direct-exe)";
    const STOP: &str =
        "Self-hosted Windows: stop the smoke's leftover runner and WebView2 processes";
    const REPORT: &str = "Report this job's resources";
    const PURGE: &str = "Purge cached bundled-PostgreSQL units that do not match the pin";
    const UBUNTU_ONLY: &str = "matrix.platform == 'ubuntu-22.04'";

    let doc = ci_workflow();
    let clippy = job_steps(&doc, "clippy-windows");
    let test = job_steps(&doc, "test");
    let count = |steps: &[serde_yaml::Value], name: &str| {
        steps.iter().filter(|s| step_name(s) == Some(name)).count()
    };

    // 1. Once in `clippy-windows`, never in the anchor (`test` and
    //    `test-windows` share it, so reading `test` reads both).
    for name in [
        TAURI_BUILD,
        ASSERT_EXE,
        EFFECT,
        CAPTURE,
        SUMMARY,
        SMOKE,
        STOP,
    ] {
        assert_eq!(
            count(&clippy, name),
            1,
            "`{name}` must appear exactly once in `clippy-windows`"
        );
    }
    for name in [EFFECT, CAPTURE, SUMMARY, SMOKE, STOP] {
        assert_eq!(
            count(&test, name),
            0,
            "`{name}` moved to `clippy-windows`; the `test-steps` anchor must not keep a copy, \
             or the windows test leg pays for it again"
        );
    }
    // `test-windows` is `steps: *test-steps`, so it holds the same steps.
    let test_windows = job_steps(&doc, "test-windows");
    for name in [EFFECT, CAPTURE, SUMMARY, SMOKE, STOP] {
        assert_eq!(
            count(&test_windows, name),
            0,
            "`{name}` must not run on `test (windows-latest)`"
        );
    }

    // 2. The anchor's build and assert: ubuntu leg only.
    for name in [TAURI_BUILD, ASSERT_EXE] {
        assert_eq!(
            count(&test, name),
            1,
            "the ubuntu leg keeps its own `{name}`"
        );
        assert_eq!(
            find_step(&test, name).get("if").and_then(|v| v.as_str()),
            Some(UBUNTU_ONLY),
            "`{name}` in the `test-steps` anchor must carry `if: {UBUNTU_ONLY}`: the windows \
             leg's copy moved to `clippy-windows`"
        );
    }

    // 3. No matrix reads in a job that has no matrix.
    for step in &clippy {
        let text = serde_yaml::to_string(step).expect("a step serialises");
        assert!(
            !text.contains("matrix."),
            "`clippy-windows` has no matrix, so a `matrix.` read in `{}` evaluates empty and \
             can skip the step silently: {text}",
            step_name(step).unwrap_or("<unnamed>")
        );
    }

    // 4. Order.
    let order = [
        "Build frontend",
        EFFECT,
        CAPTURE,
        SUMMARY,
        CLIPPY,
        TAURI_BUILD,
        ASSERT_EXE,
        SMOKE,
        STOP,
        REPORT,
    ];
    for pair in order.windows(2) {
        assert!(
            position(&clippy, pair[0]) < position(&clippy, pair[1]),
            "in `clippy-windows`, `{}` must run before `{}`",
            pair[0],
            pair[1]
        );
    }
    assert_eq!(
        position(&clippy, ASSERT_EXE),
        position(&clippy, TAURI_BUILD) + 1,
        "`{ASSERT_EXE}` must directly follow `{TAURI_BUILD}` in `clippy-windows`"
    );

    // 5. The smoke's boot and its exe.
    let smoke = find_step(&clippy, SMOKE);
    assert_eq!(
        smoke
            .get("env")
            .and_then(|e| e.get("QONTINUI_ALLOW_NO_DB"))
            .and_then(|v| v.as_str()),
        Some("1"),
        "`{SMOKE}` must keep `QONTINUI_ALLOW_NO_DB: \"1\"`: no database is provisioned here"
    );
    let smoke_cmd = command_lines(smoke, SMOKE);
    assert!(
        smoke_cmd.contains("scripts/contract-smoke.ps1")
            && smoke_cmd.contains("-DirectExe target/debug/qontinui-runner.exe"),
        "`{SMOKE}` must run the contract smoke against the exe this job built: {smoke_cmd}"
    );
    assert!(
        smoke.get("if").is_none(),
        "`{SMOKE}` must carry no `if:`: it runs whenever the build before it succeeded"
    );

    // 6. The restore-only test cache, before the build.
    let (cache_at, cache) = clippy
        .iter()
        .enumerate()
        .find(|(_, s)| {
            s.get("uses")
                .and_then(|v| v.as_str())
                .is_some_and(|u| u.starts_with("Swatinem/rust-cache@"))
                && s.get("with")
                    .and_then(|w| w.get("shared-key"))
                    .and_then(|v| v.as_str())
                    == Some("test")
        })
        .expect(
            "`clippy-windows` must restore the `test` job's rust-cache (`shared-key: \"test\"`)",
        );
    assert!(
        cache_at < position(&clippy, TAURI_BUILD),
        "the `shared-key: \"test\"` restore must run before `{TAURI_BUILD}`"
    );
    assert_eq!(
        cache.get("with").and_then(|w| w.get("save-if")),
        Some(&serde_yaml::Value::Bool(false)),
        "the `shared-key: \"test\"` cache in `clippy-windows` must be restore-only \
         (`save-if: false`); `test` owns that entry's saves"
    );

    // 7. Every step reference resolves inside this job.
    let defined: Vec<String> = clippy
        .iter()
        .filter_map(|s| s.get("id").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    let re = regex::Regex::new(r"steps\.([A-Za-z_][A-Za-z0-9_-]*)\.")
        .expect("the reference pattern compiles");
    let mut referenced = Vec::new();
    for step in &clippy {
        let text = serde_yaml::to_string(step).expect("a step serialises");
        for cap in re.captures_iter(&text) {
            referenced.push(cap[1].to_string());
        }
    }
    for id in ["clippy", "tauri_build", "windows_prep"] {
        assert!(
            referenced.iter().any(|r| r == id),
            "`clippy-windows` must reference `steps.{id}.`; found {referenced:?}"
        );
    }
    for id in &referenced {
        assert!(
            defined.contains(id),
            "`clippy-windows` references `steps.{id}.` but no step there carries `id: {id}` \
             (GitHub expands it to the empty string). Defined: {defined:?}"
        );
    }

    // 8. The job cap.
    let cap = doc
        .get("jobs")
        .and_then(|j| j.get("clippy-windows"))
        .and_then(|j| j.get("timeout-minutes"))
        .and_then(|v| v.as_u64())
        .expect("`clippy-windows` must carry a literal integer `timeout-minutes`");
    assert!(
        cap >= 105,
        "`clippy-windows`' `timeout-minutes` ({cap}) must stay more than 10 min above the \
         ~94.4 min estimate in the comment above it; re-derive both together"
    );

    // Every rust-cache call exports CACHE_ON_FAILURE job-wide (default false),
    // so the last call decides whether this job's OWN cache saves on a red main.
    for step in clippy.iter().filter(|s| {
        s.get("uses")
            .and_then(|v| v.as_str())
            .is_some_and(|u| u.starts_with("Swatinem/rust-cache@"))
    }) {
        assert_eq!(
            step.get("with")
                .and_then(|w| w.get("cache-on-failure"))
                .and_then(|v| v.as_bool()),
            Some(true),
            "`{}` in `clippy-windows` must set `cache-on-failure: true`, or it turns the \
             setting off for the job's own cache",
            step_name(step).unwrap_or("<unnamed>")
        );
    }

    // The harness checks run their own scripts under Windows PowerShell 5.1.
    for (name, script) in [
        (EFFECT, "test-effect-probe.ps1"),
        (CAPTURE, "test-component-capture-probe.ps1"),
        (SUMMARY, "test-smoke-summary.ps1"),
    ] {
        let cmd = command_lines(find_step(&clippy, name), name);
        assert!(
            cmd.trim_start().starts_with("powershell ") && cmd.contains(script),
            "`{name}` must run `{script}` under `powershell` (5.1), not `pwsh`: {cmd}"
        );
    }

    // 9. No condition or tolerance that could drop a moved gate.
    for name in [TAURI_BUILD, ASSERT_EXE, EFFECT, CAPTURE, SUMMARY, SMOKE] {
        let step = find_step(&clippy, name);
        for key in ["if", "continue-on-error"] {
            assert!(
                step.get(key).is_none(),
                "`{name}` in `clippy-windows` must carry no `{key}`: it would drop the gate silently"
            );
        }
    }

    // 10. The purge: after the restore, before the first compile, ungated.
    let purge = find_step(&clippy, PURGE);
    assert!(
        command_lines(purge, PURGE).contains("scripts/ci/purge-stale-bundled-postgres.mjs")
            && purge.get("if").is_none(),
        "`{PURGE}` must run its script in `clippy-windows`, with no `if`"
    );
    assert!(
        cache_at < position(&clippy, PURGE) && position(&clippy, PURGE) < position(&clippy, CLIPPY),
        "`{PURGE}` must run after the `test` cache restore and before `{CLIPPY}`"
    );
}
