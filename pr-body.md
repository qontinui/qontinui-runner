Lane `qontinui/qontinui-runner/auto-9` batch 1: 3 released plan range(s), rebased onto `main` b8b0345924de.

Plan: 2026-10-23-session-duration-by-work-type-and-per-device-session-load phases: 4
Plan: 2026-10-12-digital-twin-runner-panels-end-to-end phases: 1,2
Plan: 2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread phases: 1,2,3,4,5

Carried from `2026-10-23-session-duration-by-work-type-and-per-device-session-load`:

Adoption-Of: qontinui/qontinui-runner#3794

Carried from `2026-10-23-session-duration-by-work-type-and-per-device-session-load`:

Adoption-Supersedes: qontinui/qontinui-runner#3794 at 670c31ceeb4dfdfb61e7c4608c37cb3c4875d7f9
Adoption-Original-Untouched: 670c31ceeb4dfdfb61e7c4608c37cb3c4875d7f9
Adoption-Ownership-Evidence: coord_session_census session_id=64f9dc88-b616-4877-a058-737b4cb0e9c8 answered 0 rows
Adoption-Credit: Session-Id 64f9dc88-b616-4877-a058-737b4cb0e9c8, and the sessions its Session-Id-Inherited lines name

Resolves-Followup: 53b93334-27ce-4ab7-bbb9-995fedfdd90e

## Per-plan review (D7)

