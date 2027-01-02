//! Phase 8 — Tier-3 free-text → registry action resolver.
//!
//! The CommandBar's two synchronous tiers (slash autocomplete, declarative
//! regex patterns) cover the long tail of expected phrasings; this module
//! catches the rest by spawning the local `claude` CLI as a one-shot
//! subprocess and asking it to route a user's free-text prompt to a
//! registered action with structured-output enforcement.
//!
//! ## Architecture choice — local subprocess, not HTTP
//!
//! The plan's vet pass made this an explicit decision per
//! `feedback_no_anthropic_api`: the operator pays per Claude Code
//! subscription, not per-token. Calling `api.anthropic.com` from coord
//! or runner would be a double-bill failure mode. The mandated pattern
//! is the same one used by `agent_runtime.rs:638-670` — spawn `claude`
//! via tokio and pipe the prompt through. Each invocation re-uses the
//! operator's existing OAuth/keychain auth.
//!
//! ## CLI flags validated against `claude --help`
//!
//! - `-p / --print` — non-interactive mode
//! - `--output-format json` — wraps the response in a metadata envelope
//! - `--json-schema <schema>` — enforces structured output; the model
//!   can't return free text once this is set, eliminating the brittle
//!   "scrape JSON out of prose" parser the original plan relied on
//! - `--system-prompt <text>` — overrides the default system prompt
//! - `--disallowed-tools` — comma- or space-separated tool denylist; we
//!   block edit/exec tools entirely since this is a router, not an agent
//! - `--model haiku` — alias for the cheapest fast model; routing is
//!   pure classification + arg extraction, doesn't need Sonnet
//!
//! ## Envelope shape
//!
//! Verified empirically (`claude -p --output-format json --json-schema
//! ... "say hi"`):
//!
//! ```json
//! {
//!     "type": "result",
//!     "subtype": "success",
//!     "is_error": false,
//!     "duration_ms": 4111,
//!     "session_id": "...",
//!     "total_cost_usd": 0.0384,
//!     "structured_output": {...},  // ← our payload lives here
//!     "result": "",                // ← empty when --json-schema is set
//!     ...
//! }
//! ```
//!
//! On error (`is_error: true`), `.result` carries an error message and
//! `.structured_output` is absent.
//!
//! ## What's deferred from the plan's Phase 8 spec
//!
//! - **Long-lived subprocess + session resume** — claude `--print` is
//!   one-shot by design; reusing prompt-cache across calls requires
//!   threading the returned `session_id` back via `--resume`. The L1
//!   cache covers most repeated phrasings without it; revisit if the
//!   ~3-5s cold-start ever becomes a complaint.
//! - **Coord PG `command_interpretations` table + `coord_command_interpret`
//!   MCP tool (L2 cache)** — second repo, separate migration. Single-
//!   machine L1 cache lives in `instanceStorage` on the TS side.
//! - **Optimistic execution + Undo** — the CommandBar always shows the
//!   match as the selected suggestion; operator confirms with Enter.
//!   Undo affordance lands when destructive registry actions are added.
//! - **Telemetry to coord** — same gating as the coord cache.
//! - **Idle-shutdown + restart-on-crash** — irrelevant for the one-shot
//!   path. Revisit if we ever go long-lived.

use serde::{Deserialize, Serialize};
use tokio::process::Command;

/// Strict shape the model is constrained to emit by `--json-schema`.
///
/// `tool` is a registered action id (e.g. `"terminal.spawn-ai"`) or the
/// empty string when nothing fits. `args` is the parameter map matching
/// the action's `paramSchema`. `confidence` is the model's own [0..1]
/// estimate — the frontend gates display + execution on it.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct InterpretResult {
    pub tool: String,
    pub args: serde_json::Value,
    pub confidence: f64,
}

/// Schema enforced on the model's response. Kept narrow so the model
/// can't hallucinate extra fields and so any deserialization failure
/// surfaces as a clear runtime error.
const OUTPUT_SCHEMA: &str = r#"{
    "type": "object",
    "properties": {
        "tool": {"type": "string"},
        "args": {"type": "object"},
        "confidence": {"type": "number", "minimum": 0, "maximum": 1}
    },
    "required": ["tool", "args", "confidence"],
    "additionalProperties": false
}"#;

const SYSTEM_PROMPT: &str = "You are a slash-command router for the Qontinui Terminal page. \
The user will give you a free-text request. You will also receive a JSON catalog of available actions, \
each with: id (the stable wire id), slash (the slash-command form), label, description, and paramSchema \
(parameter shape). \
Choose the single action that best matches the user's intent and return ONLY a JSON object with: \
- tool: the action id from the catalog (or empty string \"\" when nothing fits) \
- args: an object whose keys match the chosen action's paramSchema; coerce numeric tokens to numbers; \
  omit optional fields the user did not mention \
- confidence: a real number in [0.0, 1.0]; use >= 0.95 only when the mapping is unambiguous \
Do not invent action ids that are not in the catalog. Do not include prose, code fences, or markdown. \
Return only the JSON object.";

