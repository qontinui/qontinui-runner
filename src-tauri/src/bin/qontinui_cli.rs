//! `qontinui-pr` — the session CLI delivered onto every runner-hosted
//! terminal's PATH by the identity-shim materializer
//! (`install_effects_producer::intercept::shim_materializer::materialize_identity`).
//!
//! Named `qontinui-pr` (NOT `qontinui`): the identity shim dir is PREPENDED to
//! PATH in every runner terminal, so a bin named `qontinui` would shadow the
//! Python qontinui library's `qontinui` console script.
//!
//! ## `qontinui-pr create`
//! Opens a pull request WITHOUT a personal GitHub login on the machine: it
//! POSTs the runner's loopback `POST /vcs/pull-requests` proxy, which injects
//! the session's live JWT and forwards to coord's brokered PR-creation
//! route (`POST {coord}/coord/repos/{owner}/{repo}/pull-requests`). Coord's
//! verdict (201 / 403 / 404 / 429) surfaces verbatim.
//!
//! ## Runner discovery (port + loopback auth)
//! The loopback route requires the per-session coord-mcp proxy nonce
//! (`Authorization: Bearer <nonce>`, or the legacy `X-Coord-Mcp-Proxy-Key` —
//! both are read here and the runner accepts either), discovered in this order:
//!
//! 1. **`$QONTINUI_MCP_CONFIG`** — the session's OWN `--mcp-config` file, which
//!    the runner (or the identity shim, for a config it self-provisions)
//!    exports at spawn. When set and not blank it is authoritative:
//!    a missing or credential-less file is an error, and the walk-up below is
//!    NOT tried, because from a worktree with no `.mcp.json` the walk-up reaches
//!    an ancestor's (another session's, possibly another tenant's) credential.
//! 2. **A `.mcp.json` walk-up from cwd** — only when the variable is unset or
//!    empty.
//!
//! The runner provisions session workdirs with a `.mcp.json` whose
//! coord-mcp server entry yields BOTH the nonce header and a `/coord-mcp` URL
//! on the ACTUALLY-BOUND API port (`coord_mcp::write_coord_mcp_proxy_config` /
//! `write_coord_mcp_agent_proxy_config`; the reconciler rewrites it on port
//! drift). The entry takes one of two shapes: an `http` entry carrying `url`
//! and `headers` inline, or a STDIO entry running the fleet shim
//! (`coord-mcp-shim.py`) that carries neither — its `--credential` argument
//! names a runner-owned file holding the flat `{url, headers}` pair. Both are
//! read through the runner's own resolver,
//! `coord_mcp_config::effective_coord_mcp_entry`, so a shim entry whose
//! credential file is missing or unparseable resolves to nothing and the
//! walk-up moves on to the next `.mcp.json` up. The nonce and the port are
//! read from the SAME resolved entry, so the POST
//! always lands on the runner that issued the nonce — there is deliberately NO
//! port probing/scanning fallback (a scan can bind the nonce to a DIFFERENT
//! runner, which then 401s it).
//!
//! Borrowing an ANCESTOR directory's `.mcp.json` is intentional: nested
//! worktrees/subdirs inside a provisioned session workdir inherit the session's
//! credential, and because port + nonce travel together the borrowed entry
//! still pairs the nonce with its issuing runner's port. That borrowing is the
//! fallback arm only: a session that carries `$QONTINUI_MCP_CONFIG` never
//! borrows, so a nested worktree with no file of its own cannot pick up the
//! workspace root's credential instead of its own.
//!
//! `QONTINUI_RUNNER_API_PORT` is honored as an EXPLICIT operator override of
//! the port only (the nonce still comes from the discovered config file).
//!
//! Style: matches the sibling standalone bins (`qontinui_git_credential`) —
//! hand-rolled arg parsing, no CLI crates; `reqwest::blocking` for HTTP (the
//! package dependency already carries the `blocking` feature).

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

/// The `.mcp.json` proxy-header contract — header names AND the resolver that
/// reads a nonce back out of a `headers` object — IMPORTED from the shared
/// module rather than re-implemented.
///
/// An earlier revision carried its own `PROXY_KEY_HEADER` /
/// `AUTHORIZATION_HEADER` / `BEARER_PREFIX` / `looks_like_jwt` and a hand-rolled
/// preference order, on the stated premise that "this bin is a separate crate
/// root and cannot reach `coord_mcp::COORD_MCP_PROXY_KEY_HEADER`". The premise
/// was false: `coord_mcp_config` is `pub mod` in `lib.rs` (it was extracted
/// there precisely because `coord_doctor` needed it too), and a bin can depend
/// on its own lib crate — this file already imports
/// `qontinui_runner_lib::plan_workunit_adapter` outside `mod tests`. "Kept in
/// sync by shape, not by import" is the five-silent-readers failure mode that
/// module was created to eliminate.
use qontinui_runner_lib::coord_mcp_config::{
    effective_coord_mcp_entry, proxy_nonce_from_header_object, COORD_MCP_PROXY_KEY_HEADER_JSON,
};

const RUNNER_PORT_ENV: &str = "QONTINUI_RUNNER_API_PORT";

fn main() -> ExitCode {
    // A subject runner's root (`QONTINUI_INSTANCE_ROOT`) is validated and its
    // defaults exported before anything here reads a path; no-op otherwise.
    qontinui_runner_lib::instance_env::enforce_instance_root_or_exit(false);
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("create") => pr_create(&args[1..]),
        Some("plan-library-backfill") => plan_library_backfill(&args[1..]),
        Some("plan-workunit-backfill") => plan_workunit_backfill(&args[1..]),
        Some("session-archive-backfill") => session_archive_backfill(&args[1..]),
        Some("plan-phase-declaration") => ExitCode::from(plan_phase_declaration(
            &args[1..],
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        )),
        Some("--help") | Some("-h") | Some("help") | None => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("qontinui-pr: unknown command {other:?}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

const USAGE: &str = "\
qontinui-pr — Qontinui Runner session CLI

USAGE:
  qontinui-pr create --title <title> [options]
  qontinui-pr plan-library-backfill [options]
  qontinui-pr plan-workunit-backfill [options]
  qontinui-pr session-archive-backfill [options]
  qontinui-pr plan-phase-declaration <plan.md>

OPTIONS (create):
  --repo <owner/name>   Target repo (default: inferred from `git remote get-url origin`)
  --head <branch>       Head branch (default: `git symbolic-ref --short HEAD`)
  --base <branch>       Base branch (default: main)
  --title <text>        PR title (required; `--title -` reads the first line of stdin)
  --body <text>         PR body
  --body-file <path>    Read the PR body from a file
  --draft               Open as a draft PR
  --intake-exempt '<class> — <reason>'
                        Declare why this new PR may open in a repo whose intake
                        holds. The separator is a spaced em dash, en dash or
                        hyphen; '<class>: <reason>' works too. Default:
                        $QONTINUI_INTAKE_EXEMPT when set and not blank, e.g.
                        'operator: decision_record/<name> covers <owner/name>'
  --allow-chain-reason <text>
                        Why this PR may supersede one that already has too many
                        unlanded predecessors (409 supersession_chain_too_long)

OPTIONS (plan-library-backfill):
  --dry-run             Scan and report only — no backend is contacted
                        (a scan root in a repo still fetches its default
                        branch, which is where the scan reads from)
  --plans-dir <path>    Active plans dir      (default: $QONTINUI_PLANS_DIR)
  --archive-dir <path>  Plans archive dir     (default: $QONTINUI_PLANS_ARCHIVE_DIR)
  --prompts-dir <path>  Prompts dir           (default: $QONTINUI_PROMPTS_DIR)
  --backend <url>       qontinui-web base URL. OVERRIDES the environment
                        ($QONTINUI_WEB_BACKEND_URL, then $QONTINUI_API_URL),
                        which is what a runner terminal exports by default.
  --limit <n>           Push at most N artifacts (ordering is the scan order)

OPTIONS (plan-workunit-backfill):
  --dry-run             Scan and report only — no backend is contacted
                        (a scan root in a repo still fetches its default
                        branch, which is where the scan reads from)
  --plans-dir <path>    Active plans dir (default: $QONTINUI_PLANS_DIR).
                        The runner's `paths.plans_dir` setting is NEVER read.
                        The run prints which source won.
  --coord <url>         coord base URL. OVERRIDES the environment
                        ($COORD_HTTP_URL) and the active runner profile.
  --limit <n>           Push at most N work units (ordering is the scan order)
  --allow-multi-bound   Push even though this device is bound to more than one
                        tenant (or coord's binding record is absent/stale).
                        Every unit lands in the tenant of this device's
                        DEFAULT credential; pass this only when that tenant
                        owns every plan in the dir.

OPTIONS (session-archive-backfill):
  --dry-run             Scan, detect and attribute — but send nothing
  --backend <url>       qontinui-web base URL. OVERRIDES the environment
                        ($QONTINUI_WEB_BACKEND_URL, then $QONTINUI_API_URL)
  --home <path>         Extra Claude Code account home (repeatable). The
                        machine's own homes are DISCOVERED, never hard-coded;
                        this only adds one the sweep cannot see
  --account <label>     Only this account label (e.g. gmail, tiohorst, unknown)
  --limit <n>           Archive at most N transcripts (scan order)
  --force               Ignore the local digest cache and re-send everything
  --state-file <path>   Re-scan cache (default:
                        ~/.qontinui/runner/session-archive-backfill-state.json)
  --idle-hours <n>      A transcript the runner's registry does not know is
                        called `open` if it was written within this many hours,
                        else `closed` (default 24)
  --tenant-repo-map <path>
                        JSON {\"<repo>\": [\"<tenant-uuid>\", ...]} exported from
                        coord's repo ownership. WITHOUT it the repo-derived
                        tenant arm is UNAVAILABLE (not empty) — coord serves
                        `coord.tenant_repos` only behind an operator Cognito
                        bearer, which a device JWT cannot present

Values that themselves begin with `--` must use the `--flag=value` form.

`create` opens the PR through the runner's coord-brokered loopback proxy — no
personal `gh auth login` required. On success prints the PR URL to stdout.

`plan-library-backfill` walks the three scan roots, classifies each markdown
file to an artifact kind, and upserts it into the qontinui-web plan & prompt
library with the runner's own device JWT. `--dry-run` prints the per-kind counts
and the duplicated/divergent stem list without contacting the backend (a root in
a repo still fetches its default branch, as the reconcile loop does). Exit 1 means
an artifact push (or the runtime) failed; edge errors are reported but do not
fail the run. Exit 3 means the run finished but a scan root was unread or read
only in part, so its counts are floors and the catch-up is incomplete
(`--limit` truncation is asked for, so it is not counted).

`plan-workunit-backfill` is its WORK-UNIT half: it parses the active plans dir
and upserts each plan into `coord.work_units`. It deliberately bypasses the
runner's `paths.plans_dir` gate — that gate is exactly what it routes around, so
a machine whose reconcile loop never armed can be caught up WITHOUT a runner
restart. Idempotent: each unit's push is seeded from coord's current status, so
an unchanged corpus emits no status write, and a changed one still goes through
the agent-owner deferral. `--dry-run` contacts no coord, so it shows the FILE
side only — it cannot tell you which units would transition. It reads the plans
where the reconcile loop reads them — the default branch's ref when the dir is
in a repo, the working tree only when it is not — and pushes NOTHING when that
ref cannot be fetched or read, dry run included. Exit codes match
`plan-library-backfill`: 1 a push failed, 2 a usage/config refusal, 3 the plans
were not all read (the ref was unreadable, so nothing was pushed; or a plan in
it was, so the push covered a subset) and the catch-up is incomplete.

`session-archive-backfill` walks every discovered Claude Code account home and
upserts a head row plus the BYTE-VERBATIM transcript into qontinui-web's session
repository with the runner's own device JWT. Bodies are never modified: a
detector records `secret_finding_count`/`secret_finding_kinds` as an audit
signal instead. Idempotent on (claude_session_id, account_label) +
content_sha256. Every run prints the `tenant_source` histogram.

`plan-phase-declaration` parses ONE plan file with the runner's own plan parser
and prints its phase declaration — the `phases`, `phase_labels` and
`phases_undeclared` keys the reconcile loop writes into the plan's work-unit
`metadata` — as one compact JSON object on stdout, so a session minting a plan
work unit by hand can send exactly that. Exit 0 printed it; exit 3 the plan
declares no phase (`NO_PHASES` on stderr, nothing on stdout); exit 2 a usage
error or an unreadable (or non-UTF-8) file; exit 1 the JSON could not be
written to stdout (e.g. a closed pipe).";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PrCreateArgs {
    repo: Option<String>,
    head: Option<String>,
    base: Option<String>,
    title: Option<String>,
    body: Option<String>,
    body_file: Option<String>,
    draft: bool,
    intake_exempt: Option<String>,
    allow_chain_reason: Option<String>,
}

/// The variable that declares an intake exemption when `--intake-exempt` is
/// not given.
const INTAKE_EXEMPT_ENV: &str = "QONTINUI_INTAKE_EXEMPT";

fn parse_pr_create_args(args: &[String]) -> Result<PrCreateArgs, String> {
    let mut out = PrCreateArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        // `--flag=value` form: split once on the first `=`.
        let (flag, inline) = match arg.starts_with("--") {
            true => match arg.split_once('=') {
                Some((f, v)) => (f, Some(v)),
                None => (arg, None),
            },
            false => (arg, None),
        };
        // Take the flag's value: the inline `=value` if given, else the next
        // argv element — but a next element that LOOKS like a flag is an error
        // (`--title --draft` must not yield a PR titled "--draft"); use
        // `--flag=value` for values that legitimately begin with `--`.
        let mut consumed = 1usize;
        let mut take_value = |slot: &mut Option<String>| -> Result<(), String> {
            if let Some(v) = inline {
                *slot = Some(v.to_string());
                return Ok(());
            }
            match args.get(i + 1) {
                Some(v) if v.starts_with("--") => Err(format!(
                    "{flag} requires a value but got the flag-like {v:?} — \
                     use {flag}=<value> if the value really starts with --"
                )),
                Some(v) => {
                    *slot = Some(v.clone());
                    consumed = 2;
                    Ok(())
                }
                None => Err(format!("{flag} requires a value")),
            }
        };
        match flag {
            "--repo" => take_value(&mut out.repo)?,
            "--head" => take_value(&mut out.head)?,
            "--base" => take_value(&mut out.base)?,
            "--title" => take_value(&mut out.title)?,
            "--body" => take_value(&mut out.body)?,
            "--body-file" => take_value(&mut out.body_file)?,
            "--intake-exempt" => take_value(&mut out.intake_exempt)?,
            "--allow-chain-reason" => take_value(&mut out.allow_chain_reason)?,
            "--draft" => {
                if inline.is_some() {
                    return Err("--draft does not take a value".to_string());
                }
                out.draft = true;
            }
            other => return Err(format!("unknown flag {other:?}")),
        }
        i += consumed;
    }
    if matches!(&out.allow_chain_reason, Some(r) if r.trim().is_empty()) {
        return Err("--allow-chain-reason requires a non-blank reason".to_string());
    }
    Ok(out)
}

/// Split an intake exemption into `(class, reason)`. Two spellings:
/// `<class> — <reason>` (a spaced em dash, en dash or hyphen, the grammar of
/// `allocate-worktree.sh --intake-exempt`) and `<class>: <reason>`. A colon in
/// the FIRST word decides, so a reason may contain either separator. Whether
/// the class is a real one is coord's verdict.
fn parse_intake_exempt(value: &str) -> Result<(String, String), String> {
    if value.contains(['\n', '\r']) {
        return Err("it contains a line break".to_string());
    }
    let value = value.trim();
    let (first, rest) = value.split_once(char::is_whitespace).unwrap_or((value, ""));
    let (class, reason) = if first.contains(':') {
        value.split_once(':').expect("the first word has a colon")
    } else {
        let rest = rest.trim_start();
        let (dash, reason) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if !matches!(dash, "—" | "–" | "-") {
            return Err("no separator after the class".to_string());
        }
        (first, reason)
    };
    let reason = reason.trim();
    if class.is_empty() {
        return Err("the class is empty".to_string());
    }
    if reason.is_empty() {
        return Err("the reason is empty".to_string());
    }
    Ok((class.to_string(), reason.to_string()))
}

/// The exemption to declare: the flag when given (the variable is then not
/// looked at), else a non-blank variable, else none. An unusable value is an
/// error naming its source, never a create without the exemption.
fn resolve_intake_exempt(
    flag: Option<&str>,
    env: Option<&std::ffi::OsStr>,
) -> Result<Option<(String, String)>, String> {
    let (source, value) = match (flag, env) {
        (Some(v), _) => ("--intake-exempt".to_string(), v),
        (None, Some(v)) => {
            let source = format!("${INTAKE_EXEMPT_ENV}");
            match v.to_str() {
                Some(v) if v.trim().is_empty() => return Ok(None),
                Some(v) => (source, v),
                None => return Err(format!("{source} is not valid Unicode")),
            }
        }
        (None, None) => return Ok(None),
    };
    parse_intake_exempt(value).map(Some).map_err(|e| {
        format!("{source}: {e} — expected '<class> — <reason>' or '<class>: <reason>'")
    })
}

/// The JSON body for the runner's `POST /vcs/pull-requests`. Options that were
/// not given are omitted.
fn pr_create_payload(
    parsed: &PrCreateArgs,
    repo: &str,
    head: &str,
    title: &str,
    body: Option<&str>,
    intake_exempt: Option<&(String, String)>,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "repo": repo,
        "head": head,
        "base": parsed.base.as_deref().unwrap_or("main"),
        "title": title,
    });
    if let Some(b) = body {
        payload["body"] = serde_json::json!(b);
    }
    if parsed.draft {
        payload["draft"] = serde_json::json!(true);
    }
    if let Some((class, reason)) = intake_exempt {
        payload["intake_exempt"] = serde_json::json!({"class": class, "reason": reason});
    }
    if let Some(reason) = &parsed.allow_chain_reason {
        payload["allow_chain_reason"] = serde_json::json!(reason);
    }
    payload
}

