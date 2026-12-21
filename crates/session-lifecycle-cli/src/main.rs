//! `qontinui-lifecycle`: the interim session-lifecycle host CLI (lifecycle
//! plan Phase 40). Shadow by default: the one subcommand that writes
//! (`paste send`) does nothing without `--act`.
//!
//! - `witness <terminal-id>` — the composer witness for one pane, as JSON.
//! - `allowlist check` — the running build's I1 match, as JSON.
//! - `paste check <terminal-id>` — lane L-c's five-conjunct admission for one
//!   pane, plus I1's `paste` admission for its cell (read-only).
//! - `paste send <terminal-id> --text T [--act]` — the registry-gated paste.
//! - `own-tasks [--claude-pid N]` — a session's live background tasks.
//! - `exit <terminal-id> [--act]` — the typed exit (architecture §4.3).
//! - `residue <terminal-id> [--act]` — clear this host's own `/exit` residue.
//! - `revive <session-id> [--act]` — the revival remedy.
//! - `drafts sweep` — delete rescued drafts past the 14-day retention.
//! - `lease take|renew|release --prepare-id <id>` — the restart executor's
//!   session-scope leases on every live session, each under its owning tenant.
//! - `verdict --at-stop <prepare_id>` — the close guard over every finished
//!   session at a restart's stop, stamped with what each verdict read; drafts
//!   are snapshotted owner-only. Read-only toward the runner and coord.
//! - `run [--act]` — the SHADOW run loop: every 2 min, per live pane, decide
//!   and journal; invokes no actuator whatever `--act` says (Phase 49 arms
//!   them), and exits 0 at a safe point after 6 days or on SIGINT/SIGTERM.
//!
//! Every `--act` is journal-then-lease: its intent is journaled, then coord's
//! session-scope lease is taken under the tenant that owns the session
//! (lifecycle plan Phase 26), and without a grant nothing is written to a
//! pane. The coord credentials are staged by qontinui-claude-config's
//! `coord-tenant-credential.sh` (`--ctc-lib`, or `$QONTINUI_CTC_LIB`), one per
//! `--tenant` or per binding of this device, with the anonymous mint off.
//!
//! The host OS in every cell key is the RUNNER's (`/settings/device-info`),
//! never this binary's compile target; a runner whose OS cannot be read, or
//! is not this host's, is refused where this host's `/proc` would be read.
//!
//! Exit codes: 0 a reading was printed (an Unknown reading is still a
//! reading) or, for `own-tasks`, no live background task; 2 usage error
//! (clap's own); `own-tasks`: 3 a live task refuses the finish, 4 UNKNOWN;
//! `paste send`: 3 refused (a gate named), 4 the runner's OS is unprovable or
//! not this host's, 5 the door failed after admission. `exit`, `residue` and
//! `revive` use the same: 3 refused (shadow reports 0), 4 host unprovable, 5 a
//! step failed after the pane was touched. `lease`: 0 every live session
//! leased (or released), 3 some session's tenant is unproven (listed, not
//! leased), 5 a door failure or a lease the verb expected was not held (a
//! `renew` that had to make a new row, a `release` that found none; the
//! session's `not_held` outcome names which). `verdict --at-stop`: 0 every
//! finished session cleared (or none is finished), 3 at least one
//! `not_cleared`, 5 the session list could not be read, 2 a bad prepare id.
//! `run`: 0 at a safe point (window elapsed or stop requested), 5 the journal
//! could not be opened (nothing is decided without one).

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;

use session_lifecycle_cli::act::doors::{HostDoors, PaneDoors};
use session_lifecycle_cli::act::exit::{admit_exit, ExitRun};
use session_lifecycle_cli::act::journal::Journal;
use session_lifecycle_cli::act::paste as act_paste;
use session_lifecycle_cli::act::remedy;
use session_lifecycle_cli::act::residue::ResidueRun;
use session_lifecycle_cli::adapters::proc::Proc;
use session_lifecycle_cli::build_id::{
    admitted, build_match, host_caps, retirement, Admit, Allowlist, Ancestry, CellKey, HostOs,
    Hosting, Launch, Provenance, R3_COMMIT,
};
use session_lifecycle_cli::coord::credential::{stage_all, CtcShim, Staged};
use session_lifecycle_cli::coord::http::{coord_base, CoordHttp, UreqCoord};
use session_lifecycle_cli::coord::lease::{restart_label, restart_lease, CoordLease, LeaseOp};
use session_lifecycle_cli::coord::CoordPosters;
use session_lifecycle_cli::own_tasks::own_tasks;
use session_lifecycle_cli::paste::check as paste_check;
use session_lifecycle_cli::run::host::{install_stop_handler, HostRunReads, WallClock};
use session_lifecycle_cli::run::{
    run_loop, RecordSink, RunConfig, ACTUATORS_ARM_PHASE, CREDENTIAL_REFRESH_MS, RUN_WINDOW_MS,
    TICK_INTERVAL_MS,
};
use session_lifecycle_cli::runner::{Runner, DEFAULT_PORT};
use session_lifecycle_cli::verdict::host::HostReads;
use session_lifecycle_cli::verdict::{run_at_stop, CoordPendingCount, DraftRescuer};
use session_lifecycle_cli::witness::{echo_confirmed, read_pane};

