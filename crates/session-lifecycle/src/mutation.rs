//! Named mutations: the conformance fixtures' mutation partners (plan
//! `2026-10-28-one-session-lifecycle-authority` Phase 38; architecture §3.6:
//! "the same fixture with the named conjunct removed from `decide()` must FAIL",
//! `testing` `a-test-must-be-able-to-fail`).
//!
//! Each conjunct a §3.6 row (or an E-CR1 / E-LM1 / E-CU1 cell) names is guarded
//! at its own site by [`mutated`]. Outside `cfg(test)` that function is a
//! constant `false` the compiler folds away, so a shipped build has no switch,
//! no state and no behaviour change. Under `cfg(test)` it reads a THREAD-LOCAL
//! set, so a partner run on one test thread never leaks into another test.
//!
//! The variant names follow the §3.6 "mutation that must fail it" column, the
//! E-CR1 / E-LM1 mutation tables, or (for an E-CU1 cell) the rule the cell
//! measures.

/// A conjunct a mutation partner removes (or replaces with the wrong rule).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Mutation {
    // --- guard / phase conjuncts (§3.3) ------------------------------------
    /// G2's R term is not read (R reads False wherever it gates).
    DropG2,
    /// G3 does not count a live non-stray shell as work.
    DropG3,
    /// G4: S is not read (no entry holds).
    DropG4,
    /// G5: P is not read.
    DropG5,
    /// G6: I is not read.
    DropG6,
    /// G7: custody is not read.
    DropG7,
    /// T12/T46: a proven stray wait counts as no child.
    CountStrayAsNoChild,
    /// T10: a finished session's Stopped outranks Scheduled.
    StoppedOutranksScheduled,
    /// T9: an unbalanced queued notice is read as empty.
    TreatQueuedNoticeEmpty,
    /// T26: a pending coord message does not hold.
    IgnorePendingMessages,
    // --- fold ---------------------------------------------------------------
    /// T33/T34: a new instance keeps the previous instance's arming.
    KeepArmingAcrossInstances,
    /// T27: a turn opening does not invalidate the R and coord-row reads.
    TurnKeepsStaleReads,
    /// E-LM1 hook arm: `quota_auto_resume_fired` keeps the park.
    FiredKeepsPark,
    /// E-LM1 hook arm: `fired` ends the park but opens no turn (A keeps the
    /// StopFailure's idle clock).
    FiredOpensNoTurn,
    /// T20: an `author_acts` conflict read as watched, not owed.
    ConflictWatchedNotOwed,
    /// T36/T45: an UNKNOWN owned-item axis read as known.
    ReadOwnedUnknownAsKnown,
    /// T48 cell 4: the typed-exit arm of D3's provenance dropped.
    DropTypedExitProvenance,
    /// T48 8b: a resume resurrects a recurring cron only under 7 days.
    CronResurrectSevenDays,
    /// E-CU1 C7/C8: a shared primary's unattributable dirt charged to the
    /// session as owed work.
    ChargeSharedPrimaryDirtToSession,
    // --- registry evaluator -------------------------------------------------
    /// T17: the idle clock is the registry's `statusUpdatedAt`.
    IdleClockFromStatusUpdatedAt,
    /// T16: only main-transcript (Stop payload) shells count.
    ReadOnlyMainTranscriptShells,
    /// T18: composer text reads Clear without the countdown evidence.
    TextClearWithoutCountdown,
    // --- parked rules (D8-D11) ----------------------------------------------
    /// T7: `T_mig = ∞` (never migrate).
    TMigInfinite,
    /// T7: `T_mig = 0` (migrate even inside Claude Code's own countdown).
    TMigZero,
    /// T6: one operator task per session instead of per account.
    AllowPerSessionTasks,
    // --- items ----------------------------------------------------------------
    /// T19: a `Pending{merge}` item is owed.
    TreatPendingMergeAsOwed,
    /// T21: an `Impeded` item is read as watched (terminal).
    TreatImpededAsWatched,
    /// T25/T41: capacity ends a first-verdict hold.
    CapacityEndsFirstVerdictHold,
    /// T25: a time cap (the item's `until`) ends a first-verdict hold.
    TimeCapEndsHold,
    // --- continue plumbing ----------------------------------------------------
    /// T22: an attended chat is continued at once.
    DeliverImmediately,
    /// T38: the Stop-hook block count resets on a tool call.
    ResetBlockCountOnToolCall,
    /// T35: D21 writes `stalled` over a `Finished` declaration.
    StalledOverFinished,
    // --- exits: D3 / D4 (T39, T48, T49) ---------------------------------------
    /// T39: every typed exit is the operator's.
    ReadEveryTypedExitAsOperator,
    /// T48: a device-socket (or unstamped relay) end is the operator's.
    RelayEndIsOperator,
    /// T48 cell 3: a stamp on a frame that carries a relay `remote` block counts.
    HonourStampWithRemoteBlock,
    /// T49 cell 1: the `CloseDoor` carrier is dropped.
    DropCloseDoor,
    /// T49 cells 2-3: every runner-initiated close reads alike (as the operator's).
    RunnerClosesAlikeAsOperator,
    /// T49 cell 2: the plain `terminal_close` (a webview door) is the operator's.
    PlainTerminalCloseIsOperator,
    /// T49 cell 4: `closed_by_creator`'s creator check is dropped.
    DropCreatorCheck,
    /// T49 cell 3: the creator is matched by device, not session.
    MatchCreatorByDevice,
    /// T49 cell 3: an unresolvable peer matches the creator.
    UnresolvablePeerMatches,
    /// T49 cell 8: `closed_by_creator`'s input-writer condition is dropped.
    DropWriterCondition,
    /// T49 cell 8c: the creator's deferred initial command and the emulator's
    /// replies count as foreign writes.
    CountInitialCommandAsForeign,
    /// T49 cell 6: the operator's per-row hold is ignored.
    IgnoreOperatorHold,
    // --- the hold after a relayed exit (T48 cells 8a-8f) ----------------------
    /// 8a: a held session is continued.
    HeldSessionContinued,
    /// 8b/8c: a held session is resumed despite a schedule a resume restores.
    ResumeDespiteSchedule,
    /// 8d: the schedules are judged at the exit, not at the resume decision.
    CompareScheduleAtExit,
    /// 8e: the hold-start notice is sent only when something is owed.
    HoldNoticeOnlyWhenOwed,
    /// L2 (Phase 39's property suite): the `hold` cap rides only the relayed
    /// hold's own D4 verdict, not every later verdict of the held session.
    HoldCapOnlyOnD4,
    /// 8a: the hold-start notice spends the 24-h "newly owes" budget.
    HoldStartSpendsOwedBudget,
    // --- transcript: W and R (T28-T32, T42, T44) ------------------------------
    /// T42: the lifecycle's own `/exit` record counts as a turn.
    CountExitRecordAsTurn,
    /// T15/T31/T32: `isMeta` records (peer, own-child, scheduled) are excluded
    /// from R.
    ExcludeIsMetaFromR,
    /// T28-T30: W is read from coord's row alone.
    ReadWFromCoordRowAlone,
    /// T44: every relayed finish is a declaration.
    ReadEveryRelayedFinishAsDeclaration,
    // --- transcript: S (T3, T35, E-CR1) ---------------------------------------
    /// T3 / E-CR1 `no_keepalive`: never arm a keepalive.
    DropKeepaliveRule,
    /// T35 / E-CR1 `no_budget`: a keepalive tick that declines re-arms.
    NoKeepaliveBudget,
    /// E-CR1 `no_flag_gate`: arm regardless of the keepalive flag.
    NoKeepaliveFlagGate,
    /// E-CR1 `typed_tick_arms`: a typed `/loop` tick that declines arms one.
    TypedTickArms,
    /// E-CR1 `no_delete`: ignore `CronDelete`.
    NoCronDelete,
    /// T35 / E-CR1 `no_stop`: ignore `ScheduleWakeup{stop:true}`.
    NoWakeupStop,
    /// E-CR1 `no_consume`: a fire does not consume its one-shot.
    NoFireConsume,
    /// E-CR1 `no_round`: the keepalive time is not rounded up to the minute.
    NoKeepaliveRound,
    /// E-CR1 CR-6: a cron turn resets the keepalive.
    CronFireClearsKeepalive,
    /// E-CR1 CR-1 (c): an API-error tick does not arm the keepalive.
    NoApiErrorKeepaliveArm,
    /// E-CR1 CR-1: an unreadable keepalive flag reads as off.
    UnknownFlagReadsFalse,
    // --- transcript: P (E-LM1) ------------------------------------------------
    /// E-LM1 `no-limit-rule`.
    NoLimitRule,
    /// E-LM1 `no-auth-rule`.
    NoAuthRule,
    /// E-LM1 `no-instance-rule`.
    NoInstanceRule,
    /// E-LM1 `no-reset-rule`.
    NoResetRule,
    /// E-LM1 `prompt-ends-park`.
    PromptEndsPark,
    /// E-LM1 `no-notice-only-rule`.
    NoNoticeOnlyRule,
    /// E-LM1 §5.2: P keyed on one transcript file, not the session id.
    KeyPOnTranscriptFile,
    // --- custody (T11, T14, E-CU1) --------------------------------------------
    /// T11 / E-CU1 C9, C12: patch-equivalence replaced by `rev-list --not
    /// --remotes`.
    ReplacePatchEquivWithRevList,
    /// E-CU1 C10, C11: a gone upstream reads UNKNOWN instead of judging the
    /// patches.
    GoneUpstreamIsUnknown,
    /// T14 / E-CU1 C15: `Absent` reads `Clean`.
    ReadAbsentAsClean,
    /// E-CU1 C1, C14: the primary-cwd hold is dropped.
    DropPrimaryCwdHold,
    /// E-CU1 C2: an empty touched set (discovery ran) reads UNKNOWN.
    EmptyTouchedSetUnknown,
    /// E-CU1 C5: the WIP slot is a SOURCE for a touched primary (missing → UNKNOWN).
    SlotCrossCheckAsSource,
    /// E-CU1 C6-C8: a touched primary is not judged.
    TouchedPrimaryNotJudged,
    /// E-CU1 C4: untracked files are ignored.
    IgnoreUntracked,
    /// E-CU1 C13: an unreadable transcript reads as an empty touched set.
    UnreadableTranscriptIsEmptySet,
    // --- child classification (T12, T13) --------------------------------------
    /// T12/T13: the session's own MCP shim counts as work.
    CountShimAsWork,
    /// T13: a bash child counts as infrastructure.
    CountBashAsInfra,
    /// T46 cell 3: a self-matching loop whose target still runs reads as a
    /// stray.
    ReadLiveTargetLoopAsStray,
    // --- restore_class (T47) --------------------------------------------------
    /// Every row restored automatically under `operator_approved`.
    RestoreAllUnderApproved,
    /// The unattended effort-held row is held for a click.
    HoldEffortRowForClick,
    /// A missing or untaken re-check reads as cleared.
    MissingRecheckCleared,
    /// The boot promotion is skipped (an arrival after the stamp is ignored).
    SkipBootPromotion,
    /// r2 or r3 applied under `agent_run`.
    R2R3UnderAgentRun,
    /// The manifest's authority label is trusted.
    TrustManifestLabel,
    /// A stale prepare record is honoured.
    HonourStalePrepare,
}

