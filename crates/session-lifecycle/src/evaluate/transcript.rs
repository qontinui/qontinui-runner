//! Transcript facts: W (declared work, with provenance), S (the schedule rules),
//! P (parked) and R (revived), from the session's transcript records
//! (architecture §2.1, §2.4).
//!
//! The records are the kernel's content-free distillation of a Claude Code
//! transcript (no prompt or reply text): a time, a scope, and a typed kind. The
//! runner's reader produces them; this module never sees a transcript line.

use crate::mutation::{mutated, Mutation};
use crate::state::{
    AccountId, ApiErrorKind, AuthError, AutoContinue, CronKind, Declared, Dur, FinishKind,
    Instance, Parked, SelfCont, SelfConts, Timestamp, Tri, Unk, KEEPALIVE, OVERDUE,
};

/// A session cron's maximum age when its `CronCreate` result carries no
/// `maxAgeMs`: 30 days, the value every create on Claude Code 2.1.332 returned
/// (E-CR1 CR-5). Read from the result when present, never hard-coded below it:
/// a shorter default would read a live cron expired and could close a session
/// that will wake.
pub const CRON_MAX_AGE_DEFAULT: Dur = Dur::days(30);

/// Whose transcript a record is from. Only MAIN records declare a finish or
/// open a turn; schedules armed in a subagent transcript still count (S).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Main,
    Subagent,
}

/// A turn-opening record's origin (`turnOrigin` / `promptSource` /
/// `origin.kind`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnOrigin {
    Human,
    /// A peer message, including an own-child `selfSent`.
    Peer,
    /// A cron or wakeup fire.
    Scheduled,
    TaskNotification,
    AutoContinuation,
    Other(String),
}

/// The tools whose use declares a finish (§2.1 W).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclareTool {
    FinishSession,
    Unattended,
    /// The finish-door call.
    FinishDoor,
    /// `coord_report_status` naming THIS session with status `finished`.
    CoordReportStatus,
    /// The session's own `work_completed` / `work_abandoned` report on its own gate.
    GateOutcome,
    /// `/next-move`'s E arm: NOT a declaration (T30). Present so a reader that
    /// sees it can say so; it never declares.
    NextMoveFinishE,
}

/// A tool use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolUse {
    Declare {
        tool: DeclareTool,
        kind: FinishKind,
        items: Vec<String>,
    },
    ScheduleWakeup {
        at: Timestamp,
        /// `stop: true` clears every loop entry.
        stop: bool,
    },
    CronCreate {
        id: String,
        next: Timestamp,
        interval: Option<Dur>,
        recurring: bool,
        durable: bool,
        /// The result's `maxAgeMs` (E-CR1 CR-5); `None` reads
        /// [`CRON_MAX_AGE_DEFAULT`].
        max_age: Option<Dur>,
    },
    CronDelete {
        id: String,
    },
}

/// One kind of record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordKind {
    /// A user record that opens (or may open) a turn.
    TurnOpen {
        origin: TurnOrigin,
        /// `isCompactSummary`: excluded from R (7 false revivals otherwise).
        compact_summary: bool,
        /// A local-command record that starts no model turn (the lifecycle's own
        /// `/exit` command record and its output, T42).
        no_turn: bool,
    },
    ToolUse(ToolUse),
    /// An assistant record that ran (not an API error): the only thing that ends
    /// a park (E-LM1 §5.1 — a delivered prompt, a `--resume` task-notification
    /// included, does not).
    Reply,
    /// `turn_end`: the end of a turn. `loop_turn`: a `/loop` tick — the typed
    /// `/loop` command, or a tick a loop cron fired (`wakeupSource:
    /// "loop_wakeup"`); a plain cron's fire (`wakeupSource: "schedule_wakeup"`)
    /// is NOT one (E-CR1 CR-4). Whether the tick was FIRED is read from the
    /// turn's opening record (CR-1). `keepalive_fired`: the turn was itself a
    /// keepalive's fire (also inferred from the fire it follows).
    TurnEnd {
        loop_turn: bool,
        keepalive_fired: bool,
    },
    /// `scheduled_task_fire`.
    WakeupFired,
    CronFired {
        id: String,
    },
    /// An unbalanced `queue-operation` enqueue (`dequeue: true` balances it).
    Queue {
        id: String,
        dequeue: bool,
    },
    /// The "continuing automatically at <t>" notice.
    AutoContinueNotice {
        resets_at: Timestamp,
    },
    /// CC's "resurrected N session cron task(s)" record after a resume.
    CronsResurrected,
    /// CC's re-armed-wakeup record after a resume.
    WakeupRearmed {
        scheduled_for: Timestamp,
    },
    /// A final `isApiErrorMessage` record.
    ApiError(ApiClass),
    /// `quotaLimits.resetsAt` / `rateLimitType`.
    QuotaLimit {
        resets_at: Timestamp,
        limit_type: String,
        account: AccountId,
    },
}