/// The line to print after a refused create, for the one refusal a flag of
/// this command answers.
fn create_refusal_hint(status: u16, body: &str) -> Option<&'static str> {
    let error = serde_json::from_str::<serde_json::Value>(body).ok()?;
    (status == 409 && error["error"] == "supersession_chain_too_long").then_some(
        "qontinui-pr: to open it anyway, pass --allow-chain-reason '<why>' (coord records the reason)",
    )
}

fn pr_create(args: &[String]) -> ExitCode {
    let parsed = match parse_pr_create_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("qontinui-pr: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let env_exempt = std::env::var_os(INTAKE_EXEMPT_ENV);
    let intake_exempt =
        match resolve_intake_exempt(parsed.intake_exempt.as_deref(), env_exempt.as_deref()) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("qontinui-pr: {e}");
                return ExitCode::from(2);
            }
        };

    // --title (required; `-` reads the first line of stdin).
    let title = match parsed.title.as_deref() {
        Some("-") => match first_stdin_line() {
            Some(t) if !t.trim().is_empty() => t,
            _ => {
                eprintln!("qontinui-pr: --title - given but stdin had no title line");
                return ExitCode::from(2);
            }
        },
        Some(t) if !t.trim().is_empty() => t.to_string(),
        _ => {
            eprintln!("qontinui-pr: --title is required (`--title -` reads it from stdin)");
            return ExitCode::from(2);
        }
    };

    // --body / --body-file (mutually additive: --body-file wins if both given).
    let body = match &parsed.body_file {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) => {
                eprintln!("qontinui-pr: read --body-file {path}: {e}");
                return ExitCode::from(2);
            }
        },
        None => parsed.body.clone(),
    };

    // --repo default: infer from `git remote get-url origin` in cwd.
    let repo = match parsed.repo.clone().or_else(|| {
        git_stdout(&["remote", "get-url", "origin"]).and_then(|u| repo_from_remote_url(&u))
    }) {
        Some(r) => r,
        None => {
            eprintln!(
                "qontinui-pr: could not infer the repo from `git remote get-url origin` — \
                 pass --repo owner/name"
            );
            return ExitCode::from(2);
        }
    };

    // --head default: the current branch.
    let head = match parsed
        .head
        .clone()
        .or_else(|| git_stdout(&["symbolic-ref", "--short", "HEAD"]))
    {
        Some(h) if !h.trim().is_empty() => h.trim().to_string(),
        _ => {
            eprintln!(
                "qontinui-pr: could not resolve the current branch (detached HEAD?) — pass --head"
            );
            return ExitCode::from(2);
        }
    };

    // Session-credential discovery (see the module comment): the session's OWN
    // `--mcp-config` file (`$QONTINUI_MCP_CONFIG`) first, the `.mcp.json`
    // walk-up only when that variable is unset or empty. The nonce AND the port
    // come from the SAME entry, so the POST lands on the runner that issued the
    // nonce.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let env_config = std::env::var_os(MCP_CONFIG_ENV);
    let session = match discover_session_mcp_config(&cwd, env_config.as_deref()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("qontinui-pr: {e}");
            return ExitCode::from(1);
        }
    };
    let port = match resolve_port(&session, std::env::var(RUNNER_PORT_ENV).ok().as_deref()) {
        Some(p) => p,
        None => {
            eprintln!(
                "qontinui-pr: the discovered session config's coord-mcp URL carries no \
                 port and ${RUNNER_PORT_ENV} is not set — cannot pair the nonce with \
                 its issuing runner. Fallback: `gh pr create` works where a personal \
                 `gh auth login` exists."
            );
            return ExitCode::from(1);
        }
    };

    let payload = pr_create_payload(
        &parsed,
        &repo,
        &head,
        &title,
        body.as_deref(),
        intake_exempt.as_ref(),
    );

    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            eprintln!("qontinui-pr: build http client: {e}");
            return ExitCode::from(1);
        }
    };
    let url = format!("http://127.0.0.1:{port}/vcs/pull-requests");
    // coord-auth-exempt(not-coord): 127.0.0.1 loopback to this runner's own
    // `/vcs/pull-requests`, authenticated by the session proxy nonce.
    let resp = match client
        .post(&url)
        .header(COORD_MCP_PROXY_KEY_HEADER_JSON, &session.nonce)
        .json(&payload)
        .send()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("qontinui-pr: POST {url}: {e}");
            return ExitCode::from(1);
        }
    };

    let status = resp.status();
    let text = resp.text().unwrap_or_default();
    if status.is_success() {
        // On success print the PR URL (and nothing else) to stdout.
        let pr_url = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(String::from));
        match pr_url {
            Some(u) => println!("{u}"),
            None => println!("{}", text.trim()),
        }
        ExitCode::SUCCESS
    } else {
        // Coord's (or the runner proxy's) error body, verbatim, to stderr.
        eprintln!("qontinui-pr: create failed ({status}): {}", text.trim());
        if let Some(hint) = create_refusal_hint(status.as_u16(), &text) {
            eprintln!("{hint}");
        }
        ExitCode::from(1)
    }
}

// ===========================================================================
// `qontinui-pr plan-phase-declaration <plan.md>`
//
// Plan `2026-11-17-a-session-minted-plan-work-unit-carries-no-phase-declaration`
// Phase 1: print the runner's OWN phase declaration for one plan file
// (`metadata::phase_declaration`, the object `build_metadata` writes), so a
// session that mints a plan work unit itself sends the same three keys the
// reconcile loop would rather than a hand re-derivation of the parser.
//
// Contract: exit 0 with exactly one line on stdout, a compact JSON object with
// exactly the keys `phases`, `phase_labels`, `phases_undeclared`; exit 3 with
// `NO_PHASES` on stderr and nothing on stdout when the plan declares no phase;
// exit 2 with a usage/error line on stderr for a missing or extra argument or
// an unreadable / non-UTF-8 file; exit 1 when the JSON could not be written to
// stdout (a closed pipe). Offline: no runner, coord or backend.
// ===========================================================================

/// Exit code when the plan declares no phase (`NO_PHASES`).
const NO_PHASES_EXIT: u8 = 3;

fn plan_phase_declaration(
    args: &[String],
    out: &mut impl std::io::Write,
    err: &mut impl std::io::Write,
) -> u8 {
    use qontinui_runner_lib::plan_workunit_adapter::{
        metadata::phase_declaration, parse_work_unit, slug_from_filename, PlanConvention,
    };
    let usage = "usage: qontinui-pr plan-phase-declaration <plan.md>";
    let path = match args {
        [one] if !one.starts_with('-') => one,
        [] => {
            let _ = writeln!(err, "qontinui-pr: missing <plan.md>\n{usage}");
            return 2;
        }
        _ => {
            let _ = writeln!(
                err,
                "qontinui-pr: expected exactly one <plan.md>, got {args:?}\n{usage}"
            );
            return 2;
        }
    };
    let body = match std::fs::read_to_string(path) {
        Ok(b) => b,
        Err(e) => {
            let _ = writeln!(
                err,
                "qontinui-pr: cannot read {path:?}{}: {e}\n{usage}",
                if e.kind() == std::io::ErrorKind::InvalidData {
                    " as UTF-8"
                } else {
                    ""
                }
            );
            return 2;
        }
    };
    // Slug as the adapter derives it (the file stem); the source path does not
    // reach the declaration.
    let parsed = parse_work_unit(
        &slug_from_filename(path),
        path,
        &body,
        &PlanConvention::operator_default(),
    );
    match phase_declaration(&parsed) {
        Some(decl) => {
            if writeln!(out, "{decl}").and_then(|()| out.flush()).is_err() {
                let _ = writeln!(err, "qontinui-pr: could not write to stdout");
                return 1;
            }
            0
        }
        None => {
            let _ = writeln!(err, "NO_PHASES");
            NO_PHASES_EXIT
        }
    }
}

