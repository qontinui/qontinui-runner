//! `qontinui-lifecycle`: the interim session-lifecycle host CLI (lifecycle
//! plan Phase 40). PR 1 carries two read-only subcommands; neither writes to
//! a pane, a session or coord.
//!
//! - `witness <terminal-id>` — the composer witness for one pane, as JSON.
//! - `allowlist check` — the running build's I1 match, as JSON.
//!
//! Exit codes: 0 a reading was printed (an Unknown reading is still a
//! reading), 2 usage error (clap's own).

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde_json::json;

use session_lifecycle_cli::build_id::{
    admitted, build_match, host_caps, retirement, Admit, Allowlist, Ancestry, CellKey, HostOs,
    Hosting, Launch, Provenance, R3_COMMIT,
};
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
    let key = CellKey {
        host_os: HostOs::current(),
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

fn main() {
    let cli = Cli::parse();
    let runner = Runner::new(cli.port);
    match &cli.command {
        Command::Witness { terminal_id } => witness(&runner, terminal_id),
        Command::Allowlist {
            command: AllowlistCommand::Check(cell),
        } => allowlist_check(&runner, cell),
    }
}