/// How a final API error classifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiClass {
    Auth(AuthError),
    Retryable(ApiErrorKind),
}

/// One distilled record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptRecord {
    pub at: Timestamp,
    pub scope: Scope,
    pub kind: RecordKind,
}

/// A turn-opening record of the MAIN transcript, as R counts it.
fn is_turn_open(r: &TranscriptRecord) -> bool {
    if r.scope != Scope::Main {
        return false;
    }
    match &r.kind {
        RecordKind::TurnOpen {
            origin,
            compact_summary: false,
            no_turn,
        } => {
            // The lifecycle's own `/exit` record starts no model turn (T42).
            if *no_turn && !mutated(Mutation::CountExitRecordAsTurn) {
                return false;
            }
            // `isMeta` is NOT the exclusion (§2.1 R): peer, own-child and
            // cron-fired turns are `isMeta: true` and all count (T31, T32).
            !(mutated(Mutation::ExcludeIsMetaFromR)
                && matches!(origin, TurnOrigin::Peer | TurnOrigin::Scheduled))
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// W
// ---------------------------------------------------------------------------

/// A declaring tool use found in the MAIN transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaringUse {
    pub at: Timestamp,
    pub tool: DeclareTool,
    pub kind: FinishKind,
    pub items: Vec<String>,
}

/// What coord's row says about the work axis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoordWork {
    Finished { since: Timestamp },
    Working,
    Stalled,
    Undeclared,
}

/// The relay's local finish for a gate outcome (runner#2425): reason
/// `relayed_gate_outcome:<outcome>`, matched with the gate's own outcome row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayedFinish {
    pub outcome_row_present: bool,
}

/// What `declared_work` is matched against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishEvidence {
    pub coord: CoordWork,
    /// The runner's LOCAL finish record (`finishedAt`, written synchronously by
    /// the finish door): `None` when unreadable.
    pub local_finish_at: Option<Timestamp>,
    pub relay: Option<RelayedFinish>,
}

/// The window a declaration may precede the local finish record by (§2.1 W).
pub const DECLARATION_WINDOW: Dur = Dur::mins(10);

/// The declaring tool uses of the MAIN transcript, in time order.
pub fn declaring_uses(records: &[TranscriptRecord]) -> Vec<DeclaringUse> {
    let mut v: Vec<DeclaringUse> = records
        .iter()
        .filter(|r| r.scope == Scope::Main)
        .filter_map(|r| match &r.kind {
            RecordKind::ToolUse(ToolUse::Declare { tool, kind, items })
                if *tool != DeclareTool::NextMoveFinishE =>
            {
                Some(DeclaringUse {
                    at: r.at,
                    tool: *tool,
                    kind: *kind,
                    items: items.clone(),
                })
            }
            _ => None,
        })
        .collect();
    v.sort_by_key(|d| d.at);
    v
}