// ===========================================================================
// `qontinui-pr plan-library-backfill`
//
// Plan `2026-08-10-plan-and-prompt-library-in-web` Phase 2: the one-shot
// backfill, so the ~1,100-file corpus lands without waiting for a reconcile
// tick.
//
// It reads the three scan roots from flags, falling back to the environment the
// runner already exports into every session (`QONTINUI_PLANS_DIR`,
// `QONTINUI_PLANS_ARCHIVE_DIR`, `QONTINUI_PROMPTS_DIR`) — so inside a
// runner-provisioned terminal the bare command already knows where to look.
// ===========================================================================

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct BackfillArgs {
    dry_run: bool,
    plans_dir: Option<String>,
    archive_dir: Option<String>,
    prompts_dir: Option<String>,
    backend: Option<String>,
    limit: Option<usize>,
}

fn parse_backfill_args(args: &[String]) -> Result<BackfillArgs, String> {
    let mut out = BackfillArgs::default();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if arg.starts_with("--") => (f, Some(v)),
            _ => (arg, None),
        };
        let mut consumed = 1usize;
        // Same value-taking discipline as `create`: a next element that looks
        // like a flag is an error, so `--plans-dir --dry-run` cannot silently
        // scan a directory named "--dry-run".
        let mut value = |consumed: &mut usize| -> Result<String, String> {
            if let Some(v) = inline {
                return Ok(v.to_string());
            }
            match args.get(i + 1) {
                Some(v) if v.starts_with("--") => Err(format!(
                    "{flag} requires a value but got the flag-like {v:?} — \
                     use {flag}=<value> if the value really starts with --"
                )),
                Some(v) => {
                    *consumed = 2;
                    Ok(v.clone())
                }
                None => Err(format!("{flag} requires a value")),
            }
        };
        match flag {
            "--dry-run" => out.dry_run = true,
            "--plans-dir" => out.plans_dir = Some(value(&mut consumed)?),
            "--archive-dir" => out.archive_dir = Some(value(&mut consumed)?),
            "--prompts-dir" => out.prompts_dir = Some(value(&mut consumed)?),
            "--backend" => out.backend = Some(value(&mut consumed)?),
            "--limit" => {
                let raw = value(&mut consumed)?;
                out.limit = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("--limit expects a number, got {raw:?}"))?,
                );
            }
            other => return Err(format!("unknown option {other:?}")),
        }
        i += consumed;
    }
    Ok(out)
}

/// A non-empty env var, or `None`. A blank value is *unset* everywhere in this
/// tree; keep that here so `QONTINUI_PROMPTS_DIR=""` disables the prompt scan
/// rather than scanning a directory named `""`.
fn env_dir(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|s| !s.trim().is_empty())
}

fn plan_library_backfill(args: &[String]) -> ExitCode {
    use qontinui_runner_lib::plan_workunit_adapter as pwa;
    use qontinui_runner_lib::plan_workunit_adapter::body_push as bp;
    use qontinui_runner_lib::plan_workunit_adapter::PlanConvention;

    let parsed = match parse_backfill_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("qontinui-pr: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    let roots = bp::scan_roots(
        parsed.plans_dir.or_else(|| env_dir("QONTINUI_PLANS_DIR")),
        parsed
            .archive_dir
            .or_else(|| env_dir("QONTINUI_PLANS_ARCHIVE_DIR")),
        parsed
            .prompts_dir
            .or_else(|| env_dir("QONTINUI_PROMPTS_DIR")),
    );
    if roots.is_empty() {
        eprintln!(
            "qontinui-pr: no scan root configured. Pass --plans-dir/--archive-dir/--prompts-dir, \
             or run inside a runner-provisioned terminal where $QONTINUI_PLANS_DIR and friends \
             are exported."
        );
        return ExitCode::from(2);
    }

    // The push path reports per-artifact failures through `tracing::warn!`, and
    // a bin with no subscriber SWALLOWS them — the operator would see
    // `errors=1` with no reason, which is the exact silent-failure shape this
    // tree argues against everywhere else. Install a minimal stderr subscriber
    // so the diagnosis (a 401 naming the dependency mismatch, a 422 naming the
    // field) actually reaches the terminal. `RUST_LOG` still wins if set.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();

    let conv = PlanConvention::operator_default();
    let mut per_root: Vec<(String, bp::RootYield)> = Vec::new();
    let mut all: Vec<bp::ScannedArtifact> = Vec::new();
    let mut skipped: Vec<bp::SkippedFile> = Vec::new();
    // Through the RESOLVED source, exactly as the reconcile loop does — never
    // `scan_one_root`'s tree walk.
    //
    // This command pushes to the same `(kind, slug, source_repo)` rows the
    // loop publishes, and CLAUDE.md names it as THE catch-up path for a box
    // whose runner predates the body sync. A tree walk here would therefore
    // overwrite every ref-sourced body with the parked one on a checkout
    // behind its default branch — re-introducing the exact defect Phase 3
    // removes, and with two writers alternating so the corpus flaps. One byte
    // source for both writers is the whole point.
    //
    // One pin for the whole run, so roots sharing a repo share one fetch and
    // one commit — the same guarantee the loop gives its two halves.
    let pin = pwa::ref_scan::CycleRefPin::default();
    for root in &roots {
        let (found, mut root_skipped) = pwa::scan_roots_at_source(
            std::slice::from_ref(root),
            &conv,
            &pwa::trigger::ProcessGit,
            &pin,
        );
        // A root that could not be read reports UNKNOWN, and a partly read
        // one a floor, never a bare count. The skip list alone left the
        // by-root table claiming an empty or a whole root.
        let yielded = bp::RootYield::of(&root.dir, found.len(), &root_skipped);
        skipped.append(&mut root_skipped);
        let label = format!(
            "{} [{}]",
            root.label,
            root.source_repo.as_deref().unwrap_or("no repo")
        );
        per_root.push((label, yielded));
        all.extend(found);
    }

    let report = bp::build_report(&all, skipped, per_root);
    println!("{}", bp::render_report(&report));
    // A run that left a root unread or partly read did its work, but on a
    // subset of the corpus. Exit 0 would tell a script the catch-up was whole,
    // which is the UNKNOWN-renders-as-a-default shape the report text avoids.
    let complete = report.is_complete();

    if parsed.dry_run {
        println!("dry run: nothing was pushed.");
        return backfill_exit(false, complete);
    }

    // Flag-first: an explicit `--backend` OUTRANKS the ambient environment.
    // The env vars are exported into every runner-provisioned terminal, so
    // threading the flag into the lowest-precedence slot (the shipped bug)
    // meant `--backend http://127.0.0.1:8000` was silently ignored exactly
    // where an operator would type it — sending the whole corpus wherever
    // $QONTINUI_API_URL happened to point, plausibly production.
    let base = match bp::backend_base_from_flag_or_env(parsed.backend) {
        Some(b) => b,
        None => {
            eprintln!(
                "qontinui-pr: no qontinui-web backend configured — pass --backend <url> or set \
                 $QONTINUI_WEB_BACKEND_URL. Refusing to guess a host for a {}-artifact push.",
                report.scanned
            );
            return ExitCode::from(2);
        }
    };
    let sink = bp::HttpArtifactSink::new(&base);
    let to_push: &[bp::ScannedArtifact] = match parsed.limit {
        Some(n) if n < all.len() => &all[..n],
        _ => &all,
    };
    println!("pushing {} artifact(s) to {base} …", to_push.len());

    // The push path is async (it shares `reqwest`'s async client with the
    // runner's own adapter); this bin has no ambient runtime, so give it a
    // single-threaded one rather than duplicating the client as blocking.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("qontinui-pr: build tokio runtime: {e}");
            return ExitCode::from(1);
        }
    };
    let mut state = bp::ArtifactSyncState::new();
    let summary = runtime.block_on(bp::backfill_once(&sink, to_push, &mut state));

    println!(
        "created={} updated={} unchanged={} skipped={} kind_forks={} errors={}",
        summary.created,
        summary.updated,
        summary.unchanged_remote,
        summary.skipped_local,
        summary.ambiguous_kind,
        summary.errors
    );
    println!(
        "edges: set={} unresolved={} errors={} gave_up={}",
        summary.edges_set, summary.edges_unresolved, summary.edge_errors, summary.edges_given_up
    );
    if summary.ambiguous_kind > 0 {
        println!(
            "note: {} artifact(s) hit a kind fork — several rows share (slug, source_repo) with \
             no locked kind. Nothing was written for those; resolve with \
             PATCH /api/v1/plan-library/<id>/kind and re-run.",
            summary.ambiguous_kind
        );
    }
    backfill_exit(summary.errors > 0, complete)
}

/// The two backfills' exit code when the corpus was not read whole — a scan
/// root unread or read only in part, so the run covered a subset of it (for
/// `plan-workunit-backfill` with a single unreadable ref, an EMPTY subset:
/// nothing was pushed). Distinct from `1` (a push error) and `2` (a
/// usage/config refusal), so a script can tell "failed" from "incomplete".
const BACKFILL_INCOMPLETE_EXIT: u8 = 3;

/// The exit code a backfill run ends with, from whether a push failed and
/// whether the corpus was read whole. A push error outranks an incomplete read:
/// `1` is the stronger claim. Pure, so the precedence is testable.
fn backfill_exit_code(push_failed: bool, complete: bool) -> u8 {
    match (push_failed, complete) {
        (true, _) => 1,
        (false, false) => BACKFILL_INCOMPLETE_EXIT,
        (false, true) => 0,
    }
}

/// [`backfill_exit_code`] as an [`ExitCode`], saying on stderr when the read
/// was incomplete — also on the push-error path, where the code alone would
/// hide that the run covered only a subset.
fn backfill_exit(push_failed: bool, complete: bool) -> ExitCode {
    // Exit 0 would tell a script the catch-up was whole, which is the
    // UNKNOWN-renders-as-a-default shape the report text avoids.
    if !complete {
        eprintln!(
            "qontinui-pr: the corpus was not read whole — the counts above are floors and the \
             catch-up is incomplete."
        );
    }
    ExitCode::from(backfill_exit_code(push_failed, complete))
}

// ===========================================================================
// `qontinui-pr plan-workunit-backfill` — the WORK-UNIT half of the backfill
// pair, and the catch-up path the fleet did not have.
//
// `plan-library-backfill` (above) pushes plan BODIES to qontinui-web's
// `agent.work_artifacts`. Nothing pushed plan WORK UNITS to `coord.work_units`
// except `plan_workunit_adapter::trigger`'s periodic loop — which scans only
// when the runner's `paths.plans_dir` setting resolves (re-read every scan
// interval, so configuring it takes effect within a minute — but only on a
// runner that is up, on a machine whose operator has configured it). A machine
// that never had the setting never ingested a single plan.
//
// This subcommand bypasses that gate on purpose: it takes the plans dir as an
// argument and drives the SAME `push_work_unit` path the loop uses, so a
// non-participating machine can be caught up now, from a terminal, with no
// runner lifecycle event at all — and no wait for a scan interval.
// ===========================================================================

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct WorkUnitBackfillArgs {
    dry_run: bool,
    plans_dir: Option<String>,
    coord: Option<String>,
    limit: Option<usize>,
    allow_multi_bound: bool,
}

fn parse_workunit_backfill_args(args: &[String]) -> Result<WorkUnitBackfillArgs, String> {
    let mut out = WorkUnitBackfillArgs::default();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if arg.starts_with("--") => (f, Some(v)),
            _ => (arg, None),
        };
        let mut consumed = 1usize;
        // Same value-taking discipline as the two siblings: a next element that
        // looks like a flag is an error, never a value.
        let mut value = |consumed: &mut usize| -> Result<String, String> {
            if let Some(v) = inline {
                return Ok(v.to_string());
            }
            match args.get(i + 1) {
                Some(v) if v.starts_with("--") => Err(format!(
                    "{flag} requires a value but got the flag-like {v:?} — \
                     use {flag}=<value> if the value really starts with --"
                )),
                Some(v) => {
                    *consumed = 2;
                    Ok(v.clone())
                }
                None => Err(format!("{flag} requires a value")),
            }
        };
        match flag {
            "--dry-run" => out.dry_run = true,
            "--plans-dir" => out.plans_dir = Some(value(&mut consumed)?),
            "--coord" => out.coord = Some(value(&mut consumed)?),
            "--allow-multi-bound" => out.allow_multi_bound = true,
            "--limit" => {
                let raw = value(&mut consumed)?;
                out.limit = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("--limit expects a number, got {raw:?}"))?,
                );
            }
            other => return Err(format!("unknown option {other:?}")),
        }
        i += consumed;
    }
    Ok(out)
}

/// Resolve the plans dir for the backfill from two ALREADY-READ candidates,
/// returning the value AND which slot won. Pure, so the precedence is testable
/// without touching the process environment.
///
/// Order: the flag, then `$QONTINUI_PLANS_DIR` — the same variable the sibling
/// `plan-library-backfill` reads, and the one a runner terminal exports from
/// `paths.plans_dir`, so both subcommands and the loop scan one corpus.
///
/// Deliberately does NOT consult the runner's `paths.plans_dir` setting — that
/// is precisely the gate this command exists to route around, and reading it
/// would make the command a no-op on exactly the machines that need it.
fn resolve_backfill_plans_dir_from(
    flag: Option<String>,
    plans_env: Option<String>,
) -> Option<(String, &'static str)> {
    let nonblank = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    if let Some(v) = nonblank(flag) {
        return Some((v, "--plans-dir"));
    }
    nonblank(plans_env).map(|v| (v, "QONTINUI_PLANS_DIR"))
}