#[cfg(test)]
thread_local! {
    static ACTIVE: std::cell::RefCell<Vec<Mutation>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether the named conjunct is removed for this test thread. A constant
/// `false` outside `cfg(test)`.
#[cfg(not(test))]
#[inline(always)]
pub(crate) const fn mutated(_m: Mutation) -> bool {
    false
}

/// Whether the named conjunct is removed for this test thread.
#[cfg(test)]
pub(crate) fn mutated(m: Mutation) -> bool {
    ACTIVE.with(|a| a.borrow().contains(&m))
}

/// Run `f` with `ms` active on this thread; the set is restored even if `f`
/// panics.
#[cfg(test)]
pub(crate) fn with<R>(ms: &[Mutation], f: impl FnOnce() -> R) -> R {
    struct Restore(Vec<Mutation>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = std::mem::take(&mut self.0);
            ACTIVE.with(|a| *a.borrow_mut() = prev);
        }
    }
    let prev = ACTIVE.with(|a| std::mem::replace(&mut *a.borrow_mut(), ms.to_vec()));
    let _restore = Restore(prev);
    f()
}

#[cfg(test)]
impl std::str::FromStr for Mutation {
    type Err = String;
    fn from_str(s: &str) -> Result<Mutation, String> {
        ALL.iter()
            .copied()
            .find(|m| format!("{m:?}") == s)
            .ok_or_else(|| format!("no mutation named {s}"))
    }
}