/// Build the Tier-3 router's `claude -p` command, fully env-prepared.
///
/// Before plan `2026-08-07-runner-context-visibility-and-session-env-secret-hygiene`
/// this seam did NO env surgery at all — it inherited the runner's whole
/// environment, plaintext passwords included. It now carries the same preamble
/// as the other Claude spawn seams: the two inherited-session markers, then the
/// credential-value scrub as the LAST env mutation before `.output()`. See
/// `crate::terminal::CREDENTIAL_VALUE_ENV_VARS`.
///
/// (The markers were previously absent here too. `claude -p` one-shots do not
/// refuse to start on a nested-session marker the way an interactive session
/// does, so their absence was not visibly broken — but the crate's spawn-site
/// strip rule, documented at `session/transport/claude_cli.rs:23-50`, applies
/// to every Claude CLI spawn site, so they belong here.)
///
/// Returned by value so the constructed environment is unit-testable without
/// spawning `claude`.
pub(crate) fn build_interpret_command(prompt: &str) -> Command {
    build_interpret_command_with_session_id_args(
        prompt,
        &crate::claude_session::runner::one_shot_session_id_args(),
    )
}

/// [`build_interpret_command`] with the session-id argv pair given, so a test
/// can assert the literal argv. The pair sits before `--model`, and the prompt
/// stays the LAST positional argument.
fn build_interpret_command_with_session_id_args(
    prompt: &str,
    session_id_args: &[String],
) -> Command {
    let mut cmd = crate::process_helpers::tokio_no_window("claude");
    cmd.arg("-p")
        .arg("--output-format")
        .arg("json")
        .arg("--json-schema")
        .arg(OUTPUT_SCHEMA)
        .arg("--system-prompt")
        .arg(SYSTEM_PROMPT)
        // Block every edit/exec tool — this is a router, not an agent.
        // The model still has read tools available (Read, Grep, etc.)
        // but those have no useful effect on a one-shot routing call.
        .arg("--disallowed-tools")
        .arg("Edit,Write,Bash,WebFetch,WebSearch,NotebookEdit,Task,Agent")
        // Every runner-spawned `claude` carries an id in argv, where the
        // fleet's session census reads it.
        .args(session_id_args)
        .arg("--model")
        .arg("haiku")
        .arg(prompt)
        .env_remove("CLAUDECODE")
        // Same rule, sibling marker — see `session::transport::claude_cli` docs.
        .env_remove(qontinui_runner_lib::claude_env::CLAUDE_CHILD_SESSION_ENV);

    // Full non-interactive git credential posture — this seam spawns a
    // `claude` that can run `git push`, so without it a credential prompt
    // is an infinite silent hang. One shared list, eight seams; see
    // `credential_helper::non_interactive_git_env`.
    crate::credential_helper::apply_non_interactive_git_env_tokio(&mut cmd);
    crate::terminal::apply_python_utf8_default_tokio(&mut cmd);
    crate::terminal::scrub_credential_env_tokio(&mut cmd);

    cmd
}

/// Phase 8 Tier-3 entry point — invoked from the TS frontend's
/// `interpretCommand` after Tier-1/2 miss.
///
/// `text` is the operator's raw input (already stripped of any leading
/// `/` slash). `tools_json` is a JSON-serialized array of `{id, slash,
/// label, description, paramSchema}` objects projected from the live
/// registry by the caller — we don't reach into the registry from Rust
/// because the registry is a frontend-only React module.
///
/// Returns the model's structured choice or an error string. Errors:
/// spawn failure, non-zero exit, missing envelope, missing
/// `structured_output`, JSON parse failure. The frontend surfaces these
/// to the operator as "Tier-3 unavailable" and falls back to fuzzy.
#[tauri::command]
pub async fn command_interpret(
    text: String,
    tools_json: String,
) -> Result<InterpretResult, String> {
    let prompt = format!(
        "Available actions (JSON array):\n{}\n\nUser input: {}",
        tools_json, text
    );

    // `.output()` semantics (stdin null, stdout and stderr captured), but
    // the spawn retries a transient launch failure (the CLI mid-reinstall by
    // its own auto-updater) before reporting it.
    let mut cmd = build_interpret_command(&prompt);
    let launch = crate::headless_scope::Launch {
        stdin: crate::headless_scope::Stream::Null,
        ..crate::headless_scope::Launch::PIPED
    };
    let output = crate::claude_cli_spawn::spawn_tokio_with_retry(&mut cmd, None, launch)
        .await
        .map_err(|f| format!("claude spawn failed: {}", f.describe_error()))?
        .wait_with_output()
        .await
        .map_err(|e| format!("claude wait failed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "claude exited {} — stderr: {}",
            output.status, stderr
        ));
    }

    let envelope: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| format!("envelope JSON parse: {e}"))?;

    if envelope
        .get("is_error")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        let result_str = envelope
            .get("result")
            .and_then(|v| v.as_str())
            .unwrap_or("(no error message)");
        return Err(format!("claude returned is_error=true: {result_str}"));
    }

    // `--json-schema` mode routes the structured payload to
    // `.structured_output` and leaves `.result` empty. If a future CLI
    // version changes this convention, the parser below will surface a
    // clear error rather than silently returning garbage.
    let structured = envelope
        .get("structured_output")
        .ok_or_else(|| "envelope missing .structured_output".to_string())?;

    let parsed: InterpretResult = serde_json::from_value(structured.clone())
        .map_err(|e| format!("structured_output parse: {e} — raw: {structured}"))?;

    Ok(parsed)
}