/// [`resolve_backfill_plans_dir_from`] reading this process's environment.
fn resolve_backfill_plans_dir(flag: Option<String>) -> Option<(String, &'static str)> {
    resolve_backfill_plans_dir_from(flag, env_dir("QONTINUI_PLANS_DIR"))
}

/// The coord base for the backfill from already-read candidates, with its
/// provenance. Flag-first for the same reason `plan-library-backfill` is: the
/// env is ambient in every runner terminal, so threading an explicit `--coord`
/// into the lowest slot would silently ignore it exactly where an operator would
/// type it.
fn resolve_backfill_coord_base_from(
    flag: Option<String>,
    env: Option<String>,
    profile: Option<String>,
) -> Option<(String, &'static str)> {
    let nonblank = |v: Option<String>| v.filter(|s| !s.trim().is_empty());
    if let Some(v) = nonblank(flag) {
        return Some((v, "--coord"));
    }
    if let Some(v) = nonblank(env) {
        return Some((v, "COORD_HTTP_URL"));
    }
    nonblank(profile).map(|v| (v, "the runner's connected profile"))
}

/// [`resolve_backfill_coord_base_from`] reading this process's environment and
/// the runner's active profile.
fn resolve_backfill_coord_base(flag: Option<String>) -> Option<(String, &'static str)> {
    resolve_backfill_coord_base_from(
        flag,
        env_dir("COORD_HTTP_URL"),
        qontinui_runner_lib::profiles::connected_coord_base(),
    )
}

/// `--limit 0` parses fine and then pushes nothing while looking like a real
/// run. Refuse it, and do so in a pure function so the rule is testable.
fn reject_zero_limit(args: &WorkUnitBackfillArgs) -> Result<(), String> {
    if args.limit == Some(0) {
        return Err(
            "--limit 0 would push nothing. Use --dry-run to inspect the scan without \
             contacting coord."
                .to_string(),
        );
    }
    Ok(())
}

fn plan_workunit_backfill(args: &[String]) -> ExitCode {
    use qontinui_runner_lib::plan_workunit_adapter as pwa;
    // `current_status` is a trait method — the preflight probe below calls it
    // directly on the concrete sink.
    use qontinui_runner_lib::plan_workunit_adapter::WorkUnitSink as _;

    let parsed = match parse_workunit_backfill_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("qontinui-pr: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    if let Err(e) = reject_zero_limit(&parsed) {
        eprintln!("qontinui-pr: {e}");
        return ExitCode::from(2);
    }

    let Some((plans_dir, dir_source)) = resolve_backfill_plans_dir(parsed.plans_dir) else {
        eprintln!(
            "qontinui-pr: no plans dir configured. Pass --plans-dir <path>, or export \
             $QONTINUI_PLANS_DIR. (This command deliberately ignores the runner's \
             `paths.plans_dir` setting — routing around it is the whole point.)"
        );
        return ExitCode::from(2);
    };

    // Same reason the sibling installs one: `push_work_unit` reports every
    // failure through `tracing::warn!`, and a bin with no subscriber swallows
    // them — the operator would see `failed=N` with no reason.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();

    let conv = pwa::PlanConvention::operator_default();
    // Through the RESOLVED source — the default branch's ref where the plans
    // dir is in a repo, the tree only where it is not — exactly as the
    // reconcile loop reads it. A tree walk here pushed a PARKED checkout's
    // statuses into the same `coord.work_units` rows the loop derives from the
    // ref, so the two writers alternated and the status flapped. Same reason
    // `plan-library-backfill` reads through `scan_roots_at_source`.
    let scan = match pwa::trigger::read_plans_for_cycle(
        Path::new(&plans_dir),
        &conv,
        &pwa::trigger::ProcessGit,
        &pwa::ref_scan::CycleRefPin::default(),
    ) {
        Ok(scan) => scan,
        Err(reason) => {
            // The loop publishes nothing on this arm, and so does the backfill:
            // substituting the working tree for an unreadable ref is the defect.
            eprintln!(
                "qontinui-pr: could not read the plans in {plans_dir} at their source: {reason}. \
                 NOTHING was pushed — the working tree is not substituted for an unreadable ref."
            );
            return ExitCode::from(BACKFILL_INCOMPLETE_EXIT);
        }
    };
    let complete = scan.complete;
    let all = scan.units;
    // Name the SOURCE, not just the path: on a box exporting both variables the
    // corpus this ingests and the corpus the reconcile loop would have ingested
    // can differ, and "which dir won" is not derivable from the path alone.
    let read_from = match &scan.ref_census {
        Some(_) => "the default branch's ref",
        None => "the working tree — not in a repo",
    };
    println!(
        "found {} plan file(s) in {plans_dir} (from {dir_source}; read from {read_from}){}",
        all.len(),
        if complete {
            ""
        } else {
            " — a FLOOR: some plans could not be read"
        }
    );
    if all.is_empty() {
        // An empty scan is UNKNOWN, not "nothing to do": a mistyped path and an
        // already-ingested corpus look identical from here. Say which one this
        // is not. An empty scan that also lost reads is the incomplete case,
        // not a config refusal.
        if !complete {
            eprintln!(
                "qontinui-pr: no plan in {plans_dir} could be read (read from {read_from}; see the \
                 warnings above). Nothing was pushed."
            );
            return ExitCode::from(BACKFILL_INCOMPLETE_EXIT);
        }
        eprintln!(
            "qontinui-pr: {plans_dir} yielded no *.md plan files (read from {read_from}) — \
             check the path (the scan is non-recursive, matching the reconcile loop). Nothing \
             was pushed."
        );
        return ExitCode::from(2);
    }

    let to_push: &[pwa::ParsedWorkUnit] = match parsed.limit {
        Some(n) if n < all.len() => &all[..n],
        _ => &all,
    };

    if parsed.dry_run {
        for u in to_push {
            println!("  {} status={} title={:?}", u.slug, u.status, u.title);
        }
        // Be explicit about what a dry run CANNOT tell you. It contacts no
        // coord, so it shows the file side only — which unit would be created, which
        // refreshed and which TRANSITIONED (the arm that overwrites coord)
        // depends entirely on each unit's current remote status.
        println!(
            "dry run: nothing was pushed, and coord was not read — this lists the FILE side only. \
             Which of these would be created / refreshed / transitioned depends on each unit's \
             current status in coord, which a dry run does not fetch."
        );
        return backfill_exit(false, complete);
    }

    let Some((base, base_source)) = resolve_backfill_coord_base(parsed.coord) else {
        eprintln!(
            "qontinui-pr: no coord base configured — pass --coord <url> or set $COORD_HTTP_URL. \
             Refusing to guess a host for a {}-unit push.",
            to_push.len()
        );
        return ExitCode::from(2);
    };
    // The same gate the runner's adapter loop applies (plan
    // 2026-09-17-plan-adapter-mints-work-units-under-the-default-binding-of-a-multi-bound-device):
    // every call below presents this device's DEFAULT credential, and coord files
    // a new unit under that credential's tenant. On a multi-bound device that is
    // a guess about who owns the plans, and a wrong guess is a unit the owning
    // tenant's sessions can then neither see nor register.
    let reading = pwa::read_device_binding_count();
    match pwa::work_unit_write_posture(reading) {
        pwa::WorkUnitWritePosture::Write => {}
        withheld if !parsed.allow_multi_bound => {
            let why = match withheld {
                pwa::WorkUnitWritePosture::WithheldMultiBound(n) => {
                    format!("this device is bound to {n} tenants")
                }
                _ => format!(
                    "coord's binding set for this device is UNKNOWN — no fresh record at {} \
                     (refreshed by the PRIMARY runner's register heartbeat — checked every 30 s, \
                     re-stamped hourly, stale after 24 h — in its own storage dir; this shell's \
                     QONTINUI_SECURE_STORAGE_DIR must match it)",
                    qontinui_runner_lib::pair::coord_bound_tenants_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "<unresolvable data dir>".to_string())
                ),
            };
            eprintln!(
                "qontinui-pr: {why}, and every unit this backfill creates would be filed under \
                 the tenant of this device's DEFAULT credential — NOTHING was pushed. If that \
                 tenant owns every plan in {plans_dir}, re-run with --allow-multi-bound; \
                 otherwise register each plan from a session in its owning tenant \
                 (coord_work_unit_upsert)."
            );
            return ExitCode::from(2);
        }
        withheld => {
            eprintln!(
                "qontinui-pr: --allow-multi-bound ({withheld:?}): pushing under the default \
                 credential's tenant."
            );
        }
    }
    let sink = pwa::HttpWorkUnitSink::new(&base);

    // `push_work_unit` is async (it shares the runner's `reqwest` async client);
    // this bin has no ambient runtime.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("qontinui-pr: build tokio runtime: {e}");
            return ExitCode::from(1);
        }
    };
    // Preflight (see the door note on `HttpWorkUnitSink::current_status`): the
    // whole backfill is seeded by `GET /coord/agent-work-units`, the
    // device-authed work-unit read door. Without this probe a credential that
    // cannot read it produces one identical warn per plan —
    // ~1,400 lines saying nothing, `failed=1400`, and no diagnosis. Probe ONCE
    // against the first unit and refuse the run with the reason, so the operator
    // learns what to fix instead of scrolling. A probe that SUCCEEDS costs one
    // request; the loop re-reads that unit anyway.
    // `first()` rather than `[0]`: the emptiness guards above already make this
    // non-empty, but an index whose safety depends on a check forty lines away
    // is a panic waiting for the next edit.
    let probe_slug = match to_push.first() {
        Some(u) => u.slug.clone(),
        None => {
            eprintln!("qontinui-pr: nothing to push after applying --limit.");
            return ExitCode::from(2);
        }
    };
    // Phase 6 — resolve the plans dir's owning tenant ONCE for the whole
    // backfill, the same way the reconcile loop resolves it once per cycle:
    // every unit `read_plan_dir` returned lives under `plans_dir`, so the
    // directory's repo IS every unit's repo.
    let scope = runtime.block_on(qontinui_runner_lib::repo_tenant::tenant_scope_for_path(
        Path::new(&plans_dir),
    ));
    if let Err(e) = runtime.block_on(sink.current_status(&probe_slug, scope)) {
        eprintln!(
            "qontinui-pr: preflight read of {base} failed, so NOTHING was pushed: {e:#}\n\
             The backfill seeds every unit from its current coord status; without that read it \
             cannot tell an absent unit from an unreadable one, and writing anyway could \
             overwrite a status an agent set. (The seed read is `GET /coord/agent-work-units`, \
             the DEVICE-authed door — so a 403 here means this device JWT resolved no tenant \
             (or is expired/absent), NOT that the route is operator-tier. The operator-tier \
             `GET /coord/work-units` is a different route and is not what the backfill calls.)"
        );
        return ExitCode::from(1);
    }
    println!(
        "pushing {} work unit(s) to {base} (from {base_source}) …",
        to_push.len()
    );

    let summary = runtime.block_on(pwa::backfill_work_units_once(to_push, &sink, scope));

    println!(
        "scanned={} created={} refreshed={} transitioned={} deferred={} \
         refused_permanently={} failed={}",
        summary.scanned,
        summary.created,
        summary.refreshed,
        summary.transitioned,
        summary.deferred,
        summary.refused_permanently,
        summary.failed
    );
    if summary.refused_permanently > 0 {
        println!(
            "note: {} unit(s) carry a status coord refused permanently (typically a \
             coord-derived stamp such as `shipped`/`ready` that coord does not hold yet); \
             their metadata was refreshed. Not an error.",
            summary.refused_permanently
        );
    }
    if summary.deferred > 0 {
        println!(
            "note: {} unit(s) deferred — a real agent last drove them, so the markdown proxy \
             left their status alone (graduation-bootstrap P2a). Not an error:",
            summary.deferred
        );
        for d in &summary.deferred_units {
            println!("  {} owner={} file wanted={}", d.slug, d.owner, d.wanted);
        }
    }
    backfill_exit(summary.failed > 0, complete)
}

// ===========================================================================
// `qontinui-pr session-archive-backfill`
//
// Plan `2026-08-26-claude-code-session-repository-in-qontinui-web` Phase 1: the
// one-shot scanner that lands the 8,308 Claude Code transcripts already on disk
// (measured 2026-08-26 across 7 account homes, ~3.5 GB) into qontinui-web's
// session repository, without waiting on the live tailer.
//
// The scanning, detection, attribution and push logic all live in
// `qontinui_runner_lib::session_archive`; this function is the flag surface and
// the resolution of the machine-local inputs that module takes as arguments.
// ===========================================================================

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct SessionArchiveArgs {
    dry_run: bool,
    force: bool,
    backend: Option<String>,
    homes: Vec<String>,
    account: Option<String>,
    limit: Option<usize>,
    state_file: Option<String>,
    idle_hours: Option<i64>,
    tenant_repo_map: Option<String>,
}