/// W with provenance. Coord's `finished` reads as `Finished` only when the
/// session's MAIN transcript holds the declaring tool use, timed before and
/// within 10 min of the runner's local finish record (coord's `since` is the
/// match only where the local record is unreadable or the declaration was
/// coord-only; a relayed gate outcome is matched by the relay's reason and the
/// gate's outcome row with no time bound). Otherwise `Unknown(declaration_
/// unverified)`: a subagent's or a peer's mis-resolved finish, or `/next-move`'s
/// E-arm finish (T28-T30, T44). Absence of a declaration is a fact, not an
/// unknown.
pub fn declared_work(records: &[TranscriptRecord], ev: &FinishEvidence) -> Declared {
    let since = match &ev.coord {
        CoordWork::Working => return Declared::Working,
        CoordWork::Stalled => return Declared::Stalled,
        CoordWork::Undeclared => return Declared::Undeclared,
        CoordWork::Finished { since } => *since,
    };
    // The T28-T30 and T44 partners: read W from coord's row alone, or every
    // relayed finish as a declaration.
    if mutated(Mutation::ReadWFromCoordRowAlone)
        || (mutated(Mutation::ReadEveryRelayedFinishAsDeclaration) && ev.relay.is_some())
    {
        return Declared::Finished {
            at: since,
            kind: FinishKind::Done,
            items: vec![],
        };
    }
    let unverified = || {
        Declared::Unknown(Unk::new(
            "declaration",
            "declaration_unverified: no declaring tool use in the main transcript matches the finish",
        ))
    };
    let within = |d: &DeclaringUse, anchor: Timestamp| -> bool {
        d.at <= anchor && anchor.since(d.at) <= DECLARATION_WINDOW
    };
    for d in declaring_uses(records).into_iter().rev() {
        let matched = match d.tool {
            DeclareTool::GateOutcome => ev.relay.as_ref().is_some_and(|r| r.outcome_row_present),
            DeclareTool::CoordReportStatus => within(&d, since),
            DeclareTool::FinishSession | DeclareTool::Unattended | DeclareTool::FinishDoor => {
                match ev.local_finish_at {
                    Some(local) => within(&d, local),
                    None => within(&d, since),
                }
            }
            DeclareTool::NextMoveFinishE => false,
        };
        if matched {
            return Declared::Finished {
                at: d.at.min(since),
                kind: d.kind,
                items: d.items,
            };
        }
    }
    unverified()
}

// ---------------------------------------------------------------------------
// R
// ---------------------------------------------------------------------------

/// R (revived): a turn-opening record in the MAIN transcript newer than the
/// finish stamp — the EARLIER of the verified declaring use's time and coord's
/// `since`. Peer, own-child (`isMeta: true`), scheduled, task-notification and
/// auto-continuation turns all count; `isMeta` is NOT the exclusion — only a
/// compaction summary and a local-command record that starts no model turn are
/// excluded. `readable: false` (no transcript read) is UNKNOWN.
pub fn revived(records: &[TranscriptRecord], readable: bool, stamp: Option<Timestamp>) -> Tri {
    if !readable {
        return Tri::unknown("transcript", "main transcript unreadable");
    }
    let Some(stamp) = stamp else {
        return Tri::unknown("revived", "no finish stamp to measure from");
    };
    Tri::from_bool(records.iter().any(|r| is_turn_open(r) && r.at > stamp))
}