#[derive(Parser)]
#[command(
    name = "qontinui-lifecycle",
    version,
    about = "The interim session-lifecycle host"
)]
struct Cli {
    /// The runner's loopback port (always dialled as 127.0.0.1).
    #[arg(long, global = true, default_value_t = DEFAULT_PORT)]
    port: u16,
    /// qontinui-claude-config's `scripts/lib/coord-tenant-credential.sh`, the
    /// one credential door (default `$QONTINUI_CTC_LIB`). Unset, no coord
    /// credential is staged and every lease refuses.
    #[arg(long, global = true)]
    ctc_lib: Option<std::path::PathBuf>,
    /// A tenant to stage a coord bearer for (repeatable). Default: every
    /// tenant this device is bound to.
    #[arg(long = "tenant", global = true)]
    tenants: Vec<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum LeaseVerb {
    Take,
    Renew,
    Release,
}

#[derive(Subcommand)]
enum Command {
    /// Read one pane's composer: Clear, Draft or Unknown, with the reason.
    Witness {
        /// The pane's terminal id (as `GET /terminals` lists it).
        terminal_id: String,
    },
    /// The I1 allow-list.
    Allowlist {
        #[command(subcommand)]
        command: AllowlistCommand,
    },
    /// The registry-gated paste (lane L-c).
    Paste {
        #[command(subcommand)]
        command: PasteCommand,
    },
    /// Close one pane with the typed exit (shadow unless `--act`).
    Exit {
        terminal_id: String,
        #[arg(long)]
        act: bool,
        /// Where the journal lives (default `~/.qontinui/lifecycle`).
        #[arg(long)]
        lifecycle_dir: Option<std::path::PathBuf>,
    },
    /// Clear this host's own `/exit` residue from one pane (shadow unless
    /// `--act`). Run it before any other action on a relaunched pane.
    Residue {
        terminal_id: String,
        #[arg(long)]
        act: bool,
        #[arg(long)]
        lifecycle_dir: Option<std::path::PathBuf>,
    },
    /// Revive one session whose close should not have happened.
    Revive {
        session_id: String,
        #[arg(long)]
        act: bool,
        #[arg(long)]
        lifecycle_dir: Option<std::path::PathBuf>,
    },
    /// Rescued-draft housekeeping.
    Drafts {
        #[command(subcommand)]
        command: DraftsCommand,
    },
    /// The restart executor's session-scope leases on every live session.
    Lease {
        #[arg(value_enum)]
        op: LeaseVerb,
        /// The restart's opaque prepare stamp (the lease label is
        /// `restart-<prepare_id>`).
        #[arg(long)]
        prepare_id: String,
    },
    /// The at-stop verdict over every finished session on the device.
    Verdict {
        /// The restart's opaque prepare stamp (validated as the lease label
        /// `restart-<prepare_id>` is, before any read).
        #[arg(long = "at-stop")]
        prepare_id: String,
        /// Where rescued drafts go (default `~/.qontinui/lifecycle`).
        #[arg(long)]
        lifecycle_dir: Option<std::path::PathBuf>,
    },
    /// The shadow run loop: decide every live pane every 2 minutes and
    /// journal it. Invokes no actuator.
    Run {
        /// Accepted, and arms NOTHING: until Phase 49 a would-act decision is
        /// journaled as suppressed either way.
        #[arg(long)]
        act: bool,
        /// Where the journal lives (default `~/.qontinui/lifecycle`).
        #[arg(long)]
        lifecycle_dir: Option<std::path::PathBuf>,
    },
    /// This session's live background tasks, classified by the kernel.
    OwnTasks {
        /// The `claude` to read; default: the nearest `claude` ancestor of
        /// this process (the session that called it).
        #[arg(long)]
        claude_pid: Option<u32>,
    },
}

#[derive(Subcommand)]
enum DraftsCommand {
    /// Delete rescued drafts older than 14 days.
    Sweep {
        #[arg(long)]
        lifecycle_dir: Option<std::path::PathBuf>,
        #[arg(long)]
        act: bool,
    },
}

#[derive(Subcommand)]
enum PasteCommand {
    /// Evaluate the five conjuncts for one pane and report; writes nothing.
    Check {
        terminal_id: String,
        /// Remove ONE conjunct from the conjunction (a measurement; a
        /// decision with a drop never admits a send).
        #[arg(long, value_parser = ["registry", "composer", "countdown", "queued_notice", "activity"])]
        drop: Option<String>,
        /// Where the Stop-hook capture writes `<session>.jsonl`.
        #[arg(long)]
        stopcap: Option<std::path::PathBuf>,
    },
    /// Paste `--text` (framed) into one pane, when admitted. Shadow unless
    /// `--act`.
    Send {
        terminal_id: String,
        #[arg(long)]
        text: String,
        #[arg(long)]
        act: bool,
        #[arg(long)]
        stopcap: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum AllowlistCommand {
    /// Read `/health` and report whether the running build is on the list,
    /// and, given a cell, which actions that cell is admitted for.
    Check(CellArgs),
}

#[derive(Args)]
struct CellArgs {
    /// The pane's Claude Code version (e.g. 2.1.332).
    #[arg(long)]
    cc_version: Option<String>,
    #[arg(long, value_enum)]
    launch: Option<LaunchArg>,
    #[arg(long, value_enum)]
    hosting: Option<HostingArg>,
}

#[derive(Clone, Copy, ValueEnum)]
enum LaunchArg {
    Direct,
    Bash,
}

#[derive(Clone, Copy, ValueEnum)]
enum HostingArg {
    InProcess,
    Holder,
}

fn print(v: &serde_json::Value) {
    match serde_json::to_string_pretty(v) {
        Ok(s) => println!("{s}"),
        Err(e) => println!("{{\"error\": \"unserializable report: {e}\"}}"),
    }
}

fn witness(runner: &Runner, terminal_id: &str) {
    let pane = read_pane(runner, terminal_id);
    let echo = echo_confirmed(&pane.reading);
    print(&json!({
        "terminal_id": pane.terminal_id,
        "state": pane.reading.state,
        "reason": pane.reading.reason,
        "kernel_witness": format!("{:?}", pane.reading.composer_witness()),
        "exit_echo": echo,
        "cols": pane.cols,
        "rows": pane.rows,
        "bytes": pane.bytes,
        "reading": pane.reading,
    }));
}

fn allowlist_check(runner: &Runner, cell: &CellArgs) {
    let list = Allowlist::compiled();
    let (health_error, prov) = match runner.health() {
        Ok(h) => (None, Provenance::from_health(&h)),
        Err(e) => (Some(e.to_string()), None),
    };
    let build = build_match(prov.as_ref(), &list);
    // The runner's OS, not this binary's compile target. Unreadable or
    // unrecognised is `None`, which matches no cell.
    let (host_os, host_os_error) = match runner.host_os() {
        Ok(os) => (os, None),
        Err(e) => (None, Some(e.to_string())),
    };
    let key = CellKey {
        host_os,
        cc_version: cell.cc_version.clone(),
        launch: cell.launch.map(|l| match l {
            LaunchArg::Direct => Launch::Direct,
            LaunchArg::Bash => Launch::Bash,
        }),
        hosting: cell.hosting.map(|h| match h {
            HostingArg::InProcess => Hosting::InProcess,
            HostingArg::Holder => Hosting::Holder,
        }),
    };
    let actions: Vec<_> = [Admit::Close, Admit::Witness, Admit::Paste]
        .into_iter()
        .map(|a| {
            let adm = admitted(&build, &key, a, &list);
            let caps = host_caps(&build, &key, &[a], &list);
            json!({
                "action": a,
                "admission": adm,
                "host_caps": {
                    "build_allowlisted": caps.build_allowlisted,
                    "cell_allowlisted": caps.cell_allowlisted,
                },
            })
        })
        .collect();
    // The kernel's one cell bit for a decision that may take every action.
    let all = host_caps(
        &build,
        &key,
        &[Admit::Close, Admit::Witness, Admit::Paste],
        &list,
    );
    print(&json!({
        "runner": runner.base(),
        "health_error": health_error,
        "host_os_source": "runner /settings/device-info",
        "host_os_error": host_os_error,
        "provenance": prov,
        "build": build,
        "cell": key,
        "actions": actions,
        "host_caps_all_actions": {
            "build_allowlisted": all.build_allowlisted,
            "cell_allowlisted": all.cell_allowlisted,
        },
        // No ancestry is computed here: with R3_COMMIT absent the verdict is
        // report-only whatever the answer would be.
        "retirement": retirement(R3_COMMIT, Ancestry::Unknown),
        "allowlist_entries": list.entries.len(),
    }));
}

/// The runner's OS must be provable and be this host's: the pane pids and
/// config paths read below are this host's.
fn same_host(runner: &Runner) -> Result<HostOs, String> {
    let os = runner
        .host_os()
        .map_err(|e| format!("the runner's OS is unprovable: {e}"))?
        .ok_or_else(|| "the runner reports an OS no cell was measured on".to_string())?;
    if Some(os) != HostOs::current() {
        return Err(format!(
            "the runner is on {os:?} but this binary runs on {:?}: its panes' pids are not readable here",
            HostOs::current()
        ));
    }
    Ok(os)
}

fn home() -> Option<String> {
    std::env::var("HOME").ok().filter(|h| !h.is_empty())
}

fn default_stopcap(arg: &Option<std::path::PathBuf>) -> std::path::PathBuf {
    arg.clone().unwrap_or_else(|| {
        std::path::Path::new(&home().unwrap_or_default()).join(".qontinui/lifecycle/stopcap")
    })
}

/// I1's `paste` admission for the cell a check read, against the running build.
fn paste_admission(
    runner: &Runner,
    host_os: HostOs,
    c: &session_lifecycle_cli::paste::Check,
) -> session_lifecycle_cli::build_id::Admission {
    admission(runner, host_os, &c.facts, Admit::Paste)
}

/// I1's admission of `action` for the cell `facts` read, against the running
/// build.
fn admission(
    runner: &Runner,
    host_os: HostOs,
    facts: &session_lifecycle_cli::paste::PaneFacts,
    action: Admit,
) -> session_lifecycle_cli::build_id::Admission {
    let list = Allowlist::compiled();
    let prov = runner
        .health()
        .ok()
        .and_then(|h| Provenance::from_health(&h));
    let build = build_match(prov.as_ref(), &list);
    let key = CellKey {
        host_os: Some(host_os),
        cc_version: facts.cc_version.clone(),
        launch: facts.launch,
        hosting: facts.hosting,
    };
    admitted(&build, &key, action, &list)
}

/// `--lifecycle-dir`, else `$HOME/.qontinui/lifecycle`. With neither, no path:
/// a journal under the working directory would hide a debt from every other
/// invocation.
fn lifecycle_dir(arg: &Option<std::path::PathBuf>) -> Result<std::path::PathBuf, String> {
    match (arg, home()) {
        (Some(d), _) => Ok(d.clone()),
        (None, Some(h)) => Ok(std::path::Path::new(&h).join(".qontinui/lifecycle")),
        (None, None) => Err("HOME is unset and no --lifecycle-dir was given".into()),
    }
}

/// `<device>` for the journal's file name: the runner's own device id.
fn device_id(runner: &Runner) -> Result<String, String> {
    runner
        .device_id()
        .map_err(|e| format!("the runner's device id is unreadable: {e}"))
}

/// What the coord adapter needs from the command line.
struct CoordArgs {
    ctc_lib: Option<std::path::PathBuf>,
    tenants: Vec<String>,
}

impl CoordArgs {
    fn http(&self) -> Result<UreqCoord, String> {
        UreqCoord::new(&coord_base()?)
    }

    /// Stage one bearer per tenant through the ccfg library.
    fn stage(&self) -> Result<Staged, String> {
        let lib = self
            .ctc_lib
            .clone()
            .or_else(|| std::env::var_os("QONTINUI_CTC_LIB").map(std::path::PathBuf::from))
            .ok_or_else(|| {
                "no credential library: pass --ctc-lib or set QONTINUI_CTC_LIB to qontinui-claude-config's scripts/lib/coord-tenant-credential.sh".to_string()
            })?;
        let shim = CtcShim {
            lib,
            coord_base: coord_base()?,
        };
        stage_all(&shim, &self.tenants)
    }
}

/// A lease that refuses every acquire with `why`, for a run whose coord
/// client could not be built.
struct NoCoord(String);

impl CoordHttp for NoCoord {
    fn call(
        &self,
        _m: session_lifecycle_cli::coord::http::Method,
        _p: &str,
        _b: &session_lifecycle_cli::coord::credential::Bearer,
        _body: Option<&serde_json::Value>,
    ) -> Result<session_lifecycle_cli::coord::http::Answer, session_lifecycle_cli::runner::DoorError>
    {
        Err(session_lifecycle_cli::runner::DoorError::Refused(
            self.0.clone(),
        ))
    }
}

fn coord_http(args: &CoordArgs) -> Box<dyn CoordHttp> {
    match args.http() {
        Ok(h) => Box::new(h),
        Err(e) => Box::new(NoCoord(e)),
    }
}

fn lease_command(runner: &Runner, args: &CoordArgs, verb: LeaseVerb, prepare_id: &str) -> i32 {
    let op = match verb {
        LeaseVerb::Take => LeaseOp::Take,
        LeaseVerb::Renew => LeaseOp::Renew,
        LeaseVerb::Release => LeaseOp::Release,
    };
    let http = coord_http(args);
    let staged = args.stage();
    let r = restart_lease(
        op,
        prepare_id,
        http.as_ref(),
        runner,
        staged.as_ref().map_err(Clone::clone),
        session_lifecycle_cli::paste::now_ms() / 1000,
    );
    print(&json!(r));
    r.exit_code
}

fn verdict_command(
    runner: &Runner,
    coord: &CoordArgs,
    prepare_id: &str,
    dir: &Option<std::path::PathBuf>,
) -> i32 {
    // Refused before any read, credential staging included.
    if let Err(e) = restart_label(prepare_id) {
        print(&json!({"prepare_id": prepare_id, "error": e, "exit_code": 2}));
        return 2;
    }
    let proc = Proc::linux();
    let http = coord_http(coord);
    let staged = coord.stage();
    let reads = HostReads::new(
        runner,
        &proc,
        http.as_ref(),
        &staged,
        same_host(runner).map(|_| ()),
        home(),
    );
    let rescuer = DraftRescuer {
        lifecycle_dir: lifecycle_dir(dir),
        now_unix: paste_now_secs(),
    };
    let m = run_at_stop(
        prepare_id,
        &reads,
        &CoordPendingCount,
        &rescuer,
        session_lifecycle_cli::paste::now_ms(),
    );
    print(&json!(m));
    m.exit_code
}

fn run_command(
    runner: &Runner,
    coord: &CoordArgs,
    act: bool,
    dir: &Option<std::path::PathBuf>,
) -> i32 {
    let journal = match open_journal(runner, dir) {
        Ok(j) => j,
        Err(e) => {
            print(
                &json!({"error": format!("the journal could not be opened; nothing is decided without one: {e}"), "exit_code": 5}),
            );
            return 5;
        }
    };
    let proc = Proc::linux();
    let http = coord_http(coord);
    // The run reads coord through HostRunReads, which stages the bearers at
    // the first tick and re-stages them every 30 min or after a 401. This
    // handle's own coord reads (the at-stop drain) are never called by the
    // run loop, so it is given no credential at all.
    let no_staged: Result<session_lifecycle_cli::coord::credential::Staged, String> = Err(
        "the run loop reads coord through its own re-staged credentials, not this handle".into(),
    );
    let host = HostReads::new(
        runner,
        &proc,
        http.as_ref(),
        &no_staged,
        same_host(runner).map(|_| ()),
        home(),
    )
    .with_required(&[Admit::Close, Admit::Witness, Admit::Paste]);
    let stage = || coord.stage();
    let reads = HostRunReads::new(runner, &host, http.as_ref(), &stage);
    let stop_handler = install_stop_handler();
    let cfg = RunConfig { act_requested: act };
    let run_id = format!("{}-{}", paste_now_secs(), std::process::id());
    let start = json!({
        "run_id": run_id,
        "act_requested": act,
        "actuators_armed": false,
        "acts_suppressed_until_phase": ACTUATORS_ARM_PHASE,
        "tick_interval_ms": TICK_INTERVAL_MS,
        "run_window_ms": RUN_WINDOW_MS,
        "credential_refresh_ms": CREDENTIAL_REFRESH_MS,
        "stop_handler": stop_handler.as_ref().map(|()| "installed").map_err(Clone::clone),
    });
    if act {
        eprintln!("qontinui-lifecycle run: --act is set, but the actuators are unarmed until Phase {ACTUATORS_ARM_PHASE}; every act is suppressed and journaled");
    }
    if let Err(e) = RecordSink::append(
        &journal,
        paste_now_secs(),
        "run.start",
        &format!("run-{run_id}"),
        None,
        None,
        start.clone(),
    ) {
        print(
            &json!({"error": format!("the journal refused the run's start record: {e}"), "exit_code": 5}),
        );
        return 5;
    }
    print(&start);
    let mut on_tick = |r: &session_lifecycle_cli::run::TickReport| match serde_json::to_string(r) {
        Ok(s) => println!("{s}"),
        Err(e) => println!("{{\"error\": \"unserializable tick report: {e}\"}}"),
    };
    let exit = run_loop(
        cfg,
        &run_id,
        &reads,
        &CoordPosters,
        &journal,
        &WallClock,
        &mut on_tick,
    );
    // A failed stop record is reported, not escalated: the loop already
    // stopped at a safe point with every decision journaled, and the stop
    // record is a bookkeeping marker (a reader of the journal sees the last
    // tick's records either way). Exit stays 0 so a supervisor does not read a
    // completed six-day run as a crash.
    let stop_record = match RecordSink::append(
        &journal,
        paste_now_secs(),
        "run.stop",
        &format!("run-{run_id}"),
        None,
        None,
        json!(exit),
    ) {
        Ok(()) => json!("journaled"),
        Err(e) => json!({"state": "not_journaled", "error": e}),
    };
    let mut out = json!(exit);
    out["stop_record"] = stop_record;
    print(&out);
    exit.exit_code
}

fn op_id(prefix: &str) -> String {
    format!("{prefix}-{}-{}", paste_now_secs(), std::process::id())
}

fn paste_now_secs() -> i64 {
    session_lifecycle_cli::paste::now_ms() / 1000
}

fn open_journal(runner: &Runner, dir: &Option<std::path::PathBuf>) -> Result<Journal, String> {
    let device = device_id(runner)?;
    Journal::at(&lifecycle_dir(dir)?, &device).map_err(|e| e.to_string())
}

fn facts_of(
    runner: &Runner,
    proc: &Proc,
    terminal_id: &str,
) -> Result<session_lifecycle_cli::paste::PaneFacts, String> {
    paste_check(
        runner,
        terminal_id,
        proc,
        &default_stopcap(&None),
        home().as_deref(),
        None,
    )
    .map(|c| c.facts)
}

fn exit_command(
    runner: &Runner,
    coord: &CoordArgs,
    terminal_id: &str,
    act: bool,
    dir: &Option<std::path::PathBuf>,
) -> i32 {
    let host_os = match same_host(runner) {
        Ok(os) => os,
        Err(e) => {
            print(&json!({"refused": "host", "reason": e}));
            return 4;
        }
    };
    let proc = Proc::linux();
    let facts = match facts_of(runner, &proc, terminal_id) {
        Ok(f) => f,
        Err(e) => {
            print(&json!({"error": e}));
            return 2;
        }
    };
    let i1 = admission(runner, host_os, &facts, Admit::Close);
    let doors = HostDoors {
        runner,
        proc: &proc,
    };
    let composer = doors.read_pane(terminal_id).reading;
    let admitted = match admit_exit(terminal_id, &i1, &composer) {
        Ok(a) => a,
        Err(r) => {
            print(&json!({"closed": false, "refused": r, "i1": i1}));
            return 3;
        }
    };
    if !act {
        print(&json!({"closed": false, "shadow": true, "would_close": true, "i1": i1}));
        return 0;
    }
    let journal = match open_journal(runner, dir) {
        Ok(j) => j,
        Err(e) => {
            print(&json!({"closed": false, "refused": {"by": "journal", "reason": e}}));
            return 3;
        }
    };
    let http = coord_http(coord);
    let lease = CoordLease::new(http.as_ref(), runner, || coord.stage());
    let run = ExitRun {
        doors: &doors,
        lease: &lease,
        journal: &journal,
    };
    let out = run.typed_exit(admitted, &op_id("exit"));
    print(
        &json!({"result": out, "journal": journal.path(), "lease_release_failures": *lease.release_failures.borrow()}),
    );
    match out {
        session_lifecycle_cli::act::exit::Outcome::Closed { .. } => 0,
        session_lifecycle_cli::act::exit::Outcome::Refused(_) => 3,
        session_lifecycle_cli::act::exit::Outcome::Failed { .. } => 5,
    }
}

fn residue_command(
    runner: &Runner,
    coord: &CoordArgs,
    terminal_id: &str,
    act: bool,
    dir: &Option<std::path::PathBuf>,
) -> i32 {
    if let Err(e) = same_host(runner) {
        print(&json!({"refused": "host", "reason": e}));
        return 4;
    }
    let journal = match open_journal(runner, dir) {
        Ok(j) => j,
        Err(e) => {
            print(&json!({"refused": {"by": "journal", "reason": e}}));
            return 3;
        }
    };
    let proc = Proc::linux();
    let doors = HostDoors {
        runner,
        proc: &proc,
    };
    if !act {
        let owed = journal
            .read()
            .map(|h| session_lifecycle_cli::act::residue::open_typings(&h.entries, terminal_id));
        print(&json!({"shadow": true, "owed": owed.map_err(|e| e.to_string())}));
        return 0;
    }
    let http = coord_http(coord);
    let lease = CoordLease::new(http.as_ref(), runner, || coord.stage());
    let run = ResidueRun {
        doors: &doors,
        lease: &lease,
        journal: &journal,
    };
    let r = run.recover(terminal_id, &op_id("residue"));
    print(&json!({"result": r, "lease_release_failures": *lease.release_failures.borrow()}));
    use session_lifecycle_cli::act::residue::Recovery;
    match r {
        Recovery::NothingOwed | Recovery::Cleared { .. } | Recovery::Absent { .. } => 0,
        Recovery::LeftInPlace { .. } | Recovery::Refused { .. } => 3,
        Recovery::Failed { .. } => 5,
    }
}

fn revive_command(
    runner: &Runner,
    coord: &CoordArgs,
    session_id: &str,
    act: bool,
    dir: &Option<std::path::PathBuf>,
) -> i32 {
    if !act {
        print(&json!({"shadow": true, "would_revive": session_id}));
        return 0;
    }
    // The liveness gate reads the panes' `claude` processes: the runner must
    // be on this host.
    if let Err(e) = same_host(runner) {
        print(&json!({"refused": "host", "reason": e}));
        return 4;
    }
    let journal = match open_journal(runner, dir) {
        Ok(j) => j,
        Err(e) => {
            print(&json!({"refused": {"by": "journal", "reason": e}}));
            return 3;
        }
    };
    let proc = Proc::linux();
    let doors = HostDoors {
        runner,
        proc: &proc,
    };
    let home = home();
    let sessions = remedy::HostSessions {
        runner,
        proc: &proc,
        home: home.as_deref(),
    };
    // The remedy's message rides lane L-c after the resume, behind its own
    // admission; this CLI has no message to deliver yet.
    let http = coord_http(coord);
    // Revive leases a Claude session that is not live: no open pane record
    // names it, so the lease joins straight from the Claude id.
    let lease = CoordLease::new(http.as_ref(), runner, || coord.stage()).keyed_by_claude_session();
    let r = remedy::revive(
        &sessions,
        &doors,
        &lease,
        &journal,
        session_id,
        &op_id("revive"),
        || Err("no message supplied".into()),
    );
    print(&json!({"result": r}));
    if r.failure.is_some() {
        if r.finish_undone || r.resumed {
            5
        } else {
            3
        }
    } else {
        0
    }
}

fn drafts_sweep(dir: &Option<std::path::PathBuf>, act: bool) -> i32 {
    let dir = match lifecycle_dir(dir) {
        Ok(d) => d,
        Err(e) => {
            print(&json!({"refused": {"by": "input", "reason": e}}));
            return 3;
        }
    };
    if !act {
        print(
            &json!({"shadow": true, "note": "deletes rescued drafts older than 14 days with --act"}),
        );
        return 0;
    }
    let removed = remedy::sweep_drafts(&dir, paste_now_secs());
    print(&json!({"removed": removed}));
    0
}

fn paste_command(runner: &Runner, cmd: &PasteCommand) -> i32 {
    let host_os = match same_host(runner) {
        Ok(os) => os,
        Err(e) => {
            print(&json!({"refused": "host", "reason": e}));
            return 4;
        }
    };
    let proc = Proc::linux();
    match cmd {
        PasteCommand::Check {
            terminal_id,
            drop,
            stopcap,
        } => {
            match paste_check(
                runner,
                terminal_id,
                &proc,
                &default_stopcap(stopcap),
                home().as_deref(),
                drop.as_deref(),
            ) {
                Ok(c) => {
                    let i1 = paste_admission(runner, host_os, &c);
                    print(
                        &json!({"check": c, "i1": i1, "would_send": c.decision.admit && c.decision.dropped.is_none() && i1.admitted}),
                    );
                    0
                }
                Err(e) => {
                    print(&json!({"error": e}));
                    2
                }
            }
        }
        PasteCommand::Send {
            terminal_id,
            text,
            act,
            stopcap,
        } => {
            let stopcap = default_stopcap(stopcap);
            let read = || {
                paste_check(
                    runner,
                    terminal_id,
                    &proc,
                    &stopcap,
                    home().as_deref(),
                    None,
                )
            };
            let first = match read() {
                Ok(c) => c,
                Err(e) => {
                    print(&json!({"error": e}));
                    return 2;
                }
            };
            let i1 = paste_admission(runner, host_os, &first);
            let admitted = match act_paste::admit(&first, &i1) {
                Ok(a) => a,
                Err(r) => {
                    print(&json!({"sent": false, "refused": r, "check": first}));
                    return 3;
                }
            };
            if let Err(r) = act_paste::framed(text) {
                print(&json!({"sent": false, "refused": r}));
                return 3;
            }
            if !act {
                print(&json!({"sent": false, "shadow": true, "would_send": true, "check": first}));
                return 0;
            }
            // Same-instant re-read: the pane must still admit, as the same
            // session, immediately before the door is called.
            let again = match read() {
                Ok(c) => c,
                Err(e) => {
                    print(&json!({"sent": false, "error": e}));
                    return 2;
                }
            };
            let same_session = again.facts.session_id.is_some()
                && again.facts.session_id == first.facts.session_id;
            let i1b = paste_admission(runner, host_os, &again);
            let re = act_paste::admit(&again, &i1b);
            if !same_session || re.is_err() {
                print(
                    &json!({"sent": false, "refused": re.err(), "same_session": same_session, "check": again}),
                );
                return 3;
            }
            match act_paste::submit(runner, admitted, text) {
                Ok(receipt) => {
                    print(&json!({"sent": true, "receipt": receipt, "check": again}));
                    0
                }
                Err(e) => {
                    // After the POST a transport, body or shape failure may
                    // still have delivered: only a refusal or an HTTP status
                    // is known not to have.
                    let known_not_sent = matches!(
                        e,
                        session_lifecycle_cli::runner::DoorError::Status(_)
                            | session_lifecycle_cli::runner::DoorError::Refused(_)
                    );
                    let sent = if known_not_sent {
                        json!(false)
                    } else {
                        json!("unknown")
                    };
                    print(&json!({"sent": sent, "door_error": e.to_string()}));
                    5
                }
            }
        }
    }
}

fn own_tasks_command(claude_pid: Option<u32>) -> i32 {
    let proc = Proc::linux();
    let pid = claude_pid.or_else(|| proc.nearest_claude_ancestor(std::process::id()));
    let Some(pid) = pid else {
        print(
            &json!({"verdict": "unknown", "exit_code": 4, "refusal": "no claude ancestor of this process and no --claude-pid"}),
        );
        return 4;
    };
    let r = own_tasks(&proc, pid);
    print(&json!(r));
    r.exit_code
}

fn main() {
    let cli = Cli::parse();
    let runner = Runner::new(cli.port);
    let coord = CoordArgs {
        ctc_lib: cli.ctc_lib.clone(),
        tenants: cli.tenants.clone(),
    };
    match &cli.command {
        Command::Paste { command } => std::process::exit(paste_command(&runner, command)),
        Command::OwnTasks { claude_pid } => std::process::exit(own_tasks_command(*claude_pid)),
        Command::Exit {
            terminal_id,
            act,
            lifecycle_dir,
        } => std::process::exit(exit_command(
            &runner,
            &coord,
            terminal_id,
            *act,
            lifecycle_dir,
        )),
        Command::Residue {
            terminal_id,
            act,
            lifecycle_dir,
        } => std::process::exit(residue_command(
            &runner,
            &coord,
            terminal_id,
            *act,
            lifecycle_dir,
        )),
        Command::Revive {
            session_id,
            act,
            lifecycle_dir,
        } => std::process::exit(revive_command(
            &runner,
            &coord,
            session_id,
            *act,
            lifecycle_dir,
        )),
        Command::Lease { op, prepare_id } => {
            std::process::exit(lease_command(&runner, &coord, *op, prepare_id))
        }
        Command::Verdict {
            prepare_id,
            lifecycle_dir,
        } => std::process::exit(verdict_command(&runner, &coord, prepare_id, lifecycle_dir)),
        Command::Run { act, lifecycle_dir } => {
            std::process::exit(run_command(&runner, &coord, *act, lifecycle_dir))
        }
        Command::Drafts {
            command: DraftsCommand::Sweep { lifecycle_dir, act },
        } => std::process::exit(drafts_sweep(lifecycle_dir, *act)),
        Command::Witness { terminal_id } => witness(&runner, terminal_id),
        Command::Allowlist {
            command: AllowlistCommand::Check(cell),
        } => allowlist_check(&runner, cell),
    }
}