fn parse_session_archive_args(args: &[String]) -> Result<SessionArchiveArgs, String> {
    let mut out = SessionArchiveArgs::default();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if arg.starts_with("--") => (f, Some(v)),
            _ => (arg, None),
        };
        let mut consumed = 1usize;
        // Same value-taking discipline as the two siblings above: a next
        // element that looks like a flag is an error, so `--home --dry-run`
        // cannot silently scan a directory named "--dry-run".
        let mut value = |consumed: &mut usize| -> Result<String, String> {
            if let Some(v) = inline {
                return Ok(v.to_string());
            }
            match args.get(i + 1) {
                Some(v) if v.starts_with("--") => Err(format!(
                    "{flag} requires a value but got the flag-like {v:?} — \
                     use {flag}=<value> if the value really starts with --"
                )),
                Some(v) => {
                    *consumed = 2;
                    Ok(v.clone())
                }
                None => Err(format!("{flag} requires a value")),
            }
        };
        match flag {
            "--dry-run" => out.dry_run = true,
            "--force" => out.force = true,
            "--backend" => out.backend = Some(value(&mut consumed)?),
            // Repeatable: an operator with an account home outside the swept
            // locations names each one.
            "--home" => out.homes.push(value(&mut consumed)?),
            "--account" => out.account = Some(value(&mut consumed)?),
            "--state-file" => out.state_file = Some(value(&mut consumed)?),
            "--tenant-repo-map" => out.tenant_repo_map = Some(value(&mut consumed)?),
            "--limit" => {
                let raw = value(&mut consumed)?;
                out.limit = Some(
                    raw.parse::<usize>()
                        .map_err(|_| format!("--limit expects a number, got {raw:?}"))?,
                );
            }
            "--idle-hours" => {
                let raw = value(&mut consumed)?;
                let hours = raw
                    .parse::<i64>()
                    .map_err(|_| format!("--idle-hours expects a number, got {raw:?}"))?;
                if hours <= 0 {
                    return Err("--idle-hours must be positive".to_string());
                }
                out.idle_hours = Some(hours);
            }
            other => return Err(format!("unknown option {other:?}")),
        }
        i += consumed;
    }
    Ok(out)
}