/// The finish stamp §2.1 R is measured from.
pub fn finish_stamp(w: &Declared, coord_since: Option<Timestamp>) -> Option<Timestamp> {
    match (w, coord_since) {
        (Declared::Finished { at, .. }, Some(s)) => Some((*at).min(s)),
        (Declared::Finished { at, .. }, None) => Some(*at),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// S
// ---------------------------------------------------------------------------

/// Undelivered coord messages (C2's count) and the Deliverer's in-flight set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Arrivals {
    pub pending: Vec<PendingMessage>,
    pub in_flight: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMessage {
    pub id: String,
    pub blocking: bool,
    pub delivered: bool,
    pub acked: bool,
}

/// Where the live instance began, so entries armed by an earlier instance are
/// lost unless the new instance's transcript shows a re-arm or a fire (§2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstanceBounds {
    pub instance: Instance,
    pub started_at: Timestamp,
}

/// S from the transcript rules: `ScheduleWakeup` / `CronCreate` / `CronDelete`
/// tool uses (main AND subagent transcripts), fires, the cron's max_age expiry, the
/// keepalive rule, the auto-continue notice, unbalanced queue enqueues newer
/// than the process start, CC's resurrect / re-arm records, and C2's arrivals.
/// `readable: false` is `Unknown` (gating: no close).
///
/// **The keepalive rule (E-CR1 CR-1, CR-2, CR-6).** A keepalive is inferred
/// only for a `/loop` tick a loop cron FIRED (its opening record's origin is
/// `Scheduled`; a typed `/loop` tick arms nothing) that ended with no
/// `ScheduleWakeup`, was not itself a keepalive's fire (the budget is 1), and
/// only when `keepalive_flag` is `True` (`CLAUDE_CODE_LOOP_KEEPALIVE` set, else
/// the account flag `tengu_kairos_loop_keepalive`; ABSENT is `False`) or the tick
/// ended on an API error. Its time is turn end + 1,200 s ROUNDED UP to the whole
/// minute (it is a one-shot `M H * * *` cron). A cron turn does not reset it.
/// With the flag `Unknown` such a tick makes S `Unknown` until its would-be fire
/// is `OVERDUE` past (no default either way).
pub fn selfconts_from(
    records: &[TranscriptRecord],
    readable: bool,
    live: InstanceBounds,
    arrivals: &Arrivals,
    stop_crons: Option<&[SelfCont]>,
    keepalive_flag: &Tri,
    now: Timestamp,
) -> SelfConts {
    if !readable {
        return SelfConts::Unknown(Unk::new("transcript", "unreadable"));
    }
    let mut recs: Vec<&TranscriptRecord> = records.iter().collect();
    recs.sort_by_key(|r| r.at);

    // (wakeup target, armed_at)
    let mut wakeup: Option<(Timestamp, Timestamp)> = None;
    let mut keepalive: Option<(Timestamp, Timestamp)> = None;
    struct Cron {
        id: String,
        next: Timestamp,
        interval: Option<Dur>,
        recurring: bool,
        durable: bool,
        created: Timestamp,
        max_age: Dur,
    }
    let mut crons: Vec<Cron> = Vec::new();
    let mut auto: Option<(Timestamp, Timestamp)> = None;
    let mut queued: Vec<(String, Timestamp)> = Vec::new();
    let mut scheduled_in_turn = false;
    // The open turn was started by a scheduled fire (CR-1), ended on an API
    // error (CR-1 (c)), or is a keepalive's own fire (the budget).
    let mut turn_fired = false;
    let mut turn_api_error = false;
    let mut keepalive_tick = false;
    // A keepalive candidate whose arming the unreadable flag leaves UNKNOWN.
    let mut keepalive_unknown: Option<(Timestamp, Unk)> = None;
    let mut lost: Vec<Timestamp> = Vec::new();

    for r in recs {
        match &r.kind {
            RecordKind::TurnOpen {
                origin,
                compact_summary: false,
                no_turn: false,
            } => {
                if r.scope == Scope::Main {
                    scheduled_in_turn = false;
                    turn_fired = *origin == TurnOrigin::Scheduled;
                    turn_api_error = false;
                }
            }
            RecordKind::TurnOpen { .. } | RecordKind::Reply => {}
            RecordKind::ToolUse(ToolUse::ScheduleWakeup { at, stop }) => {
                if *stop {
                    if !mutated(Mutation::NoWakeupStop) {
                        wakeup = None;
                        keepalive = None;
                    }
                } else {
                    wakeup = Some((*at, r.at));
                    scheduled_in_turn = true;
                }
            }
            RecordKind::ToolUse(ToolUse::CronCreate {
                id,
                next,
                interval,
                recurring,
                durable,
                max_age,
            }) => {
                crons.retain(|c| &c.id != id);
                crons.push(Cron {
                    id: id.clone(),
                    next: *next,
                    interval: *interval,
                    recurring: *recurring,
                    durable: *durable,
                    created: r.at,
                    max_age: max_age.unwrap_or(CRON_MAX_AGE_DEFAULT),
                });
            }
            RecordKind::ToolUse(ToolUse::CronDelete { id }) => {
                if !mutated(Mutation::NoCronDelete) {
                    crons.retain(|c| &c.id != id);
                }
            }
            RecordKind::ToolUse(ToolUse::Declare { .. }) => {}
            RecordKind::TurnEnd {
                loop_turn,
                keepalive_fired,
            } => {
                // The keepalive rule, as E-CR1 measured it (see the doc above).
                let fired = turn_fired || mutated(Mutation::TypedTickArms);
                let budget_spent =
                    (*keepalive_fired || keepalive_tick) && !mutated(Mutation::NoKeepaliveBudget);
                let candidate = *loop_turn
                    && fired
                    && !scheduled_in_turn
                    && !budget_spent
                    && !mutated(Mutation::DropKeepaliveRule);
                if candidate {
                    let at = keepalive_time(r.at);
                    let api_error_arm =
                        turn_api_error && !mutated(Mutation::NoApiErrorKeepaliveArm);
                    let gate = if api_error_arm || mutated(Mutation::NoKeepaliveFlagGate) {
                        Tri::True
                    } else {
                        keepalive_flag.clone()
                    };
                    let gate = match gate {
                        Tri::Unknown(_) if mutated(Mutation::UnknownFlagReadsFalse) => Tri::False,
                        g => g,
                    };
                    match gate {
                        Tri::True => keepalive = Some((at, r.at)),
                        Tri::False => {}
                        Tri::Unknown(u) => keepalive_unknown = Some((at, u)),
                    }
                }
                if r.scope == Scope::Main {
                    keepalive_tick = false;
                }
            }
            RecordKind::WakeupFired => {
                keepalive_tick = wakeup.is_none() && keepalive.is_some();
                if !mutated(Mutation::NoFireConsume) {
                    wakeup = None;
                    keepalive = None;
                }
                keepalive_unknown = None;
            }
            RecordKind::CronFired { id } => {
                // A cron turn does not reset the keepalive (CR-6).
                if mutated(Mutation::CronFireClearsKeepalive) {
                    keepalive = None;
                }
                if let Some(c) = crons.iter_mut().find(|c| &c.id == id) {
                    if c.recurring {
                        if let Some(iv) = c.interval {
                            while c.next <= r.at {
                                c.next = c.next.plus(iv);
                            }
                        }
                    }
                }
                crons.retain(|c| &c.id != id || c.recurring);
            }
            RecordKind::Queue { id, dequeue } => {
                if *dequeue {
                    queued.retain(|(q, _)| q != id);
                } else {
                    queued.push((id.clone(), r.at));
                }
            }
            RecordKind::AutoContinueNotice { resets_at } => auto = Some((*resets_at, r.at)),
            RecordKind::CronsResurrected | RecordKind::WakeupRearmed { .. } => {}
            RecordKind::ApiError(_) => {
                if r.scope == Scope::Main {
                    turn_api_error = true;
                }
            }
            RecordKind::QuotaLimit { .. } => {}
        }
    }
    if let Some((at, u)) = keepalive_unknown {
        if now <= at.plus(OVERDUE) {
            return SelfConts::Unknown(Unk::new(
                "keepalive_flag",
                format!(
                    "a declining loop tick's keepalive arming is UNKNOWN: {}",
                    u.reason
                ),
            ));
        }
    }

    // Re-arm records after the live instance began.
    let rearmed_crons = records
        .iter()
        .any(|r| r.at >= live.started_at && matches!(r.kind, RecordKind::CronsResurrected));
    let rearmed_wakeup: Option<Timestamp> = records.iter().find_map(|r| match r.kind {
        RecordKind::WakeupRearmed { scheduled_for } if r.at >= live.started_at => {
            Some(scheduled_for)
        }
        _ => None,
    });

    let by = live.instance;
    let mut out: Vec<SelfCont> = Vec::new();

    if let Some((target, armed_at)) = wakeup {
        if armed_at >= live.started_at || rearmed_wakeup == Some(target) {
            out.push(SelfCont::Wakeup {
                at: target,
                armed_by: by,
            });
        } else {
            lost.push(target);
        }
    }
    if let Some((at, armed_at)) = keepalive {
        if armed_at >= live.started_at {
            out.push(SelfCont::KeepaliveInferred { at, armed_by: by });
        } else {
            lost.push(at);
        }
    }
    for c in &crons {
        let expired = c.recurring && !c.durable && now > c.created.plus(c.max_age);
        if expired {
            continue;
        }
        let one_shot_dead = !c.recurring && c.next <= now && !c.durable;
        if one_shot_dead && c.created < live.started_at {
            continue;
        }
        // A cron armed before this instance survives only if CC resurrected it
        // (recurring within its max_age, a one-shot with a future fire) or it is
        // durable.
        let survives = c.created >= live.started_at
            || c.durable
            || (rearmed_crons && (c.recurring || c.next > now));
        if !survives {
            continue;
        }
        let kind = if c.durable {
            CronKind::Durable
        } else if c.recurring {
            CronKind::Recurring {
                created: c.created,
                max_age: c.max_age,
            }
        } else {
            CronKind::OneShot { fire: c.next }
        };
        out.push(SelfCont::Cron {
            id: c.id.clone(),
            next: c.next,
            kind,
            armed_by: by,
        });
    }
    if let Some((resets_at, armed_at)) = auto {
        if armed_at >= live.started_at {
            out.push(SelfCont::AutoContinue {
                resets_at,
                armed_by: by,
            });
        }
        // else: the arming instance is gone; P reads `withdrawn` (§2.3).
    }
    // A Stop hook's `session_crons` (first-seen stamped) corroborate or add.
    if let Some(stop) = stop_crons {
        for e in stop {
            if !out.contains(e) {
                out.push(e.clone());
            }
        }
    }
    // An unbalanced enqueue newer than the process start.
    for (_, at) in queued {
        if at >= live.started_at {
            out.push(SelfCont::QueuedNotice { since: at });
        }
    }
    for at in lost {
        out.push(SelfCont::LostOnNewInstance { at });
    }
    for m in &arrivals.pending {
        out.push(SelfCont::PendingMessage {
            msg_id: m.id.clone(),
            blocking_unacked: m.blocking && m.delivered && !m.acked,
        });
    }
    for id in &arrivals.in_flight {
        out.push(SelfCont::InFlightDelivery { msg_id: id.clone() });
    }
    SelfConts::Known(out)
}

/// A keepalive's time: turn end + 1,200 s, rounded UP to the whole minute
/// (E-CR1 CR-2: decline 00:12:01.378 → fire 00:33:00.5).
fn keepalive_time(turn_end: Timestamp) -> Timestamp {
    let t = turn_end.plus(KEEPALIVE);
    if mutated(Mutation::NoKeepaliveRound) {
        return t;
    }
    const MIN: u64 = 60_000;
    Timestamp(t.0.div_ceil(MIN) * MIN)
}

// ---------------------------------------------------------------------------
// P
// ---------------------------------------------------------------------------

/// The records of every account copy of ONE session, merged by time: P (and
/// every transcript axis) is keyed on the session id across account copies,
/// never on one transcript file (E-LM1 §5.2: `9bb2e358`'s countdown armed in its
/// `.claude-gmail` copy and the session migrated to `.claude-lukas` seconds
/// later, where the interrupted turn continued — read alone, the gmail copy
/// still says `Limit{armed}`).
pub fn merge_copies(copies: &[Vec<TranscriptRecord>]) -> Vec<TranscriptRecord> {
    let take = if mutated(Mutation::KeyPOnTranscriptFile) {
        copies.len().min(1)
    } else {
        copies.len()
    };
    let mut out: Vec<TranscriptRecord> = copies[..take].iter().flatten().cloned().collect();
    out.sort_by_key(|r| r.at);
    out
}

/// How long past `resets_at` an unfired countdown reads `withdrawn` (§2.1 P).
pub const RESET_GRACE: Dur = Dur::mins(10);

/// P: the last turn ended on an API error and nothing has resumed it.
/// `armed` holds only while the instance that armed the countdown lives (it is
/// in memory: a restart, resume or migration drops it), and a reset passed by
/// more than 10 min with no fire reads `withdrawn`.
///
/// E-LM1's two rules (§5.1, §5.3): a park ends only on a REPLY that ran
/// ([`RecordKind::Reply`]), never on a delivered prompt (a `--resume`
/// task-notification included); and a countdown notice with no main-chain limit
/// error is a park of its own (`d10ca6fb`, finding `adae09b3`'s class), read as
/// `Limit{limit_type: "notice_only"}` with the notice's reset.
pub fn parked_from(
    records: &[TranscriptRecord],
    readable: bool,
    live: InstanceBounds,
    now: Timestamp,
) -> Parked {
    if !readable {
        return Parked::Unknown(Unk::new("transcript", "unreadable"));
    }
    let mut recs: Vec<&TranscriptRecord> = records.iter().collect();
    recs.sort_by_key(|r| r.at);
    let mut parked = Parked::None;
    let mut auto: Option<(Timestamp, Timestamp)> = None;
    let mut limit: Option<(Timestamp, String, AccountId)> = None;
    for r in recs {
        match &r.kind {
            // A reply that ran resumes: parking is over. A delivered prompt does
            // not (E-LM1 §5.1), except under the `prompt-ends-park` partner.
            RecordKind::Reply if r.scope == Scope::Main => {
                parked = Parked::None;
                limit = None;
                auto = None;
            }
            RecordKind::TurnOpen {
                compact_summary: false,
                no_turn: false,
                ..
            } if r.scope == Scope::Main && mutated(Mutation::PromptEndsPark) => {
                parked = Parked::None;
                limit = None;
                auto = None;
            }
            RecordKind::QuotaLimit { .. } if mutated(Mutation::NoLimitRule) => {}
            RecordKind::ApiError(ApiClass::Auth(_)) if mutated(Mutation::NoAuthRule) => {}
            RecordKind::QuotaLimit {
                resets_at,
                limit_type,
                account,
            } => {
                limit = Some((*resets_at, limit_type.clone(), account.clone()));
                parked = Parked::Limit {
                    limit_type: limit_type.clone(),
                    resets_at: *resets_at,
                    account: account.clone(),
                    auto_continue: AutoContinue::Withdrawn,
                };
            }
            RecordKind::ApiError(ApiClass::Auth(e)) => {
                parked = Parked::Auth {
                    error: *e,
                    account: String::new(),
                };
            }
            RecordKind::ApiError(ApiClass::Retryable(k)) => {
                parked = Parked::ApiError {
                    kind: *k,
                    since: r.at,
                };
            }
            RecordKind::AutoContinueNotice { resets_at } => auto = Some((*resets_at, r.at)),
            _ => {}
        }
    }
    let armed_now = |armed_at: Timestamp, resets_at: Timestamp| -> bool {
        (armed_at >= live.started_at || mutated(Mutation::NoInstanceRule))
            && (now <= resets_at.plus(RESET_GRACE) || mutated(Mutation::NoResetRule))
    };
    // A countdown notice with no limit error on the main chain is a park.
    if let (Parked::None, Some((resets_at, armed_at))) = (&parked, auto) {
        if !mutated(Mutation::NoNoticeOnlyRule) {
            return Parked::Limit {
                limit_type: "notice_only".to_string(),
                resets_at,
                account: String::new(),
                auto_continue: if armed_now(armed_at, resets_at) {
                    AutoContinue::Armed {
                        armed_by: live.instance,
                    }
                } else {
                    AutoContinue::Withdrawn
                },
            };
        }
    }
    if let (
        Parked::Limit {
            limit_type,
            resets_at,
            account,
            ..
        },
        Some((_, _, _)),
    ) = (&parked, &limit)
    {
        let armed = match auto {
            Some((_, armed_at)) => armed_now(armed_at, *resets_at),
            None => false,
        };
        return Parked::Limit {
            limit_type: limit_type.clone(),
            resets_at: *resets_at,
            account: account.clone(),
            auto_continue: if armed {
                AutoContinue::Armed {
                    armed_by: live.instance,
                }
            } else {
                AutoContinue::Withdrawn
            },
        };
    }
    parked
}

#[cfg(test)]
mod tests;