#[cfg(test)]
mod spawn_env_tests {
    use super::{build_interpret_command, build_interpret_command_with_session_id_args};

    /// The literal argv, with the session id pair before `--model` and the
    /// prompt last (plan
    /// `2026-11-22-runner-one-shot-claude-spawns-carry-a-session-id-and-the-identity-shims-share-one-token-list`,
    /// Phase 4). `--json-schema` carries the schema constant, so it is asserted
    /// by position rather than restated.
    #[test]
    fn interpret_command_argv_carries_the_session_id_before_model_and_prompt_last() {
        let id = "22222222-2222-4222-8222-222222222222";
        let cmd = build_interpret_command_with_session_id_args(
            "open the settings page",
            &["--session-id".to_string(), id.to_string()],
        );
        let argv: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv[0], "-p");
        assert_eq!(argv[1], "--output-format");
        assert_eq!(argv[2], "json");
        assert_eq!(argv[3], "--json-schema");
        assert_eq!(argv[5], "--system-prompt");
        assert_eq!(
            &argv[7..],
            [
                "--disallowed-tools",
                "Edit,Write,Bash,WebFetch,WebSearch,NotebookEdit,Task,Agent",
                "--session-id",
                id,
                "--model",
                "haiku",
                "open the settings page"
            ]
        );
    }

    /// The production builder mints the id: exactly one `--session-id`
    /// followed by a v4 uuid.
    #[test]
    fn production_interpret_command_mints_a_v4_session_id() {
        let cmd = build_interpret_command("hi");
        let argv: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv.iter().filter(|a| *a == "--session-id").count(), 1);
        let i = argv.iter().position(|a| a == "--session-id").unwrap();
        let parsed = uuid::Uuid::parse_str(&argv[i + 1]).expect("a uuid");
        assert_eq!(parsed.get_version_num(), 4);
        assert_eq!(argv.last().map(String::as_str), Some("hi"));
    }

    // =======================================================================
    // Tier-3 router spawn seam — production call-site coverage for the
    // credential scrub (plan
    // 2026-08-07-runner-context-visibility-and-session-env-secret-hygiene).
    //
    // `build_interpret_command` IS the command `command_interpret` runs —
    // deleting the `scrub_credential_env_tokio` call from it reddens this test.
    // =======================================================================

    #[test]
    fn interpret_command_scrubs_credential_values() {
        let cmd = build_interpret_command("open the settings page");

        crate::terminal::assert_credentials_scrubbed_tokio(&cmd, "build_interpret_command");

        let envs: Vec<(String, Option<String>)> = cmd
            .as_std()
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.map(|v| v.to_string_lossy().to_string()),
                )
            })
            .collect();
        for marker in ["CLAUDECODE", "CLAUDE_CODE_CHILD_SESSION"] {
            assert!(
                envs.iter().any(|(k, v)| k == marker && v.is_none()),
                "{marker} must still be stripped"
            );
        }
    }

    /// The non-interactive git credential posture, asserted from the ONE shared
    /// list so this seam cannot drift from the other seven. Removing the
    /// `apply_non_interactive_git_env_*` call from the production function
    /// reddens this test.
    #[test]
    fn interpret_command_applies_non_interactive_git_posture() {
        let cmd = build_interpret_command("open the settings page");
        crate::credential_helper::assert_non_interactive_git_posture_tokio(
            &cmd,
            "build_interpret_command",
        );
        crate::terminal::assert_python_utf8_default_tokio(&cmd, "build_interpret_command");
    }
}