/// Every variant, for name lookup and the coverage meta-test.
#[cfg(test)]
pub(crate) const ALL: &[Mutation] = &[
    Mutation::DropG2,
    Mutation::DropG3,
    Mutation::DropG4,
    Mutation::DropG5,
    Mutation::DropG6,
    Mutation::DropG7,
    Mutation::CountStrayAsNoChild,
    Mutation::StoppedOutranksScheduled,
    Mutation::TreatQueuedNoticeEmpty,
    Mutation::IgnorePendingMessages,
    Mutation::KeepArmingAcrossInstances,
    Mutation::TurnKeepsStaleReads,
    Mutation::FiredKeepsPark,
    Mutation::FiredOpensNoTurn,
    Mutation::ConflictWatchedNotOwed,
    Mutation::ReadOwnedUnknownAsKnown,
    Mutation::DropTypedExitProvenance,
    Mutation::CronResurrectSevenDays,
    Mutation::ChargeSharedPrimaryDirtToSession,
    Mutation::IdleClockFromStatusUpdatedAt,
    Mutation::ReadOnlyMainTranscriptShells,
    Mutation::TextClearWithoutCountdown,
    Mutation::TMigInfinite,
    Mutation::TMigZero,
    Mutation::AllowPerSessionTasks,
    Mutation::TreatPendingMergeAsOwed,
    Mutation::TreatImpededAsWatched,
    Mutation::CapacityEndsFirstVerdictHold,
    Mutation::TimeCapEndsHold,
    Mutation::DeliverImmediately,
    Mutation::ResetBlockCountOnToolCall,
    Mutation::StalledOverFinished,
    Mutation::ReadEveryTypedExitAsOperator,
    Mutation::RelayEndIsOperator,
    Mutation::HonourStampWithRemoteBlock,
    Mutation::DropCloseDoor,
    Mutation::RunnerClosesAlikeAsOperator,
    Mutation::PlainTerminalCloseIsOperator,
    Mutation::DropCreatorCheck,
    Mutation::MatchCreatorByDevice,
    Mutation::UnresolvablePeerMatches,
    Mutation::DropWriterCondition,
    Mutation::CountInitialCommandAsForeign,
    Mutation::IgnoreOperatorHold,
    Mutation::HeldSessionContinued,
    Mutation::ResumeDespiteSchedule,
    Mutation::CompareScheduleAtExit,
    Mutation::HoldNoticeOnlyWhenOwed,
    Mutation::HoldCapOnlyOnD4,
    Mutation::HoldStartSpendsOwedBudget,
    Mutation::CountExitRecordAsTurn,
    Mutation::ExcludeIsMetaFromR,
    Mutation::ReadWFromCoordRowAlone,
    Mutation::ReadEveryRelayedFinishAsDeclaration,
    Mutation::DropKeepaliveRule,
    Mutation::NoKeepaliveBudget,
    Mutation::NoKeepaliveFlagGate,
    Mutation::TypedTickArms,
    Mutation::NoCronDelete,
    Mutation::NoWakeupStop,
    Mutation::NoFireConsume,
    Mutation::NoKeepaliveRound,
    Mutation::CronFireClearsKeepalive,
    Mutation::NoApiErrorKeepaliveArm,
    Mutation::UnknownFlagReadsFalse,
    Mutation::NoLimitRule,
    Mutation::NoAuthRule,
    Mutation::NoInstanceRule,
    Mutation::NoResetRule,
    Mutation::PromptEndsPark,
    Mutation::NoNoticeOnlyRule,
    Mutation::KeyPOnTranscriptFile,
    Mutation::ReplacePatchEquivWithRevList,
    Mutation::GoneUpstreamIsUnknown,
    Mutation::ReadAbsentAsClean,
    Mutation::DropPrimaryCwdHold,
    Mutation::EmptyTouchedSetUnknown,
    Mutation::SlotCrossCheckAsSource,
    Mutation::TouchedPrimaryNotJudged,
    Mutation::IgnoreUntracked,
    Mutation::UnreadableTranscriptIsEmptySet,
    Mutation::CountShimAsWork,
    Mutation::CountBashAsInfra,
    Mutation::ReadLiveTargetLoopAsStray,
    Mutation::RestoreAllUnderApproved,
    Mutation::HoldEffortRowForClick,
    Mutation::MissingRecheckCleared,
    Mutation::SkipBootPromotion,
    Mutation::R2R3UnderAgentRun,
    Mutation::TrustManifestLabel,
    Mutation::HonourStalePrepare,
];
