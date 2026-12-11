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
//!
//! The host OS in every cell key is the RUNNER's (`/settings/device-info`),
//! never this binary's compile target; a runner whose OS cannot be read, or
//! is not this host's, is refused where this host's `/proc` would be read.
//!
//! Exit codes: 0 a reading was printed (an Unknown reading is still a
//! reading) or, for `own-tasks`, no live background task; 2 usage error
//! (clap's own); `own-tasks`: 3 a live task refuses the finish, 4 UNKNOWN;
//! `paste send`: 3 refused (a gate named), 4 the runner's OS is unprovable or
//! not this host's, 5 the door failed after admission.

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;

use session_lifecycle_cli::act::paste as act_paste;
use session_lifecycle_cli::adapters::proc::Proc;
use session_lifecycle_cli::build_id::{
    admitted, build_match, host_caps, retirement, Admit, Allowlist, Ancestry, CellKey, HostOs,
    Hosting, Launch, Provenance, R3_COMMIT,
};
use session_lifecycle_cli::own_tasks::own_tasks;
use session_lifecycle_cli::paste::check as paste_check;
use session_lifecycle_cli::runner::{Runner, DEFAULT_PORT};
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
    #[command(subcommand)]
    command: Command,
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
    /// This session's live background tasks, classified by the kernel.
    OwnTasks {
        /// The `claude` to read; default: the nearest `claude` ancestor of
        /// this process (the session that called it).
        #[arg(long)]
        claude_pid: Option<u32>,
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
    let list = Allowlist::compiled();
    let prov = runner
        .health()
        .ok()
        .and_then(|h| Provenance::from_health(&h));
    let build = build_match(prov.as_ref(), &list);
    let key = CellKey {
        host_os: Some(host_os),
        cc_version: c.facts.cc_version.clone(),
        launch: c.facts.launch,
        hosting: c.facts.hosting,
    };
    admitted(&build, &key, Admit::Paste, &list)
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
    match &cli.command {
        Command::Paste { command } => std::process::exit(paste_command(&runner, command)),
        Command::OwnTasks { claude_pid } => std::process::exit(own_tasks_command(*claude_pid)),
        Command::Witness { terminal_id } => witness(&runner, terminal_id),
        Command::Allowlist {
            command: AllowlistCommand::Check(cell),
        } => allowlist_check(&runner, cell),
    }
}