| Plan | Commits (by trailer, after rebase) | Review finding id | Verification banner | Released |
|---|---|---|---|---|
| `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | 1 commit(s) carrying `Plan: 2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `review-arm:7814a9ef-4bd9-4b1b-b33e-7ff0c3a44ba3@627bdd61dad61e11355536ba7ef6f3adefe02ec6` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=1 tests_ran=4812 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=126` | 2026-12-29T05:56:56Z at `627bdd61dad6` |
| `2026-10-12-digital-twin-runner-panels-end-to-end` | 1 commit(s) carrying `Plan: 2026-10-12-digital-twin-runner-panels-end-to-end` | `review-arm:87e4b3ec-9252-4300-838b-f7a139bd899e@3048a80dc93794d706a80852d754313af914df1e` | `cargo-verify: verdict=VERIFIED repo=qontinui-runner crate_targets=8 tests_ran=22450 floor=none target_floor=none cargo_exit=0 tree_bracket=stable tree_samples=104` | 2026-12-29T10:17:23Z at `3048a80dc937` |
| `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | 6 commit(s) carrying `Plan: 2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `review-arm:df556722-ed8c-4a60-88c8-e2a4089c6402@1ddeb8b1e03c8072453cf17a5a7cd2ee3d88ddd4` | `test-verify: verdict=VERIFIED repo=UNRESOLVED runner=vitest tests_ran=2010 skipped=0 runner_exit=0 min_tests=none` | 2026-12-29T22:51:13Z at `1ddeb8b1e03c` |

## Rebase proof (D4 step 2)

The closer rebased the batch by hand. Every commit is still there, in order, with its author and message. These changed, and were reviewed as `review-arm:1955cb17-ad6a-43ba-8155-07cf1ace88bd@cd84bd61deddd0057820428c77b01613cad7ef9a`:

- feat(session): durable run records for Claude session runs (supersedes #3794)
- fix(terminal): look up previous sessions cheaply, off the window thread
- perf(terminal): the Session Manager's polls run once per window

Every difference from a plain rebase, and the test that would fail if it were wrong (all texts and answers: `refs/lanes/auto-9/resolved/1`):

| Item | Kind | Plan | File | Commit | Test |
|---|---|---|---|---|---|
| `36530ab8d80cde5f` | outside | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/coord_sync.rs` | `9e8681bb2e37` | src-tauri/src/session/coord_sync.rs::tests::every_session_outbox_kind_has_a_dispatch_arm, and before it the compiler: each side alone had 22 kinds, together the |
| `c2b5216cdc094739` | conflict | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/coord_sync.rs` | `9e8681bb2e37` | none: it is module documentation, which no test reads; what it describes is held by src-tauri/src/session/coord_sync.rs::tests::session_run_429_is_kept_and_retr |
| `11b8524f1469d3e5` | conflict | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/coord_sync.rs` | `9e8681bb2e37` | src-tauri/src/session/coord_sync/tests/lifecycle_event_drain_tests.rs::an_event_coord_refuses_is_dropped_and_counted; src-tauri/src/session/coord_sync.rs::tests |
| `d5f8c5e995ab0405` | conflict | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/coord_sync.rs` | `9e8681bb2e37` | the compiler ('fail_status' is used 16 lines further down) and src-tauri/src/session/coord_sync.rs::continuation_outcome_drain_tests::a_session_run_401_is_a_cre |
| `41f685b4cb59f253` | conflict | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/coord_sync.rs` | `9e8681bb2e37` | src-tauri/src/session/coord_sync/tests/lifecycle_event_drain_tests.rs::an_event_waits_for_a_credential_and_for_coords_pace and src-tauri/src/session/coord_sync/ |
| `93476b1bf69fc8ae` | conflict | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/coord_sync.rs` | `9e8681bb2e37` | the tests themselves: src-tauri/src/session/coord_sync/tests/lifecycle_event_drain_tests.rs::closing_events_arrive_in_order_and_without_the_credential_stamp (3  |
| `9a6df9ee96ec02d3` | conflict | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/mod.rs` | `9e8681bb2e37` | the compiler, and src-tauri/src/session/run_record_emitter.rs::tests::start_then_end_carries_the_store_timestamps_and_raw_close_reason for the module; the lande |
| `7d9d72182ed7f81c` | conflict | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/wind_down_executor.rs` | `9e8681bb2e37` | src-tauri/src/session/wind_down_executor/tests.rs::the_wind_down_outcome_is_recorded_on_the_record_it_names (the record of the lane's two lines, see 83092ae3e21 |
| `83092ae3e21671ee` | outside | `2026-10-23-session-duration-by-work-type-and-per-device-session-load` | `src-tauri/src/session/wind_down_executor/tests.rs` | `9e8681bb2e37` | src-tauri/src/session/wind_down_executor/tests.rs::the_wind_down_outcome_is_recorded_on_the_record_it_names, and before it the compiler (missing fields) |
| `1c6613fda68b88f2` | outside | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src-tauri/src/session/closing/recently_closed.rs` | `1e0bd971873f` | the compiler, and src-tauri/src/session/closing/recently_closed_tests.rs::a_line_says_how_to_open_it_again_and_what_it_said_last |
| `62a588acb408d3fe` | outside | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src-tauri/src/session/closing/recently_closed.rs` | `1e0bd971873f` | the compiler, and src-tauri/src/session/closing/recently_closed_tests.rs::a_line_says_how_to_open_it_again_and_what_it_said_last (its record holds a folder, so  |
| `c9f43d01c43b8b3f` | outside | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src-tauri/src/session/closing/recently_closed.rs` | `1e0bd971873f` | the compiler (missing argument), and src-tauri/src/session/closing/recently_closed_tests.rs::a_line_says_how_to_open_it_again_and_what_it_said_last |
| `072fed6941ca1649` | conflict | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src-tauri/src/session/past_sessions.rs` | `1e0bd971873f` | src-tauri/src/session/past_sessions.rs::tests::each_row_reads_the_transcript_the_single_lookup_finds for the finder; for 'pub(crate)' the compiler, through src- |
| `4cf5ed01fdd03dca` | outside | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src/components/terminal/sharedPoll.test.tsx` | `3da73d6df1ea` | the type check (pnpm typecheck: without the line it reports TS2345, tried in a copy) for src/components/terminal/sharedPoll.test.tsx, "run once for all pages" |
| `d08808c6216fc8ae` | outside | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src/components/terminal/useSessionManager.status.test.tsx` | `3da73d6df1ea` | none: it is a type annotation in a test helper; type check and eslint accept 'void' as well (tried in a copy), and types do not exist at run time |
| `afcac44a2d52ddd2` | outside | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src/components/terminal/useSessionManager.status.test.tsx` | `3da73d6df1ea` | the type check (pnpm typecheck: without the line, or without 'as const', it reports TS2345, tried in a copy) for src/components/terminal/useSessionManager.statu |
| `b39d7ddc96af1567` | outside | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src/components/terminal/useSessionManager.status.test.tsx` | `3da73d6df1ea` | the type check (pnpm typecheck: without the line, or without 'as const', it reports TS2345, tried in a copy) for src/components/terminal/useSessionManager.statu |
| `9ad172986cc12282` | conflict | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src/components/terminal/useSessionManager.status.test.tsx` | `3da73d6df1ea` | src/components/terminal/useSessionManager.status.test.tsx: "a close by hand is recorded as a person's, with the last thing the session said" and "keep what the  |
| `537619a2123fc169` | conflict | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src/components/terminal/useSessionManager.status.test.tsx` | `3da73d6df1ea` | none: 'PageOptions' has the same three fields as the landed literal type (its '=> unknown' is item d08808c6216fc8ae), so neither the type check nor a test can t |
| `aa7cf0d777ada476` | conflict | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src/components/terminal/useSessionManager.status.test.tsx` | `3da73d6df1ea` | the type check (pnpm typecheck: a page without them reports TS2345, tried in a copy), and src/components/terminal/useSessionManager.status.test.tsx: "a close by |
| `d31b16564cbb9655` | conflict | `2026-12-29-selecting-a-terminal-tab-runs-slow-commands-on-the-window-thread` | `src/components/terminal/useSessionManager.ts` | `3da73d6df1ea` | src/components/terminal/useSessionManager.status.test.tsx: "keep what the accounts have used when it cannot be read again" for the poll; for 'folderOf', a requi |

