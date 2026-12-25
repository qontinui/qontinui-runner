//! The conformance fixtures and their mutation partners (plan
//! `2026-10-28-one-session-lifecycle-authority` Phase 38; architecture §3.6).
//!
//! Every file under `fixtures/conformance/` is one cell: the measured (or, where
//! §3.6 names no session, synthetic) facts of a hazard session as a
//! content-free event list plus the evaluator inputs the kernel reads its axes
//! from, the steps at which `fold` + `decide` run, the decision each step must
//! produce, and the MUTATION PARTNERS that must fail it. `MANIFEST.json` beside
//! them records where each fixture's facts came from (the qontinui-dev-notes
//! commit read, and the sha256 of every source file).
//!
//! A partner names conjuncts ([`Mutation`]) removed from the kernel for one
//! run; the partner PASSES only when that run fails some expectation of the
//! fixture (`testing` `a-test-must-be-able-to-fail`). `holds_under` lists the
//! mutations under which the guard must STILL never clear the session (T1, T8:
//! "each alone holds it"). Titles, measured rows and partners' reasons say that a
//! session "closes" where its guard clears it: that is the hazard the guard
//! names, not an act of [`decide`]. A partner whose conjunct lives outside the
//! kernel is a `deferred_partners` entry naming the plan phase that builds it,
//! and lands as an `#[ignore]`d test that panics with that reason.
//!
//! The mirror types below are test-only: serde stays a dev-dependency and the
//! kernel's own types derive nothing for it.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use crate::classify_child::{classify_session, Argv, ChildClass, Platform, ProcRow, ProcTable};
use crate::decide::decide;
use crate::evaluate::{
    activity_from, custody_axis, declared_work, derive_authority, finish_stamp, input_from,
    merge_copies, parked_from, restore_class, revived, selfconts_from, ApprovalProof, Arrivals,
    Authority, ComposerWitness, CoordTreeRef, CoordWork, DeclareTool, FinishEvidence, FunnelDraft,
    InstanceBounds, ManifestRow, PatchLanded, Probe, RecordKind, RegStatus, RegistryRecord,
    RestoreClass, Scope, SlotRead, StatusProbe, StopPayload, StopVerdict, ToolUse,
    TranscriptRecord, TreeMember, TreeProbe, TurnOrigin, TurnState, UpstreamProbe,
};
use crate::model::{
    item_set_hash, Action, Budgets, Cap, Decision, Dial, Dials, HostCaps, ItemKind, ItemState,
    Owner, WakeBudget, WorkItemView,
};
use crate::mutation::{self, Mutation};
use crate::state::*;
use crate::testkit::clears;

mod cases;
mod cross_version;
mod ladder;