fn session_archive_backfill(args: &[String]) -> ExitCode {
    use qontinui_runner_lib::session_archive as sa;

    let parsed = match parse_session_archive_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("qontinui-pr: {e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    // The push path reports per-file failures through `tracing::warn!`, and a
    // bin with no subscriber SWALLOWS them. Same reasoning as the sibling
    // backfill: an operator seeing `errors=17` with no reason is the silent
    // failure this tree argues against. `RUST_LOG` still wins if set.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_target(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();

    // Account homes: the machine's own are DISCOVERED (env pin → the
    // machine-global roster → the `C:/claude/.claude-*` sweep → the default
    // home), and `--home` only ADDS. A hard-coded roster here would archive a
    // subset of the corpus while reporting success.
    let mut configured = sa::discovery::roster_config_dirs();
    configured.extend(parsed.homes.iter().cloned());
    let homes = sa::discovery::discover_account_homes_from_env(&configured);
    if homes.is_empty() {
        eprintln!(
            "qontinui-pr: no Claude Code account home found. A home is a directory with a \
             `projects/` subdirectory; pass --home <path>, or set $CLAUDE_CONFIG_DIR."
        );
        return ExitCode::from(2);
    }
    if let Some(filter) = parsed.account.as_deref() {
        if !homes.iter().any(|h| h.label == filter) {
            eprintln!(
                "qontinui-pr: --account {filter:?} matches none of the discovered homes ({}). \
                 Note the plain `%USERPROFILE%/.claude` home is labelled `unknown`.",
                homes
                    .iter()
                    .map(|h| h.label.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            return ExitCode::from(2);
        }
    }

    let tenant_repo_map = match parsed.tenant_repo_map.as_deref() {
        Some(path) => match sa::tenancy::RepoTenantMap::from_json_file(Path::new(path)) {
            Ok(m) => Some(m),
            Err(e) => {
                // An operator who passed the flag ASKED for repo-derived
                // attribution. Degrading 8,000 rows to `unknown` because the
                // file had a typo is exactly the quiet failure this plan is
                // full of warnings about.
                eprintln!("qontinui-pr: {e}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let runner_dir = sa::metadata::default_runner_dir();
    let opts = sa::BackfillOptions {
        homes,
        // The runner's own lifecycle registry — primary plus every discovered
        // `instance-*` secondary — is what supplies the tenant, the account
        // binding, the session name and the observed open/closed state for the
        // sessions it knows.
        registry: sa::metadata::load_all_registries(&runner_dir),
        device_bindings: qontinui_runner_lib::pair::read_paired_binding_tenant_ids(),
        repo_map: tenant_repo_map,
        device_id: qontinui_runner_lib::machine_identity::read_device_id().ok(),
        machine_hostname: sa::machine_hostname(),
        machine_pin_tenant: sa::machine_pin_tenant(),
        idle_cutoff_ms: parsed
            .idle_hours
            .map(|h| h * 60 * 60 * 1000)
            .unwrap_or(sa::DEFAULT_IDLE_CUTOFF_MS),
        now_ms: chrono::Utc::now().timestamp_millis(),
        limit: parsed.limit,
        account_filter: parsed.account.clone(),
        force: parsed.force,
    };

    let state_path = parsed
        .state_file
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(sa::default_state_path);
    let mut state = sa::push::ScanState::load(&state_path);

    // Resolve the backend BEFORE scanning, so a misconfigured run fails in a
    // second rather than after reading 3.5 GB. Flag-first, for the reason the
    // sibling backfill documents: a runner terminal exports the env vars, so
    // threading `--backend` into the lowest-precedence slot would silently
    // ignore it exactly where an operator reaches for it.
    let sink = if parsed.dry_run {
        None
    } else {
        let base = match qontinui_runner_lib::plan_workunit_adapter::body_push::backend_base_from_flag_or_env(
            parsed.backend.clone(),
        ) {
            Some(b) => b,
            None => {
                eprintln!(
                    "qontinui-pr: no qontinui-web backend configured — pass --backend <url> or \
                     set $QONTINUI_WEB_BACKEND_URL. Refusing to guess a host for a transcript \
                     archive push."
                );
                return ExitCode::from(2);
            }
        };
        println!("archiving to {base} …");
        Some(sa::push::HttpSessionSink::new(&base))
    };

    // The sink is async (it shares `reqwest`'s async client with the runner's
    // own adapters); this bin has no ambient runtime, so give it a
    // single-threaded one rather than duplicating the client as blocking.
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("qontinui-pr: build tokio runtime: {e}");
            return ExitCode::from(1);
        }
    };

    let report = runtime.block_on(sa::backfill(
        &opts,
        sink.as_ref().map(|s| s as &dyn sa::push::SessionSink),
        &mut state,
    ));

    println!("{}", report.render());

    if parsed.dry_run {
        println!(
            "dry run: nothing was sent. Every number above — including the tenant_source \
             histogram and the detector findings — is what a real run would report."
        );
        return ExitCode::SUCCESS;
    }

    // Best-effort: the cache is an optimisation, and by this point the corpus
    // is already archived. Say so rather than failing a successful run.
    if let Err(e) = state.save(&state_path) {
        eprintln!(
            "qontinui-pr: warning: could not write the re-scan cache {}: {e:#} — the archive \
             is unaffected; the next run will simply re-upload unchanged transcripts.",
            state_path.display()
        );
    }

    if report.errors > 0 {
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// First line of stdin (for `--title -`).
fn first_stdin_line() -> Option<String> {
    let stdin = std::io::stdin();
    let mut line = String::new();
    stdin.lock().read_line(&mut line).ok()?;
    let trimmed = line.trim_end_matches(['\r', '\n']).to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// Run `git <args>` in cwd and return trimmed stdout on success.
fn git_stdout(args: &[&str]) -> Option<String> {
    // git-env-ok: a console tool run by the user in their own shell — the
    // repo the inherited environment names IS the repo the user means, so
    // the runner's repository-local scrub (`process_helpers::no_window`)
    // would be wrong here.
    let out = std::process::Command::new("git")
        .args(args)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Extract `owner/name` from a git remote URL. Handles the common GitHub
/// forms: `https://github.com/owner/name(.git)`, `git@github.com:owner/name(.git)`,
/// and `ssh://git@github.com/owner/name(.git)`.
fn repo_from_remote_url(url: &str) -> Option<String> {
    let url = url.trim().trim_end_matches('/');
    let tail = if let Some(rest) = url.strip_prefix("git@") {
        // git@host:owner/name
        rest.split_once(':')?.1
    } else if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("ssh://"))
    {
        // [git@]host/owner/name
        rest.split_once('/')?.1
    } else {
        return None;
    };
    let tail = tail.trim_end_matches(".git");
    let (owner_path, name) = tail.rsplit_once('/')?;
    // The owner is the LAST path segment before the repo name (drops any
    // leading path noise on unusual remotes).
    let owner = owner_path.rsplit('/').next()?;
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

/// A discovered session credential: the coord-mcp proxy nonce plus the bound
/// runner port parsed from the entry's `/coord-mcp` URL (when present).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionMcpConfig {
    nonce: String,
    port: Option<u16>,
}

/// The env var the runner exports at spawn naming the session's OWN coord-mcp
/// `--mcp-config` file. The literal is the runner's `coord_mcp::MCP_CONFIG_ENV`,
/// which lives in the runner BIN crate (`main.rs`) and so cannot be imported
/// here — the identity shim (`qontinui_shim.rs`) carries the same literal for
/// the same reason.
const MCP_CONFIG_ENV: &str = "QONTINUI_MCP_CONFIG";

/// Why no session credential could be discovered.
#[derive(Debug)]
enum DiscoveryError {
    /// `$QONTINUI_MCP_CONFIG` names a file that cannot be read.
    EnvFileUnreadable { path: PathBuf, error: String },
    /// `$QONTINUI_MCP_CONFIG` names a readable file holding no usable
    /// coord-mcp nonce entry (unparseable JSON, no `coord-mcp`, a static
    /// bearer, a shim entry whose credential file is missing).
    EnvFileNoCredential { path: PathBuf },
    /// The variable is unset/empty and no `.mcp.json` from `cwd` up holds one.
    WalkUpFoundNothing { cwd: PathBuf },
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EnvFileUnreadable { path, error } => write!(
                f,
                "${MCP_CONFIG_ENV} names {} but it cannot be read ({error}) — \
                 typically because the runner retired it or never wrote it, or \
                 because it was the identity shim's self-provisioned temp config, \
                 deleted when its `claude` exited — so \
                 there is no session credential. The `.mcp.json` \
                 walk-up is deliberately NOT tried: an ancestor's file belongs to a \
                 different session and possibly a different tenant. Fallback: \
                 `gh pr create` works where a personal `gh auth login` exists.",
                path.display()
            ),
            Self::EnvFileNoCredential { path } => write!(
                f,
                "${MCP_CONFIG_ENV} names {} but it holds no usable coord-mcp nonce \
                 entry (unparseable JSON, no `coord-mcp` server, a static bearer, or \
                 a stdio shim whose `--credential` file is missing or unparseable). \
                 The `.mcp.json` walk-up is deliberately NOT tried: an ancestor's \
                 file belongs to a different session and possibly a different \
                 tenant. Fallback: `gh pr create` works where a personal \
                 `gh auth login` exists.",
                path.display()
            ),
            Self::WalkUpFoundNothing { cwd } => write!(
                f,
                "no runner session credential found — ${MCP_CONFIG_ENV} is unset or blank and \
                 no `.mcp.json` with a coord-mcp nonce entry lies between {} and the \
                 filesystem root. A stdio shim entry (`coord-mcp-shim.py`) whose \
                 `--credential` file is missing, unreadable, or not a JSON \
                 `{{url, headers}}` object lands here too — check the file it names. \
                 Otherwise this session was not provisioned by the runner, or \
                 provisioning is degraded (check for a `.coord-mcp-status` breadcrumb \
                 in the session workdir). Fallback: `gh pr create` works where a \
                 personal `gh auth login` exists.",
                cwd.display()
            ),
        }
    }
}

/// Discover this session's credential.
///
/// `env_config` is the value of `$QONTINUI_MCP_CONFIG`. When it is set and
/// non-empty it is AUTHORITATIVE: the file it names is parsed with the same
/// [`parse_mcp_json`] the walk-up uses, and a missing or credential-less file
/// is an ERROR — never a fall-through to the walk-up. The walk-up is the hazard
/// this precedence exists to close: from a worktree with no `.mcp.json` of its
/// own it reaches an ancestor's file (the workspace root's), whose nonce is a
/// different session's and may act in a different tenant. A session the runner
/// handed its own config must use that config or nothing.
///
/// Only an unset or empty variable (a session the runner did not provision
/// through `--mcp-config`, or a hand-run shell) falls back to
/// [`find_session_mcp_config`].
fn discover_session_mcp_config(
    cwd: &Path,
    env_config: Option<&std::ffi::OsStr>,
) -> Result<SessionMcpConfig, DiscoveryError> {
    if let Some(raw) = env_config.filter(|v| !v.to_string_lossy().trim().is_empty()) {
        let path = PathBuf::from(raw);
        let text =
            std::fs::read_to_string(&path).map_err(|e| DiscoveryError::EnvFileUnreadable {
                path: path.clone(),
                error: e.to_string(),
            })?;
        return parse_mcp_json(&text).ok_or(DiscoveryError::EnvFileNoCredential { path });
    }
    find_session_mcp_config(cwd).ok_or_else(|| DiscoveryError::WalkUpFoundNothing {
        cwd: cwd.to_path_buf(),
    })
}

/// Walk up from `start` looking for a `.mcp.json` with a coord-mcp proxy
/// entry. First hit wins (the session workdir is the nearest ancestor).
/// Borrowing an ancestor's config is intentional — nested worktrees/subdirs
/// inherit the enclosing session's credential, and the entry pairs the nonce
/// with its issuing runner's port (see the module comment).
fn find_session_mcp_config(start: &Path) -> Option<SessionMcpConfig> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let candidate = d.join(".mcp.json");
        if let Ok(text) = std::fs::read_to_string(&candidate) {
            if let Some(cfg) = parse_mcp_json(&text) {
                return Some(cfg);
            }
        }
        dir = d.parent();
    }
    None
}

/// Parse a `.mcp.json` payload: find a server entry whose URL contains
/// `/coord-mcp` and read its proxy nonce — from
/// `Authorization: Bearer <nonce>` (preferred; the Phase 2 shape) or the legacy
/// `X-Coord-Mcp-Proxy-Key` header, both matched case-insensitively — plus the
/// port embedded in the URL. Entries with NEITHER (e.g. a static-bearer config,
/// whose `Authorization` holds a JWT) are SKIPPED per-entry — a non-nonce
/// `/coord-mcp` entry must not mask a later valid one.
///
/// The `coord-mcp` entry is resolved through
/// `coord_mcp_config::effective_coord_mcp_entry`: an inline `http` entry is
/// read as is, a stdio-shim entry is read from the `{url, headers}` credential
/// file its `--credential` argument names (a missing or unparseable file skips
/// the entry), and a stdio entry that is NOT the fleet shim is never read as a
/// credential. The URL is NOT checked to be loopback — only its port is taken.
/// That is safe because the caller always POSTs to `127.0.0.1:<port>`, so the
/// nonce cannot leave the box through this path whatever host the URL names.
///
/// The nonce extraction itself is `coord_mcp_config::proxy_nonce_from_header_object`
/// — the SAME function the runner's own config readers and `coord doctor` use,
/// so the accepted shapes, the preference order and the nonce-vs-JWT
/// discriminator cannot drift between the walk-up and the door it presents to.
fn parse_mcp_json(text: &str) -> Option<SessionMcpConfig> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let servers = v.get("mcpServers")?.as_object()?;
    // First match wins, so walk entries in NAME order: serde_json's
    // `preserve_order` is on for this build (see `util::json_canon`) and file
    // order would otherwise decide which of two proxy-shaped entries is used.
    let mut servers: Vec<(&String, &serde_json::Value)> = servers.iter().collect();
    servers.sort_by(|a, b| a.0.cmp(b.0));
    for (name, server) in servers {
        // The `coord-mcp` entry is read through the runner's own resolver: a
        // stdio-shaped entry keeps its `url` and `headers` in the credential
        // file it names, and a walk-up that read the entry raw would go dark in
        // every workdir the runner wrote that shape into.
        let resolved: Option<std::borrow::Cow<'_, serde_json::Value>> = if name == "coord-mcp" {
            match effective_coord_mcp_entry(&v) {
                Some(entry) => Some(entry),
                None => continue,
            }
        } else {
            None
        };
        let server: &serde_json::Value = resolved.as_deref().unwrap_or(server);
        let url = server.get("url").and_then(|u| u.as_str()).unwrap_or("");
        if !url.contains("/coord-mcp") {
            continue;
        }
        let Some(nonce) = server
            .get("headers")
            .and_then(proxy_nonce_from_header_object)
        else {
            continue;
        };
        return Some(SessionMcpConfig {
            nonce,
            port: port_from_url(url),
        });
    }
    None
}

/// Port from a `http://host:port/...` URL.
fn port_from_url(url: &str) -> Option<u16> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let host_port = rest.split('/').next()?;
    host_port.rsplit_once(':')?.1.parse().ok()
}

/// Resolve the runner port: the explicit `QONTINUI_RUNNER_API_PORT` override
/// when set (operator escape hatch), else the port from the SAME `.mcp.json`
/// entry that carried the nonce. NO probing/scan fallback — a scanned port can
/// belong to a different runner than the nonce's issuer, which then 401s it.
fn resolve_port(session: &SessionMcpConfig, env_override: Option<&str>) -> Option<u16> {
    if let Some(p) = env_override.and_then(|v| v.trim().parse::<u16>().ok()) {
        return Some(p);
    }
    session.port
}

#[cfg(test)]
mod backfill_tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_the_full_backfill_flag_set() {
        let parsed = parse_backfill_args(&argv(&[
            "--dry-run",
            "--plans-dir",
            "D:/qontinui-root/plans",
            "--archive-dir=D:/qontinui-root/plans/archive",
            "--prompts-dir",
            "D:/qontinui-root/prompts",
            "--backend",
            "http://127.0.0.1:8000",
            "--limit",
            "25",
        ]))
        .expect("must parse");
        assert!(parsed.dry_run);
        assert_eq!(parsed.plans_dir.as_deref(), Some("D:/qontinui-root/plans"));
        assert_eq!(
            parsed.archive_dir.as_deref(),
            Some("D:/qontinui-root/plans/archive")
        );
        assert_eq!(
            parsed.prompts_dir.as_deref(),
            Some("D:/qontinui-root/prompts")
        );
        assert_eq!(parsed.backend.as_deref(), Some("http://127.0.0.1:8000"));
        assert_eq!(parsed.limit, Some(25));
    }

    #[test]
    fn no_flags_is_a_valid_env_driven_invocation() {
        assert_eq!(parse_backfill_args(&[]).unwrap(), BackfillArgs::default());
    }

    /// A flag-shaped value is an error, not a directory named `--dry-run`.
    #[test]
    fn a_flag_like_value_is_rejected() {
        let err = parse_backfill_args(&argv(&["--plans-dir", "--dry-run"])).unwrap_err();
        assert!(err.contains("--plans-dir"), "got {err}");
        assert!(err.contains("flag-like"), "got {err}");
        // …unless spelled with `=`.
        assert_eq!(
            parse_backfill_args(&argv(&["--plans-dir=--weird"]))
                .unwrap()
                .plans_dir
                .as_deref(),
            Some("--weird")
        );
    }

    #[test]
    fn unknown_flags_and_bad_limits_are_rejected() {
        assert!(parse_backfill_args(&argv(&["--nope"])).is_err());
        assert!(parse_backfill_args(&argv(&["--limit", "many"])).is_err());
        assert!(parse_backfill_args(&argv(&["--plans-dir"])).is_err());
    }

    /// The new subcommand must be reachable AND documented — a hand-rolled
    /// dispatch and a hand-written USAGE string can drift silently.
    #[test]
    fn the_subcommand_is_documented_in_usage() {
        assert!(USAGE.contains("plan-library-backfill"));
        assert!(USAGE.contains("--dry-run"));
        assert!(USAGE.contains("QONTINUI_PROMPTS_DIR"));
    }

    // ---- plan-workunit-backfill -------------------------------------------

    #[test]
    fn workunit_backfill_parses_its_full_flag_set() {
        let parsed = parse_workunit_backfill_args(&argv(&[
            "--dry-run",
            "--plans-dir",
            "/home/x/qontinui-dev-notes/plans",
            "--coord=https://coord.qontinui.io",
            "--limit",
            "40",
        ]))
        .expect("must parse");
        assert!(parsed.dry_run);
        assert_eq!(
            parsed.plans_dir.as_deref(),
            Some("/home/x/qontinui-dev-notes/plans")
        );
        assert_eq!(parsed.coord.as_deref(), Some("https://coord.qontinui.io"));
        assert_eq!(parsed.limit, Some(40));
    }

    #[test]
    fn workunit_backfill_rejects_flag_like_values_and_junk() {
        let err = parse_workunit_backfill_args(&argv(&["--plans-dir", "--dry-run"])).unwrap_err();
        assert!(err.contains("flag-like"), "got {err}");
        assert!(parse_workunit_backfill_args(&argv(&["--backend", "x"])).is_err());
        assert!(parse_workunit_backfill_args(&argv(&["--limit", "lots"])).is_err());
        assert_eq!(
            parse_workunit_backfill_args(&[]).unwrap(),
            WorkUnitBackfillArgs::default()
        );
    }

    /// Full precedence, tested against SUPPLIED candidates rather than the
    /// ambient process environment — the earlier version of this test never set
    /// a variable, so the property in its own name went unverified and its
    /// result depended on the box it ran on.
    ///
    /// Two rungs only: the flag, then `QONTINUI_PLANS_DIR`. The retired
    /// adapter env var is not a rung — the loop no longer reads it either, so
    /// there is no "different corpus than the loop" for it to guard against.
    #[test]
    fn workunit_backfill_plans_dir_precedence_is_flag_then_plans_env() {
        let d = |v: &str| Some(v.to_string());
        assert_eq!(
            resolve_backfill_plans_dir_from(d("/flag"), d("/plans")),
            Some(("/flag".to_string(), "--plans-dir"))
        );
        assert_eq!(
            resolve_backfill_plans_dir_from(None, d("/plans")),
            Some(("/plans".to_string(), "QONTINUI_PLANS_DIR"))
        );
        assert_eq!(resolve_backfill_plans_dir_from(None, None), None);
        // Blank is UNSET at every layer — never a directory named "   ".
        assert_eq!(
            resolve_backfill_plans_dir_from(d("   "), d("/plans")),
            Some(("/plans".to_string(), "QONTINUI_PLANS_DIR"))
        );
        assert_eq!(
            resolve_backfill_plans_dir_from(d("/flag"), d("  "))
                .unwrap()
                .0,
            "/flag"
        );
    }

    /// The coord base has the same shape, and the same blank-is-unset rule —
    /// the arm most likely to surprise is a blank `--coord` silently falling
    /// through to the ambient environment (or, worse, to the profile's
    /// production URL), so pin it.
    #[test]
    fn workunit_backfill_coord_base_precedence_and_blank_handling() {
        let d = |v: &str| Some(v.to_string());
        assert_eq!(
            resolve_backfill_coord_base_from(d("http://flag"), d("http://env"), d("http://prof")),
            Some(("http://flag".to_string(), "--coord"))
        );
        assert_eq!(
            resolve_backfill_coord_base_from(None, d("http://env"), d("http://prof")),
            Some(("http://env".to_string(), "COORD_HTTP_URL"))
        );
        assert_eq!(
            resolve_backfill_coord_base_from(None, None, d("http://prof")),
            Some(("http://prof".to_string(), "the runner's connected profile"))
        );
        assert_eq!(resolve_backfill_coord_base_from(None, None, None), None);
        assert_eq!(
            resolve_backfill_coord_base_from(d(" "), None, d("http://prof")),
            Some(("http://prof".to_string(), "the runner's connected profile")),
            "a blank --coord is unset, not a base URL of \" \""
        );
    }

    /// `--limit 0` parses, and is then REFUSED — the refusal is what keeps the
    /// preflight probe's slice index non-empty, so it is tested, not assumed.
    #[test]
    fn workunit_backfill_limit_zero_is_refused() {
        let zero = parse_workunit_backfill_args(&argv(&["--limit", "0"])).unwrap();
        assert_eq!(zero.limit, Some(0));
        let err = reject_zero_limit(&zero).unwrap_err();
        assert!(err.contains("--limit 0"), "got {err}");
        assert!(reject_zero_limit(&WorkUnitBackfillArgs::default()).is_ok());
        assert!(reject_zero_limit(
            &parse_workunit_backfill_args(&argv(&["--limit", "1"])).unwrap()
        )
        .is_ok());
    }

    /// USAGE must document the second backfill too, and must name the gate it
    /// routes around — an operator reading `--help` on a machine that ingests
    /// nothing needs to be told why.
    #[test]
    fn the_workunit_subcommand_is_documented_in_usage() {
        assert!(USAGE.contains("plan-workunit-backfill"));
        assert!(USAGE.contains("--coord <url>"));
        assert!(USAGE.contains("paths.plans_dir"));
        // The dry run's blind spot must be documented, not discovered.
        assert!(USAGE.contains("it cannot tell you which units would transition"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A push error outranks an incomplete read; an incomplete read alone is 3,
    /// never 0 — a script must not read a subset as the whole catch-up.
    #[test]
    fn backfill_exit_code_precedence() {
        assert_eq!(backfill_exit_code(false, true), 0);
        assert_eq!(backfill_exit_code(false, false), BACKFILL_INCOMPLETE_EXIT);
        assert_eq!(backfill_exit_code(true, true), 1);
        assert_eq!(backfill_exit_code(true, false), 1);
        assert_ne!(BACKFILL_INCOMPLETE_EXIT, 2, "2 is the usage/config refusal");
    }

    #[test]
    fn usage_documents_the_workunit_backfill_exit_codes() {
        let wu = USAGE
            .split("`plan-workunit-backfill` is its WORK-UNIT half")
            .nth(1)
            .and_then(|rest| rest.split("\n\n").next())
            .expect("the work-unit paragraph exists");
        // Reflowing the help text must not break the pin, so compare words.
        let wu = wu.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(wu.contains("3 the plans were not all read"), "{wu}");
        assert!(
            wu.contains("pushes NOTHING when that ref cannot be fetched or read, dry run included"),
            "{wu}"
        );
    }

    #[test]
    fn parse_args_full_flag_set() {
        let args: Vec<String> = [
            "--repo",
            "qontinui/qontinui-runner",
            "--head",
            "feat/x",
            "--base",
            "develop",
            "--title",
            "feat: x",
            "--body",
            "body text",
            "--draft",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let parsed = parse_pr_create_args(&args).unwrap();
        assert_eq!(parsed.repo.as_deref(), Some("qontinui/qontinui-runner"));
        assert_eq!(parsed.head.as_deref(), Some("feat/x"));
        assert_eq!(parsed.base.as_deref(), Some("develop"));
        assert_eq!(parsed.title.as_deref(), Some("feat: x"));
        assert_eq!(parsed.body.as_deref(), Some("body text"));
        assert!(parsed.draft);
    }

    fn exempt(class: &str, reason: &str) -> (String, String) {
        (class.to_string(), reason.to_string())
    }

    #[test]
    fn intake_exempt_accepts_both_spellings() {
        for (value, class, reason) in [
            (
                "operator — decision_record/x",
                "operator",
                "decision_record/x",
            ),
            (
                "operator – decision_record/x",
                "operator",
                "decision_record/x",
            ),
            (
                "operator - decision_record/x",
                "operator",
                "decision_record/x",
            ),
            (
                "operator: decision_record/x",
                "operator",
                "decision_record/x",
            ),
            (
                "operator:decision_record/x",
                "operator",
                "decision_record/x",
            ),
            ("red-main — main is red", "red-main", "main is red"),
            ("red-main: a - b: c", "red-main", "a - b: c"),
            (
                "operator — ruling: covers o/r — all",
                "operator",
                "ruling: covers o/r — all",
            ),
            ("  operator  —  spaced  ", "operator", "spaced"),
        ] {
            assert_eq!(
                parse_intake_exempt(value),
                Ok(exempt(class, reason)),
                "{value:?}"
            );
        }
    }

    #[test]
    fn intake_exempt_refuses_unusable_values() {
        for (value, why) in [
            ("", "no separator"),
            ("operator", "no separator"),
            ("operator decision_record/x", "no separator"),
            ("operator —decision_record/x", "no separator"),
            ("operator —", "reason is empty"),
            ("operator:", "reason is empty"),
            (": decision_record/x", "class is empty"),
            ("operator — a\nb", "line break"),
            ("operator: a\r", "line break"),
        ] {
            let err = parse_intake_exempt(value).unwrap_err();
            assert!(err.contains(why), "{value:?}: {err}");
        }
    }

    #[test]
    fn intake_exempt_flag_wins_over_the_variable() {
        use std::ffi::OsStr;
        let flag = Some("red-main — main is red");
        let from_flag = Ok(Some(exempt("red-main", "main is red")));
        assert_eq!(resolve_intake_exempt(flag, None), from_flag);
        assert_eq!(
            resolve_intake_exempt(flag, Some(OsStr::new("operator: x"))),
            from_flag
        );
        assert_eq!(
            resolve_intake_exempt(flag, Some(OsStr::new("malformed"))),
            from_flag
        );
        assert_eq!(
            resolve_intake_exempt(None, Some(OsStr::new("operator: x"))),
            Ok(Some(exempt("operator", "x")))
        );
        assert_eq!(
            resolve_intake_exempt(None, Some(OsStr::new("  "))),
            Ok(None)
        );
        assert_eq!(resolve_intake_exempt(None, None), Ok(None));

        // An empty flag is a refusal, not "none", and does not fall back.
        let err = resolve_intake_exempt(Some(""), Some(OsStr::new("operator: x"))).unwrap_err();
        assert!(err.starts_with("--intake-exempt: "), "{err}");
        let err = resolve_intake_exempt(None, Some(OsStr::new("malformed"))).unwrap_err();
        assert!(err.starts_with("$QONTINUI_INTAKE_EXEMPT: "), "{err}");
        assert!(
            err.contains("'<class> — <reason>' or '<class>: <reason>'"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn intake_exempt_variable_that_is_not_unicode_is_an_error() {
        use std::os::unix::ffi::OsStrExt;
        let raw = std::ffi::OsStr::from_bytes(b"operator \x97 x");
        let err = resolve_intake_exempt(None, Some(raw)).unwrap_err();
        assert!(err.contains("$QONTINUI_INTAKE_EXEMPT"), "{err}");
    }

    #[test]
    fn payload_carries_the_exemption_and_the_chain_reason_only_when_given() {
        let mut args = PrCreateArgs::default();
        assert_eq!(
            pr_create_payload(&args, "o/r", "h", "t", None, None),
            serde_json::json!({"repo": "o/r", "head": "h", "base": "main", "title": "t"})
        );
        args.base = Some("develop".to_string());
        args.draft = true;
        args.allow_chain_reason = Some("the head is unlandable".to_string());
        assert_eq!(
            pr_create_payload(
                &args,
                "o/r",
                "h",
                "t",
                Some("text"),
                Some(&exempt("operator", "decision_record/x")),
            ),
            serde_json::json!({
                "repo": "o/r",
                "head": "h",
                "base": "develop",
                "title": "t",
                "body": "text",
                "draft": true,
                "intake_exempt": {"class": "operator", "reason": "decision_record/x"},
                "allow_chain_reason": "the head is unlandable",
            })
        );
    }

    #[test]
    fn parse_args_reads_the_exemption_and_chain_reason_flags() {
        let parse = |args: &[&str]| {
            parse_pr_create_args(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        for args in [
            &[
                "--intake-exempt",
                "operator — x",
                "--allow-chain-reason",
                "why",
            ][..],
            &["--intake-exempt=operator — x", "--allow-chain-reason=why"][..],
        ] {
            let parsed = parse(args).unwrap();
            assert_eq!(parsed.intake_exempt.as_deref(), Some("operator — x"));
            assert_eq!(parsed.allow_chain_reason.as_deref(), Some("why"));
        }
        for args in [
            &["--intake-exempt"][..],
            &["--allow-chain-reason"][..],
            &["--allow-chain-reason", "--draft"][..],
            &["--allow-chain-reason="][..],
            &["--allow-chain-reason", "  "][..],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn chain_refusal_names_the_flag_and_other_refusals_do_not() {
        let hint = create_refusal_hint(409, r#"{"error":"supersession_chain_too_long"}"#);
        assert!(hint.unwrap().contains("--allow-chain-reason"));
        assert_eq!(
            create_refusal_hint(409, r#"{"error":"repo_intake_new_pr_held"}"#),
            None
        );
        assert_eq!(create_refusal_hint(409, "not json"), None);
    }

    #[test]
    fn parse_args_rejects_unknown_flag_and_missing_value() {
        let bad: Vec<String> = vec!["--frobnicate".to_string()];
        assert!(parse_pr_create_args(&bad).is_err());
        let dangling: Vec<String> = vec!["--title".to_string()];
        assert!(parse_pr_create_args(&dangling).is_err());
    }

    #[test]
    fn parse_args_rejects_flag_like_value() {
        // `--title --draft` must NOT yield a PR titled "--draft".
        let args: Vec<String> = ["--title", "--draft"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let err = parse_pr_create_args(&args).unwrap_err();
        assert!(err.contains("--title"), "{err}");
        assert!(
            err.contains("--flag=value")
                || err.contains("--title=<value>")
                || err.contains("--title="),
            "{err}"
        );
        // A single-dash value is fine (`--title -` is the stdin sentinel).
        let ok: Vec<String> = ["--title", "-"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            parse_pr_create_args(&ok).unwrap().title.as_deref(),
            Some("-")
        );
    }

    #[test]
    fn parse_args_supports_flag_equals_value_form() {
        // Values that legitimately begin with `--` use the `=` form.
        let args: Vec<String> = ["--title=--weird title", "--base=main", "--draft"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let parsed = parse_pr_create_args(&args).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("--weird title"));
        assert_eq!(parsed.base.as_deref(), Some("main"));
        assert!(parsed.draft);
        // Value containing `=` splits only on the FIRST `=`.
        let args: Vec<String> = vec!["--body=a=b=c".to_string()];
        assert_eq!(
            parse_pr_create_args(&args).unwrap().body.as_deref(),
            Some("a=b=c")
        );
        // --draft takes no value.
        assert!(parse_pr_create_args(&["--draft=true".to_string()]).is_err());
    }

    #[test]
    fn repo_from_remote_url_handles_common_github_forms() {
        for url in [
            "https://github.com/qontinui/qontinui-runner.git",
            "https://github.com/qontinui/qontinui-runner",
            "git@github.com:qontinui/qontinui-runner.git",
            "ssh://git@github.com/qontinui/qontinui-runner.git",
            "https://github.com/qontinui/qontinui-runner/",
        ] {
            assert_eq!(
                repo_from_remote_url(url).as_deref(),
                Some("qontinui/qontinui-runner"),
                "{url}"
            );
        }
        assert_eq!(repo_from_remote_url("not-a-url"), None);
        assert_eq!(repo_from_remote_url("https://github.com/loner"), None);
    }

    #[test]
    fn parse_mcp_json_reads_proxy_nonce_and_port() {
        let text = r#"{
            "mcpServers": {
                "coord-mcp": {
                    "type": "http",
                    "url": "http://127.0.0.1:9877/coord-mcp",
                    "headers": { "X-Coord-Mcp-Proxy-Key": "abc123" }
                }
            }
        }"#;
        let cfg = parse_mcp_json(text).unwrap();
        assert_eq!(cfg.nonce, "abc123");
        assert_eq!(cfg.port, Some(9877));
    }

    #[test]
    fn parse_mcp_json_header_lookup_is_case_insensitive() {
        let text = r#"{
            "mcpServers": {
                "coord-mcp": {
                    "url": "http://127.0.0.1:9876/coord-mcp",
                    "headers": { "x-coord-mcp-proxy-key": "n0nce" }
                }
            }
        }"#;
        assert_eq!(parse_mcp_json(text).unwrap().nonce, "n0nce");
    }

    #[test]
    fn parse_mcp_json_ignores_static_bearer_configs() {
        // Agent-path static-bearer shape (no nonce header) must yield None —
        // the CLI cannot authenticate the loopback route with a bearer.
        let text = r#"{
            "mcpServers": {
                "coord-mcp": {
                    "url": "https://coord.qontinui.io/mcp",
                    "headers": { "Authorization": "Bearer xyz" }
                }
            }
        }"#;
        assert!(parse_mcp_json(text).is_none());
    }

    #[test]
    fn parse_mcp_json_skips_non_nonce_entry_without_masking_later_valid_one() {
        // A `/coord-mcp` entry WITHOUT the nonce header must be skipped
        // per-entry (continue), so a later valid entry is still found —
        // previously a `?` aborted the whole parse.
        let text = r#"{
            "mcpServers": {
                "coord-mcp-static": {
                    "url": "http://127.0.0.1:9876/coord-mcp",
                    "headers": { "X-Unrelated": "no-nonce-here" }
                },
                "coord-mcp": {
                    "url": "http://127.0.0.1:9877/coord-mcp",
                    "headers": { "X-Coord-Mcp-Proxy-Key": "later-valid" }
                }
            }
        }"#;
        let cfg = parse_mcp_json(text).unwrap();
        assert_eq!(cfg.nonce, "later-valid");
        assert_eq!(cfg.port, Some(9877));
    }

    #[test]
    fn port_from_url_parses_loopback_urls() {
        assert_eq!(port_from_url("http://127.0.0.1:9877/coord-mcp"), Some(9877));
        assert_eq!(port_from_url("http://localhost:9876/x"), Some(9876));
        assert_eq!(port_from_url("https://coord.qontinui.io/mcp"), None);
    }

    #[test]
    fn resolve_port_pairs_config_port_with_nonce_env_is_explicit_override() {
        let session = SessionMcpConfig {
            nonce: "n".to_string(),
            port: Some(9878),
        };
        // Default: the port from the SAME .mcp.json as the nonce.
        assert_eq!(resolve_port(&session, None), Some(9878));
        // Explicit env override wins.
        assert_eq!(resolve_port(&session, Some("9899")), Some(9899));
        // Garbled env is ignored — falls back to the config port.
        assert_eq!(resolve_port(&session, Some("not-a-port")), Some(9878));
        // No port anywhere → None (caller errors out; NO scanning fallback).
        let portless = SessionMcpConfig {
            nonce: "n".to_string(),
            port: None,
        };
        assert_eq!(resolve_port(&portless, None), None);
        assert_eq!(resolve_port(&portless, Some("9880")), Some(9880));
    }

    #[test]
    fn find_session_mcp_config_walks_up_from_nested_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"coord-mcp":{"url":"http://127.0.0.1:9878/coord-mcp","headers":{"X-Coord-Mcp-Proxy-Key":"walkup"}}}}"#,
        )
        .unwrap();
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        let cfg = find_session_mcp_config(&nested).unwrap();
        assert_eq!(cfg.nonce, "walkup");
        assert_eq!(cfg.port, Some(9878));
    }

    fn proxy_mcp_json(port: u16, nonce: &str) -> String {
        format!(
            r#"{{"mcpServers":{{"coord-mcp":{{"url":"http://127.0.0.1:{port}/coord-mcp","headers":{{"Authorization":"Bearer {nonce}"}}}}}}}}"#
        )
    }

    /// The session's own `$QONTINUI_MCP_CONFIG` file wins over a `.mcp.json`
    /// in the cwd itself (the NEAREST walk-up hit) — and over the ancestor one
    /// the 9ab6bae0 hazard is about.
    #[test]
    fn discovery_prefers_the_env_config_over_a_nearer_mcp_json() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join(".mcp.json"), proxy_mcp_json(9876, "root-nonce")).unwrap();
        let cwd = root.join("worktree");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join(".mcp.json"), proxy_mcp_json(9877, "cwd-nonce")).unwrap();
        let own = root.join("app-data").join("session.mcp.json");
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, proxy_mcp_json(9881, "own-nonce")).unwrap();

        let cfg = discover_session_mcp_config(&cwd, Some(own.as_os_str())).unwrap();
        assert_eq!(cfg.nonce, "own-nonce");
        assert_eq!(cfg.port, Some(9881), "the port comes from the same file");
    }

    /// Unset or empty (including whitespace-only) env: the walk-up runs
    /// exactly as before, ancestor borrowing included.
    #[test]
    fn discovery_falls_back_to_the_walk_up_when_the_env_is_unset_or_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join(".mcp.json"), proxy_mcp_json(9878, "walkup")).unwrap();
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        for env in [None, Some(""), Some("   ")] {
            let cfg = discover_session_mcp_config(&nested, env.map(std::ffi::OsStr::new))
                .unwrap_or_else(|e| panic!("env {env:?}: {e}"));
            assert_eq!(cfg.nonce, "walkup", "env {env:?}");
            assert_eq!(cfg.port, Some(9878), "env {env:?}");
        }
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            discover_session_mcp_config(empty.path(), None),
            Err(DiscoveryError::WalkUpFoundNothing { .. })
        ));
    }

    /// A set-but-missing env file is an error naming the path, and the
    /// walk-up — which WOULD find a credential here — is not consulted.
    #[test]
    fn discovery_refuses_a_missing_env_file_without_walking_up() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join(".mcp.json"), proxy_mcp_json(9876, "root-nonce")).unwrap();
        let missing = root.join("retired").join("session.mcp.json");

        let err = discover_session_mcp_config(root, Some(missing.as_os_str())).unwrap_err();
        assert!(
            matches!(&err, DiscoveryError::EnvFileUnreadable { path, .. } if path == &missing),
            "{err:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains(&missing.display().to_string()), "{msg}");
        assert!(msg.contains(MCP_CONFIG_ENV), "{msg}");
        assert!(!msg.contains("root-nonce"), "{msg}");
    }

    /// A set env file that parses to no nonce entry (garbage, or a static
    /// bearer) is the same refusal class: no walk-up.
    #[test]
    fn discovery_refuses_a_credential_less_env_file_without_walking_up() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join(".mcp.json"), proxy_mcp_json(9876, "root-nonce")).unwrap();
        for (i, body) in [
            "not json".to_string(),
            r#"{"mcpServers":{}}"#.to_string(),
            r#"{"mcpServers":{"coord-mcp":{"url":"https://coord.qontinui.io/coord-mcp","headers":{"Authorization":"Bearer eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ4In0.c2ln"}}}}"#.to_string(),
        ]
        .iter()
        .enumerate()
        {
            let own = root.join(format!("own-{i}.json"));
            std::fs::write(&own, body).unwrap();
            let err = discover_session_mcp_config(root, Some(own.as_os_str())).unwrap_err();
            assert!(
                matches!(&err, DiscoveryError::EnvFileNoCredential { path } if path == &own),
                "body {body:?}: {err:?}"
            );
            assert!(err.to_string().contains(&own.display().to_string()));
        }
    }

    /// Write a stdio-shim `.mcp.json` into `dir` in the shape
    /// `coord_mcp::write_coord_mcp_proxy_config` emits when the stdio gate is
    /// open (pinned by `coord_mcp`'s
    /// `write_coord_mcp_proxy_config_emits_the_stdio_shim_shape_when_the_gate_is_open`):
    /// `type: "stdio"`, `args: [<…>/coord-mcp-shim.py, "--credential", <abs path>]`,
    /// and NO `url`/`headers` in the document itself.
    fn write_stdio_shim_mcp_json(dir: &Path, credential: &Path) {
        let doc = serde_json::json!({
            "mcpServers": {
                "coord-mcp": {
                    "type": "stdio",
                    "command": "python",
                    "args": [
                        dir.join("scripts").join("coord-mcp-shim.py").to_string_lossy(),
                        "--credential",
                        credential.to_string_lossy(),
                    ],
                }
            }
        });
        std::fs::write(dir.join(".mcp.json"), doc.to_string()).unwrap();
    }

    /// The flat `{url, headers}` credential file the shim's `load_credential`
    /// reads, as the runner writes it: both the legacy `X-Coord-Mcp-Proxy-Key`
    /// and the Phase 2 `Authorization: Bearer` header carry the nonce.
    fn write_shim_credential(path: &Path, port: u16, nonce: &str) {
        let cred = serde_json::json!({
            "url": format!("http://127.0.0.1:{port}/coord-mcp"),
            "headers": {
                "X-Coord-Mcp-Proxy-Key": nonce,
                "Authorization": format!("Bearer {nonce}"),
            },
        });
        std::fs::write(path, cred.to_string()).unwrap();
    }

    /// (a) A stdio-shim entry keeps its `url` and `headers` in the credential
    /// file it names; the walk-up must resolve the nonce AND the port through
    /// that file (`effective_coord_mcp_entry`), not from the raw entry, which
    /// carries neither.
    #[test]
    fn walk_up_resolves_a_stdio_shim_entry_through_its_credential_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let credential = root.join("coord-mcp-credential.json");
        write_shim_credential(&credential, 9881, "shimnonce");
        write_stdio_shim_mcp_json(root, &credential);
        let nested = root.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();

        let cfg = find_session_mcp_config(&nested).expect("shim entry must resolve");
        assert_eq!(cfg.nonce, "shimnonce");
        assert_eq!(cfg.port, Some(9881));
    }

    /// (b) A nearer stdio-shim entry whose credential file is MISSING resolves
    /// to nothing, and must not mask a valid `.mcp.json` farther up.
    ///
    /// (b) and (c) pin the OUTCOME — a bad credential file is never misread as
    /// a credential, and neither panics nor stops the walk. They cannot tell
    /// the resolver's failure arm from a raw read of the entry (which carries
    /// no `url`, so also yields nothing); (a) is the case that pins the
    /// resolver is used at all.
    #[test]
    fn walk_up_skips_a_shim_entry_with_a_missing_credential_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let near = root.join("near");
        std::fs::create_dir_all(&near).unwrap();
        let missing = near.join("no-such-credential.json");
        write_stdio_shim_mcp_json(&near, &missing);
        assert!(
            parse_mcp_json(&std::fs::read_to_string(near.join(".mcp.json")).unwrap()).is_none(),
            "a shim entry with no credential file must resolve to nothing"
        );

        let far_credential = root.join("far-credential.json");
        write_shim_credential(&far_credential, 9882, "farnonce");
        write_stdio_shim_mcp_json(root, &far_credential);

        let cfg = find_session_mcp_config(&near).expect("walk-up must reach the farther file");
        assert_eq!(cfg.nonce, "farnonce");
        assert_eq!(cfg.port, Some(9882));
    }

    /// (c) A nearer stdio-shim entry whose credential file is UNPARSEABLE
    /// resolves to nothing, and must not mask a valid `.mcp.json` farther up.
    #[test]
    fn walk_up_skips_a_shim_entry_with_an_unparseable_credential_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let near = root.join("near");
        std::fs::create_dir_all(&near).unwrap();
        let garbled = near.join("garbled-credential.json");
        std::fs::write(&garbled, "{ not json").unwrap();
        write_stdio_shim_mcp_json(&near, &garbled);
        assert!(
            parse_mcp_json(&std::fs::read_to_string(near.join(".mcp.json")).unwrap()).is_none(),
            "a shim entry with an unparseable credential file must resolve to nothing"
        );

        std::fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"coord-mcp":{"url":"http://127.0.0.1:9883/coord-mcp","headers":{"Authorization":"Bearer httpnonce"}}}}"#,
        )
        .unwrap();

        let cfg = find_session_mcp_config(&near).expect("walk-up must reach the farther file");
        assert_eq!(cfg.nonce, "httpnonce");
        assert_eq!(cfg.port, Some(9883));
    }

    /// (d) A stdio entry that is NOT the fleet shim (`args[0]` is not
    /// `coord-mcp-shim.py`) must not have its `--credential` argument read as
    /// a credential file — even when that file holds a well-formed
    /// `{url, headers}`. Only the shim check (`config_doc_is_stdio_shim`)
    /// keeps this entry dark, so dropping it reddens this case.
    #[test]
    fn walk_up_does_not_read_a_non_shim_stdio_entrys_credential_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let credential = root.join("valid-credential.json");
        write_shim_credential(&credential, 9884, "notashim");
        let doc = serde_json::json!({
            "mcpServers": {
                "coord-mcp": {
                    "type": "stdio",
                    "command": "node",
                    "args": ["server.js", "--credential", credential.to_string_lossy()],
                }
            }
        });
        // Parsed directly rather than walked: a walk-up from a temp dir would
        // continue into the real ancestors, which this case must not depend on.
        assert!(
            parse_mcp_json(&doc.to_string()).is_none(),
            "a non-shim stdio entry's --credential file must not be read as a session credential"
        );
    }

    /// Phase 2 (plan 2026-08-20): the runner now emits the nonce in
    /// `Authorization: Bearer <nonce>` as well. This walk-up is a genuine
    /// reader break if it only knows the legacy name — against an
    /// Authorization-only config it would find NO key at all and the CLI would
    /// have nothing to send, silently (`continue` → `None`).
    #[test]
    fn walk_up_reads_the_nonce_from_authorization_too() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join(".mcp.json"),
            r#"{"mcpServers":{"coord-mcp":{"url":"http://127.0.0.1:9878/coord-mcp","headers":{"Authorization":"Bearer authshape"}}}}"#,
        )
        .unwrap();
        let cfg = find_session_mcp_config(root).unwrap();
        assert_eq!(cfg.nonce, "authshape");
        assert_eq!(cfg.port, Some(9878));
    }

    /// Both present → `Authorization` wins, matching the runner's request-side
    /// resolver so the CLI can never present the losing key.
    #[test]
    fn walk_up_prefers_authorization_when_both_headers_are_present() {
        let cfg = parse_mcp_json(
            r#"{"mcpServers":{"coord-mcp":{"url":"http://127.0.0.1:9878/coord-mcp","headers":{"Authorization":"Bearer fromauth","X-Coord-Mcp-Proxy-Key":"fromlegacy"}}}}"#,
        )
        .unwrap();
        assert_eq!(cfg.nonce, "fromauth");
    }

    /// A STATIC-BEARER entry (a real JWT in `Authorization`) is still skipped
    /// per-entry rather than presented as a proxy key — and must not mask a
    /// later valid entry.
    #[test]
    fn walk_up_skips_a_static_bearer_entry_and_keeps_scanning() {
        let cfg = parse_mcp_json(
            r#"{"mcpServers":{"coord-mcp":{"url":"https://coord.example.test/coord-mcp","headers":{"Authorization":"Bearer eyJhbGciOiJFZERTQSJ9.eyJhIjoxfQ.c2ln"}},"coord-mcp-proxy":{"url":"http://127.0.0.1:9878/coord-mcp","headers":{"Authorization":"Bearer realnonce"}}}}"#,
        )
        .unwrap();
        assert_eq!(cfg.nonce, "realnonce");
        assert_eq!(cfg.port, Some(9878));
    }

    /// Two proxy-shaped entries: the first by NAME wins, not the first in the
    /// file (serde_json `preserve_order` is on for this build).
    #[test]
    fn parse_mcp_json_picks_the_first_entry_by_name_not_file_order() {
        let text = r#"{
            "mcpServers": {
                "zeta": {
                    "url": "http://127.0.0.1:9890/coord-mcp",
                    "headers": { "X-Coord-Mcp-Proxy-Key": "zeta-nonce" }
                },
                "alpha": {
                    "url": "http://127.0.0.1:9891/coord-mcp",
                    "headers": { "X-Coord-Mcp-Proxy-Key": "alpha-nonce" }
                }
            }
        }"#;
        let cfg = parse_mcp_json(text).unwrap();
        assert_eq!(cfg.nonce, "alpha-nonce");
        assert_eq!(cfg.port, Some(9891));
    }
}