Full verification of this tree: `ci-wait: run 53001921247 of commit cd84bd61deddd0057820428c77b01613cad7ef9a: required jobs succeeded, tests_ran=23985; test-verify: verdict=VERIFIED repo=qontinui-runner runner=vitest tests_ran=7948 skipped=0 runner_exit=0 min_tests=none`

`git range-diff ea5a5292f04d..e44dbfaae4b1 b8b0345924de..cd84bd61dedd`:

```
 1:  646b658e7 !  1:  9e8681bb2 feat(session): durable run records for Claude session runs (supersedes #3794)
    @@ Commit message
         Session-Id: 7814a9ef-4bd9-4b1b-b33e-7ff0c3a44ba3
         Session-Name: resume-unit-08613d26-phase-4-b15a0b41
         Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## src-tauri/src/agent_runtime.rs ##
     @@ src-tauri/src/agent_runtime.rs: fn apply_drain_to_claim_with_role(
    @@ src-tauri/src/commands/terminal.rs: pub async fn terminal_create(
              let _create_span = tracing::debug_span!("terminal_spawn.manager_create").entered();
              // door-scan: spawn — the door's real spawn; the context is in hand until here.
     @@ src-tauri/src/commands/terminal.rs: pub async fn terminal_create(
    -         ctx.remove_unspawned("terminal_create command", e.child_started, &e.message)
    -     })?;
    +         }
    +     }
      
     +    // Run ledger: the runner UI's own "new terminal". A claude the operator
     +    // launches in it inherits these facts onto its own record.
    @@ src-tauri/src/session/coord_sync.rs
      //! `warm_quota_exceeded` or `transcript_sync_disabled` — those two are standing
     -//! tenant answers and ACK-drop the chunk) and the session LIFECYCLE kinds
     +//! tenant answers and ACK-drop the chunk), the session LIFECYCLE kinds
    - //! `started` / `state_change` / `closed` / `finished` ([`is_lifecycle_kind`]),
    --//! whose loss would leave coord's row wrong for good;
    --//! every other kind treats a 429 as coord refusing the row and ACK-drops it:
    -+//! whose loss would leave coord's row wrong for good, and `session_run` (a run's
    -+//! start or end is the only record of that run); every other kind treats a 429
    -+//! as coord refusing the row and ACK-drops it:
    + //! `started` / `state_change` / `closed` / `finished` / `lifecycle_event`
    +-//! ([`is_lifecycle_kind`]), whose loss would leave coord's row wrong for good;
    ++//! ([`is_lifecycle_kind`]), whose loss would leave coord's row wrong for good,
    ++//! and `session_run` (a run's start or end is the only record of that run);
    + //! every other kind treats a 429 as coord refusing the row and ACK-drops it:
      //! its rows move to the `<outbox>.quarantine.jsonl` sidecar with a `warn!`,
      //! and stop being retried. Only a row coord itself took counts as "taking" —
    - //! a locally ACK-dropped row (spent best-effort budget, a 4xx) does not — so
    -@@ src-tauri/src/session/coord_sync.rs: pub(crate) static TRANSPORT_RUNG_DROPPED_404: AtomicU64 = AtomicU64::new(0);
    - /// hoisting it out of the function changed nothing about the log cadence.
    - pub(crate) static TRANSPORT_RUNG_DROPPED_405: AtomicU64 = AtomicU64::new(0);
    +@@ src-tauri/src/session/coord_sync.rs: pub(crate) static TRANSPORT_RUNG_DROPPED_405: AtomicU64 = AtomicU64::new(0);
    + /// `sessionOutbox.lifecycleEventsDropped`.
    + pub(crate) static LIFECYCLE_EVENTS_DROPPED: AtomicU64 = AtomicU64::new(0);
      
     +/// `session_run` rows ACK-dropped because the serving coord answered 404/405
     +/// for `POST /coord/session-runs` (a build predating the route) since this
    @@ src-tauri/src/session/coord_sync.rs: async fn drain_tick(inner: &Arc<CoordSyncIn
                  entry.unconfirmed_finish = None;
              }
     -        // A 429 on a kind that retries it (`output_chunk`, and the lifecycle
    --        // kinds of `is_lifecycle_kind`: `started` / `state_change` / `closed`
    --        // / `finished`) is coord pacing this runner, not
    +-        // kinds of `is_lifecycle_kind`) is coord pacing this runner, not
     -        // refusing the row — it never counts toward quarantine.
     -        let fail_kind = classify_push_failure(&err, false).0;
     +        // A 429 on a kind that retries it (`output_chunk`, `session_run`, and
    -+        // the lifecycle kinds of `is_lifecycle_kind`: `started` /
    -+        // `state_change` / `closed` / `finished`) is coord pacing this runner,
    -+        // not refusing the row — it never counts toward quarantine.
    ++        // the lifecycle kinds of `is_lifecycle_kind`) is coord pacing this
    ++        // runner, not refusing the row — it never counts toward quarantine.
     +        let (fail_kind, fail_status) = classify_push_failure(&err, false);
              let rate_limited = fail_kind == "rate_limited";
              // An unconfirmed finish has its own bound (below): it never counts
    @@ src-tauri/src/session/coord_sync.rs: async fn push_record(inner: &Arc<CoordSyncI
                  // CUMULATIVE token totals per model (plan
                  // 2026-10-09-kpi-telemetry-and-dashboards, Phase 1). POST
     @@ src-tauri/src/session/coord_sync.rs: async fn push_record(inner: &Arc<CoordSyncInner>, rec: &OutboxRecord) -> PushOut
    -             if is_usage_totals_kind(kind) {
    -                 return usage_totals_failure_outcome(rec, status, resp).await;
    +                 );
    +                 return PushOutcome::Acked;
                  }
     -            if is_lifecycle_kind(kind) && status == StatusCode::TOO_MANY_REQUESTS {
     +            if (is_lifecycle_kind(kind) || kind == "session_run")
    @@ src-tauri/src/session/coord_sync.rs: mod tests {
          /// this drain never sees it), and `HandoffRequest` / `AttachRequest`
          /// (never pushed by the runner — they fall to `push_record`'s ACK-drop
          /// catch-all on purpose).
    --    const DRAINED_KINDS: [SessionEventKind; 21] = [
    -+    const DRAINED_KINDS: [SessionEventKind; 22] = [
    +-    const DRAINED_KINDS: [SessionEventKind; 22] = [
    ++    const DRAINED_KINDS: [SessionEventKind; 23] = [
              SessionEventKind::Started,
              SessionEventKind::StateChange,
              SessionEventKind::Closed,
    @@ src-tauri/src/session/coord_sync.rs: mod tests {
     +        SessionEventKind::SessionRun,
              SessionEventKind::UsageTotals,
              SessionEventKind::OperatorTouchClose,
    -     ];
    +         SessionEventKind::LifecycleEvent,
     @@ src-tauri/src/session/coord_sync.rs: mod tests {
              /// `(status, raw JSON body)` instead of `200 {"recorded": true}`
              /// (still recording the body) — drives the delivery arms.
    @@ src-tauri/src/session/coord_sync.rs: mod tests {
                      "/coord/sessions/operator-touch",
                      post(
     @@ src-tauri/src/session/coord_sync.rs: mod tests {
    -     // The `operator_input` kind's drain tests:
    -     // `session/coord_sync/tests/operator_input_drain_tests.rs`.
    -     mod operator_input_drain_tests;
    +     // The `lifecycle_event` kind's:
    +     // `session/coord_sync/tests/lifecycle_event_drain_tests.rs`.
    +     mod lifecycle_event_drain_tests;
     +    /// Drain one `session_run` row into a fake coord whose
     +    /// `/coord/session-runs` answers `status`; returns the POSTed bodies once
     +    /// the row is ACKed (removed from the outbox).
    @@ src-tauri/src/session/mod.rs: pub mod restore_census; // Pre/post-restart sessio
      pub mod resume_argv; // The persisted launch argv and the shell-inert `--resume` relaunch built from it (plan 2026-09-12-out-of-process-pty-owner-for-terminal-hosted-sessions, Phase 6 / D11)
      pub mod resume_door; // POST /control/sessions/resume — local resume of closed unfinished sessions (plan 2026-10-06-closed-sessions-whose-work-is-unfinished, Phase 4)
     +pub mod run_record_emitter; // Session RUN records -> coord.session_runs (plan 2026-10-23-session-duration-by-work-type-and-per-device-session-load, Phase 4)
    - pub mod served_residue; // The served-corpus residue rule the custody probe applies before calling a tree dirty — the runner half of qontinui-claude-config session-closeable.sh (plan 2026-11-03-the-runners-served-claude-corpus-makes-every-no-op-closeout-not-closeable, Phase 2)
    + pub mod served_residue; // The served-corpus residue rule: which untracked files of a tree are the runner's own copies and no work of its session — the runner half of qontinui-claude-config session-closeable.sh (plan 2026-11-03-the-runners-served-claude-corpus-makes-every-no-op-closeout-not-closeable, Phase 2)
      pub mod session_id; // The ONE Rust answer to "is this a usable provider session id?" — mirrors the frontend isValidSessionId (plan 2026-08-23-single-source-derived-facts, item 1 step 1)
      pub mod session_ledger; // Rebuild-safe, DISK-persisted open-session ledger — the post-rebuild "what did not come back" report (plan 2026-08-22-wip-custody, Phase 4)
     @@ src-tauri/src/session/mod.rs: pub enum SessionEventKind {
    @@ src-tauri/src/session/mod.rs: impl SessionEventKind {
     +            SessionEventKind::SessionRun => "session_run",
                  SessionEventKind::UsageTotals => "usage_totals",
                  SessionEventKind::OperatorTouchClose => "operator_touch_close",
    -         }
    +             SessionEventKind::LifecycleEvent => "lifecycle_event",
     
      ## src-tauri/src/session/reconcile.rs ##
     @@ src-tauri/src/session/reconcile.rs: mod tests {
    @@ src-tauri/src/session/stop_reason.rs: mod tests {
     +                "CLOSE_REASON_POLL_DEAD",
     +            ),
                  (
    -                 "session/session_lifecycle_store.rs",
    -                 "SessionLifecycleStore::open_locked",
    +                 "session/closing/anyway.rs",
    +                 "write_on_purpose",
     @@ src-tauri/src/session/stop_reason.rs: mod tests {
                      "close_reason",
                      1,
    @@ src-tauri/src/session/transcript_autobind.rs: mod tests {
              };
              rec.working_dir = Some("/w".into());
     
    - ## src-tauri/src/session/wind_down_executor.rs ##
    -@@ src-tauri/src/session/wind_down_executor.rs: mod tests {
    -                 gate_consuming_device_id: None,
    -                 gate_bound_boot_ms: None,
    -                 pane_native_terminal: None,
    -+                spawn: None,
    -+                run: Default::default(),
    -                 gate_dispatched_at: None,
    -             },
    -         );
    + ## src-tauri/src/session/wind_down_executor/tests.rs ##
    +@@ src-tauri/src/session/wind_down_executor/tests.rs: fn the_wind_down_outcome_is_recorded_on_the_record_it_names() {
    +             gate_consuming_device_id: None,
    +             gate_bound_boot_ms: None,
    +             pane_native_terminal: None,
    ++            spawn: None,
    ++            run: Default::default(),
    +             gate_dispatched_at: None,
    +         },
    +     );
     
      ## src-tauri/src/terminal/transcript.rs ##
     @@ src-tauri/src/terminal/transcript.rs: fn strip_xml_tags(text: &str) -> String {
 2:  5af8dfeef !  2:  69527e734 fix: relay chats carry their run id and their session state
    @@ Commit message
         Session-Id: 87e4b3ec-9252-4300-838b-f7a139bd899e
         Session-Name: Vet-imp-sweep coord plan store
         Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## src-tauri/src/claude_session/dispatcher.rs ##
     @@ src-tauri/src/claude_session/dispatcher.rs: fn emit_state_if_possible(
    @@ src-tauri/src/mcp/backend_relay.rs: mod egress_tests {
          }
      }
     @@ src-tauri/src/mcp/backend_relay.rs: mod resolve_local_terminal_tests {
    -         ));
    +         assert!(tm.get("pane-b4dd").is_some());
          }
      }
     +
 3:  a753390bb !  3:  90c498f29 fix: classify the agentic run record's provider stamp
    @@ Commit message
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
         Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## scripts/cli-shaped-sites-allowlist.json ##
     @@
 4:  75d4881db !  4:  1e0bd9718 fix(terminal): look up previous sessions cheaply, off the window thread
    @@ Commit message
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
         Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## src-tauri/src/commands/terminal.rs ##
     @@ src-tauri/src/commands/terminal.rs: pub(crate) fn record_close_for(
    @@ src-tauri/src/commands/terminal.rs: pub(crate) fn record_close_for(
     +/// (`nets.rearm`). Async, so no other command waits for the coord calls.
      #[tauri::command]
      pub async fn terminal_session_set_finished(
    -     store: tauri::State<'_, Arc<SessionLifecycleStore>>,
    +     app: tauri::AppHandle,
     @@ src-tauri/src/commands/terminal.rs: pub fn terminal_cli_profiles() -> Vec<qontinui_types::cli_session::CliProfile> {
      /// was withheld or has run (see `BootRestorePhase`). A reader that merely
      /// LOOKS at the set must not release the poll's hold on records nobody has
    @@ src-tauri/src/mcp/sessions.rs: async fn list_history(
      }
      
     
    + ## src-tauri/src/session/closing/recently_closed.rs ##
    +@@ src-tauri/src/session/closing/recently_closed.rs: use crate::session::session_ledger::display_name;
    + use crate::session::session_lifecycle_store::{SessionLifecycleStore, TerminalSessionRecord};
    + use crate::session::session_org_store::{SessionOrgOp, SessionOrgStore};
    + use crate::session::transcript_facts::{newest_copy, TAIL_DEEP};
    +-use crate::terminal::transcript::find_transcript_config_dirs;
    ++use crate::terminal::transcript::{find_transcript_config_dirs, TranscriptFinder};
    + use crate::turn_ending_shadow::{read_turn_final_text_at, DEFAULT_READ_CAP_BYTES};
    + use qontinui_runner_lib::cli_profile::claude::PROFILE as CLAUDE;
    + 
    +@@ src-tauri/src/session/closing/recently_closed.rs: fn lines(accounts: &[PathBuf], gone: Vec<Gone>) -> Vec<SessionOrgOp> {
    +         .iter()
    +         .map(|gone| gone.record.claude_session_id.clone());
    +     let found = activity::find(accounts, &ids.collect());
    ++    let finder = TranscriptFinder::on_this_machine();
    +     let line = |Gone { record, by, at }: Gone| {
    +         let id = &record.claude_session_id;
    +         let working_dir = record.working_dir.as_deref();
    +@@ src-tauri/src/session/closing/recently_closed.rs: fn lines(accounts: &[PathBuf], gone: Vec<Gone>) -> Vec<SessionOrgOp> {
    +                 id,
    +             )
    +         };
    +-        let config_dir = || resume_config_dir(record.config_dir.as_deref(), working_dir, id);
    ++        let config_dir =
    ++            || resume_config_dir(record.config_dir.as_deref(), working_dir, id, &finder);
    +         started.then(|| SessionOrgOp::RecordClosed {
    +             session_key: id.clone(),
    +             // A line that is there keeps the name the person saw.
    +
      ## src-tauri/src/session/past_sessions.rs ##
     @@ src-tauri/src/session/past_sessions.rs: use serde::{Deserialize, Serialize};
      
    @@ src-tauri/src/session/past_sessions.rs: pub(crate) fn resolve_transcript_path(
     +/// dirs whose transcript for the session exists. `config_dirs` is every one
     +/// `finder` knows; they are looked at only when the record carries no
     +/// `config_dir` of its own.
    - fn resume_config_dir(
    + pub(crate) fn resume_config_dir(
          recorded: Option<&str>,
          working_dir: Option<&str>,
          session_id: &str,
 5:  c617e7f53 !  5:  3da73d6df perf(terminal): the Session Manager's polls run once per window
    @@ Commit message
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
         Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## src/components/terminal/SessionManagerPanel.render.test.tsx ##
     @@ src/components/terminal/SessionManagerPanel.render.test.tsx: function managerOver(
    @@ src/components/terminal/sharedPoll.test.tsx (new)
     +    const infos = useSessionInfoList(ids);
     +    const { digests } = useSessionDigests(ids);
     +    const transcripts = useTranscriptSessions();
    -+    const { prCi } = useSessionFacts({ rows: NO_ROWS, org: { phase: "loading" }, ...infos });
    ++    const { prCi } = useSessionFacts({
    ++      rows: NO_ROWS,
    ++      org: { phase: "loading" },
    ++      closing: { kind: "reading" },
    ++      ...infos,
    ++    });
     +    return { infos, digests, transcripts, prCi };
     +  }
     +  const NO_ROWS: never[] = [];
    @@ src/components/terminal/useSessionFacts.ts: export async function fetchSessionIn
     +}
     +
      /** Every row's facts over `info`, with coord's CI read for the open PRs it names. */
    - export function useSessionFacts({ rows, org, info }: UseSessionFactsParams): SessionFactsState {
    -   const [prCi, setPrCi] = useState<ReadonlyMap<string, PrCiRead> | null>(null);
    -@@ src/components/terminal/useSessionFacts.ts: export function useSessionFacts({ rows, org, info }: UseSessionFactsParams): Ses
    + export function useSessionFacts({
    +   rows,
    +@@ src/components/terminal/useSessionFacts.ts: export function useSessionFacts({
        useEffect(() => {
          const mine = ++seq.current;
          if (wanted === null || wanted.length === 0) return;
    @@ src/components/terminal/useSessionFacts.ts: export function useSessionFacts({ ro
     
      ## src/components/terminal/useSessionManager.status.test.tsx ##
     @@ src/components/terminal/useSessionManager.status.test.tsx: interface Backend {
    -   registry: RegistryRow[] | "fail";
    -   externalPids: number[] | "degraded";
        finished?: Record<string, boolean>;
    +   /** Who wrote the last message of these sessions; the session itself when not said. */
    +   lastMessageOf?: Record<string, "user">;
     +  savedDirs?: string[];
     +  usage?: "fail";
      }
    @@ src/components/terminal/useSessionManager.status.test.tsx: function serve(backen
     +interface PageOptions {
     +  tabs?: TerminalTab[];
     +  visible?: string[];
    -+  onCloseSessionTab?: (tabId: string) => void;
    ++  onCloseSessionTab?: (tabId: string) => unknown;
     +}
     +
     +function pageOf(transcripts: TranscriptSession[], opts: PageOptions = {}) {
    @@ src/components/terminal/useSessionManager.status.test.tsx: function serve(backen
     +    desktopNotify: false,
     +    onRefreshSessions: () => {},
     +    onResumeSession: async () => "resumed" as const,
    ++    onResumeTarget: async () => "resumed" as const,
     +    onSelectSession: () => {},
     +    onFocusSessionTab: () => {},
    ++    onGoToPane: () => "not-found" as const,
     +    visibleTabIds: new Set(opts.visible ?? []),
     +    onCloseSessionTab: opts.onCloseSessionTab as never,
     +  };
    @@ src/components/terminal/useSessionManager.status.test.tsx: function serve(backen
     -  opts: {
     -    tabs?: TerminalTab[];
     -    visible?: string[];
    --    onCloseSessionTab?: (tabId: string) => void;
    +-    onCloseSessionTab?: (tabId: string) => unknown;
     -  } = {},
     +  opts: PageOptions = {},
      ): Promise<() => UseSessionManagerReturn> {
    @@ src/components/terminal/useSessionManager.status.test.tsx: function serve(backen
     -      desktopNotify: false,
     -      onRefreshSessions: () => {},
     -      onResumeSession: async () => "resumed",
    +-      onResumeTarget: async () => "resumed",
     -      onSelectSession: () => {},
     -      onFocusSessionTab: () => {},
    +-      onGoToPane: () => "not-found",
     -      visibleTabIds: visible,
     -      onCloseSessionTab: opts.onCloseSessionTab as never,
     -    });
    @@ src/components/terminal/useSessionManager.status.test.tsx: function serve(backen
        }
        act(() => root.render(createElement(Page)));
     @@ src/components/terminal/useSessionManager.status.test.tsx: describe("useSessionManager → sessionStatusModel wiring", () => {
    -     expect(onCloseSessionTab).toHaveBeenCalledWith("t-still-hosted");
    +     ]);
        });
      });
     +
    @@ src/components/terminal/useSessionManager.ts: export interface UseSessionManager
        // Filter: the one query string (D5), persisted per window.
        /** The query, its parse, the filter result and every chip's count. */
     @@ src/components/terminal/useSessionManager.ts: export function routeOpenSession(
    -   return session.source === "transcript" ? { kind: "transcript" } : { kind: "none" };
    - }
    + /** Where a resume of the row would open its terminal. */
    + const folderOfTranscript = (row: UnifiedSession) => row._transcript?.project_path ?? null;
      
     +/** What each account has used, asked for by config dir. */
     +const accountUsagePoll = createSharedPoll<AccountUsageInfo[]>({
 6:  59486b2e8 !  6:  d088da5f0 fix: run app commands off the window thread and correct the freeze notice
    @@ Commit message
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
         Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## crates/runner-repo-tests/tests/repo_lints/sync_tauri_command_no_block_on.rs ##
     @@
    @@ src-tauri/src/health_monitor.rs: mod tests {
     +        assert_eq!(
     +            WedgeKind::Commands.breadcrumb_reason(),
     +            "command_thread_wedged"
    -+        );
    +         );
     +        for kind in [WedgeKind::Backend, WedgeKind::UiThread, WedgeKind::Commands] {
     +            // Or whoever counts the incidents counts each of them twice.
     +            assert!(!kind.recovered_reason().contains(kind.breadcrumb_reason()));
    @@ src-tauri/src/health_monitor.rs: mod tests {
     +                (63, FreezeNotice::StillFrozen(lasted(62))),
     +                (200, FreezeNotice::Over(lasted(199))),
     +            ]
    -         );
    ++        );
     +        assert_eq!(told(WedgeKind::Backend), []);
     +        assert_eq!(told(WedgeKind::Commands), []);
     +    }
    @@ src-tauri/src/webview_recovery.rs: fn surface_incident_to_user(
      
          if channels == IncidentChannels::NotificationAndDialog {
              use tauri_plugin_dialog::DialogExt;
    -@@ src-tauri/src/webview_recovery.rs: pub async fn trigger_ui_recovery(
    +@@ src-tauri/src/webview_recovery.rs: async fn settle_late_pong(
      /// neither state is there a live webview to render a banner — and the
      /// supervisor is dev-only and must never carry user-facing behaviour (module
      /// docs). So it goes through [`surface_incident_to_user`], like the exhaustion
    @@ src-tauri/src/webview_recovery.rs: mod tests {
     +        }
          }
      
    -     #[test]
    +     #[tokio::test]
     
      ## src-tauri/src/wedge_diagnostics.rs ##
     @@ src-tauri/src/wedge_diagnostics.rs: pub struct WedgeDiagnosticRecord {
    @@ src/components/terminal/TerminalInstance.tsx: const TerminalInstanceInner = forw
                  `\r\n\x1b[90m[Process exited with code ${payload.exitCode ?? "unknown"}]\x1b[0m\r\n`,
                );
     @@ src/components/terminal/TerminalInstance.tsx: const TerminalInstanceInner = forwardRef<TerminalInstanceHandle, TerminalInstanc
    -           // finished sessions stay mounted. See DEAD_TERMINAL_SCROLLBACK.
                backend.setScrollback(DEAD_TERMINAL_SCROLLBACK);
    +           scrollbackCapRef.current = DEAD_TERMINAL_SCROLLBACK;
                onExitRef.current?.(payload.exitCode ?? null);
     -        });
     -        if (disposed) return;
 7:  d5cae2858 !  7:  b87c70657 fix(session): keep the run records cheap and count the ends coord ignores
    @@ Commit message
         Session-Id: df556722-ed8c-4a60-88c8-e2a4089c6402
         Session-Name: sessions-more-performant
         Rebased-By: df556722-ed8c-4a60-88c8-e2a4089c6402
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## src-tauri/src/mcp_api.rs ##
     @@ src-tauri/src/mcp_api.rs: async fn health(
    @@ src-tauri/src/mcp_api.rs: async fn health(
                      // 401s with NO credential presented (nothing to wait for).
     
      ## src-tauri/src/session/coord_sync.rs ##
    -@@ src-tauri/src/session/coord_sync.rs: pub(crate) static TRANSPORT_RUNG_DROPPED_405: AtomicU64 = AtomicU64::new(0);
    +@@ src-tauri/src/session/coord_sync.rs: pub(crate) static LIFECYCLE_EVENTS_DROPPED: AtomicU64 = AtomicU64::new(0);
      /// under-count is visible without a log grep.
      pub(crate) static SESSION_RUN_DROPPED_NO_ROUTE: AtomicU64 = AtomicU64::new(0);
      
 8:  4959c1c82 !  8:  798b02ae7 fix(session): box the snapshot variant of the past-session source
    @@ Commit message
         Change-Id: Icb74f155143198f2a88e995b199e6a254dd60298
         Session-Id: b37a74df-5829-4f46-be14-420d987b7516
         Session-Name: pr-runner#3850
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## src-tauri/src/session/past_sessions.rs ##
     @@ src-tauri/src/session/past_sessions.rs: fn past_from_snapshot(s: &SnapshotSession, finder: &TranscriptFinder) -> PastSes
 9:  e44dbfaae !  9:  cd84bd61d fix(terminal): publish page values through a store, not provider state
    @@ Commit message
         Change-Id: Icb74f155143198f2a88e995b199e6a254dd60298
         Session-Id: a0b2499e-7c77-4582-9dba-9ce15490f882
         Session-Name: Runner build and restart
    +    Rebased-By: 1955cb17-ad6a-43ba-8155-07cf1ace88bd
     
      ## src/App.tsx ##
     @@ src/App.tsx: function AppContent() {
```