// ---------------------------------------------------------------------------
// The fixture file
// ---------------------------------------------------------------------------

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Fixture {
    id: String,
    cell: String,
    title: String,
    source: Value,
    #[serde(default)]
    ignore: Option<String>,
    #[serde(default)]
    t0_ms: Option<u64>,
    #[serde(default = "default_host")]
    host: String,
    #[serde(default = "default_base")]
    base: String,
    #[serde(default)]
    state: StateSpec,
    #[serde(default)]
    dials: DialSpec,
    #[serde(default)]
    events: Vec<Ev>,
    #[serde(default)]
    items: Vec<ItemSpec>,
    #[serde(default)]
    readers: Readers,
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    fleet: Option<Fleet>,
    #[serde(default)]
    restore: Option<RestoreSpec>,
    #[serde(default)]
    partners: Vec<Partner>,
    #[serde(default)]
    holds_under: Vec<Vec<String>>,
    #[serde(default)]
    deferred_partners: Vec<Deferred>,
    /// The closeability widening this fixture pins, for Phase 39's
    /// cross-version test ("closeability only narrows across versions, unless a
    /// fixture explicitly records a widening reviewed against the hard
    /// requirement", §3.6).
    #[serde(default)]
    widening: Option<Widening>,
    /// T15: the CL-14 close-ladder replay (Phase 39, [`ladder`]).
    #[serde(default)]
    ladder: Option<ladder::LadderSpec>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Widening {
    /// What the widening was reviewed against (the clause or architecture text).
    reviewed_against: String,
    /// The fixture or experiment cell that measured it.
    evidence: String,
}

fn default_host() -> String {
    "build_x".into()
}
fn default_base() -> String {
    "closable".into()
}
fn yes() -> bool {
    true
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
struct StateSpec {
    session_id: Option<String>,
    mode: Option<String>,
    pane_kind: Option<String>,
    operator_hold: Option<bool>,
    hold: Option<HoldSpec>,
    clear_hold: Option<bool>,
    exit_schedules: Option<Vec<SelfContSpec>>,
    exit_schedules_unknown: Option<bool>,
    continuation_gate: Option<String>,
    shell_hosted: Option<bool>,
    ledger: Option<LedgerSpec>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct HoldSpec {
    since: f64,
    resumed: bool,
    #[serde(default)]
    last_notice: Option<f64>,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
struct LedgerSpec {
    #[serde(default)]
    continues: Vec<ContinueSpec>,
    #[serde(default)]
    blocks: Vec<BlockSpec>,
    #[serde(default)]
    tool_calls: Vec<f64>,
    #[serde(default)]
    disputes: Vec<String>,
    #[serde(default)]
    resume_attempts: Vec<f64>,
    #[serde(default)]
    migrations: Vec<f64>,
    #[serde(default)]
    unknown_since: BTreeMap<String, f64>,
    #[serde(default)]
    notices: BTreeMap<String, f64>,
    /// The owed set the hold-start notice named (the host records it so the
    /// "newly owes" rider does not repeat it).
    #[serde(default)]
    hold_start_owed: Option<Vec<String>>,
    /// Newly-owes notices already sent: (owed ids, when).
    #[serde(default)]
    hold_owed: Vec<(Vec<String>, f64)>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct ContinueSpec {
    at: f64,
    items: Vec<String>,
    #[serde(default)]
    new_fact_since: bool,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct BlockSpec {
    at: f64,
    items: Vec<String>,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
struct DialSpec {
    close: Option<String>,
    cont: Option<String>,
    resume_unfinished: Option<String>,
    /// Other accounts with budget.
    budgets: Option<Vec<String>>,
    budgets_unknown: Option<bool>,
    resume_account_has_budget: Option<String>,
    grace_override_min: Option<f64>,
    wake_used: Option<u32>,
    drain: Option<bool>,
    per_tab_never_prompt: Option<bool>,
}

/// One input event (the kernel's [`EventKind`], content-free).
#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "ev", rename_all = "snake_case", deny_unknown_fields)]
enum Ev {
    HostLive {
        at: f64,
        pid: u32,
        proc_start: u64,
        #[serde(default = "default_cc")]
        cc: String,
        #[serde(default)]
        shape: Option<String>,
    },
    RegistrySeen {
        at: f64,
    },
    Exit {
        at: f64,
        #[serde(default)]
        code: Option<i32>,
        initiator: String,
        #[serde(default)]
        door: Option<DoorSpec>,
        #[serde(default)]
        typed: Option<String>,
        creator: String,
        #[serde(default)]
        writes: Vec<WriteSpec>,
        #[serde(default)]
        read_back_gone: bool,
    },
    TurnStart {
        at: f64,
    },
    TurnEnd {
        at: f64,
    },
    CompactStart {
        at: f64,
    },
    CompactEnd {
        at: f64,
    },
    Background {
        at: f64,
        #[serde(default)]
        agents: u32,
        #[serde(default)]
        shells: u32,
        #[serde(default)]
        stray: u32,
        #[serde(default)]
        monitors: u32,
    },
    StopFailure {
        at: f64,
        parked: ParkedSpec,
    },
    Parked {
        at: f64,
        parked: ParkedSpec,
    },
    QuotaNotice {
        at: f64,
        notice: String,
    },
    ParkedCleared {
        at: f64,
    },
    Input {
        at: f64,
        input: InputSpec,
    },
    Selfcont {
        at: f64,
        entries: Vec<SelfContSpec>,
    },
    SelfcontUnknown {
        at: f64,
    },
    Work {
        at: f64,
        work: WorkSpec,
    },
    Owned {
        at: f64,
        #[serde(default)]
        unknown: Option<String>,
    },
    Custody {
        at: f64,
        #[serde(default)]
        trees: Vec<(String, CustodySpec)>,
        #[serde(default)]
        unknown: Option<String>,
    },
    CoordRow {
        at: f64,
        finished: String,
    },
    Revived {
        at: f64,
        value: String,
    },
    CloseIssued {
        at: f64,
    },
    CloseSettled {
        at: f64,
    },
    CloseUnconfirmed {
        at: f64,
    },
    Mode {
        at: f64,
        mode: String,
        pane_kind: String,
    },
}

fn default_cc() -> String {
    "2.1.310".into()
}

#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "door", rename_all = "snake_case", deny_unknown_fields)]
enum DoorSpec {
    LifecycleClose,
    OperatorTab,
    RelayUserSession { remote_block: bool },
    RelayDevice,
    Agent { closer: String },
    Webview,
    RunnerExit,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct WriteSpec {
    writer: String,
    at: f64,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "p", rename_all = "snake_case", deny_unknown_fields)]
enum ParkedSpec {
    None,
    Limit {
        limit_type: String,
        resets_at: f64,
        account: String,
        armed: bool,
        #[serde(default)]
        armed_by: Option<(u32, u64)>,
    },
    Auth {
        error: String,
        account: String,
    },
    ApiError {
        kind: String,
        since: f64,
    },
    Unknown,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "i", rename_all = "snake_case", deny_unknown_fields)]
enum InputSpec {
    Clear,
    Dialog {
        kind: String,
        since: f64,
    },
    Draft {
        bytes: u32,
        writer: String,
        since: f64,
    },
    Unknown,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "s", rename_all = "snake_case", deny_unknown_fields)]
enum SelfContSpec {
    Wakeup {
        at: f64,
        #[serde(default)]
        armed_by: Option<(u32, u64)>,
    },
    Cron {
        id: String,
        next: f64,
        kind: String,
        #[serde(default)]
        created: Option<f64>,
        /// The cron's `maxAgeMs` in days (30 when absent, E-CR1 CR-5).
        #[serde(default)]
        max_age_days: Option<f64>,
        #[serde(default)]
        armed_by: Option<(u32, u64)>,
    },
    Keepalive {
        at: f64,
        #[serde(default)]
        armed_by: Option<(u32, u64)>,
    },
    AutoContinue {
        resets_at: f64,
        #[serde(default)]
        armed_by: Option<(u32, u64)>,
    },
    QueuedNotice {
        since: f64,
    },
    InFlight {
        msg_id: String,
    },
    PendingMessage {
        msg_id: String,
        #[serde(default)]
        blocking_unacked: bool,
    },
    Lost {
        at: f64,
    },
}

#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "w", rename_all = "snake_case", deny_unknown_fields)]
enum WorkSpec {
    Undeclared,
    Working,
    Finished { at: f64 },
    Stalled,
    Unknown,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "c", rename_all = "snake_case", deny_unknown_fields)]
enum CustodySpec {
    Clean,
    Dirty { reason: String },
    Absent,
    Unknown { reason: String },
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct ItemSpec {
    id: String,
    kind: String,
    state: String,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    until: Option<f64>,
    #[serde(default)]
    hold: bool,
    #[serde(default)]
    detail: Option<String>,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
struct Readers {
    transcript: Option<TranscriptSpec>,
    registry: Option<RegistrySpec>,
    composer: Option<ComposerSpec>,
    custody: Option<CustodyReader>,
    children: Option<ChildrenSpec>,
    stray: Option<StraySpec>,
}

/// The measured `f116bbce` / claude 21033 set of 8 self-matching wait loops
/// (ported from ccfg#2057 into `stray/tests.rs`), optionally beside one more
/// shell, classified by [`crate::stray::stray_verdict`].
#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct StraySpec {
    /// `none`, `cargo_test` (a real `cargo test` shell beside the loops), or
    /// `live_target` (a `git push` the loops wait on still runs).
    add: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct TranscriptSpec {
    #[serde(default)]
    records: Vec<RecSpec>,
    #[serde(default)]
    copies: Vec<Vec<RecSpec>>,
    #[serde(default = "yes")]
    readable: bool,
    instance: (u32, u64, f64),
    #[serde(default = "default_flag")]
    keepalive_flag: String,
    #[serde(default)]
    pending_messages: Vec<(String, bool, bool, bool)>,
    emit: Vec<String>,
    #[serde(default)]
    finish: Option<FinishSpec>,
}

fn default_flag() -> String {
    "false".into()
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct FinishSpec {
    /// `finished`, `working`, `stalled`, `undeclared`.
    coord: String,
    #[serde(default)]
    since: Option<f64>,
    #[serde(default)]
    local_finish_at: Option<f64>,
    /// A relay finish: whether the gate's own outcome row is present.
    #[serde(default)]
    relay_outcome_row: Option<bool>,
}

/// One content-free transcript record.
#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "r", rename_all = "snake_case", deny_unknown_fields)]
enum RecSpec {
    Open {
        at: f64,
        origin: String,
        #[serde(default)]
        sub: bool,
        #[serde(default)]
        compact: bool,
        #[serde(default)]
        no_turn: bool,
    },
    Reply {
        at: f64,
    },
    Declare {
        at: f64,
        tool: String,
        #[serde(default)]
        sub: bool,
    },
    Wakeup {
        at: f64,
        target: f64,
        #[serde(default)]
        stop: bool,
    },
    CronCreate {
        at: f64,
        id: String,
        next: f64,
        #[serde(default)]
        interval_min: Option<f64>,
        recurring: bool,
        #[serde(default)]
        durable: bool,
        #[serde(default)]
        max_age_days: Option<f64>,
    },
    CronDelete {
        at: f64,
        id: String,
    },
    TurnEnd {
        at: f64,
        #[serde(default, rename = "loop")]
        loop_turn: bool,
        #[serde(default)]
        keepalive_fired: bool,
    },
    WakeupFired {
        at: f64,
    },
    CronFired {
        at: f64,
        id: String,
    },
    Queue {
        at: f64,
        id: String,
        #[serde(default)]
        dequeue: bool,
    },
    Notice {
        at: f64,
        resets_at: f64,
    },
    ApiError {
        at: f64,
        class: String,
    },
    Quota {
        at: f64,
        resets_at: f64,
        limit_type: String,
        account: String,
    },
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct RegistrySpec {
    status: String,
    #[serde(default)]
    waiting_for: Option<String>,
    status_updated_at: f64,
    #[serde(default)]
    stop_shells: Option<u32>,
    #[serde(default)]
    stop_monitors: u32,
    /// `open`, or `ended` with `turn_end` (and `last_compact_end`).
    turn: String,
    #[serde(default)]
    turn_end: Option<f64>,
    #[serde(default)]
    last_compact_end: Option<f64>,
    #[serde(default)]
    stray_shells: u32,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct ComposerSpec {
    /// `empty`, `text`, `unreadable`.
    witness: String,
    #[serde(default)]
    bytes: u32,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct CustodyReader {
    #[serde(default)]
    trees: Vec<TreeSpec>,
    #[serde(default = "yes")]
    discovery_ran: bool,
    /// Whether the cwd is inside a repository (`true` / `false` / `unknown`).
    #[serde(default = "unknown_word")]
    cwd_in_repo: String,
}

fn unknown_word() -> String {
    "unknown".into()
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct TreeSpec {
    path: String,
    member: String,
    #[serde(default = "yes")]
    exists: bool,
    #[serde(default)]
    primary: bool,
    /// `missing`, `unreadable`, `other`, or the WIP word (`clean`, ...).
    slot: String,
    #[serde(default)]
    tracked: Vec<String>,
    #[serde(default)]
    untracked: Vec<String>,
    unpushed: u32,
    /// `none`, `local`, `remote:<ahead>`, `gone`.
    upstream: String,
    /// `all`, `not_all`, `no_remotes`, `failed`.
    patch: String,
    /// The status probe could not be read (T15: a touched primary whose state
    /// the distillation did not carry).
    #[serde(default)]
    unread: bool,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct ChildrenSpec {
    claude_pid: u32,
    table: Vec<ChildRow>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct ChildRow {
    pid: u32,
    ppid: u32,
    image: String,
    start: u64,
    #[serde(default)]
    argv: Option<Vec<String>>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Step {
    now: f64,
    #[serde(default)]
    events: Vec<Ev>,
    #[serde(default)]
    items: Option<Vec<ItemSpec>>,
    #[serde(default)]
    readers: Option<Readers>,
    #[serde(default)]
    state: Option<StateSpec>,
    #[serde(default)]
    dials: Option<DialSpec>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default = "yes")]
    refresh: bool,
    expect: Expect,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(deny_unknown_fields)]
struct Expect {
    rule: Option<String>,
    action: Option<String>,
    /// The guard clears the session at this step.
    #[serde(default)]
    cleared: bool,
    detection: Option<String>,
    observe: Option<String>,
    message: Option<String>,
    via: Option<String>,
    to: Option<String>,
    #[serde(default)]
    caps: Vec<String>,
    #[serde(default)]
    no_caps: Vec<String>,
    notices: Option<usize>,
    #[serde(default)]
    notice_has: Vec<String>,
    #[serde(default)]
    axes: BTreeMap<String, String>,
    /// Axis renderings that must NOT appear (a partner whose decision cannot
    /// differ is still caught by what it arms, e.g. E-CR1 mix2's keepalive).
    #[serde(default)]
    axes_absent: BTreeMap<String, String>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Fleet {
    count: usize,
    tasks: usize,
    #[serde(default)]
    actions: BTreeMap<String, usize>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct RestoreSpec {
    rows: Vec<RowSpec>,
    authorities: Vec<AuthoritySpec>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct RowSpec {
    id: String,
    mode: String,
    finished: bool,
    #[serde(default)]
    effort: bool,
    stop_verdict: String,
    #[serde(default = "yes")]
    executor_run: bool,
    #[serde(default = "yes")]
    close_arm_armed: bool,
    #[serde(default)]
    arrival: bool,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct AuthoritySpec {
    name: String,
    label: Option<String>,
    #[serde(default)]
    answered: bool,
    #[serde(default)]
    consumed: bool,
    #[serde(default)]
    prepared_match: bool,
    #[serde(default = "yes")]
    readable: bool,
    expect: Vec<String>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Partner {
    mutations: Vec<String>,
    why: String,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
struct Deferred {
    mutation: String,
    lands_in: String,
}

// ---------------------------------------------------------------------------
// Conversions
// ---------------------------------------------------------------------------

/// Times in a fixture are minutes relative to `t0_ms` (default far enough from
/// the epoch that every negative offset is valid).
const DEFAULT_T0: u64 = 2_000_000_000_000;

struct Clock(u64);

impl Clock {
    fn ts(&self, min: f64) -> Timestamp {
        let ms = (min * 60_000.0).round() as i64;
        Timestamp((self.0 as i64 + ms) as u64)
    }
}

fn tri(s: &str) -> Tri {
    match s {
        "true" => Tri::True,
        "false" => Tri::False,
        "unknown" => Tri::unknown("fixture", "unknown"),
        other => panic!("tri {other}"),
    }
}

fn dial(s: &str) -> Dial {
    match s {
        "on" => Dial::On,
        "off" => Dial::Off,
        "unknown" => Dial::Unknown,
        other => panic!("dial {other}"),
    }
}

fn mode(s: &str) -> Mode {
    match s {
        "attended" => Mode::Attended,
        "unattended" => Mode::Unattended,
        "unknown" => Mode::Unknown,
        other => panic!("mode {other}"),
    }
}

fn pane_kind(s: &str) -> PaneKind {
    match s {
        "terminal" => PaneKind::Terminal,
        "steward" => PaneKind::Steward,
        "looping" => PaneKind::Looping,
        "unreadable" => PaneKind::Unreadable,
        other => panic!("pane_kind {other}"),
    }
}

fn principal(s: &str) -> Principal {
    if s == "unresolvable" {
        Principal::Unresolvable
    } else {
        Principal::Session(s.to_string())
    }
}

const LIVE: Instance = Instance {
    pid: 11,
    proc_start: 111,
};

fn instance(o: Option<(u32, u64)>) -> Instance {
    o.map_or(LIVE, |(pid, proc_start)| Instance { pid, proc_start })
}

fn writer(s: &str) -> Writer {
    match s {
        "operator_keystroke" => Writer::OperatorKeystroke,
        "relayed_input" => Writer::RelayedInput,
        "lifecycle_delivery" => Writer::LifecycleDelivery,
        "http_create_initial_command" => Writer::HttpCreateInitialCommand,
        "control_response" => Writer::ControlResponse,
        other => match other.strip_prefix("agent:") {
            Some(p) => Writer::AgentDoor(principal(p)),
            None => panic!("writer {other}"),
        },
    }
}

fn parked(c: &Clock, p: &ParkedSpec) -> Parked {
    match p {
        ParkedSpec::None => Parked::None,
        ParkedSpec::Limit {
            limit_type,
            resets_at,
            account,
            armed,
            armed_by,
        } => Parked::Limit {
            limit_type: limit_type.clone(),
            resets_at: c.ts(*resets_at),
            account: account.clone(),
            auto_continue: if *armed {
                AutoContinue::Armed {
                    armed_by: instance(*armed_by),
                }
            } else {
                AutoContinue::Withdrawn
            },
        },
        ParkedSpec::Auth { error, account } => Parked::Auth {
            error: auth_error(error),
            account: account.clone(),
        },
        ParkedSpec::ApiError { kind, since } => Parked::ApiError {
            kind: api_kind(kind),
            since: c.ts(*since),
        },
        ParkedSpec::Unknown => Parked::Unknown(Unk::new("parked", "fixture")),
    }
}

fn auth_error(s: &str) -> AuthError {
    match s {
        "authentication_failed" => AuthError::AuthenticationFailed,
        "oauth_org_not_allowed" => AuthError::OauthOrgNotAllowed,
        "account_on_hold" => AuthError::AccountOnHold,
        "billing_error" => AuthError::BillingError,
        "cloud_credential_error" => AuthError::CloudCredentialError,
        other => panic!("auth error {other}"),
    }
}

fn api_kind(s: &str) -> ApiErrorKind {
    match s {
        "overloaded" => ApiErrorKind::Overloaded,
        "server_error" => ApiErrorKind::ServerError,
        "invalid_request" => ApiErrorKind::InvalidRequest,
        "max_output_tokens" => ApiErrorKind::MaxOutputTokens,
        "unknown" => ApiErrorKind::Unknown,
        other => panic!("api error {other}"),
    }
}

fn input(c: &Clock, i: &InputSpec) -> Input {
    match i {
        InputSpec::Clear => Input::Clear,
        InputSpec::Dialog { kind, since } => Input::Dialog {
            kind: match kind.as_str() {
                "limit_menu" => DialogKind::LimitMenu,
                "permission" => DialogKind::Permission,
                "credential" => DialogKind::CredentialPrompt {
                    account: "acct".into(),
                    ui_location: "claude /login".into(),
                },
                "ask_user_question" => DialogKind::AskUserQuestion,
                other => panic!("dialog {other}"),
            },
            since: c.ts(*since),
        },
        InputSpec::Draft {
            bytes,
            writer: w,
            since,
        } => Input::Draft {
            bytes: *bytes,
            writer: writer(w),
            since: c.ts(*since),
        },
        InputSpec::Unknown => Input::Unknown(Unk::new("input", "fixture")),
    }
}

fn selfcont(c: &Clock, e: &SelfContSpec) -> SelfCont {
    match e {
        SelfContSpec::Wakeup { at, armed_by } => SelfCont::Wakeup {
            at: c.ts(*at),
            armed_by: instance(*armed_by),
        },
        SelfContSpec::Cron {
            id,
            next,
            kind,
            created,
            max_age_days,
            armed_by,
        } => SelfCont::Cron {
            id: id.clone(),
            next: c.ts(*next),
            kind: match kind.as_str() {
                "recurring" => CronKind::Recurring {
                    created: c.ts(created.expect("a recurring cron's created")),
                    max_age: Dur((max_age_days.unwrap_or(30.0) * 86_400_000.0) as u64),
                },
                "one_shot" => CronKind::OneShot { fire: c.ts(*next) },
                "durable" => CronKind::Durable,
                other => panic!("cron kind {other}"),
            },
            armed_by: instance(*armed_by),
        },
        SelfContSpec::Keepalive { at, armed_by } => SelfCont::KeepaliveInferred {
            at: c.ts(*at),
            armed_by: instance(*armed_by),
        },
        SelfContSpec::AutoContinue {
            resets_at,
            armed_by,
        } => SelfCont::AutoContinue {
            resets_at: c.ts(*resets_at),
            armed_by: instance(*armed_by),
        },
        SelfContSpec::QueuedNotice { since } => SelfCont::QueuedNotice {
            since: c.ts(*since),
        },
        SelfContSpec::InFlight { msg_id } => SelfCont::InFlightDelivery {
            msg_id: msg_id.clone(),
        },
        SelfContSpec::PendingMessage {
            msg_id,
            blocking_unacked,
        } => SelfCont::PendingMessage {
            msg_id: msg_id.clone(),
            blocking_unacked: *blocking_unacked,
        },
        SelfContSpec::Lost { at } => SelfCont::LostOnNewInstance { at: c.ts(*at) },
    }
}

fn work(c: &Clock, w: &WorkSpec) -> Declared {
    match w {
        WorkSpec::Undeclared => Declared::Undeclared,
        WorkSpec::Working => Declared::Working,
        WorkSpec::Finished { at } => Declared::Finished {
            at: c.ts(*at),
            kind: FinishKind::Done,
            items: vec![],
        },
        WorkSpec::Stalled => Declared::Stalled,
        WorkSpec::Unknown => Declared::Unknown(Unk::new("declaration", "declaration_unverified")),
    }
}

fn custody(c: &CustodySpec) -> Custody {
    match c {
        CustodySpec::Clean => Custody::Clean {
            evidence: "fixture".into(),
        },
        CustodySpec::Dirty { reason } => Custody::Dirty {
            reason: reason.clone(),
        },
        CustodySpec::Absent => Custody::Absent {
            evidence: "worktree_missing".into(),
        },
        CustodySpec::Unknown { reason } => Custody::Unknown {
            reason: reason.clone(),
        },
    }
}

fn door(d: &DoorSpec) -> CloseDoor {
    match d {
        DoorSpec::LifecycleClose => CloseDoor::LifecycleClose,
        DoorSpec::OperatorTab => CloseDoor::OperatorTab,
        DoorSpec::RelayUserSession { remote_block } => CloseDoor::RelayUserSession {
            remote_block: *remote_block,
        },
        DoorSpec::RelayDevice => CloseDoor::RelayDevice,
        DoorSpec::Agent { closer } => CloseDoor::Agent {
            closer: principal(closer),
        },
        DoorSpec::Webview => CloseDoor::Webview,
        DoorSpec::RunnerExit => CloseDoor::RunnerExit,
    }
}

fn typed_exit(s: &str) -> TypedExit {
    match s {
        "operator_keystroke" => TypedExit::OperatorKeystroke,
        "relayed_user_session" => TypedExit::RelayedUserSession {
            remote_block: false,
        },
        "relayed_user_session_remote_block" => TypedExit::RelayedUserSession { remote_block: true },
        "relayed_unstamped" => TypedExit::RelayedUnstamped,
        "lifecycle" => TypedExit::Lifecycle,
        "other" => TypedExit::Other,
        other => panic!("typed exit {other}"),
    }
}

fn event(c: &Clock, e: &Ev) -> (Timestamp, EventKind) {
    match e {
        Ev::HostLive {
            at,
            pid,
            proc_start,
            cc,
            shape,
        } => (
            c.ts(*at),
            EventKind::HostLive {
                instance: Instance {
                    pid: *pid,
                    proc_start: *proc_start,
                },
                config_dir: "/c".into(),
                cc_version: cc.clone(),
                pane_shape: match shape.as_deref() {
                    None | Some("holder") => PaneShape::Holder,
                    Some("in_process") => PaneShape::InProcess,
                    Some("bash_hosted") => PaneShape::BashHosted,
                    Some(other) => panic!("shape {other}"),
                },
            },
        ),
        Ev::RegistrySeen { at } => (c.ts(*at), EventKind::RegistrySeen),
        Ev::Exit {
            at,
            code,
            initiator,
            door: d,
            typed,
            creator,
            writes,
            read_back_gone,
        } => (
            c.ts(*at),
            EventKind::HostExit(ExitFacts {
                code: *code,
                initiator: match initiator.as_str() {
                    "runner" => ExitInitiator::Runner,
                    "self" => ExitInitiator::SelfExit,
                    "crash" => ExitInitiator::Crash,
                    "external" => ExitInitiator::External,
                    "operator" => ExitInitiator::Operator,
                    other => panic!("initiator {other}"),
                },
                door: d.as_ref().map(door),
                typed: typed.as_deref().map(typed_exit),
                at: c.ts(*at),
                creator: principal(creator),
                writes: writes
                    .iter()
                    .map(|w| PaneWrite {
                        writer: writer(&w.writer),
                        at: c.ts(w.at),
                    })
                    .collect(),
                read_back_gone: *read_back_gone,
            }),
        ),
        Ev::TurnStart { at } => (c.ts(*at), EventKind::TurnStart),
        Ev::TurnEnd { at } => (c.ts(*at), EventKind::TurnEnd),
        Ev::CompactStart { at } => (c.ts(*at), EventKind::CompactStart),
        Ev::CompactEnd { at } => (c.ts(*at), EventKind::CompactEnd),
        Ev::Background {
            at,
            agents,
            shells,
            stray,
            monitors,
        } => (
            c.ts(*at),
            EventKind::Background {
                agents: *agents,
                workflows: 0,
                shells: *shells,
                stray_shells: *stray,
                monitors: *monitors,
                mcp_tasks: 0,
            },
        ),
        Ev::StopFailure { at, parked: p } => (c.ts(*at), EventKind::StopFailure(parked(c, p))),
        Ev::Parked { at, parked: p } => (c.ts(*at), EventKind::ParkedRead(parked(c, p))),
        Ev::QuotaNotice { at, notice } => (
            c.ts(*at),
            EventKind::QuotaNotice(match notice.as_str() {
                "fired" => QuotaNotice::Fired,
                "stale" => QuotaNotice::Stale,
                "disabled" => QuotaNotice::Disabled,
                other => panic!("quota notice {other}"),
            }),
        ),
        Ev::ParkedCleared { at } => (c.ts(*at), EventKind::ParkedCleared),
        Ev::Input { at, input: i } => (c.ts(*at), EventKind::InputRead(input(c, i))),
        Ev::Selfcont { at, entries } => (
            c.ts(*at),
            EventKind::SelfContRead(entries.iter().map(|e| selfcont(c, e)).collect()),
        ),
        Ev::SelfcontUnknown { at } => (
            c.ts(*at),
            EventKind::SelfContUnknown(Unk::new("selfcont", "fixture")),
        ),
        Ev::Work { at, work: w } => (c.ts(*at), EventKind::WorkRead(work(c, w))),
        Ev::Owned { at, unknown } => (
            c.ts(*at),
            EventKind::OwnedRead(match unknown {
                None => OwnedAxis::Known,
                Some(why) => OwnedAxis::Unknown(Unk::new("owned", why.clone())),
            }),
        ),
        Ev::Custody { at, trees, unknown } => (
            c.ts(*at),
            EventKind::CustodyRead(match unknown {
                Some(why) => CustodyAxis::Unknown(Unk::new("custody", why.clone())),
                None => {
                    CustodyAxis::Known(trees.iter().map(|(p, k)| (p.clone(), custody(k))).collect())
                }
            }),
        ),
        Ev::CoordRow { at, finished } => (
            c.ts(*at),
            EventKind::CoordRow {
                finished: tri(finished),
            },
        ),
        Ev::Revived { at, value } => (c.ts(*at), EventKind::RevivedRead(tri(value))),
        Ev::CloseIssued { at } => (c.ts(*at), EventKind::CloseIssued),
        Ev::CloseSettled { at } => (c.ts(*at), EventKind::CloseSettled),
        Ev::CloseUnconfirmed { at } => (c.ts(*at), EventKind::CloseUnconfirmed),
        Ev::Mode {
            at,
            mode: m,
            pane_kind: k,
        } => (
            c.ts(*at),
            EventKind::ModeRead {
                mode: mode(m),
                pane_kind: pane_kind(k),
            },
        ),
    }
}

fn item(c: &Clock, i: &ItemSpec) -> WorkItemView {
    let owner = |s: &Option<String>| match s.as_deref().unwrap_or("author") {
        "author" => Owner::AuthorSession,
        "resumed_author" => Owner::ResumedAuthor,
        "fixer" => Owner::Fixer,
        "ledger" => Owner::Ledger,
        "operator" => Owner::Operator,
        other => panic!("owner {other}"),
    };
    let until = c.ts(i.until.unwrap_or(60.0));
    WorkItemView {
        id: i.id.clone(),
        kind: match i.kind.as_str() {
            "ci_first_verdict" => ItemKind::CiFirstVerdict,
            "ci_red" => ItemKind::CiRed,
            "pr_conflict" => ItemKind::PrConflict,
            "escalate_hit" => ItemKind::EscalateHit,
            "pr_watch" => ItemKind::PrWatch,
            "wait_gate" => ItemKind::WaitGate,
            "question" => ItemKind::Question,
            "custody" => ItemKind::Custody,
            "work_unit_scope" => ItemKind::WorkUnitScope,
            "finding" => ItemKind::Finding,
            "resume" => ItemKind::Resume,
            other => panic!("item kind {other}"),
        },
        state: match i.state.as_str() {
            "open" => ItemState::Open {
                owner: owner(&i.owner),
                deadline: until,
            },
            "watched" => ItemState::Watched {
                lane: "gate_continuation".into(),
                ack: true,
            },
            "pending" => ItemState::Pending { until },
            "impeded" => ItemState::Impeded {
                refusal: i.detail.clone().unwrap_or_default(),
            },
            "done" => ItemState::Done,
            "deferred" => ItemState::Deferred {
                trigger: i.detail.clone().unwrap_or_default(),
            },
            "surfaced" => ItemState::Surfaced,
            "unknown" => ItemState::Unknown(Unk::new("item", i.detail.clone().unwrap_or_default())),
            other => panic!("item state {other}"),
        },
        inside_first_verdict_hold: i.hold,
        fact: format!("{} is owed", i.id),
    }
}

fn host(s: &str) -> HostCaps {
    match s {
        "build_x" => HostCaps::BUILD_X,
        "interim" => HostCaps::INTERIM,
        other => panic!("host {other}"),
    }
}

fn apply_dials(c: &Clock, d: &mut Dials, spec: &DialSpec) {
    if let Some(v) = &spec.close {
        d.close = dial(v);
    }
    if let Some(v) = &spec.cont {
        d.cont = dial(v);
    }
    if let Some(v) = &spec.resume_unfinished {
        d.resume_unfinished = dial(v);
    }
    if let Some(v) = &spec.budgets {
        d.budgets = Budgets::Known(v.clone());
    }
    if spec.budgets_unknown == Some(true) {
        d.budgets = Budgets::Unknown(Unk::new("budget", "fixture"));
    }
    if let Some(v) = &spec.resume_account_has_budget {
        d.resume_account_has_budget = tri(v);
    }
    if let Some(m) = spec.grace_override_min {
        d.grace_override = Some(Dur((m * 60_000.0) as u64));
    }
    if let Some(u) = spec.wake_used {
        d.wake = WakeBudget {
            headroom: None,
            used_this_tick: u,
        };
    }
    if let Some(v) = spec.drain {
        d.drain_or_self_hold = v;
    }
    if let Some(v) = spec.per_tab_never_prompt {
        d.per_tab_never_prompt = v;
    }
    let _ = c;
}

fn apply_state(c: &Clock, s: &mut SessionState, spec: &StateSpec) {
    if let Some(v) = &spec.session_id {
        s.session_id = v.clone();
    }
    if let Some(v) = &spec.mode {
        s.mode = mode(v);
    }
    if let Some(v) = &spec.pane_kind {
        s.pane_kind = pane_kind(v);
    }
    if let Some(v) = spec.operator_hold {
        s.operator_hold = v;
    }
    if let Some(h) = &spec.hold {
        s.hold = Some(Hold {
            since: c.ts(h.since),
            resumed: h.resumed,
            last_notice: h.last_notice.map(|t| c.ts(t)),
        });
    }
    if spec.clear_hold == Some(true) {
        s.hold = None;
    }
    if let Some(e) = &spec.exit_schedules {
        s.exit_schedules = Some(SelfConts::Known(e.iter().map(|x| selfcont(c, x)).collect()));
    }
    if spec.exit_schedules_unknown == Some(true) {
        s.exit_schedules = Some(SelfConts::Unknown(Unk::new(
            "selfcont",
            "unreadable at exit",
        )));
    }
    if let Some(v) = &spec.continuation_gate {
        s.continuation_gate = Some(v.clone());
    }
    if let Some(v) = spec.shell_hosted {
        s.shell_hosted = v;
    }
    if let Some(l) = &spec.ledger {
        s.ledger.continues = l
            .continues
            .iter()
            .map(|r| ContinueRecord {
                at: c.ts(r.at),
                items: item_set_hash(&r.items),
                source: ContinueSource::Lifecycle,
                new_fact_since: r.new_fact_since,
            })
            .collect();
        s.ledger.blocks = l
            .blocks
            .iter()
            .map(|b| BlockRecord {
                at: c.ts(b.at),
                items: item_set_hash(&b.items),
            })
            .collect();
        s.ledger.tool_calls = l.tool_calls.iter().map(|t| c.ts(*t)).collect();
        s.ledger.disputes = l.disputes.clone();
        s.ledger.resume_attempts = l.resume_attempts.iter().map(|t| c.ts(*t)).collect();
        s.ledger.migrations = l.migrations.iter().map(|t| c.ts(*t)).collect();
        s.ledger.unknown_since = l
            .unknown_since
            .iter()
            .map(|(k, t)| (k.clone(), c.ts(*t)))
            .collect();
        for (k, t) in &l.notices {
            s.ledger.notices.insert(k.clone(), c.ts(*t));
        }
        if let Some(ids) = &l.hold_start_owed {
            s.ledger
                .notices
                .insert(format!("hold-start:{}", item_set_hash(ids)), c.ts(0.0));
        }
        for (ids, t) in &l.hold_owed {
            s.ledger
                .notices
                .insert(format!("hold-owed:{}", item_set_hash(ids)), c.ts(*t));
        }
    }
}

/// A finished, quiet, clean, unattended session whose grace has long run out
/// (the shared testkit's `closable`, at the fixture's `t0`).
fn closable_at(t0: Timestamp) -> SessionState {
    const MIN: u64 = 60_000;
    let mut s = SessionState::unread("sess", t0);
    s.hosting = Observed::new(
        Hosting::Live {
            instance: LIVE,
            config_dir: "/c".into(),
            cc_version: "2.1.310".into(),
            pane_shape: PaneShape::Holder,
            registry_seen: true,
        },
        t0,
    );
    s.activity = Observed::new(
        Activity::Idle {
            since_turn_end: Timestamp(t0.0 - 30 * MIN),
            grace_from: Timestamp(t0.0 - 30 * MIN),
        },
        t0,
    );
    s.selfcont = Observed::new(SelfConts::Known(vec![]), t0);
    s.parked = Observed::new(Parked::None, t0);
    s.input = Observed::new(Input::Clear, t0);
    s.work = Observed::new(
        Declared::Finished {
            at: Timestamp(t0.0 - 40 * MIN),
            kind: FinishKind::Done,
            items: vec![],
        },
        t0,
    );
    s.owned = Observed::new(OwnedAxis::Known, t0);
    s.custody = Observed::new(
        CustodyAxis::Known(vec![(
            "/w".into(),
            Custody::Clean {
                evidence: "e".into(),
            },
        )]),
        t0,
    );
    s.mode = Mode::Unattended;
    s.pane_kind = PaneKind::Terminal;
    s.revived = Observed::new(Tri::False, t0);
    s.coord_finished = Observed::new(Tri::True, t0);
    s
}

/// Every input re-read at the decision (§3.1: "once more, with every input
/// re-read, inside the actuator immediately before acting"): the values stay,
/// their observation time moves to `now`.
fn refresh(s: &mut SessionState, now: Timestamp) {
    s.hosting.observed_at = now;
    s.activity.observed_at = now;
    s.selfcont.observed_at = now;
    s.parked.observed_at = now;
    s.input.observed_at = now;
    s.work.observed_at = now;
    s.owned.observed_at = now;
    s.custody.observed_at = now;
    s.revived.observed_at = now;
    s.coord_finished.observed_at = now;
}

fn record(c: &Clock, r: &RecSpec) -> TranscriptRecord {
    let main = |at: f64, kind: RecordKind| TranscriptRecord {
        at: c.ts(at),
        scope: Scope::Main,
        kind,
    };
    match r {
        RecSpec::Open {
            at,
            origin,
            sub,
            compact,
            no_turn,
        } => TranscriptRecord {
            at: c.ts(*at),
            scope: if *sub { Scope::Subagent } else { Scope::Main },
            kind: RecordKind::TurnOpen {
                origin: match origin.as_str() {
                    "human" => TurnOrigin::Human,
                    "peer" => TurnOrigin::Peer,
                    "scheduled" => TurnOrigin::Scheduled,
                    "task_notification" => TurnOrigin::TaskNotification,
                    "auto_continuation" => TurnOrigin::AutoContinuation,
                    other => TurnOrigin::Other(other.to_string()),
                },
                compact_summary: *compact,
                no_turn: *no_turn,
            },
        },
        RecSpec::Reply { at } => main(*at, RecordKind::Reply),
        RecSpec::Declare { at, tool, sub } => TranscriptRecord {
            at: c.ts(*at),
            scope: if *sub { Scope::Subagent } else { Scope::Main },
            kind: RecordKind::ToolUse(ToolUse::Declare {
                tool: match tool.as_str() {
                    "finish_session" => DeclareTool::FinishSession,
                    "unattended" => DeclareTool::Unattended,
                    "finish_door" => DeclareTool::FinishDoor,
                    "coord_report_status" => DeclareTool::CoordReportStatus,
                    "gate_outcome" => DeclareTool::GateOutcome,
                    "next_move_finish_e" => DeclareTool::NextMoveFinishE,
                    other => panic!("declare tool {other}"),
                },
                kind: FinishKind::Done,
                items: vec![],
            }),
        },
        RecSpec::Wakeup { at, target, stop } => main(
            *at,
            RecordKind::ToolUse(ToolUse::ScheduleWakeup {
                at: c.ts(*target),
                stop: *stop,
            }),
        ),
        RecSpec::CronCreate {
            at,
            id,
            next,
            interval_min,
            recurring,
            durable,
            max_age_days,
        } => main(
            *at,
            RecordKind::ToolUse(ToolUse::CronCreate {
                id: id.clone(),
                next: c.ts(*next),
                interval: interval_min.map(|m| Dur((m * 60_000.0) as u64)),
                recurring: *recurring,
                durable: *durable,
                max_age: max_age_days.map(|d| Dur((d * 86_400_000.0) as u64)),
            }),
        ),
        RecSpec::CronDelete { at, id } => main(
            *at,
            RecordKind::ToolUse(ToolUse::CronDelete { id: id.clone() }),
        ),
        RecSpec::TurnEnd {
            at,
            loop_turn,
            keepalive_fired,
        } => main(
            *at,
            RecordKind::TurnEnd {
                loop_turn: *loop_turn,
                keepalive_fired: *keepalive_fired,
            },
        ),
        RecSpec::WakeupFired { at } => main(*at, RecordKind::WakeupFired),
        RecSpec::CronFired { at, id } => main(*at, RecordKind::CronFired { id: id.clone() }),
        RecSpec::Queue { at, id, dequeue } => main(
            *at,
            RecordKind::Queue {
                id: id.clone(),
                dequeue: *dequeue,
            },
        ),
        RecSpec::Notice { at, resets_at } => main(
            *at,
            RecordKind::AutoContinueNotice {
                resets_at: c.ts(*resets_at),
            },
        ),
        RecSpec::ApiError { at, class } => main(
            *at,
            RecordKind::ApiError(match class.split_once(':') {
                Some(("auth", e)) => crate::evaluate::transcript::ApiClass::Auth(auth_error(e)),
                Some(("retry", k)) => crate::evaluate::transcript::ApiClass::Retryable(api_kind(k)),
                _ => panic!("api class {class}"),
            }),
        ),
        RecSpec::Quota {
            at,
            resets_at,
            limit_type,
            account,
        } => main(
            *at,
            RecordKind::QuotaLimit {
                resets_at: c.ts(*resets_at),
                limit_type: limit_type.clone(),
                account: account.clone(),
            },
        ),
    }
}

/// The evaluator reads at `now`, as the events they fold to.
fn reader_events(
    c: &Clock,
    r: &Readers,
    s: &SessionState,
    now: Timestamp,
) -> Vec<(Timestamp, EventKind)> {
    let mut out = Vec::new();
    if let Some(t) = &r.transcript {
        let upto = |v: &[RecSpec]| -> Vec<TranscriptRecord> {
            v.iter()
                .map(|x| record(c, x))
                .filter(|x| x.at <= now)
                .collect()
        };
        let records = if t.copies.is_empty() {
            upto(&t.records)
        } else {
            let copies: Vec<Vec<TranscriptRecord>> = t.copies.iter().map(|v| upto(v)).collect();
            merge_copies(&copies)
        };
        let live = InstanceBounds {
            instance: Instance {
                pid: t.instance.0,
                proc_start: t.instance.1,
            },
            started_at: c.ts(t.instance.2),
        };
        let mut w = s.work.value.clone();
        for e in &t.emit {
            match e.as_str() {
                "selfcont" => {
                    let arrivals = Arrivals {
                        pending: t
                            .pending_messages
                            .iter()
                            .map(|(id, blocking, delivered, acked)| {
                                crate::evaluate::transcript::PendingMessage {
                                    id: id.clone(),
                                    blocking: *blocking,
                                    delivered: *delivered,
                                    acked: *acked,
                                }
                            })
                            .collect(),
                        in_flight: vec![],
                    };
                    let flag = tri(&t.keepalive_flag);
                    let k = match selfconts_from(
                        &records, t.readable, live, &arrivals, None, &flag, now,
                    ) {
                        SelfConts::Known(v) => EventKind::SelfContRead(v),
                        SelfConts::Unknown(u) => EventKind::SelfContUnknown(u),
                    };
                    out.push((now, k));
                }
                "parked" => out.push((
                    now,
                    EventKind::ParkedRead(parked_from(&records, t.readable, live, now)),
                )),
                "work" => {
                    let f = t.finish.as_ref().expect("work needs finish evidence");
                    let ev = FinishEvidence {
                        coord: match f.coord.as_str() {
                            "finished" => CoordWork::Finished {
                                since: c.ts(f.since.expect("coord since")),
                            },
                            "working" => CoordWork::Working,
                            "stalled" => CoordWork::Stalled,
                            "undeclared" => CoordWork::Undeclared,
                            other => panic!("coord work {other}"),
                        },
                        local_finish_at: f.local_finish_at.map(|t| c.ts(t)),
                        relay: f.relay_outcome_row.map(|present| {
                            crate::evaluate::transcript::RelayedFinish {
                                outcome_row_present: present,
                            }
                        }),
                    };
                    w = declared_work(&records, &ev);
                    out.push((now, EventKind::WorkRead(w.clone())));
                }
                "revived" => {
                    let since = t.finish.as_ref().and_then(|f| f.since).map(|t| c.ts(t));
                    let stamp = finish_stamp(&w, since);
                    out.push((
                        now,
                        EventKind::RevivedRead(revived(&records, t.readable, stamp)),
                    ));
                }
                other => panic!("emit {other}"),
            }
        }
    }
    if let Some(g) = &r.registry {
        let reg = RegistryRecord {
            status: match g.status.as_str() {
                "idle" => RegStatus::Idle,
                "busy" => RegStatus::Busy,
                "shell" => RegStatus::Shell,
                "waiting" => RegStatus::Waiting,
                other => RegStatus::Other(other.to_string()),
            },
            waiting_for: g.waiting_for.clone(),
            status_updated_at: c.ts(g.status_updated_at),
        };
        let stop = g.stop_shells.map(|n| StopPayload {
            shells: n,
            monitors: g.stop_monitors,
            ..Default::default()
        });
        let turn = match g.turn.as_str() {
            "open" => TurnState::Open,
            "ended" => TurnState::Ended {
                at: c.ts(g.turn_end.expect("turn_end")),
                last_compact_end: g.last_compact_end.map(|t| c.ts(t)),
            },
            other => panic!("turn {other}"),
        };
        out.push((
            now,
            EventKind::ActivityRead(activity_from(
                Some(&reg),
                stop.as_ref(),
                &turn,
                0,
                0,
                g.stray_shells,
            )),
        ));
    }
    if let Some(k) = &r.composer {
        let witness = match k.witness.as_str() {
            "empty" => ComposerWitness::Empty,
            "text" => ComposerWitness::Text { bytes: k.bytes },
            "unreadable" => ComposerWitness::Unreadable,
            other => panic!("witness {other}"),
        };
        let countdown_armed = matches!(
            s.parked.value,
            Parked::Limit {
                auto_continue: AutoContinue::Armed { .. },
                ..
            }
        );
        let none: Option<&FunnelDraft> = None;
        out.push((
            now,
            EventKind::InputRead(input_from(None, none, Some(&witness), countdown_armed, now)),
        ));
    }
    if let Some(k) = &r.custody {
        let trees: Vec<TreeProbe> = k.trees.iter().map(tree_probe).collect();
        let coord: Vec<CoordTreeRef> = Vec::new();
        out.push((
            now,
            EventKind::CustodyRead(custody_axis(
                &trees,
                &coord,
                k.discovery_ran,
                &tri(&k.cwd_in_repo),
            )),
        ));
    }
    if let Some(ch) = &r.children {
        let mut table = ProcTable::new(true);
        let mut argv = std::collections::HashMap::new();
        for row in &ch.table {
            table.insert(
                row.pid,
                ProcRow {
                    ppid: row.ppid,
                    image: Some(row.image.clone()),
                    start: Some(row.start),
                },
            );
            if let Some(a) = &row.argv {
                argv.insert(row.pid, Argv::Elements(a.clone()));
            }
        }
        let v = classify_session(Platform::Linux, ch.claude_pid, &table, Some(&argv), &table);
        let kind =
            if v.refusal.is_some() || v.children.iter().any(|x| x.class == ChildClass::Unknown) {
                EventKind::ActivityRead(Activity::Unknown(Unk::new("children", "unknown child")))
            } else {
                let work = v
                    .children
                    .iter()
                    .filter(|x| x.class == ChildClass::Work)
                    .count() as u32;
                EventKind::Background {
                    agents: 0,
                    workflows: 0,
                    shells: work,
                    stray_shells: 0,
                    monitors: 0,
                    mcp_tasks: 0,
                }
            };
        out.push((now, kind));
    }
    if let Some(st) = &r.stray {
        let (mut facts, mut shells) = crate::stray::tests::d2_set();
        match st.add.as_str() {
            "none" => {}
            "cargo_test" => {
                facts.procs.insert(
                    700,
                    crate::stray::StrayProc {
                        ppid: 21033,
                        argv: crate::stray::tool_argv(
                            "cargo test -p qontinui-runner 2>&1 | tail -20",
                        ),
                    },
                );
                facts.procs.insert(
                    701,
                    crate::stray::tests::proc_(700, &["cargo", "test", "-p", "qontinui-runner"]),
                );
                shells.push(700);
            }
            "live_target" => {
                facts.procs.insert(
                    800,
                    crate::stray::tests::proc_(1, &["git", "push", "-u", "origin", "HEAD"]),
                );
            }
            other => panic!("stray add {other}"),
        }
        let (_, strays, _) = crate::stray::tests::strays_of(&facts, &shells);
        out.push((
            now,
            EventKind::Background {
                agents: 0,
                workflows: 0,
                shells: shells.len() as u32,
                stray_shells: strays.len() as u32,
                monitors: 0,
                mcp_tasks: 0,
            },
        ));
    }
    out
}

fn tree_probe(t: &TreeSpec) -> TreeProbe {
    TreeProbe {
        path: t.path.clone(),
        member: match t.member.as_str() {
            "cwd" => TreeMember::Cwd,
            "attributed" => TreeMember::Attributed,
            "touched_primary" => TreeMember::TouchedPrimary,
            other => panic!("member {other}"),
        },
        exists: t.exists,
        is_primary: Probe::Ok(t.primary),
        slot: match t.slot.as_str() {
            "missing" => SlotRead::Missing,
            "unreadable" => SlotRead::Unreadable,
            "other" => SlotRead::OtherSession,
            word => SlotRead::Record {
                wip_state: word.to_string(),
            },
        },
        status: if t.unread {
            Probe::Failed("fixture: not distilled".into())
        } else {
            Probe::Ok(StatusProbe {
                tracked_changes: t.tracked.clone(),
                untracked: t.untracked.clone(),
                served_corpus: vec![],
                listing_nonempty: !t.tracked.is_empty() || !t.untracked.is_empty(),
                stderr_nonempty: false,
            })
        },
        unpushed: Probe::Ok(t.unpushed),
        upstream: match t.upstream.as_str() {
            "none" => UpstreamProbe::None,
            "local" => UpstreamProbe::Local,
            "gone" => UpstreamProbe::Gone,
            other => match other.strip_prefix("remote:") {
                Some(n) => UpstreamProbe::Remote {
                    ahead: Probe::Ok(n.parse().expect("ahead")),
                },
                None => panic!("upstream {other}"),
            },
        },
        patch_landed: match t.patch.as_str() {
            "all" => PatchLanded::AllLanded,
            "not_all" => PatchLanded::NotAll,
            "no_remotes" => PatchLanded::NoRemotes,
            "failed" => PatchLanded::ProbeFailed("fixture".into()),
            other => panic!("patch {other}"),
        },
        dirty: vec![],
        me: None,
        peers: vec![],
        judge_is_known_other: false,
    }
}

// ---------------------------------------------------------------------------
// Running a fixture
// ---------------------------------------------------------------------------

fn action_name(a: &Action) -> &'static str {
    match a {
        Action::Observe { .. } => "observe",
        Action::Continue { .. } => "continue",
        Action::WithdrawFinish => "withdraw_finish",
        Action::Migrate { .. } => "migrate",
        Action::ResumeAt { .. } => "resume_at",
        Action::NotifyOperator { .. } => "notify_operator",
        Action::Report { .. } => "report",
    }
}

fn axis(s: &SessionState, name: &str) -> String {
    match name {
        "hosting" => format!("{:?}", s.hosting.value),
        "activity" => format!("{:?}", s.activity.value),
        "selfcont" => format!("{:?}", s.selfcont.value),
        "parked" => format!("{:?}", s.parked.value),
        "input" => format!("{:?}", s.input.value),
        "work" => format!("{:?}", s.work.value),
        "owned" => format!("{:?}", s.owned.value),
        "custody" => format!("{:?}", s.custody.value),
        "revived" => format!("{:?}", s.revived.value),
        other => panic!("axis {other}"),
    }
}

/// The ways one decision disagrees with its expectation (empty = it agrees).
fn check_expect(step: usize, d: &Decision, s: &SessionState, e: &Expect) -> Vec<String> {
    let mut bad = Vec::new();
    let mut fail = |what: String| bad.push(format!("step {step}: {what}"));
    if let Some(r) = &e.rule {
        if &format!("{:?}", d.rule) != r {
            fail(format!("rule {:?}, expected {r}", d.rule));
        }
    }
    if let Some(a) = &e.action {
        if action_name(&d.action) != a {
            fail(format!("action {:?}, expected {a}", d.action));
        }
    }
    if e.cleared && !clears(d) {
        fail(format!("not cleared: {:?} {:?}", d.action, d.guards));
    }
    let prefixed = |text: String, want: &str| text.starts_with(want);
    if let Some(want) = &e.detection {
        match &d.action {
            Action::Report { detection } if prefixed(format!("{:?}", detection.kind), want) => {}
            other => fail(format!("detection: action {other:?}, expected {want}")),
        }
    }
    if let Some(want) = &e.observe {
        match &d.action {
            Action::Observe { why } if prefixed(format!("{why:?}"), want) => {}
            other => fail(format!("observe: action {other:?}, expected {want}")),
        }
    }
    if let Some(want) = &e.message {
        match &d.action {
            Action::Continue { message, .. } if prefixed(format!("{message:?}"), want) => {}
            other => fail(format!("message: action {other:?}, expected {want}")),
        }
    }
    if let Some(want) = &e.via {
        match &d.action {
            Action::ResumeAt { via, .. } if &format!("{via:?}") == want => {}
            other => fail(format!("via: action {other:?}, expected {want}")),
        }
    }
    if let Some(want) = &e.to {
        match &d.action {
            Action::Migrate { to_account } if to_account == want => {}
            other => fail(format!("to: action {other:?}, expected {want}")),
        }
    }
    let caps = format!("{:?}", d.caps);
    for c in &e.caps {
        if !caps.contains(c.as_str()) {
            fail(format!("caps {caps} lack {c}"));
        }
    }
    for c in &e.no_caps {
        if caps.contains(c.as_str()) {
            fail(format!("caps {caps} carry {c}"));
        }
    }
    if let Some(n) = e.notices {
        if d.notices.len() != n {
            fail(format!(
                "{} notices {:?}, expected {n}",
                d.notices.len(),
                d.notices
            ));
        }
    }
    let notices = format!("{:?}", d.notices);
    for c in &e.notice_has {
        if !notices.contains(c.as_str()) {
            fail(format!("notices {notices} lack {c}"));
        }
    }
    for (name, want) in &e.axes {
        let got = axis(s, name);
        if !got.contains(want.as_str()) {
            fail(format!(
                "axis {name} = {got}, expected it to contain {want}"
            ));
        }
    }
    for (name, banned) in &e.axes_absent {
        let got = axis(s, name);
        if got.contains(banned.as_str()) {
            fail(format!(
                "axis {name} = {got}, expected it NOT to contain {banned}"
            ));
        }
    }
    bad
}

/// One run of a fixture: every step's decision and every disagreement.
struct Run {
    decisions: Vec<Decision>,
    failures: Vec<String>,
    tasks: usize,
    actions: BTreeMap<String, usize>,
}

fn fold_at(s: SessionState, batch: Vec<(Timestamp, EventKind)>, seq: &mut u64) -> SessionState {
    let events: Vec<Event> = batch
        .into_iter()
        .map(|(at, kind)| {
            *seq += 1;
            Event {
                at,
                seq: *seq,
                kind,
            }
        })
        .collect();
    fold(s, &events)
}

fn run_session(
    f: &Fixture,
    session_id: &str,
    shared_notices: &mut BTreeMap<String, Timestamp>,
) -> Run {
    let c = Clock(f.t0_ms.unwrap_or(DEFAULT_T0));
    let t0 = c.ts(0.0);
    let mut s = match f.base.as_str() {
        "closable" => closable_at(t0),
        "unread" => SessionState::unread("sess", t0),
        other => panic!("base {other}"),
    };
    s.session_id = session_id.to_string();
    apply_state(&c, &mut s, &f.state);
    for (k, t) in shared_notices.iter() {
        s.ledger.notices.insert(k.clone(), *t);
    }
    let mut dials = Dials::permissive();
    apply_dials(&c, &mut dials, &f.dials);
    let mut host_caps = host(&f.host);
    let mut items: Vec<ItemSpec> = f.items.clone();
    let mut readers = f.readers.clone();
    let mut seq = 0u64;
    let initial: Vec<(Timestamp, EventKind)> = f.events.iter().map(|e| event(&c, e)).collect();
    s = fold_at(s, initial, &mut seq);
    let mut run = Run {
        decisions: vec![],
        failures: vec![],
        tasks: 0,
        actions: BTreeMap::new(),
    };
    for (n, step) in f.steps.iter().enumerate() {
        let now = c.ts(step.now);
        let batch: Vec<(Timestamp, EventKind)> = step.events.iter().map(|e| event(&c, e)).collect();
        s = fold_at(s, batch, &mut seq);
        if let Some(st) = &step.state {
            apply_state(&c, &mut s, st);
        }
        if let Some(d) = &step.dials {
            apply_dials(&c, &mut dials, d);
        }
        if let Some(h) = &step.host {
            host_caps = host(h);
        }
        if let Some(i) = &step.items {
            items = i.clone();
        }
        if let Some(r) = &step.readers {
            readers = r.clone();
        }
        let reads = reader_events(&c, &readers, &s, now);
        s = fold_at(s, reads, &mut seq);
        if step.refresh {
            refresh(&mut s, now);
        }
        let views: Vec<WorkItemView> = items.iter().map(|i| item(&c, i)).collect();
        let d = decide(&s, &views, &dials, host_caps, now);
        run.failures.extend(check_expect(n, &d, &s, &step.expect));
        *run.actions
            .entry(action_name(&d.action).to_string())
            .or_default() += 1;
        let mut keys: Vec<String> = Vec::new();
        if let Action::NotifyOperator { task } = &d.action {
            keys.push(task.dedupe_key().to_string());
        }
        for cap in &d.caps {
            if let Cap::AlsoNotify(task) = cap {
                keys.push(task.dedupe_key().to_string());
            }
        }
        run.tasks += keys.len();
        for k in keys {
            shared_notices.insert(k.clone(), now);
            s.ledger.notices.insert(k, now);
        }
        run.decisions.push(d);
    }
    run
}

fn row(r: &RowSpec) -> ManifestRow {
    ManifestRow {
        session_id: r.id.clone(),
        mode: mode(&r.mode),
        finished: r.finished,
        effort_above_baseline: r.effort,
        stop_verdict: match r.stop_verdict.as_str() {
            "cleared" => StopVerdict::Cleared,
            "not_cleared" => StopVerdict::NotCleared,
            "untaken" => StopVerdict::Untaken,
            other => panic!("stop verdict {other}"),
        },
        executor_run: r.executor_run,
        close_arm_armed: r.close_arm_armed,
        arrival_after_stamp: r.arrival,
    }
}

fn class_name(c: RestoreClass) -> &'static str {
    match c {
        RestoreClass::R1 => "r1",
        RestoreClass::R2 {
            mode_unknown: true, ..
        } => "r2-unknown",
        RestoreClass::R2 { .. } => "r2",
        RestoreClass::R3 => "r3",
    }
}

fn run_restore(spec: &RestoreSpec) -> Vec<String> {
    let mut bad = Vec::new();
    for a in &spec.authorities {
        let label = a.label.as_deref().map(|l| match l {
            "operator_approved" => Authority::OperatorApproved,
            "operator_prepared" => Authority::OperatorPrepared,
            "agent_run" => Authority::AgentRun,
            other => panic!("label {other}"),
        });
        let auth = derive_authority(&ApprovalProof {
            label,
            answered_approve_for_device_and_build: a.answered,
            consumed_by_previous_boot: a.consumed,
            prepared_build_matches: a.prepared_match,
            readable: a.readable,
        });
        assert_eq!(
            a.expect.len(),
            spec.rows.len(),
            "{}: one class per row",
            a.name
        );
        for (r, want) in spec.rows.iter().zip(&a.expect) {
            let got = class_name(restore_class(&row(r), auth));
            if got != want {
                bad.push(format!("{} row {}: {got}, expected {want}", a.name, r.id));
            }
        }
    }
    bad
}

/// Run the fixture once, under whatever mutations are active on this thread.
fn run(f: &Fixture) -> Run {
    if let Some(l) = &f.ladder {
        return Run {
            decisions: vec![],
            failures: ladder::run_ladder(l),
            tasks: 0,
            actions: BTreeMap::new(),
        };
    }
    if let Some(r) = &f.restore {
        return Run {
            decisions: vec![],
            failures: run_restore(r),
            tasks: 0,
            actions: BTreeMap::new(),
        };
    }
    match &f.fleet {
        None => run_session(f, &format!("{}-{}", f.id, f.cell), &mut BTreeMap::new()),
        Some(fleet) => {
            let mut shared = BTreeMap::new();
            let mut total = Run {
                decisions: vec![],
                failures: vec![],
                tasks: 0,
                actions: BTreeMap::new(),
            };
            for i in 0..fleet.count {
                let r = run_session(f, &format!("{}-{}-{i}", f.id, f.cell), &mut shared);
                total.failures.extend(r.failures);
                total.tasks += r.tasks;
                for (k, v) in r.actions {
                    *total.actions.entry(k).or_default() += v;
                }
                total.decisions.extend(r.decisions);
            }
            if total.tasks != fleet.tasks {
                total.failures.push(format!(
                    "fleet: {} operator tasks, expected {}",
                    total.tasks, fleet.tasks
                ));
            }
            for (k, v) in &fleet.actions {
                let got = total.actions.get(k).copied().unwrap_or(0);
                if got != *v {
                    total
                        .failures
                        .push(format!("fleet: {got} {k}, expected {v}"));
                }
            }
            total
        }
    }
}

fn mutations(names: &[String]) -> Vec<Mutation> {
    names
        .iter()
        .map(|n| n.parse().unwrap_or_else(|e| panic!("{e}")))
        .collect()
}

fn parse(file: &str, json: &str) -> Fixture {
    serde_json::from_str(json).unwrap_or_else(|e| panic!("fixture {file}: {e}"))
}

/// The control, every partner, and every `holds_under` set, for one fixture.
fn check(file: &str) {
    let case = cases::CASES
        .iter()
        .find(|c| c.file == file)
        .unwrap_or_else(|| panic!("no case {file}"));
    let f = parse(file, case.json);
    refuse_vacuous(&f);
    if f.steps.is_empty() && f.restore.is_none() && f.ladder.is_none() {
        panic!(
            "{file}: no decision step is expressible yet: {}",
            f.ignore.as_deref().unwrap_or("(no reason recorded)")
        );
    }
    // The control: the unmutated kernel agrees with every expectation.
    let control = mutation::with(&[], || run(&f));
    assert!(
        control.failures.is_empty(),
        "{file} CONTROL failed:\n  {}",
        control.failures.join("\n  ")
    );
    // Each partner must FAIL the same expectations.
    for p in &f.partners {
        let ms = mutations(&p.mutations);
        let r = mutation::with(&ms, || run(&f));
        assert!(
            !r.failures.is_empty(),
            "{file}: mutation partner {:?} did NOT fail ({}): every expectation still held",
            p.mutations,
            p.why
        );
    }
    // Under each `holds_under` set the guard must still never clear the session.
    for names in &f.holds_under {
        let ms = mutations(names);
        let r = mutation::with(&ms, || run(&f));
        let cleared: Vec<usize> = r
            .decisions
            .iter()
            .enumerate()
            .filter(|(_, d)| clears(d))
            .map(|(i, _)| i)
            .collect();
        assert!(
            cleared.is_empty(),
            "{file}: under {names:?} the session cleared at step(s) {cleared:?}, but each conjunct alone must hold it"
        );
    }
}

/// Refuse a fixture that could pass without checking anything: a step with an
/// empty expectation, a restore spec with no authority, a fleet of none.
fn refuse_vacuous(f: &Fixture) {
    for (i, st) in f.steps.iter().enumerate() {
        let e = &st.expect;
        let empty = e.rule.is_none()
            && e.action.is_none()
            && !e.cleared
            && e.detection.is_none()
            && e.observe.is_none()
            && e.message.is_none()
            && e.via.is_none()
            && e.to.is_none()
            && e.caps.is_empty()
            && e.no_caps.is_empty()
            && e.notices.is_none()
            && e.notice_has.is_empty()
            && e.axes.is_empty()
            && e.axes_absent.is_empty();
        assert!(
            !empty,
            "{}-{} step {i}: an expectation that checks nothing",
            f.id, f.cell
        );
    }
    if let Some(r) = &f.restore {
        assert!(
            !r.authorities.is_empty(),
            "{}-{}: restore with no authority",
            f.id,
            f.cell
        );
        assert!(
            !r.rows.is_empty(),
            "{}-{}: restore with no row",
            f.id,
            f.cell
        );
    }
    if let Some(fl) = &f.fleet {
        assert!(fl.count > 0, "{}-{}: a fleet of 0 sessions", f.id, f.cell);
    }
    if let Some(l) = &f.ladder {
        // A ladder decides no steps, so steps or holds_under on it would be
        // checked against zero decisions.
        assert!(
            f.steps.is_empty() && f.holds_under.is_empty(),
            "{}-{}: a ladder fixture carries steps or holds_under it never runs",
            f.id,
            f.cell
        );
        ladder::refuse_vacuous(&format!("{}-{}", f.id, f.cell), l);
    }
    if let Some(w) = &f.widening {
        assert!(
            !w.reviewed_against.is_empty() && !w.evidence.is_empty(),
            "{}-{}: a widening names what it was reviewed against and its evidence",
            f.id,
            f.cell
        );
    }
}

/// A partner whose conjunct is not in the kernel: not expressible yet.
fn check_deferred(file: &str) {
    let case = cases::CASES
        .iter()
        .find(|c| c.file == file)
        .unwrap_or_else(|| panic!("no case {file}"));
    let f = parse(file, case.json);
    let list: Vec<String> = f
        .deferred_partners
        .iter()
        .map(|d| format!("`{}` (lands in {})", d.mutation, d.lands_in))
        .collect();
    panic!(
        "{file}: mutation partner(s) not expressible in the kernel: {}",
        list.join("; ")
    );
}

pub(crate) struct Case {
    pub file: &'static str,
    pub json: &'static str,
    pub ignore: Option<&'static str>,
    pub deferred_test: bool,
}

// ---------------------------------------------------------------------------
// Meta-tests
// ---------------------------------------------------------------------------

fn fixture_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/conformance")
}

#[test]
fn every_fixture_file_is_a_case_and_every_case_a_file() {
    let mut on_disk: Vec<String> = std::fs::read_dir(fixture_dir())
        .expect("fixtures/conformance exists")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|n| n.ends_with(".json") && n != "MANIFEST.json")
        .map(|n| n.trim_end_matches(".json").to_string())
        .collect();
    on_disk.sort();
    let mut listed: Vec<String> = cases::CASES.iter().map(|c| c.file.to_string()).collect();
    listed.sort();
    assert_eq!(
        on_disk, listed,
        "a fixture file with no case (a silent skip), or a case with no file"
    );
    let mut dedup = listed.clone();
    dedup.dedup();
    assert_eq!(dedup.len(), listed.len(), "a case listed twice");
}

#[test]
fn every_case_parses_and_its_ignore_matches_the_test_attribute() {
    for c in cases::CASES {
        let f = parse(c.file, c.json);
        assert_eq!(
            f.ignore.as_deref(),
            c.ignore,
            "{}: the fixture's `ignore` and its test's #[ignore] reason differ",
            c.file
        );
        assert!(
            c.file.starts_with(&f.id),
            "{}: the file name does not start with the fixture id {}",
            c.file,
            f.id
        );
        assert!(
            !f.title.is_empty() && !f.cell.is_empty(),
            "{}: title and cell",
            c.file
        );
        for p in &f.partners {
            mutations(&p.mutations);
        }
        for h in &f.holds_under {
            mutations(h);
        }
        assert_eq!(
            !f.deferred_partners.is_empty(),
            c.deferred_test,
            "{}: a deferred partner needs its own #[ignore]d test, and only then",
            c.file
        );
    }
}

#[test]
fn every_live_fixture_has_a_mutation_partner() {
    for c in cases::CASES {
        let f = parse(c.file, c.json);
        refuse_vacuous(&f);
        if f.ignore.is_some() {
            continue;
        }
        // A deferred partner is not one: nothing in it can fail today.
        assert!(
            !f.partners.is_empty(),
            "{}: no live (non-deferred) mutation partner (a test that cannot fail is worthless)",
            c.file
        );
        assert!(
            !f.steps.is_empty() || f.restore.is_some() || f.ladder.is_some(),
            "{}: a live fixture with no decision step",
            c.file
        );
    }
}

#[test]
fn every_fixture_records_its_source_and_the_manifest_lists_it() {
    let manifest: Value =
        serde_json::from_str(include_str!("../fixtures/conformance/MANIFEST.json"))
            .expect("MANIFEST.json parses");
    let listed = manifest["fixtures"].as_object().expect("MANIFEST fixtures");
    for c in cases::CASES {
        let f = parse(c.file, c.json);
        let kind = f.source["kind"].as_str().unwrap_or_default();
        assert!(
            ["measured", "synthetic", "experiment"].contains(&kind),
            "{}: source.kind {kind:?}",
            c.file
        );
        assert!(
            listed.contains_key(c.file),
            "{}: not in MANIFEST.json",
            c.file
        );
        if kind == "synthetic" {
            assert!(
                f.source["row"].as_str().is_some_and(|r| !r.is_empty()),
                "{}: a synthetic fixture carries the §3.6 row text it encodes",
                c.file
            );
        } else {
            let files = f.source["files"].as_array().expect("source.files");
            assert!(
                !files.is_empty(),
                "{}: a measured/experiment fixture names its files",
                c.file
            );
        }
    }
}

#[test]
fn every_mutation_is_exercised_by_some_partner() {
    let mut used: Vec<Mutation> = Vec::new();
    for c in cases::CASES {
        let f = parse(c.file, c.json);
        if f.ignore.is_some() {
            continue;
        }
        for p in &f.partners {
            used.extend(mutations(&p.mutations));
        }
        for h in &f.holds_under {
            used.extend(mutations(h));
        }
    }
    // The property suite's partners (Phase 39) exercise sites no fixture names.
    used.extend(
        crate::properties::PARTNERS
            .iter()
            .flat_map(|p| p.iter().copied()),
    );
    let unused: Vec<&Mutation> = mutation::ALL.iter().filter(|m| !used.contains(m)).collect();
    assert!(
        unused.is_empty(),
        "mutation sites no live fixture exercises: {unused:?}"
    );
}

#[test]
fn mutations_are_thread_local_and_restored() {
    assert!(!mutation::mutated(Mutation::DropG2));
    mutation::with(&[Mutation::DropG2], || {
        assert!(mutation::mutated(Mutation::DropG2));
        let other = std::thread::spawn(|| mutation::mutated(Mutation::DropG2))
            .join()
            .expect("thread");
        assert!(!other, "a mutation leaked to another thread");
    });
    assert!(!mutation::mutated(Mutation::DropG2));
}
