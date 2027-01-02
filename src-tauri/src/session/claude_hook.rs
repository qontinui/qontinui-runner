//! Bundled Claude `SessionStart` hook materializer + `--settings` delivery
//! (session-restore-redesign plan §4 `capture_hook_delivery`, Phase 2).
//!
//! ## What this delivers and why it never touches `~/.claude`
//!
//! The runner needs Claude to POST a confirmation/liveness signal to its
//! loopback control server on `SessionStart` (startup AND `--resume`). The
//! Phase-0 probe PROVED that a `SessionStart` hook supplied ONLY via
//! `claude --settings <file>` fires on both, additively — Claude MERGES the
//! `--settings` file's hooks on top of any `~/.claude` config WITHOUT writing
//! to it. So the entire delivery is SEVEN runner-owned files in the runner's OWN
//! app-data dir (`~/.qontinui/runner/session-restore/`) — six bundled scripts
//! and the one `--settings` carrier that registers them ([`hook_files`] is the
//! roster):
//!
//!   * `claude_session_hook.sh` — the confirmation/liveness hook (POSTs
//!     `{session_id, source, terminal_id, provider, cwd}` to
//!     `/control/session-open`). `SessionStart`, unconditional.
//!   * `claude_policy_hook.sh` — policy injection, a SECOND command inside the
//!     SAME `SessionStart` block (see [`resolve_commands`] for why that forces
//!     the substitution to key on the placeholder, not the event).
//!   * `claude_precompact_hook.sh` — the context-exhaustion signal.
//!     `PreCompact`, unconditional.
//!   * `claude_stop_hook.sh` — the continuation verdict. `Stop`, and the ONLY
//!     one whose REGISTRATION is gated.
//!   * `claude_permission_request_hook.sh` — the permission auto-accept
//!     decision point (plan
//!     `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`
//!     D2/D6). `PermissionRequest`, unconditional: the DECISION is dialled at
//!     the runner's pad per prompt, never at registration, so the key is in
//!     both variants.
//!   * `claude_bash_guard_hook.sh` — the command-safety rewrite guard (plan
//!     `2026-10-03-runner-sessions-stop-on-builtin-command-safety-prompts`).
//!     `PreToolUse` on `Bash`, and the second one whose REGISTRATION is gated:
//!     on the tenant's `command_safety_rewrite` dial, on by default
//!     ([`BashGuard`]). It denies a command Claude Code's own command-safety
//!     check would stop on, with a reason saying how to rewrite it, so the
//!     agent rewrites instead of the operator being asked. A carrier that
//!     registers it has `-bg` in its name.
//!   * `claude_hook_settings-lc.json` / `claude_hook_settings-lc-nostop.json`
//!     ([`HOOK_SETTINGS_NAME`] / [`HOOK_SETTINGS_NAME_NOSTOP`]; a `-p<port>`
//!     suffix before `.json` when the lifecycle hooks below are written, and
//!     `-bg` before that when the guard above is registered) —
//!     `{ "hooks": { "SessionStart": [...], "PreCompact": [...],
//!     "PermissionRequest": [...], "Stop": [...] },
//!     "permissions": { "allow": [...] },
//!     "env": { "DISABLE_AUTOUPDATER": "1" } }`, each `command` pointing at the
//!     corresponding materialized script. **`permissions.allow` rides this same
//!     carrier** (it pre-approves `mcp__coord-mcp`), which is why the file is
//!     built structurally rather than by text surgery — see [`build_settings`].
//!     The `Stop` COMMAND is registered ONLY when the continuation flag is armed
//!     (see [`StopHookRegistration`]); a dark session gets the `-nostop` file,
//!     which has no `Stop` command, so Claude never spawns `bash` for it once
//!     per assistant turn. The two variants use DISTINCT FILENAMES because the
//!     hook dir is machine-global — see [`session_restore_dir`].
//!
//!   * the LIFECYCLE `type: "http"` hooks ([`LIFECYCLE_HOOKS`], plan
//!     `2026-10-28-one-session-lifecycle-authority` Phase 82) — Stop,
//!     StopFailure, SubagentStop, Notification, PermissionRequest,
//!     UserPromptSubmit, PreCompact, PostCompact, SessionEnd, PreToolUse on
//!     `Bash` and PostToolUse on the file-writing tools, each POSTing the CLI's
//!     own payload to the HOSTING runner's `/lifecycle/hook/<event>`. Merged
//!     into BOTH Stop variants as their own matcher blocks, beside (never
//!     inside) the command hooks. **Written only by a build that also serves
//!     that route** ([`LIFECYCLE_HOOK_ROUTE_SERVED`], [`crate::lifecycle`]):
//!     without the route every Stop, PreToolUse and PostToolUse would get a
//!     404, a non-blocking error per tool call. Their URL bakes in the runner
//!     API port, so the port is a filename component whenever they are
//!     written ([`LifecycleHooks::file_suffix`]); a build that does not write
//!     them keeps the plain names.
//!
//! Every carrier also sets `env.DISABLE_AUTOUPDATER = "1"` (Phase 82): a
//! runner-spawned session must not have Claude Code swap its own binary under
//! the live sessions sharing it (`claude.exe: Text file busy`, observed
//! 2026-10-29). Without more, a box running only runner-hosted sessions would
//! stay on its installed Claude Code (plugins included — the variable also
//! stops their background updates) until someone ran `claude update`; the
//! runner-owned updater (`crate::claude_cli_update`) installs each newly
//! published release once instead, unless the user switched it off on the AI
//! settings page or opted out in their own environment. It narrows the hazard rather than closing it:
//! a `claude` started OUTSIDE the runner still auto-updates and can still swap
//! the binary under runner sessions.
//!
//! The carrier reaches every session that is HANDED it — the identity shim and
//! every direct `--settings` spawn alike — but not one that is not: a direct
//! `claude` exec with no `--settings` in its argv, or any spawn where
//! [`materialize`] failed open. So the runner also exports the same variable
//! into its OWN process environment at startup ([`export_auto_updater_off`],
//! called from `main` while it is still single-threaded), which every child
//! process it spawns inherits; the carrier's copy covers a session launched by
//! anything else that hands it the carrier.
//!
//! Transcript retention (`cleanupPeriodDays`) is deliberately NOT set here: it
//! stays Claude Code's default, and a longer one would be an account-wide
//! choice for the served `claude_settings/baseline`, never a per-session
//! carrier.
//!
//! **This build writes exactly one of its two carrier names per posture**, so
//! nothing outside this module should name one: in the DEFAULT (dark) posture
//! the armed name ([`HOOK_SETTINGS_NAME`]) is the file that is NOT written.
//! The bundled scripts' own headers therefore say "the runner-owned
//! `--settings` carrier" rather than a filename — pinned by
//! `tests::only_the_stop_script_may_name_a_carrier_file`.
//!
//! **The names carry a ROSTER TOKEN (`-lc`).** The dir is machine-global
//! (see [`session_restore_dir`]), and an OLDER runner instance on the same box
//! writes an older carrier under an older roster's names (listed in
//! [`RETIRED_SETTINGS_NAMES`]): the pre-`PermissionRequest` pair, and the
//! `-permreq` pair, which carries no `env.DISABLE_AUTOUPDATER`. Had this build
//! kept one of those names, that older instance would overwrite this build's
//! carrier with a file missing what this build delivers while this process's
//! cache still reported a hit — the per-variant-name rule below, applied to
//! the roster change. A future roster change takes a new token the same way.
//! The guard needed none: a carrier WITHOUT it is byte-identical to the one
//! older `-lc` builds write under the plain names, and one WITH it has a name
//! (`-bg`) no older build writes.
//!
//! ## Two delivery paths, because only one has a wrapper in the chain
//!
//! For a HAND-STARTED or shell-wrapped `claude`, the identity shim appends
//! `--settings <that settings file>` to the real argv (alongside
//! `--session-id`), reading the path from [`CLAUDE_SETTINGS_ENV`] — zero setup.
//!
//! An AUTONOMOUS spawn execs `claude` as the PTY child itself, so there is no
//! shim in the chain and the env var lands on the process that was supposed to
//! already carry the flag. That path must spell the flag out for itself, via
//! [`direct_spawn_settings_args`]. It did not until 2026-08-24, which meant
//! every runner-spawned autonomous session ran with no hooks at all.
//!
//! **Nothing is ever written to or read from `~/.claude/settings.json`** — the
//! out-of-box, zero-touch guarantee (plan §2 Principle 2). The SessionStart hook
//! is confirmation-only for identity purposes: that is already pinned + recorded
//! synchronously at spawn (the §3b determinism mechanism). What is NOT
//! redundant is the second `SessionStart` command in the same block — the policy
//! injection ([`crate::mcp::policy_context`]) — and the `Stop` / `PreCompact`
//! hooks. The policy BODY now also has a spawn-time carrier
//! ([`crate::session::spawn_prompt`]), but the policy hook still runs on every
//! start: its attributed coord read is the compliance record, and it re-sends
//! the body whenever it cannot verify the spawn-time copy is current.
//!
//! ## Materialization
//!
//! [`materialize`] is idempotent, and CACHED: the first call in a process
//! writes all seven files (cheap, a few hundred bytes each) and every later call
//! for the same (`base_dir`, variant) costs one `stat` per file — see
//! [`cached_materialization`]. A runner upgrade that ships a newer template
//! still refreshes them because it is a NEW PROCESS, not because each call
//! rewrites; an externally deleted file, or a flag flip, also falls through to
//! a full rewrite. Returns the absolute settings-file path. Fail-open: any
//! IO error returns `None` (the launch then omits `--settings` — identity still
//! rides the spawn-time `--session-id` pin; only the confirmation hook is
//! absent). The settings/script live OUTSIDE any session cwd so they are never
//! committed by a user inspecting their repo.

use std::path::{Path, PathBuf};

mod bash_guard;

pub use bash_guard::BashGuard;
use bash_guard::{
    merge_bash_guard, BASH_GUARD_HOOK_SCRIPT, BASH_GUARD_HOOK_SCRIPT_NAME, BASH_GUARD_NAME_SUFFIX,
};

// Phase 82 (lifecycle plan): the lifecycle http-hook carrier. Every test that
// names a symbol Phase 82 added or re-signed (`LifecycleHooks`, the 3-argument
// `settings_path` / `hook_files`, `merge_lifecycle_hooks`, ...) lives in this
// module rather than in `tests`, so `tests` still builds against a tree with
// this phase's production code reverted (the arming proof's revert tree).
#[cfg(test)]
mod lifecycle_carrier_tests {
    use super::*;

    /// `GET /terminals` `permissionRequestHook`, over the three delivery paths.
    #[test]
    fn permission_request_hook_follows_the_carrier_each_spawn_path_hands_over() {
        use PermissionRequestHook::{Absent, Registered};
        let dir = Path::new("/r/session-restore");
        let armed = settings_path(
            dir,
            StopHookRegistration::Registered,
            LifecycleHooks::Omitted,
            BashGuard::Registered,
        );
        let dark = settings_path(
            dir,
            StopHookRegistration::Omitted,
            LifecycleHooks::Omitted,
            BashGuard::Omitted,
        );
        let old = dir.join("claude_hook_settings-nostop.json");
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();

        // 3. The shell pane: the seam's carrier rides the env var to the shim.
        assert_eq!(permission_request_hook_for(None, Some(&dark)), Registered);
        assert_eq!(
            permission_request_hook_for(Some(&[]), Some(&armed)),
            Registered
        );
        assert_eq!(
            permission_request_hook_for(None, None),
            Absent,
            "materialize failed"
        );
        assert_eq!(
            permission_request_hook_for(None, Some(&old)),
            Absent,
            "a retired roster's carrier does not register the hook"
        );

        // 1. A direct exec carrying `--settings` (direct_spawn_settings_args,
        // the provider adapter's launch spec): judged on THAT path.
        let direct = s(&[
            "/bin/claude",
            "--settings",
            &dark.to_string_lossy(),
            "-p",
            "x",
        ]);
        assert_eq!(permission_request_hook_for(Some(&direct), None), Registered);
        let eq_form = s(&["claude", &format!("--settings={}", armed.display())]);
        assert_eq!(
            permission_request_hook_for(Some(&eq_form), None),
            Registered
        );
        let stale = s(&["claude", "--settings", &old.to_string_lossy()]);
        assert_eq!(
            permission_request_hook_for(Some(&stale), Some(&dark)),
            Absent,
            "the argv's own carrier decides, not the env var"
        );

        // 2. A direct `claude` exec with no argv carrier: no shim, so Absent
        // even though the seam materialized one.
        for program in [
            "claude",
            "/usr/local/bin/claude",
            r"C:\npm\claude.cmd",
            "CLAUDE.exe",
        ] {
            let bare = s(&[program, "--resume", "abc"]);
            assert_eq!(
                permission_request_hook_for(Some(&bare), Some(&dark)),
                Absent,
                "{program}"
            );
        }
        // An explicit SHELL wrapper goes through the shim like the shell pane.
        for shell in [
            "bash",
            "/bin/sh",
            "zsh",
            "pwsh",
            r"C:\Windows\System32\cmd.exe",
        ] {
            let wrapped = s(&[shell, "-lc", "claude"]);
            assert_eq!(
                permission_request_hook_for(Some(&wrapped), Some(&dark)),
                Registered,
                "{shell}"
            );
            assert_eq!(
                permission_request_hook_for(Some(&wrapped), None),
                Absent,
                "{shell} with no materialized carrier"
            );
        }
        // RISK 6: any OTHER program with no argv carrier is absent, however a
        // carrier was materialized for its env.
        for argv in [
            s(&["node", "/opt/claude-code/cli.js"]),
            s(&["npm", "run", "dev"]),
            s(&["codex"]),
            s(&["pi", "--model", "x"]),
            s(&["python3", "-m", "http.server"]),
        ] {
            assert_eq!(
                permission_request_hook_for(Some(&argv), Some(&dark)),
                Absent,
                "{argv:?}"
            );
        }
        assert_eq!(Registered.as_str(), "registered");
        assert_eq!(Absent.as_str(), "absent");
    }

    #[test]
    fn is_current_carrier_names_exactly_the_names_this_build_writes() {
        let dir = Path::new("/x/session-restore");
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            for lifecycle in [
                LifecycleHooks::Omitted,
                LifecycleHooks::Registered { port: 9876 },
            ] {
                for guard in [BashGuard::Registered, BashGuard::Omitted] {
                    assert!(
                        is_current_carrier(&settings_path(dir, reg, lifecycle, guard)),
                        "{reg:?} {lifecycle:?} {guard:?}"
                    );
                }
            }
        }
        for other in [
            "claude_hook_settings.json",
            "claude_hook_settings-nostop.json",
            "claude_hook_settings-permreq.json",
            "claude_hook_settings-permreq-nostop.json",
            "settings.json",
            "claude_hook_settings-lc.json.bak",
            "claude_hook_settings-lc-p0.json",
            "claude_hook_settings-lc-p09876.json",
            "claude_hook_settings-lc-p70000.json",
            "claude_hook_settings-lc-p+9876.json",
            "claude_hook_settings-lc-p.json",
            "claude_hook_settings-lc-nostop-px.json",
            "claude_hook_settings-bg.json",
            "claude_hook_settings-lc-bg-bg.json",
            "claude_hook_settings-lc-p9876-bg.json",
            "claude_hook_settings-lc-bg-nostop.json",
            "",
        ] {
            assert!(!is_current_carrier(&dir.join(other)), "{other:?}");
        }
        assert!(!is_current_carrier(Path::new("")));
    }

    /// The caller's half of the fail-open contract: a `None` build must NOT
    /// leave a partial settings file behind.
    #[test]
    fn shipped_template_builds_and_a_none_build_writes_nothing() {
        // Sanity: the real bundled template is well-formed in both variants —
        // otherwise the `None` arm below would pass vacuously.
        let p = Path::new("/tmp/x.sh");
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            assert!(
                build_settings(HOOK_SETTINGS, p, p, p, p, p, reg).is_some(),
                "the bundled template builds under {reg:?}"
            );
        }

        // And the caller propagates a `None` build as `None` WITHOUT writing a
        // partial settings file — while the scripts (materialization, not
        // registration) are still written, and the cache is not poisoned.
        let tmp = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let settings_path = tmp.path().join(reg.settings_name());
            assert!(
                materialize_from_template(
                    tmp.path(),
                    reg,
                    LifecycleHooks::Omitted,
                    BashGuard::Omitted,
                    "{ not json"
                )
                .is_none(),
                "{reg:?}: a malformed template degrades to no --settings"
            );
            assert!(
                !settings_path.exists(),
                "{reg:?}: no partial settings file written"
            );
            // Materialization is NOT gated on the build succeeding.
            assert!(tmp.path().join(HOOK_SCRIPT_NAME).exists());
            assert!(tmp.path().join(STOP_HOOK_SCRIPT_NAME).exists());
            assert!(tmp.path().join(PRECOMPACT_HOOK_SCRIPT_NAME).exists());
            assert!(tmp
                .path()
                .join(PERMISSION_REQUEST_HOOK_SCRIPT_NAME)
                .exists());
        }

        // A later good build still works — the failed attempt cached nothing.
        let dark_settings = tmp.path().join(HOOK_SETTINGS_NAME_NOSTOP);
        let ok = materialize_with(tmp.path(), StopHookRegistration::Omitted);
        assert_eq!(ok.as_deref(), Some(dark_settings.as_path()));
        assert!(dark_settings.exists());
    }

    /// The roster [`hook_files`] stats: seven entries — six scripts plus the
    /// variant's carrier — every one of which [`materialize_with`] writes.
    #[test]
    fn hook_files_is_the_seven_entry_roster_materialize_writes() {
        let tmp = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let files = hook_files(tmp.path(), reg, LifecycleHooks::Omitted, BashGuard::Omitted);
            assert_eq!(files.len(), 7);
            let names: Vec<String> = files
                .iter()
                .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                names,
                [
                    HOOK_SCRIPT_NAME,
                    STOP_HOOK_SCRIPT_NAME,
                    PRECOMPACT_HOOK_SCRIPT_NAME,
                    POLICY_HOOK_SCRIPT_NAME,
                    PERMISSION_REQUEST_HOOK_SCRIPT_NAME,
                    BASH_GUARD_HOOK_SCRIPT_NAME,
                    reg.settings_name(),
                ]
            );
            materialize_with(tmp.path(), reg).unwrap();
            for f in &files {
                assert!(f.exists(), "{} not materialized", f.display());
            }
        }
    }

    /// The events the lifecycle carrier registers, and each one's matcher.
    const LIFECYCLE_EVENTS: [(&str, Option<&str>); 11] = [
        ("Stop", None),
        ("StopFailure", None),
        ("SubagentStop", None),
        ("Notification", None),
        ("PermissionRequest", None),
        ("UserPromptSubmit", None),
        ("PreCompact", None),
        ("PostCompact", None),
        ("SessionEnd", None),
        ("PreToolUse", Some("Bash")),
        ("PostToolUse", Some("Edit|Write|MultiEdit|NotebookEdit")),
    ];

    /// A port no real runner uses.
    const LC: LifecycleHooks = LifecycleHooks::Registered { port: 49_876 };

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// Every `type: "http"` entry in a parsed carrier, as (event, entry).
    fn http_entries(v: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
        let mut out = Vec::new();
        for (event, blocks) in v["hooks"].as_object().unwrap() {
            for block in blocks.as_array().unwrap() {
                for entry in block["hooks"].as_array().unwrap() {
                    if entry["type"] == "http" {
                        out.push((event.clone(), entry.clone()));
                    }
                }
            }
        }
        out
    }

    /// This build serves the route its hooks POST to, for every event the
    /// carrier registers, so it writes them.
    #[test]
    fn this_build_serves_every_event_its_carrier_registers() {
        use qontinui_runner_lib::lifecycle_hook::{known_event, EVENTS};
        assert_eq!(
            LifecycleHooks::resolve(LIFECYCLE_HOOK_ROUTE_SERVED, 9876),
            LifecycleHooks::Registered { port: 9876 }
        );
        let tmp = tempfile::tempdir().unwrap();
        let path = materialize_variant(
            tmp.path(),
            StopHookRegistration::Registered,
            LC,
            BashGuard::Omitted,
        )
        .unwrap();
        let mut events = std::collections::BTreeSet::new();
        for (event, entry) in http_entries(&read_json(&path)) {
            assert_eq!(known_event(&event), Some(event.as_str()), "{event}");
            let url = entry["url"].as_str().unwrap();
            assert!(url.ends_with(&format!("/lifecycle/hook/{event}")), "{url}");
            events.insert(event);
        }
        assert_eq!(events.len(), EVENTS.len());
    }

    /// The omitting variant (no route, or no port) registers command hooks
    /// only.
    #[test]
    fn an_omitted_lifecycle_variant_writes_no_http_hook() {
        let tmp = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let path =
                materialize_variant(tmp.path(), reg, LifecycleHooks::Omitted, BashGuard::Omitted)
                    .unwrap();
            assert_eq!(
                path.file_name().unwrap().to_string_lossy(),
                reg.settings_name()
            );
            let v = read_json(&path);
            assert!(http_entries(&v).is_empty(), "{reg:?} wrote an http hook");
            assert!(v.get("allowedHttpHookUrls").is_none());
        }
    }

    #[test]
    fn lifecycle_hooks_resolve_needs_the_route_and_a_port() {
        assert_eq!(
            LifecycleHooks::resolve(true, 9877),
            LifecycleHooks::Registered { port: 9877 }
        );
        assert_eq!(LifecycleHooks::resolve(true, 0), LifecycleHooks::Omitted);
        assert_eq!(
            LifecycleHooks::resolve(false, 9877),
            LifecycleHooks::Omitted
        );
        assert_eq!(LC.file_suffix(), "-p49876");
        assert_eq!(LifecycleHooks::Omitted.file_suffix(), "");
    }

    /// Every carrier this build writes — both Stop variants, with and
    /// without the lifecycle hooks — sets `env.DISABLE_AUTOUPDATER = "1"`, and
    /// leaves transcript retention at Claude Code's default.
    #[test]
    fn every_carrier_disables_the_auto_updater_and_keeps_default_retention() {
        let tmp = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            for lifecycle in [LifecycleHooks::Omitted, LC] {
                let v = read_json(
                    &materialize_variant(tmp.path(), reg, lifecycle, BashGuard::Omitted).unwrap(),
                );
                assert_eq!(
                    v["env"][DISABLE_AUTOUPDATER_ENV], "1",
                    "{reg:?} {lifecycle:?}"
                );
                assert!(
                    v.get("cleanupPeriodDays").is_none(),
                    "retention stays the default"
                );
            }
        }
    }

    /// The auto-updater value is SET, not read: a template that sets it to
    /// something else, or carries other env keys, cannot change it; a
    /// non-object `env` is malformed and fails open.
    #[test]
    fn the_auto_updater_value_is_set_by_the_builder_not_the_template() {
        let p = Path::new("/x/s.sh");
        let base = r##""hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]}],"PreCompact":[{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}],"PermissionRequest":[{"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}]}"##;
        let overridden = format!(r#"{{{base},"env":{{"DISABLE_AUTOUPDATER":"0","KEEP":"x"}}}}"#);
        let out = build_settings(&overridden, p, p, p, p, p, StopHookRegistration::Omitted)
            .expect("builds");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["env"][DISABLE_AUTOUPDATER_ENV], "1");
        assert_eq!(v["env"]["KEEP"], "x");
        let bad_env = format!(r#"{{{base},"env":[]}}"#);
        assert!(build_settings(&bad_env, p, p, p, p, p, StopHookRegistration::Omitted).is_none());
        // An http entry in the COMMAND template would be written whatever the
        // route gate says, so it is malformed there. The entry also carries a
        // resolvable `command`, so the http guard is the ONLY thing that
        // refuses it: the same entry typed `command` builds.
        let open_hooks = base
            .strip_suffix('}')
            .expect("the template ends by closing its hooks object");
        let stop_entry = |kind: &str| {
            format!(
                r#"{{{open_hooks},"Stop":[{{"hooks":[{{"type":"{kind}","url":"http://127.0.0.1:1/x","command":"bash '@@STOP_HOOK_SCRIPT@@'"}}]}}]}}}}"#
            )
        };
        let with_http = stop_entry("http");
        assert!(serde_json::from_str::<serde_json::Value>(&with_http).is_ok());
        assert!(
            build_settings(&with_http, p, p, p, p, p, StopHookRegistration::Registered).is_none()
        );
        assert!(build_settings(
            &stop_entry("command"),
            p,
            p,
            p,
            p,
            p,
            StopHookRegistration::Registered
        )
        .is_some());
        // The shipped command template carries none.
        assert!(build_settings(
            HOOK_SETTINGS,
            p,
            p,
            p,
            p,
            p,
            StopHookRegistration::Registered
        )
        .is_some());
    }

    /// The registered lifecycle carrier: every event POSTs to the HOSTING
    /// runner's `/lifecycle/hook/<event>`, never blocks the session, names the
    /// pane through an allowed header, keeps its own matcher, and sits beside —
    /// never inside — the command hooks.
    #[test]
    fn registered_lifecycle_hooks_post_every_event_to_the_hosting_runner() {
        let tmp = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let path = materialize_variant(tmp.path(), reg, LC, BashGuard::Omitted).unwrap();
            assert_eq!(
                path.file_name().unwrap().to_string_lossy(),
                settings_file_name(reg, LC, BashGuard::Omitted)
            );
            assert!(path.to_string_lossy().ends_with("-p49876.json"));
            let v = read_json(&path);
            let entries = http_entries(&v);
            assert_eq!(
                entries.len(),
                LIFECYCLE_EVENTS.len(),
                "{reg:?}: one http hook per event"
            );
            for (event, matcher) in LIFECYCLE_EVENTS {
                let blocks = v["hooks"][event]
                    .as_array()
                    .unwrap_or_else(|| panic!("{event} absent"));
                let block = blocks
                    .iter()
                    .find(|b| b["hooks"][0]["type"] == "http")
                    .unwrap_or_else(|| panic!("{event}: no http block"));
                assert_eq!(
                    block["hooks"].as_array().unwrap().len(),
                    1,
                    "{event}: own block"
                );
                assert_eq!(
                    block.get("matcher").and_then(|m| m.as_str()),
                    matcher,
                    "{event}"
                );
                let h = &block["hooks"][0];
                assert_eq!(
                    h["url"],
                    format!("http://127.0.0.1:49876/lifecycle/hook/{event}")
                );
                assert_eq!(
                    h["onFailure"], "continue",
                    "{event} must never block a session"
                );
                assert_eq!(h["timeout"], 1);
                assert_eq!(h["headers"]["X-Qontinui-Terminal"], "$QONTINUI_TERMINAL_ID");
                assert_eq!(
                    h["allowedEnvVars"],
                    serde_json::json!(["QONTINUI_TERMINAL_ID"])
                );
            }
            // SessionStart keeps exactly its two command hooks and gains none.
            let ss = v["hooks"]["SessionStart"].as_array().unwrap();
            assert_eq!(ss.len(), 1);
            assert!(ss[0]["hooks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|h| h["type"] == "command"));
            // The command hooks are untouched: PermissionRequest's command block
            // is still first, PreCompact's command still runs our script.
            assert!(v["hooks"]["PermissionRequest"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains(PERMISSION_REQUEST_HOOK_SCRIPT_NAME));
            assert!(v["hooks"]["PreCompact"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains(PRECOMPACT_HOOK_SCRIPT_NAME));
            let stop_commands = v["hooks"]["Stop"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|b| b["hooks"].as_array().unwrap().clone())
                .filter(|h| h["type"] == "command")
                .count();
            assert_eq!(
                stop_commands,
                usize::from(reg == StopHookRegistration::Registered),
                "the dark variant still spawns no bash per turn"
            );
            assert_eq!(
                v["allowedHttpHookUrls"],
                serde_json::json!(["http://127.0.0.1:49876/lifecycle/hook/*"])
            );
        }
    }

    /// Two runners on two ports never share a carrier, and each names its own
    /// port — the carrier is instance-keyed, because the URL cannot
    /// interpolate the port.
    #[test]
    fn two_ports_write_two_carriers_each_naming_its_own_port() {
        let tmp = tempfile::tempdir().unwrap();
        let a = materialize_variant(
            tmp.path(),
            StopHookRegistration::Omitted,
            LifecycleHooks::Registered { port: 40_001 },
            BashGuard::Omitted,
        )
        .unwrap();
        let b = materialize_variant(
            tmp.path(),
            StopHookRegistration::Omitted,
            LifecycleHooks::Registered { port: 40_002 },
            BashGuard::Omitted,
        )
        .unwrap();
        assert_ne!(a, b);
        assert!(std::fs::read_to_string(&a)
            .unwrap()
            .contains("127.0.0.1:40001/lifecycle/hook/"));
        assert!(!std::fs::read_to_string(&a).unwrap().contains("40002"));
        assert!(std::fs::read_to_string(&b)
            .unwrap()
            .contains("127.0.0.1:40002/lifecycle/hook/"));
        assert!(is_current_carrier(&a) && is_current_carrier(&b));
        // Back to the first port in the same dir: the cache holds B's entry
        // and every file A needs is on disk, so only the lifecycle half of
        // the cache comparison stops it handing back B's carrier.
        let again = materialize_variant(
            tmp.path(),
            StopHookRegistration::Omitted,
            LifecycleHooks::Registered { port: 40_001 },
            BashGuard::Omitted,
        )
        .unwrap();
        assert_eq!(again, a, "port A again is served A's carrier, never B's");
    }

    /// The runner's own environment carries `DISABLE_AUTOUPDATER=1` once
    /// `main` has run the export, and a `std::process::Command` child inherits
    /// it. (The PTY seam's `CommandBuilder` seeds its env from the same process
    /// env; on Windows it also overlays the registry `Environment` values.)
    #[test]
    fn the_runner_exports_the_auto_updater_off_into_its_own_environment() {
        let _lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[DISABLE_AUTOUPDATER_ENV]);
        std::env::remove_var(DISABLE_AUTOUPDATER_ENV);
        export_auto_updater_off();
        assert_eq!(std::env::var(DISABLE_AUTOUPDATER_ENV).as_deref(), Ok("1"));
        #[cfg(unix)]
        {
            let out = std::process::Command::new("sh")
                .args(["-c", "printf %s \"$DISABLE_AUTOUPDATER\""])
                .output()
                .expect("sh runs");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "1",
                "a child inherits it"
            );
        }
    }

    /// `Omitted` returns the carrier byte for byte, so a build that serves no
    /// route writes exactly the carrier `build_settings` produced.
    #[test]
    fn an_omitted_merge_is_the_identity() {
        let p = Path::new("/x/s.sh");
        let built = build_settings(
            HOOK_SETTINGS,
            p,
            p,
            p,
            p,
            p,
            StopHookRegistration::Registered,
        )
        .unwrap();
        assert_eq!(
            merge_lifecycle_hooks(&built, LIFECYCLE_HOOKS, LifecycleHooks::Omitted).as_deref(),
            Some(built.as_str())
        );
        // Even a malformed lifecycle template cannot affect an omitted merge.
        assert_eq!(
            merge_lifecycle_hooks(&built, "{ not json", LifecycleHooks::Omitted).as_deref(),
            Some(built.as_str())
        );
    }

    /// A malformed lifecycle template fails the whole carrier OPEN (`None`),
    /// never into a carrier with a hook that blocks, 404s or points elsewhere.
    #[test]
    fn a_malformed_lifecycle_template_fails_open() {
        let p = Path::new("/x/s.sh");
        let built =
            build_settings(HOOK_SETTINGS, p, p, p, p, p, StopHookRegistration::Omitted).unwrap();
        let entry = |url: &str, on_failure: &str, kind: &str| {
            format!(r#"{{"type":"{kind}","url":"{url}","onFailure":"{on_failure}"}}"#)
        };
        let ok_url = "http://127.0.0.1:@@RUNNER_API_PORT@@/lifecycle/hook/Stop";
        let doc = |hook: &str, patterns: &str| {
            format!(
                r#"{{"hooks":{{"Stop":[{{"hooks":[{hook}]}}]}},"allowedHttpHookUrls":{patterns}}}"#
            )
        };
        let good_patterns = r#"["http://127.0.0.1:@@RUNNER_API_PORT@@/lifecycle/hook/*"]"#;
        let good = doc(&entry(ok_url, "continue", "http"), good_patterns);
        assert!(
            merge_lifecycle_hooks(&built, &good, LC).is_some(),
            "the control case builds"
        );
        for (label, template) in [
            ("not json", "{ not json".to_string()),
            ("no hooks", r#"{"allowedHttpHookUrls":[]}"#.to_string()),
            (
                "empty hooks",
                r#"{"hooks":{},"allowedHttpHookUrls":[]}"#.to_string(),
            ),
            (
                "unknown placeholder",
                doc(
                    &entry(
                        "http://127.0.0.1:@@PORT@@/lifecycle/hook/Stop",
                        "continue",
                        "http",
                    ),
                    good_patterns,
                ),
            ),
            (
                "a command entry",
                doc(&entry(ok_url, "continue", "command"), good_patterns),
            ),
            (
                "onFailure block",
                doc(&entry(ok_url, "block", "http"), good_patterns),
            ),
            (
                "onFailure misspelled",
                doc(&entry(ok_url, "Continue", "http"), good_patterns),
            ),
            (
                "another route",
                doc(
                    &entry(
                        "http://127.0.0.1:@@RUNNER_API_PORT@@/terminals/agent-event",
                        "continue",
                        "http",
                    ),
                    good_patterns,
                ),
            ),
            (
                "another event's route",
                doc(
                    &entry(
                        "http://127.0.0.1:@@RUNNER_API_PORT@@/lifecycle/hook/SessionEnd",
                        "continue",
                        "http",
                    ),
                    good_patterns,
                ),
            ),
            (
                "another host",
                doc(
                    &entry("http://example.com/lifecycle/hook/Stop", "continue", "http"),
                    good_patterns,
                ),
            ),
            (
                "no url allowlist",
                format!(
                    r#"{{"hooks":{{"Stop":[{{"hooks":[{}]}}]}}}}"#,
                    entry(ok_url, "continue", "http")
                ),
            ),
            (
                "an empty url allowlist",
                doc(&entry(ok_url, "continue", "http"), "[]"),
            ),
            (
                "an allowlist for elsewhere",
                doc(
                    &entry(ok_url, "continue", "http"),
                    r#"["http://example.com/*"]"#,
                ),
            ),
        ] {
            assert!(
                merge_lifecycle_hooks(&built, &template, LC).is_none(),
                "{label}"
            );
        }
    }

    /// The shipped lifecycle template carries exactly the Phase 82 event set.
    #[test]
    fn the_shipped_lifecycle_template_is_the_phase_82_event_set() {
        let v: serde_json::Value = serde_json::from_str(LIFECYCLE_HOOKS).unwrap();
        let mut events: Vec<&str> = v["hooks"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        events.sort_unstable();
        let mut want: Vec<&str> = LIFECYCLE_EVENTS.iter().map(|(e, _)| *e).collect();
        want.sort_unstable();
        assert_eq!(events, want);
        assert!(!v["hooks"].as_object().unwrap().contains_key("SessionStart"));
    }
}

/// Hook-script template (bundled). Substitutes nothing — it reads everything it
/// needs from env (`QONTINUI_TERMINAL_ID`, `QONTINUI_INSTALL_INTERCEPT_PORT`)
/// and stdin, so the same bytes work for every terminal.
const HOOK_SCRIPT: &str = include_str!("../../resources/session-restore/claude_session_hook.sh");
/// Stop-hook script template (bundled) — the continuation-verdict `Stop` hook
/// (plan `2026-07-17-session-autonomy-fabric.md` Phase 1). Like the
/// SessionStart hook it substitutes nothing: it reads the session key + the
/// runner API port from env (`QONTINUI_TERMINAL_ID`,
/// `QONTINUI_RUNNER_API_PORT`) and the Stop payload from stdin, so the same
/// bytes work for every terminal. Verdict policy lives entirely in the
/// runner's `POST /sessions/{id}/continuation-verdict` endpoint (D4) —
/// flag-gated `QONTINUI_STOP_HOOK_CONTINUATION` default `off`.
///
/// The script is materialized UNCONDITIONALLY (so [`hook_files`] stays
/// variant-independent), but its REGISTRATION in the delivered settings is
/// gated on the flag — see [`StopHookRegistration`]. A dark session therefore
/// gets no `Stop` command at all rather than a registered hook whose script exits
/// immediately: the script-level early exit still cost one `bash` spawn per
/// assistant turn, which is exactly what the gating removes.
const STOP_HOOK_SCRIPT: &str = include_str!("../../resources/session-restore/claude_stop_hook.sh");
/// PreCompact-hook script template (bundled) — the context-exhaustion signal
/// (plan `2026-07-17-session-autonomy-fabric.md` Phase 7). Same posture as
/// the Stop hook: a dumb curl reading its seam from env
/// (`QONTINUI_TERMINAL_ID`, `QONTINUI_RUNNER_API_PORT`) and the PreCompact
/// payload from stdin; all policy lives in the runner's
/// `POST /sessions/{id}/context-low` endpoint — flag-gated
/// `QONTINUI_CONTEXT_HANDOFF` default `off`, so shipping the hook to every
/// session is behaviorally inert until the flag is armed.
const PRECOMPACT_HOOK_SCRIPT: &str =
    include_str!("../../resources/session-restore/claude_precompact_hook.sh");
/// Policy-injection hook script template (bundled) — the SECOND `SessionStart`
/// command (plan `2026-08-08-runner-enforced-policy-pull.md` Phase 1). It rides
/// the same `SessionStart` block as [`HOOK_SCRIPT`] rather than extending it,
/// because that script is the confirmation/liveness carrier and must keep its
/// silent-stdout contract; this one exists precisely to PRINT — its stdout is
/// the `hookSpecificOutput.additionalContext` envelope Claude splices into the
/// session's context, so `policy/session-protocol` Step 0 is satisfied by
/// construction instead of by the agent volunteering. Same dumb-curl posture as
/// the Stop/PreCompact scripts: it reads its seam from env
/// (`QONTINUI_TERMINAL_ID`, `QONTINUI_RUNNER_API_PORT`) and prints the runner's
/// response verbatim; every decision lives in the runner's
/// `GET /sessions/{id}/policy-context` endpoint — flag-gated
/// `QONTINUI_POLICY_INJECTION` — which, unlike its Stop/PreCompact siblings,
/// defaults to **`on`**: this hook IS live for every session unless the flag
/// says `off` out loud. (It was `off` when the hook shipped, so that the
/// unproven SessionStart seam could land safely; the default was flipped once
/// delivering the policy became the desired baseline.)
const POLICY_HOOK_SCRIPT: &str =
    include_str!("../../resources/session-restore/claude_policy_hook.sh");
/// PermissionRequest-hook script template (bundled) — the permission
/// auto-accept decision point (plan
/// `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`
/// Phase 2). A dumb curl like its siblings: it reads its seam from env
/// (`QONTINUI_TERMINAL_ID`, `QONTINUI_RUNNER_API_PORT`), POSTs the payload to
/// the runner's `POST /sessions/{id}/permission-request` pad within ~1 s, and
/// prints Claude Code's allow envelope ONLY when the pad answers
/// `decision: allow`. Every decision — the tenant dial, the never-answered
/// classes — lives in [`crate::session::permission_accept`]. Registered in
/// BOTH variants: no dial gates its registration (D6), so a flip of the dial
/// reaches running sessions instead of only new ones.
const PERMISSION_REQUEST_HOOK_SCRIPT: &str =
    include_str!("../../resources/session-restore/claude_permission_request_hook.sh");
/// Settings template (bundled). [`build_settings`] parses it and resolves each
/// `command` by the `@@…@@` PLACEHOLDER that command already carries —
/// `@@HOOK_SCRIPT@@`, `@@STOP_HOOK_SCRIPT@@`, `@@PRECOMPACT_HOOK_SCRIPT@@`,
/// `@@POLICY_HOOK_SCRIPT@@`, `@@PERMISSION_REQUEST_HOOK_SCRIPT@@` — swapping in
/// the matching materialized script's absolute path.
///
/// **The placeholders are load-bearing, not decoration.** They are the
/// substitution KEY, which is what lets ONE `SessionStart` block carry TWO
/// different scripts (the confirmation hook and the policy-injection hook).
/// Keying on the event instead would point both at the same path. Renaming one
/// here without renaming its `*_PLACEHOLDER` const makes the build fail open —
/// no `--settings` at all — rather than emitting a broken hook.
const HOOK_SETTINGS: &str =
    include_str!("../../resources/session-restore/claude_hook_settings.json");

/// The lifecycle `type: "http"` hook entries (bundled) — plan
/// `2026-10-28-one-session-lifecycle-authority` Phase 82 (architecture node
/// R3-1), adopting runner#2196's agent-event carrier as its base: the same
/// template-plus-port shape and the same per-port filename rule, aimed at the
/// lifecycle module's route and carrying its event set.
///
/// Why each property, measured or documented rather than assumed:
/// - **http, not command**: zero process spawn per event on a saturated box,
///   no Git Bash. The body is the same JSON a command hook reads on stdin
///   (runner#2196's probe, 2.1.285; loopback answers in 5–14 ms).
/// - **`onFailure: "continue"`, spelled exactly**: 2.1.318's `--settings`
///   http-hook schema is `onFailure: enum ["continue", "block"]`, optional,
///   with `"continue"` its documented default — so a misspelled value fails
///   the settings file's validation rather than meaning `continue`, and an
///   absent one leaves the behaviour to a default this carrier does not
///   control. Spelling it out keeps the one property that matters fixed: a
///   down or wedged runner must never hold a session's turn; the 1 s
///   `timeout` bounds what it costs.
/// - **the terminal id rides a header**: `X-Qontinui-Terminal:
///   $QONTINUI_TERMINAL_ID`, interpolated only because `allowedEnvVars` names
///   it (an unlisted `$VAR` interpolates to the empty string).
/// - **`allowedHttpHookUrls` names the route**: a settings source that SETS
///   that allowlist blocks every http hook whose URL matches none of its
///   patterns, and the arrays MERGE across settings sources, so carrying our
///   own pattern is what keeps a managed allowlist from silently dropping
///   these hooks. The cost: where no other
///   source sets it, this pattern makes the allowlist DEFINED, and a
///   session's own http hooks to any other URL are then blocked.
/// - **`PreToolUse` on `Bash` only, `PostToolUse` on the file-writing tools
///   only**: the touched set (git commands, cwd, command class, written
///   paths) is all the lifecycle module reads at tool grain; every other tool
///   call costs nothing.
/// - **SessionStart is NOT here**: it keeps its two `command` hooks (the
///   confirmation hook and the policy injection, whose stdout IS the
///   injected context); the architecture reads http as unsupported there
///   (SIG-3).
const LIFECYCLE_HOOKS: &str =
    include_str!("../../resources/session-restore/claude_lifecycle_hooks.json");

/// The Claude Code env var every carrier sets to `"1"` through its `env` key
/// (module docs; [`build_settings`]), and the runner exports into its own
/// environment ([`export_auto_updater_off`]).
pub const DISABLE_AUTOUPDATER_ENV: &str = "DISABLE_AUTOUPDATER";

/// Set [`DISABLE_AUTOUPDATER_ENV`]`=1` in THIS process's environment, so every
/// child the runner spawns — a PTY session, a headless `claude`, a direct
/// `claude` exec with no `--settings`, a spawn whose carrier failed to
/// materialize — inherits it (module docs). Writing the environment is sound
/// only while no other thread exists, so `main` calls this beside its other
/// startup `set_var`s, before any runtime starts.
pub fn export_auto_updater_off() {
    std::env::set_var(DISABLE_AUTOUPDATER_ENV, "1");
}

/// Placeholder for the hosting runner's API port in [`LIFECYCLE_HOOKS`].
const RUNNER_API_PORT_PLACEHOLDER: &str = "@@RUNNER_API_PORT@@";

/// Whether THIS build serves `/lifecycle/hook/<event>` ([`crate::lifecycle`]),
/// the route the [`LIFECYCLE_HOOKS`] entries POST to.
///
/// It is a build constant, not an env flag, because the question is a fact
/// about the binary: a carrier naming a route this build does not serve turns
/// every Stop, PreToolUse and PostToolUse into a 404, a non-blocking error per
/// tool call, and no runtime setting makes the route exist.
pub const LIFECYCLE_HOOK_ROUTE_SERVED: bool = true;

/// Whether the delivered carrier registers the [`LIFECYCLE_HOOKS`], and
/// against which runner API port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LifecycleHooks {
    /// Register them, POSTing to this (the hosting runner's) port.
    Registered { port: u16 },
    /// Omit them: this build serves no `/lifecycle/hook` route, or the port
    /// did not resolve (a URL naming port 0 fails on every event).
    Omitted,
}

impl LifecycleHooks {
    /// PURE: `served && port != 0` ⇒ `Registered`; anything else ⇒ `Omitted`.
    pub fn resolve(served: bool, port: u16) -> Self {
        if served && port != 0 {
            LifecycleHooks::Registered { port }
        } else {
            LifecycleHooks::Omitted
        }
    }

    /// Live read: [`LIFECYCLE_HOOK_ROUTE_SERVED`] and the port this runner
    /// BOUND — the same one a PTY child's `QONTINUI_RUNNER_API_PORT` names, so
    /// the URL names the HOSTING runner even when several share a box.
    pub fn from_env() -> Self {
        Self::resolve(
            LIFECYCLE_HOOK_ROUTE_SERVED,
            crate::terminal::spawn_seam_api_port(),
        )
    }

    /// The carrier FILENAME component for this variant. The carrier dir is
    /// shared by every runner instance that shares a `QONTINUI_HOME`, and the
    /// port is baked into the file's CONTENT, so two runners on different
    /// ports must never share a name — the rule [`HOOK_SETTINGS_NAME_NOSTOP`]
    /// documents for the Stop variants. This is also what makes the carrier
    /// INSTANCE-keyed rather than home-keyed: Claude Code interpolates env vars
    /// into hook headers only, never into the URL. `Omitted` keeps the plain
    /// names.
    fn file_suffix(self) -> String {
        match self {
            LifecycleHooks::Registered { port } => format!("-p{port}"),
            LifecycleHooks::Omitted => String::new(),
        }
    }
}

/// File name of the materialized hook script.
const HOOK_SCRIPT_NAME: &str = "claude_session_hook.sh";
/// File name of the materialized Stop-hook script.
const STOP_HOOK_SCRIPT_NAME: &str = "claude_stop_hook.sh";
/// File name of the materialized PreCompact-hook script.
const PRECOMPACT_HOOK_SCRIPT_NAME: &str = "claude_precompact_hook.sh";
/// File name of the materialized SessionStart policy-injection script.
const POLICY_HOOK_SCRIPT_NAME: &str = "claude_policy_hook.sh";
/// File name of the materialized PermissionRequest-hook script.
const PERMISSION_REQUEST_HOOK_SCRIPT_NAME: &str = "claude_permission_request_hook.sh";
/// File name of the materialized `--settings` file for the ARMED variant
/// ([`StopHookRegistration::Registered`]). Carries the `-lc` roster token —
/// see the module docs and [`RETIRED_SETTINGS_NAMES`].
const HOOK_SETTINGS_NAME: &str = "claude_hook_settings-lc.json";
/// File name of the materialized `--settings` file for the DARK variant
/// ([`StopHookRegistration::Omitted`]).
///
/// The two variants get DISTINCT FILENAMES on purpose. [`session_restore_dir`]
/// is machine-global and deliberately unscoped — every runner instance on the
/// box (primary, secondary, supervisor-spawned temp runners) shares it. Before
/// registration gating the content was a pure function of `base_dir`, so every
/// instance wrote byte-identical bytes and the collision was benign; now it is
/// a function of each PROCESS's flag, so one filename would let a dark temp
/// runner silently rewrite the armed primary's settings (and vice versa) while
/// the other process's cache still reports a hit. Separate names make that
/// impossible by construction rather than narrowing the race — the same reason
/// `coord_mcp.rs` keys its `--mcp-config` filename per workdir+terminal.
///
/// The same rule covers a ROSTER change, which is why both names carry the
/// `-lc` token: an older build writes a carrier without the
/// `PermissionRequest` key or without `env.DISABLE_AUTOUPDATER`, and it must
/// not be able to write it under a name this build delivers.
const HOOK_SETTINGS_NAME_NOSTOP: &str = "claude_hook_settings-lc-nostop.json";

/// The carrier names of the PREVIOUS rosters: the pair before the
/// `PermissionRequest` key, and the `-permreq` pair before
/// `env.DISABLE_AUTOUPDATER`. This build never writes or delivers them; an
/// older runner instance on the same box still may, which is exactly why this
/// build moved off them. DO NOT delete them from disk — that would be reaching
/// into another live process's delivery (see [`hook_files`]).
pub const RETIRED_SETTINGS_NAMES: [&str; 4] = [
    "claude_hook_settings.json",
    "claude_hook_settings-nostop.json",
    "claude_hook_settings-permreq.json",
    "claude_hook_settings-permreq-nostop.json",
];

/// Template placeholders, one per bundled script. These are the substitution
/// KEY — [`resolve_commands`] matches each `command` on the placeholder it
/// already carries rather than on its event, which is what lets the one
/// `SessionStart` block hold two different scripts.
const HOOK_SCRIPT_PLACEHOLDER: &str = "@@HOOK_SCRIPT@@";
const STOP_HOOK_SCRIPT_PLACEHOLDER: &str = "@@STOP_HOOK_SCRIPT@@";
const PRECOMPACT_HOOK_SCRIPT_PLACEHOLDER: &str = "@@PRECOMPACT_HOOK_SCRIPT@@";
const POLICY_HOOK_SCRIPT_PLACEHOLDER: &str = "@@POLICY_HOOK_SCRIPT@@";
const PERMISSION_REQUEST_HOOK_SCRIPT_PLACEHOLDER: &str = "@@PERMISSION_REQUEST_HOOK_SCRIPT@@";

/// Whether the delivered settings registers the `Stop` continuation hook.
///
/// The Stop-hook SCRIPT is always materialized; this decides only whether the
/// settings file carries the `hooks.Stop` command. Claude Code spawns `bash` once per
/// assistant turn for every registered `Stop` hook — even one that exits
/// immediately — so a dark session must not register it at all. The lifecycle
/// http `Stop` hook spawns no `bash` and is in both variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopHookRegistration {
    /// The flag is armed (`observe`/`on`) — register the `hooks.Stop` command.
    Registered,
    /// The flag is dark (`off`, unset, empty or unknown) — omit that command.
    Omitted,
}

impl StopHookRegistration {
    /// Pure — the unit-test surface. `Off` ⇒ `Omitted`; `Observe`/`On` ⇒
    /// `Registered`.
    pub fn from_mode(mode: crate::mcp::continuation_verdict::Mode) -> Self {
        use crate::mcp::continuation_verdict::Mode;
        match mode {
            Mode::Off => StopHookRegistration::Omitted,
            Mode::Observe | Mode::On => StopHookRegistration::Registered,
        }
    }

    /// Live read, mirroring `Mode::from_env` — including its fail-safe parse
    /// (`None`/empty/unknown ⇒ `Off` ⇒ `Omitted`).
    pub fn from_env() -> Self {
        Self::from_mode(crate::mcp::continuation_verdict::Mode::from_env())
    }

    /// The variant for one spawn. Pure — the unit-test surface.
    ///
    /// A GATE continuation reads an UNSET flag as armed
    /// ([`crate::mcp::continuation_verdict::FlagReading::mode_for`]), so it gets
    /// the `Stop` hook unless the flag is explicitly `off`. Every other spawn
    /// keeps [`Self::from_env`]'s dark default. Measured 2026-10-28 on the
    /// operator box (coord finding 4eef6693): all 89 null-status sessions ran
    /// with the `-nostop` carrier, so the turn-end check could never run for
    /// the continuations that idled holding a slot.
    pub fn for_spawn(
        reading: crate::mcp::continuation_verdict::FlagReading,
        gate_continuation: bool,
    ) -> Self {
        Self::from_mode(reading.mode_for(gate_continuation))
    }

    /// The `--settings` file name this variant materializes. Distinct per
    /// variant — see [`HOOK_SETTINGS_NAME_NOSTOP`] for why.
    fn settings_name(self) -> &'static str {
        match self {
            StopHookRegistration::Registered => HOOK_SETTINGS_NAME,
            StopHookRegistration::Omitted => HOOK_SETTINGS_NAME_NOSTOP,
        }
    }

    /// Stable wire string for the variant, for diagnostics that must name WHICH
    /// carrier a session would get. Distinct vocabulary from
    /// [`crate::mcp::continuation_verdict::Mode::as_str`] on purpose: two of the
    /// three modes collapse to one registration, so reporting the mode would not
    /// name the file.
    pub fn as_str(self) -> &'static str {
        match self {
            StopHookRegistration::Registered => "registered",
            StopHookRegistration::Omitted => "omitted",
        }
    }
}

/// The absolute path of the `--settings` carrier `base_dir` holds for the
/// (`reg`, `lifecycle`, `guard`) variant.
///
/// THE one definition of that path. [`materialize_from_template`] writes it,
/// [`hook_files`] stats it and `config_report_cmd::claude_settings_carrier_reading`
/// REPORTS it, all through here — so a diagnostic that names the carrier cannot
/// name a different file than the spawn seam writes. A second copy of
/// `base_dir.join(settings_file_name(..))` would compile, agree on the day it was
/// written, and start lying the first time either half moved, which is exactly
/// the defect class the config report exists to expose.
pub fn settings_path(
    base_dir: &Path,
    reg: StopHookRegistration,
    lifecycle: LifecycleHooks,
    guard: BashGuard,
) -> PathBuf {
    base_dir.join(settings_file_name(reg, lifecycle, guard))
}

/// The carrier's file name for a (Stop, lifecycle, guard) variant:
/// `claude_hook_settings-lc[-nostop][-bg][-p<port>].json`. Every per-process
/// difference in the carrier's CONTENT is a component of this name.
fn settings_file_name(
    reg: StopHookRegistration,
    lifecycle: LifecycleHooks,
    guard: BashGuard,
) -> String {
    let base = reg.settings_name();
    let stem = base.strip_suffix(".json").unwrap_or(base);
    format!(
        "{stem}{}{}.json",
        guard.file_suffix(),
        lifecycle.file_suffix()
    )
}

/// Whether `path` names a carrier THIS build writes — either Stop variant, with
/// or without the `Bash` guard, plain or port-suffixed ([`settings_file_name`]).
/// Every such file registers the
/// `PermissionRequest` hook ([`build_settings`] refuses a template without
/// it), so this is what `GET /terminals` `permissionRequestHook` keys on for a
/// `--settings` carried in a spawn's argv.
pub fn is_current_carrier(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_current_carrier_name)
}

/// PURE: whether `name` is one of the names [`settings_file_name`] can
/// produce — either Stop variant, an optional `-bg`, then nothing or a
/// `-p<port>` lifecycle suffix
/// naming a non-zero port.
fn is_current_carrier_name(name: &str) -> bool {
    [HOOK_SETTINGS_NAME, HOOK_SETTINGS_NAME_NOSTOP]
        .iter()
        .any(|base| {
            let stem = base.strip_suffix(".json").unwrap_or(base);
            let Some(rest) = name.strip_prefix(stem) else {
                return false;
            };
            let rest = rest.strip_prefix(BASH_GUARD_NAME_SUFFIX).unwrap_or(rest);
            if rest == ".json" {
                return true;
            }
            rest.strip_prefix("-p")
                .and_then(|r| r.strip_suffix(".json"))
                .is_some_and(|port| {
                    // Digits only: `u16::from_str` also takes a leading `+`,
                    // which `settings_file_name` never writes.
                    port.bytes().all(|b| b.is_ascii_digit())
                        && !port.starts_with('0')
                        && port.parse::<u16>().is_ok_and(|p| p != 0)
                })
        })
}

/// Whether a terminal was handed a carrier that registers the
/// `PermissionRequest` hook — `GET /terminals` `permissionRequestHook` (plan
/// `2026-10-23-runner-sessions-stop-at-permission-dialogs-so-accept-them-by-default-with-a-tenant-switch`
/// D7). Decided ONCE, at spawn, from what the spawn actually carried; a pane
/// adopted from a holder or mirrored from another machine was spawned by
/// someone else and reads [`PermissionRequestHook::Absent`].
///
/// `Registered` says the HOOK is registered, not that the pad will answer
/// `allow`: a terminal spawned for a tenant other than the dial's, or one
/// whose grant was evicted from the bounded registry
/// (`permission_accept::MAX_TERMINAL_GRANTS`), still raises its dialogs. A
/// consumer that types into a pane on the strength of this field must still
/// read the pane's own screen first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionRequestHook {
    /// Spawned with a carrier THIS build wrote ([`is_current_carrier`]).
    Registered,
    /// No such carrier: adopted, remote, spawned by an older build, or the
    /// carrier could not be materialized.
    Absent,
}

impl PermissionRequestHook {
    /// The wire word: `"registered"` | `"absent"`.
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionRequestHook::Registered => "registered",
            PermissionRequestHook::Absent => "absent",
        }
    }
}

/// The carrier a spawn's argv names with `--settings <path>` (or
/// `--settings=<path>`), if any. PURE.
fn argv_settings_path(argv: &[String]) -> Option<&str> {
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        if arg == "--settings" {
            return it.next().map(String::as_str);
        }
        if let Some(path) = arg.strip_prefix("--settings=") {
            return Some(path);
        }
    }
    None
}

/// Whether `program` is `claude` itself (a direct exec — no identity shim in
/// the chain to turn [`CLAUDE_SETTINGS_ENV`] into `--settings`). PURE.
///
/// Splits on BOTH separators rather than through `Path`: a Windows argv
/// (`C:\npm\claude.cmd`) is not split on `\` by `Path` on a Unix host, and the
/// verdict must not depend on which OS evaluates it.
fn is_direct_claude_exec(program: &str) -> bool {
    program_stem(program).eq_ignore_ascii_case("claude")
}

/// `program`'s basename without its extension, splitting on BOTH separators.
fn program_stem(program: &str) -> &str {
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    base.split('.').next().unwrap_or(base)
}

/// Shells whose interactive `claude` resolves through the identity shim the
/// seam prepends to `PATH` — the only non-empty argv the env-var carrier
/// reaches.
const SHELL_PROGRAMS: [&str; 10] = [
    "bash",
    "sh",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "pwsh",
    "powershell",
    "cmd",
    "nu",
];

/// Whether `program` is one of [`SHELL_PROGRAMS`]. PURE.
///
/// Also the runner's one answer to "is this process image a shell" — the
/// project move's bare-idle-shell reading (`terminal_probe_claude`'s
/// `rootIsShell`) asks it of a pane's root image (`bash`, `pwsh.exe`), which
/// splits the same way an argv's program does.
pub(crate) fn is_shell_program(program: &str) -> bool {
    let stem = program_stem(program);
    SHELL_PROGRAMS.iter().any(|s| stem.eq_ignore_ascii_case(s))
}

/// What a terminal spawned with `command` (`None`/empty ⇒ the interactive
/// shell) reports as `permissionRequestHook`, given the carrier its identity
/// seam materialized into [`CLAUDE_SETTINGS_ENV`] (`seam_carrier`). PURE.
///
/// The three delivery paths, each judged on what it actually hands the child:
///
/// 1. A spawn whose argv carries `--settings <path>` — the direct-exec path
///    ([`direct_spawn_settings_args`]) and the provider adapter's launch spec
///    (`provider_adapter::ClaudeAdapter::capture_hook_delivery`) — is
///    `Registered` iff that path is a carrier THIS build writes.
/// 2. The SHELL pane (an empty argv) or an explicit shell wrapper
///    ([`SHELL_PROGRAMS`]) — where the identity shim appends
///    `--settings $QONTINUI_CLAUDE_HOOK_SETTINGS` to the `claude` started in
///    it — is `Registered` iff the seam materialized a current carrier.
/// 3. Everything else is `Absent`: a direct `claude` exec without an argv
///    carrier (no shim in its chain), and any other program (`node cli.js`,
///    `npm run dev`, another agent CLI) — nothing shows the env var ever
///    reaches a `claude` there.
pub fn permission_request_hook_for(
    command: Option<&[String]>,
    seam_carrier: Option<&Path>,
) -> PermissionRequestHook {
    let argv = command.unwrap_or(&[]);
    let registered = match (argv_settings_path(argv), argv.first()) {
        (Some(path), _) => is_current_carrier(Path::new(path)),
        (None, Some(program)) if is_direct_claude_exec(program) => false,
        (None, None) => seam_carrier.is_some_and(is_current_carrier),
        (None, Some(program)) if is_shell_program(program) => {
            seam_carrier.is_some_and(is_current_carrier)
        }
        (None, Some(_)) => false,
    };
    if registered {
        PermissionRequestHook::Registered
    } else {
        PermissionRequestHook::Absent
    }
}

/// Env var the runner injects at spawn carrying the absolute path of the
/// materialized Claude `--settings` hook file. The identity shim's `claude`
/// wrapper reads it and appends `--settings $that` to the real argv. Empty/unset
/// ⇒ the shim appends nothing (fail-open — identity still rides `--session-id`).
pub const CLAUDE_SETTINGS_ENV: &str = "QONTINUI_CLAUDE_HOOK_SETTINGS";

/// The runner's OWN app-data dir for session-restore artifacts —
/// `~/.qontinui/runner/session-restore/`. Co-located with the lifecycle store +
/// shutdown marker (`~/.qontinui/runner/`). NEVER `~/.claude`.
///
/// MACHINE-GLOBAL AND DELIBERATELY UNSCOPED: every runner instance on the box
/// shares this one dir (same posture as `session_lifecycle_store`'s hook dir).
/// Anything written here whose CONTENT varies per process must therefore carry
/// that variation in its FILE NAME — which is why the settings file is named
/// per [`StopHookRegistration`] variant.
pub fn session_restore_dir() -> PathBuf {
    qontinui_runner_lib::ambient::runner_dir_or_cwd().join("session-restore")
}

/// Materialize the bundled Claude SessionStart hook + its `--settings` file into
/// `base_dir` (prod: [`session_restore_dir`]; tests: a tempdir), substituting
/// the hook-script absolute path into the settings, and return the absolute path
/// of the settings file (for `claude --settings <path>`).
///
/// Idempotent + fail-open: any IO failure logs at warn and returns `None`, so a
/// launch that can't write the hook simply omits `--settings` (identity still
/// pinned via `--session-id`; only the confirmation hook is absent). The hook
/// script is marked executable on Unix.
///
/// CACHED PER (`base_dir`, [`StopHookRegistration`], [`LifecycleHooks`],
/// [`BashGuard`]) (Phase 6, B2). The six SCRIPTS are byte-identical for a given `base_dir`
/// (they are `include_str!`'d constants), and the settings file is a function
/// of `base_dir` AND every variant — each combination writes a DIFFERENT
/// filename with different content, so the cache carries the variants both to
/// key the right file names and to rewrite rather than serve a path built under another
/// flag state or port. Every terminal spawn used to rewrite all of them plus a `chmod`
/// each; after the first materialize in this process a spawn with the SAME
/// variant costs one `stat` per file (proving they are still there) and nothing
/// else. An externally deleted or modified file — or a variant mismatch — falls
/// straight through to a full rewrite, so the cache can never serve a path that
/// is not on disk or whose content disagrees with the wanted variant.
///
/// Reads the live flag, [`LifecycleHooks::from_env`] and
/// [`BashGuard::from_dial`]; see
/// [`materialize_variant`] for the explicit-variant form.
pub fn materialize(base_dir: &Path) -> Option<PathBuf> {
    materialize_variant(
        base_dir,
        StopHookRegistration::from_env(),
        LifecycleHooks::from_env(),
        BashGuard::from_dial(),
    )
}

/// The `--settings <path>` argv pair for a spawn that execs `claude` DIRECTLY,
/// or an EMPTY vector when the carrier could not be materialized.
///
/// ## Why a direct spawn needs its own resolver
///
/// The module docs above describe delivery as "the identity shim appends
/// `--settings`", and for a hand-typed or shell-wrapped `claude` that is exactly
/// what happens: [`CLAUDE_SETTINGS_ENV`] is injected onto the PTY child and the
/// shim on `PATH` reads it. **An autonomous spawn never goes through the shim.**
/// It execs `claude` as the PTY child itself, so the env var lands on the very
/// process that was supposed to have the flag already — nothing is left in the
/// chain to turn it into argv. The result was silent and total: every
/// runner-spawned autonomous session ran with NO `SessionStart`, `PreCompact` or
/// `Stop` hook at all, which is the same failure shape
/// [`crate::mcp::policy_context`] exists to remove (measured 2026-08-24 on the
/// operator box: 118 terminal spawns, zero `/control/session-open` posts and
/// zero `policy-context` fetches, while the route and the hook script both
/// worked when invoked by hand).
///
/// The direct-exec path already injects `--append-system-prompt` for precisely
/// this reason — it is the seam where a runner-owned flag has to be spelled out
/// because no wrapper will spell it for us. This is that same seam for the hook
/// carrier.
///
/// ## Materializes rather than guessing the path
///
/// It calls [`materialize`] instead of composing [`settings_path`], for two
/// reasons. The carrier must EXIST when `claude` parses the flag — pointing
/// `--settings` at a missing file is a launch-time failure, and this path must
/// fail OPEN (no flag) rather than break a session start. And the variant name
/// is a function of the `Stop`-hook flag, which only [`materialize`] resolves;
/// a second copy of that decision is the drift the [`settings_path`] docs warn
/// about. `materialize` is idempotent and memoized ([`cached_materialization`]),
/// so calling it here and again at the spawn seam costs one cache hit.
pub fn direct_spawn_settings_args() -> Vec<String> {
    settings_args_from(materialize(&session_restore_dir()))
}

/// [`direct_spawn_settings_args`] for a spawn that knows whether it is a GATE
/// continuation: the variant comes from [`StopHookRegistration::for_spawn`]
/// over the runner's live flag, so a gate continuation is Stop-armed unless the
/// flag is explicitly `off`. `false` is exactly [`direct_spawn_settings_args`].
///
/// The PTY env half — the parsed mode the Stop script's own short-circuit
/// reads — is forwarded for the same spawns by
/// `commands::terminal::gate_identity_env`, so the carrier and the script agree.
pub fn spawn_settings_args(gate_continuation: bool) -> Vec<String> {
    let reg = StopHookRegistration::for_spawn(
        crate::mcp::continuation_verdict::FlagReading::from_env(),
        gate_continuation,
    );
    settings_args_from(materialize_variant(
        &session_restore_dir(),
        reg,
        LifecycleHooks::from_env(),
        BashGuard::from_dial(),
    ))
}

/// [`direct_spawn_settings_args`] over an already-resolved carrier path — the
/// pure half, so both arms are assertable without writing to the real
/// [`session_restore_dir`].
///
/// `None` ⇒ EMPTY, never a bare `--settings`: a flag with no value, or one
/// naming a file that does not exist, is a launch-time failure, and this path
/// must fail OPEN. A session with no hooks is the pre-change behaviour; a
/// session that will not start is not.
fn settings_args_from(path: Option<PathBuf>) -> Vec<String> {
    match path {
        Some(path) => vec![
            "--settings".to_string(),
            path.to_string_lossy().into_owned(),
        ],
        // The failure is already logged at `warn` inside `materialize`.
        None => Vec::new(),
    }
}

/// [`materialize`] with the `Stop`-hook registration variant supplied
/// explicitly, NO lifecycle hooks and NO `Bash` guard (the unit-test surface;
/// production reads the env and the dial).
pub fn materialize_with(base_dir: &Path, stop: StopHookRegistration) -> Option<PathBuf> {
    materialize_variant(base_dir, stop, LifecycleHooks::Omitted, BashGuard::Omitted)
}

/// [`materialize`] with every variant supplied explicitly.
pub fn materialize_variant(
    base_dir: &Path,
    stop: StopHookRegistration,
    lifecycle: LifecycleHooks,
    guard: BashGuard,
) -> Option<PathBuf> {
    materialize_from_template(base_dir, stop, lifecycle, guard, HOOK_SETTINGS)
}

/// [`materialize_with`] against an explicit settings template. Private seam:
/// `HOOK_SETTINGS` is an `include_str!` const, so this is the only way to
/// exercise the caller's half of the fail-open contract — a `None` build must
/// return `None` WITHOUT leaving a partial settings file behind.
fn materialize_from_template(
    base_dir: &Path,
    stop: StopHookRegistration,
    lifecycle: LifecycleHooks,
    guard: BashGuard,
    template: &str,
) -> Option<PathBuf> {
    if let Some(settings_path) = cached_materialization(base_dir, stop, lifecycle, guard) {
        return Some(settings_path);
    }
    if let Err(e) = std::fs::create_dir_all(base_dir) {
        tracing::warn!(
            error = %e,
            dir = %base_dir.display(),
            "session-restore: claude hook dir create failed — --settings hook delivery off (identity still pinned)"
        );
        return None;
    }

    let script_path = base_dir.join(HOOK_SCRIPT_NAME);
    if let Err(e) = std::fs::write(&script_path, HOOK_SCRIPT.as_bytes()) {
        tracing::warn!(error = %e, path = %script_path.display(), "session-restore: claude hook script write failed");
        return None;
    }
    set_executable(&script_path);

    // Stop hook (continuation verdict, session-autonomy-fabric Phase 1) —
    // rides the SAME settings file, so it inherits the identical delivery +
    // fail-open posture as the SessionStart hook.
    let stop_script_path = base_dir.join(STOP_HOOK_SCRIPT_NAME);
    if let Err(e) = std::fs::write(&stop_script_path, STOP_HOOK_SCRIPT.as_bytes()) {
        tracing::warn!(error = %e, path = %stop_script_path.display(), "session-restore: claude stop-hook script write failed");
        return None;
    }
    set_executable(&stop_script_path);

    // PreCompact hook (context-exhaustion handoff, session-autonomy-fabric
    // Phase 7) — same carrier, same fail-open posture.
    let precompact_script_path = base_dir.join(PRECOMPACT_HOOK_SCRIPT_NAME);
    if let Err(e) = std::fs::write(&precompact_script_path, PRECOMPACT_HOOK_SCRIPT.as_bytes()) {
        tracing::warn!(error = %e, path = %precompact_script_path.display(), "session-restore: claude precompact-hook script write failed");
        return None;
    }
    set_executable(&precompact_script_path);

    // SessionStart policy injection (runner-enforced-policy-pull Phase 1) —
    // same carrier, same fail-open posture. Registered as a SECOND command in
    // the EXISTING `SessionStart` block, so the confirmation hook above keeps
    // its silent-stdout contract while this one carries the injected text.
    let policy_script_path = base_dir.join(POLICY_HOOK_SCRIPT_NAME);
    if let Err(e) = std::fs::write(&policy_script_path, POLICY_HOOK_SCRIPT.as_bytes()) {
        tracing::warn!(error = %e, path = %policy_script_path.display(), "session-restore: claude policy-hook script write failed");
        return None;
    }
    set_executable(&policy_script_path);

    // PermissionRequest hook (permission auto-accept, plan 2026-10-23 Phase 2)
    // — same carrier, same fail-open posture; registered in BOTH variants.
    let permission_request_script_path = base_dir.join(PERMISSION_REQUEST_HOOK_SCRIPT_NAME);
    if let Err(e) = std::fs::write(
        &permission_request_script_path,
        PERMISSION_REQUEST_HOOK_SCRIPT.as_bytes(),
    ) {
        tracing::warn!(error = %e, path = %permission_request_script_path.display(), "session-restore: claude permission-request-hook script write failed");
        return None;
    }
    set_executable(&permission_request_script_path);

    // PreToolUse `Bash` guard (command-safety rewrite) — same carrier, same
    // fail-open posture; written always, registered only under `guard`. Written
    // ATOMICALLY because it is the one hook that can stop a tool call: a
    // session reading a half-written script would get bash's syntax-error exit,
    // 2, which Claude Code reads as a block. It is also the one OPTIONAL hook,
    // so a failed write costs the guard alone, not the whole carrier.
    let bash_guard_script_path = base_dir.join(BASH_GUARD_HOOK_SCRIPT_NAME);
    let guard = match crate::fs_atomic::atomic_write(
        &bash_guard_script_path,
        BASH_GUARD_HOOK_SCRIPT.as_bytes(),
    ) {
        Ok(_) => {
            set_executable(&bash_guard_script_path);
            guard
        }
        Err(e) => {
            tracing::warn!(error = %e, path = %bash_guard_script_path.display(), "session-restore: claude bash-guard script write failed; carrier written without it");
            BashGuard::Omitted
        }
    };

    // Build the settings by parsing the template, resolving each `command`'s
    // OWN `@@…@@` placeholder to that script's absolute path, and (when dark)
    // dropping the `Stop` key entirely. serde_json does the JSON escaping, so a
    // Windows path needs no hand-rolled backslash doubling.
    let settings = match build_settings(
        template,
        &script_path,
        &stop_script_path,
        &precompact_script_path,
        &policy_script_path,
        &permission_request_script_path,
        stop,
    )
    .and_then(|built| merge_bash_guard(&built, &bash_guard_script_path, guard))
    .and_then(|built| merge_lifecycle_hooks(&built, LIFECYCLE_HOOKS, lifecycle))
    {
        Some(s) => s,
        None => {
            tracing::warn!(
                path = %settings_path(base_dir, stop, lifecycle, guard).display(),
                "session-restore: claude hook settings template malformed — --settings hook delivery off (identity still pinned)"
            );
            return None;
        }
    };
    let settings_path = settings_path(base_dir, stop, lifecycle, guard);
    if let Err(e) = std::fs::write(&settings_path, settings.as_bytes()) {
        tracing::warn!(error = %e, path = %settings_path.display(), "session-restore: claude hook settings write failed");
        return None;
    }

    if let Ok(mut done) = MATERIALIZED.lock() {
        done.insert(
            base_dir.to_path_buf(),
            (stop, lifecycle, guard, settings_path.clone()),
        );
    }
    Some(settings_path)
}

/// Resolve every `command` in the template by the `@@…@@` placeholder it
/// ALREADY carries, mapping each to its materialized script's absolute path.
///
/// **Keyed on the placeholder, never on the event or the position.** One
/// `SessionStart` block holds TWO different scripts — the silent confirmation
/// hook and, since `2026-08-08-runner-enforced-policy-pull` Phase 1, the
/// policy-injection hook as a sibling command inside the same block. An
/// event-keyed substitution would give both the same path: policy injection
/// silently disabled, the confirmation hook run twice per session start, and
/// nothing anywhere to notice. That bug type-checks, so the shape of this
/// function is the thing preventing it.
///
/// Paths go in as JSON string CONTENT; serde_json escapes them on serialization,
/// which is what retired the hand-rolled `.replace('\', "\\\\")` this module
/// used to carry for Windows paths.
///
/// `None` on any unexpected shape — an event whose value is not a non-empty
/// array of matcher objects, a matcher with no non-empty `hooks` array, a hook
/// entry with no string `command`, or a `command` carrying NO known placeholder.
/// That last one is deliberate: an unrecognised placeholder would otherwise be
/// emitted verbatim, registering a hook that fails on every session start. This
/// module's contract is fail-OPEN (`None` ⇒ no `--settings`), never fail-broken.
fn resolve_commands(
    hooks: &mut serde_json::Map<String, serde_json::Value>,
    scripts: &[(&str, &Path)],
) -> Option<()> {
    for (_event, blocks) in hooks.iter_mut() {
        let matchers = blocks.as_array_mut()?;
        if matchers.is_empty() {
            return None;
        }
        for matcher in matchers.iter_mut() {
            let inner = matcher.as_object_mut()?.get_mut("hooks")?.as_array_mut()?;
            if inner.is_empty() {
                return None;
            }
            for entry in inner.iter_mut() {
                let obj = entry.as_object_mut()?;
                let command = obj.get("command")?.as_str()?;
                // EXACTLY ONE placeholder must match — not "the first that
                // matches". Order-dependent matching is a trap waiting for the
                // next placeholder to be added: today none of these is a
                // substring of another (`@@HOOK_SCRIPT@@` is not inside
                // `@@STOP_HOOK_SCRIPT@@` — the `STOP_` breaks the leading `@@`),
                // but that is a property of the current NAMES, not of the code,
                // and it would flip silently on a rename. An ambiguous or
                // unrecognised `command` fails open instead.
                let mut matched = scripts.iter().filter(|(ph, _)| command.contains(*ph));
                let (placeholder, script) = matched.next()?;
                if matched.next().is_some() {
                    return None;
                }
                let resolved = command.replace(placeholder, &script.display().to_string());
                obj.insert("command".to_string(), serde_json::Value::String(resolved));
            }
        }
    }
    Some(())
}

/// Pure: template + resolved script paths + variant → settings JSON.
///
/// `None` on a malformed or unexpected-shape template — never a panic. Every
/// shape assumption is an `Option` walk, so the caller ([`materialize_with`])
/// can log at `warn` and degrade to "no `--settings`" rather than writing a
/// partial file. Taking the template as a PARAMETER (rather than reading the
/// `include_str!` const) is what makes that fail-open path testable.
fn build_settings(
    template: &str,
    session: &Path,
    stop: &Path,
    precompact: &Path,
    policy: &Path,
    permission_request: &Path,
    reg: StopHookRegistration,
) -> Option<String> {
    let mut root: serde_json::Value = serde_json::from_str(template).ok()?;
    {
        let hooks = root.get_mut("hooks")?.as_object_mut()?;
        if hooks.is_empty() {
            return None;
        }
        // Load-bearing in BOTH variants, so their ABSENCE is a malformed
        // template: identity pinning and policy injection ride `SessionStart`,
        // and `PreCompact` is unconditional by design. Checked by name because
        // the resolve below iterates whatever events the template HAS — it
        // cannot notice one that was never there.
        //
        // `PermissionRequest` is load-bearing in both variants too, for a
        // REPORTING reason as well as a behavioural one: `GET /terminals`
        // reports `permissionRequestHook: registered` for any terminal handed
        // a carrier this build wrote ([`is_current_carrier`]), and that is only
        // true if no such carrier can lack the key.
        hooks.get("SessionStart")?;
        hooks.get("PreCompact")?;
        hooks.get("PermissionRequest")?;
        // No lifecycle http entry may ride the COMMAND template: those are
        // merged in afterwards, gated on the route this build serves
        // ([`merge_lifecycle_hooks`]). One in the template would be written
        // whatever the gate says.
        if hooks
            .values()
            .filter_map(|blocks| blocks.as_array())
            .flatten()
            .filter_map(|block| block.get("hooks").and_then(|h| h.as_array()))
            .flatten()
            .any(|entry| entry.get("type").and_then(|t| t.as_str()) == Some("http"))
        {
            return None;
        }
        // SETTLE `Stop` BEFORE resolving, never after. Order is load-bearing:
        // under the dark variant the key is DELETED, so a malformed `Stop` block
        // never reaches the delivered file and must not be able to veto it.
        // Validating first would trade the SessionStart identity hook, the
        // policy injection and the coord-mcp pre-approval — the whole
        // `--settings` file — for a block we were about to throw away.
        match reg {
            // Armed: the `Stop` registration is the whole point, so a template
            // without it is malformed HERE, even though it is perfectly valid
            // for the dark arm below. Its SHAPE is then validated by the resolve.
            StopHookRegistration::Registered => {
                hooks.get("Stop")?;
            }
            // Dark: drop the key so Claude never spawns `bash` per turn.
            //
            // SEMANTICS: a Stop-less template is a VALID DARK TEMPLATE. The dark
            // path must not require the very key it deletes — remove it if
            // present, otherwise carry on. (Requiring it would mean that
            // retiring the Stop hook from the template — the natural next change
            // here — silently dropped the whole `--settings` file for every
            // session.)
            StopHookRegistration::Omitted => {
                hooks.remove("Stop");
            }
        }
        resolve_commands(
            hooks,
            &[
                (HOOK_SCRIPT_PLACEHOLDER, session),
                (STOP_HOOK_SCRIPT_PLACEHOLDER, stop),
                (PRECOMPACT_HOOK_SCRIPT_PLACEHOLDER, precompact),
                (POLICY_HOOK_SCRIPT_PLACEHOLDER, policy),
                (
                    PERMISSION_REQUEST_HOOK_SCRIPT_PLACEHOLDER,
                    permission_request,
                ),
            ],
        )?;
    }
    // Every carrier disables Claude Code's auto-updater (module docs). SET here
    // rather than read from the template, so no template can drop or change
    // it: a session that swapped the binary would swap it under every other
    // live session on the box. Any other `env` key the template carries is
    // kept; a non-object `env` is a malformed template.
    root.as_object_mut()?
        .entry("env")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
        .as_object_mut()?
        .insert(
            DISABLE_AUTOUPDATER_ENV.to_string(),
            serde_json::Value::String("1".to_string()),
        );
    serde_json::to_string_pretty(&root).ok()
}

/// PURE: the carrier [`build_settings`] produced (`built`), plus the
/// [`LIFECYCLE_HOOKS`] entries when `lifecycle` registers them.
///
/// `Omitted` returns `built` UNCHANGED — byte for byte, which is what keeps a
/// build that serves no `/lifecycle/hook` route writing exactly the carrier
/// [`build_settings`] produced: the command hooks plus the `env` key, no http
/// entry and no `allowedHttpHookUrls`.
///
/// `Registered { port }` renders the port into the template, then adds each
/// event's blocks as their OWN matcher blocks appended to that event's array —
/// never inside an existing command block, so the template's own `matcher`
/// (`Bash`; the file-writing tools) is kept and [`resolve_commands`] never
/// sees an http entry. It also adds the template's `allowedHttpHookUrls`
/// patterns to the carrier's list.
///
/// `None` — the whole carrier fails open — when the lifecycle template is
/// malformed, leaves a placeholder unrendered, carries an entry that is not
/// `type: "http"` with a `url` on this port's `/lifecycle/hook/`, or one whose
/// `onFailure` is not exactly `"continue"`. The shipped template is pinned
/// well-formed by a test.
fn merge_lifecycle_hooks(
    built: &str,
    lifecycle_template: &str,
    lifecycle: LifecycleHooks,
) -> Option<String> {
    let LifecycleHooks::Registered { port } = lifecycle else {
        return Some(built.to_string());
    };
    let rendered = lifecycle_template.replace(RUNNER_API_PORT_PLACEHOLDER, &port.to_string());
    if rendered.contains("@@") {
        return None;
    }
    let lifecycle_root: serde_json::Value = serde_json::from_str(&rendered).ok()?;
    let route = format!("http://127.0.0.1:{port}/lifecycle/hook/");
    let lifecycle_hooks = lifecycle_root.get("hooks")?.as_object()?;
    if lifecycle_hooks.is_empty() {
        return None;
    }
    let mut root: serde_json::Value = serde_json::from_str(built).ok()?;
    {
        let hooks = root.get_mut("hooks")?.as_object_mut()?;
        for (event, blocks) in lifecycle_hooks {
            let blocks = blocks.as_array()?;
            if blocks.is_empty() {
                return None;
            }
            for block in blocks {
                let inner = block.get("hooks")?.as_array()?;
                if inner.is_empty() {
                    return None;
                }
                for entry in inner {
                    let well_formed = entry.get("type")?.as_str()? == "http"
                        && entry
                            .get("url")?
                            .as_str()?
                            .strip_prefix(route.as_str())
                            .is_some_and(|tail| tail == event)
                        && entry.get("onFailure")?.as_str()? == "continue";
                    if !well_formed {
                        return None;
                    }
                }
            }
            match hooks.get_mut(event.as_str()) {
                Some(existing) => existing.as_array_mut()?.extend(blocks.iter().cloned()),
                None => {
                    hooks.insert(event.clone(), serde_json::Value::Array(blocks.clone()));
                }
            }
        }
    }
    let patterns = lifecycle_root.get("allowedHttpHookUrls")?.as_array()?;
    if patterns.is_empty()
        || patterns
            .iter()
            .any(|p| !p.as_str().is_some_and(|p| p.starts_with(route.as_str())))
    {
        return None;
    }
    let obj = root.as_object_mut()?;
    let list = obj
        .entry("allowedHttpHookUrls")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()?;
    for p in patterns {
        if !list.contains(p) {
            list.push(p.clone());
        }
    }
    serde_json::to_string_pretty(&root).ok()
}

/// Base dirs whose hook set this process has already materialized, mapped to
/// the Stop registration, lifecycle and guard variants it was built under and
/// the settings path it returned. The variants are part of the VALUE (not just
/// the key) so a mismatch in any is detectable and forces a rewrite.
static MATERIALIZED: once_cell::sync::Lazy<
    std::sync::Mutex<
        std::collections::HashMap<
            PathBuf,
            (StopHookRegistration, LifecycleHooks, BashGuard, PathBuf),
        >,
    >,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Every file a [`materialize`] under (`reg`, `lifecycle`, `guard`) is responsible for,
/// in `base_dir`.
///
/// The six SCRIPTS are variant-INDEPENDENT (they are written unconditionally
/// — registration is gated, materialization is not), so every variant leaves all
/// six on disk. The SETTINGS entry FOLLOWS THE VARIANT, so the existence
/// check below validates the file this variant actually delivers rather than
/// the other one's.
///
/// A stale settings file from the OTHER variant may sit in the dir alongside
/// (a machine-global dir shared with other runner instances, or this process
/// after a flag flip). That is fine and harmless — every instance's spawn
/// points `--settings` at its own name — so DO NOT "clean it up": deleting the
/// other variant's file would be reaching into another live process's delivery.
fn hook_files(
    base_dir: &Path,
    reg: StopHookRegistration,
    lifecycle: LifecycleHooks,
    guard: BashGuard,
) -> [PathBuf; 7] {
    [
        base_dir.join(HOOK_SCRIPT_NAME),
        base_dir.join(STOP_HOOK_SCRIPT_NAME),
        base_dir.join(PRECOMPACT_HOOK_SCRIPT_NAME),
        base_dir.join(POLICY_HOOK_SCRIPT_NAME),
        base_dir.join(PERMISSION_REQUEST_HOOK_SCRIPT_NAME),
        base_dir.join(BASH_GUARD_HOOK_SCRIPT_NAME),
        settings_path(base_dir, reg, lifecycle, guard),
    ]
}

/// The settings path for `base_dir` if this process already materialized it
/// UNDER THE WANTED VARIANTS (Stop, lifecycle AND guard) and all seven
/// files are still present. `None` (⇒
/// full rewrite) otherwise, so an operator who deletes the dir gets it back on
/// the next spawn — and a variant change rewrites rather than serving a file
/// whose bytes were produced under the other flag state.
///
/// (Both production call sites share one `base_dir` — [`session_restore_dir`] —
/// so in prod this is a single cache entry.)
///
/// The check is EXISTENCE-only, never content: this process's cache says
/// nothing about what another runner instance sharing the machine-global dir
/// may have written. What makes that safe is the per-variant FILE NAME, not
/// this cache — no other instance writes the name this variant reads.
fn cached_materialization(
    base_dir: &Path,
    want: StopHookRegistration,
    want_lifecycle: LifecycleHooks,
    want_guard: BashGuard,
) -> Option<PathBuf> {
    let (cached_variant, cached_lifecycle, cached_guard, settings_path) =
        MATERIALIZED.lock().ok()?.get(base_dir)?.clone();
    if (cached_variant, cached_lifecycle, cached_guard) != (want, want_lifecycle, want_guard) {
        return None;
    }
    if hook_files(base_dir, want, want_lifecycle, want_guard)
        .iter()
        .all(|p| p.exists())
    {
        Some(settings_path)
    } else {
        None
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o755);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::mcp::continuation_verdict::Mode;

    /// The direct-exec carrier: a resolved path becomes the two-token pair, in
    /// that order, with the path VERBATIM (it is a Windows absolute path in
    /// production, so no quoting or normalization may creep in — the argv is
    /// exec'd, not shell-parsed).
    #[test]
    fn settings_args_pair_a_resolved_carrier_path() {
        let carrier = r"C:\Users\x\.qontinui\runner\session-restore\claude_hook_settings.json";
        let args = settings_args_from(Some(PathBuf::from(carrier)));
        assert_eq!(args, vec!["--settings".to_string(), carrier.to_string()]);
    }

    /// Fail-open. A materialize failure must yield NOTHING — never a dangling
    /// `--settings` and never a path that is not on disk. Either would turn a
    /// best-effort hook into a broken session start, which is the one thing
    /// this delivery path is forbidden to do.
    #[test]
    fn settings_args_are_empty_when_the_carrier_is_unavailable() {
        assert!(settings_args_from(None).is_empty());
    }

    /// Everything that must hold for BOTH variants: all six scripts on disk,
    /// SessionStart + PreCompact + PermissionRequest registered and pointing at
    /// them, no
    /// unsubstituted placeholders, `permissions.allow` intact, and nothing
    /// outside the tempdir. Returns the parsed settings for variant-specific
    /// assertions.
    fn assert_variant_invariants(
        tmp: &Path,
        settings_path: &Path,
        reg: StopHookRegistration,
    ) -> serde_json::Value {
        // Settings file exists at the returned path with the VARIANT's name.
        assert!(settings_path.exists());
        assert_eq!(
            settings_path.file_name().unwrap().to_string_lossy(),
            reg.settings_name()
        );

        // All six scripts exist alongside it — registration is gated,
        // MATERIALIZATION is not.
        let script_path = tmp.join(HOOK_SCRIPT_NAME);
        let stop_script_path = tmp.join(STOP_HOOK_SCRIPT_NAME);
        let precompact_script_path = tmp.join(PRECOMPACT_HOOK_SCRIPT_NAME);
        assert!(script_path.exists(), "hook script materialized");
        assert!(stop_script_path.exists(), "stop-hook script materialized");
        assert!(
            tmp.join(BASH_GUARD_HOOK_SCRIPT_NAME).exists(),
            "bash-guard script materialized"
        );
        assert!(
            precompact_script_path.exists(),
            "precompact-hook script materialized"
        );
        let policy_script_path = tmp.join(POLICY_HOOK_SCRIPT_NAME);
        assert!(
            policy_script_path.exists(),
            "policy-hook script materialized"
        );
        let permission_request_script_path = tmp.join(PERMISSION_REQUEST_HOOK_SCRIPT_NAME);
        assert!(
            permission_request_script_path.exists(),
            "permission-request-hook script materialized"
        );

        // Settings is valid JSON with every placeholder substituted.
        let settings_text = std::fs::read_to_string(settings_path).unwrap();
        for placeholder in [
            HOOK_SCRIPT_PLACEHOLDER,
            STOP_HOOK_SCRIPT_PLACEHOLDER,
            PRECOMPACT_HOOK_SCRIPT_PLACEHOLDER,
            POLICY_HOOK_SCRIPT_PLACEHOLDER,
            PERMISSION_REQUEST_HOOK_SCRIPT_PLACEHOLDER,
        ] {
            assert!(
                !settings_text.contains(placeholder),
                "{placeholder} substituted"
            );
        }
        let v: serde_json::Value = serde_json::from_str(&settings_text).unwrap();

        // SessionStart is load-bearing for identity pinning — never gated.
        let cmd = v["hooks"]["SessionStart"][0]["hooks"][0]["command"]
            .as_str()
            .expect("SessionStart registered");
        assert!(
            cmd.contains(HOOK_SCRIPT_NAME),
            "command runs our hook script"
        );

        // PreCompact reads no flag and fires per-compaction — never gated.
        let precompact_cmd = v["hooks"]["PreCompact"][0]["hooks"][0]["command"]
            .as_str()
            .expect("PreCompact registered");
        assert!(
            precompact_cmd.contains(PRECOMPACT_HOOK_SCRIPT_NAME),
            "PreCompact command runs our precompact-hook script"
        );

        // PermissionRequest is registered in BOTH variants (D6 — no dial
        // gates its registration; the decision is dialled at the pad), with
        // the `*` matcher the Phase 0 probe measured, as ONE command.
        let permission_request = v["hooks"]["PermissionRequest"]
            .as_array()
            .expect("PermissionRequest registered in every variant");
        assert_eq!(permission_request.len(), 1, "one PermissionRequest block");
        assert_eq!(permission_request[0]["matcher"].as_str(), Some("*"));
        let pr_cmds = permission_request[0]["hooks"].as_array().unwrap();
        assert_eq!(pr_cmds.len(), 1, "one PermissionRequest command");
        assert_eq!(
            pr_cmds[0]["command"].as_str(),
            Some(format!("bash '{}'", permission_request_script_path.display()).as_str()),
            "PermissionRequest command runs our permission-request-hook script"
        );

        // The permission-request script POSTs to the pad within the ~1 s
        // budget, reads the seam env, and prints exactly Claude Code's allow
        // envelope (behaviour is exercised for real in
        // `spawn_prompt::script_tests`).
        let pr_text = std::fs::read_to_string(&permission_request_script_path).unwrap();
        assert!(pr_text.contains("/permission-request"));
        assert!(pr_text.contains("QONTINUI_RUNNER_API_PORT"));
        assert!(pr_text.contains("QONTINUI_TERMINAL_ID"));
        assert!(pr_text.contains("--connect-timeout 1 --max-time 1"));
        assert!(pr_text.contains(
            r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#
        ));

        // The precompact script POSTs to the context-low route, reads the seam
        // env, and never blocks the compaction (exit 0 everywhere).
        let precompact_text = std::fs::read_to_string(&precompact_script_path).unwrap();
        assert!(precompact_text.contains("/context-low"));
        assert!(precompact_text.contains("QONTINUI_RUNNER_API_PORT"));
        assert!(precompact_text.contains("QONTINUI_TERMINAL_ID"));

        // The SAME settings file registers the SessionStart POLICY-INJECTION
        // hook (runner-enforced-policy-pull Phase 1) as a SECOND command inside
        // the EXISTING `SessionStart` block — not a second `SessionStart` key,
        // which would be a distinct registration Claude has no obligation to
        // merge, and not an edit to the confirmation script, which must keep
        // its silent-stdout contract.
        //
        // THIS IS THE REGRESSION GUARD for the substitution key. Gating `Stop`
        // meant rebuilding the settings structurally, and the obvious structural
        // shape — one script per EVENT — gives both commands in this block the
        // same path: policy injection silently off, the confirmation hook run
        // twice. Asserting the SECOND command by name is what catches that.
        let session_start = v["hooks"]["SessionStart"]
            .as_array()
            .expect("SessionStart is an array");
        assert_eq!(
            session_start.len(),
            1,
            "exactly ONE SessionStart registration — the policy hook is a              sibling command inside it, never a second matcher block"
        );
        let session_start_cmds = session_start[0]["hooks"]
            .as_array()
            .expect("SessionStart block has a hooks array");
        assert_eq!(
            session_start_cmds.len(),
            2,
            "confirmation hook + policy hook share the one SessionStart block"
        );
        let policy_cmd = session_start_cmds[1]["command"].as_str().unwrap();
        assert!(
            policy_cmd.contains(POLICY_HOOK_SCRIPT_NAME),
            "second SessionStart command runs our POLICY-hook script, not the confirmation one"
        );
        assert!(
            !policy_cmd.contains(HOOK_SCRIPT_NAME),
            "the policy command must NOT have been overwritten with the confirmation script's path"
        );

        // The policy script GETs the policy-context route, reads the seam env,
        // and — the load-bearing difference from every other bundled hook —
        // PRINTS the runner's response, because its stdout IS the injection.
        let policy_text = std::fs::read_to_string(&policy_script_path).unwrap();
        assert!(policy_text.contains("/policy-context"));
        assert!(policy_text.contains("QONTINUI_RUNNER_API_PORT"));
        assert!(policy_text.contains("QONTINUI_TERMINAL_ID"));
        assert!(
            policy_text.contains("printf '%s' \"$resp\""),
            "the response is printed VERBATIM — the script builds no JSON"
        );

        // The confirmation hook stays silent. If this script ever grows a
        // stdout write, Claude would try to read it as a hook envelope and the
        // two SessionStart commands would fight over the same channel.
        let script_text = std::fs::read_to_string(&script_path).unwrap();
        assert!(
            !script_text.contains("printf '%s' \"$resp\""),
            "claude_session_hook.sh must keep its silent-stdout contract"
        );

        // The SAME delivered settings file pre-approves the coord-mcp tools, so a
        // fresh user's first coord tool call isn't blocked by a per-tool prompt
        // (mcp-config-universal-provisioning Phase 2). This rides the `--settings`
        // the shim already appends — one file delivers both hook + pre-approval.
        // It is unrelated to hooks yet rides the same carrier, so it is the block
        // most likely to be lost by a settings rebuild: assert it in BOTH variants.
        let allow = v["permissions"]["allow"]
            .as_array()
            .expect("permissions.allow present");
        assert!(
            allow.iter().any(|a| a.as_str() == Some("mcp__coord-mcp")),
            "coord-mcp tools pre-approved in the delivered settings"
        );

        // The hook script POSTs to the control route and reads the seam env.
        let script_text = std::fs::read_to_string(&script_path).unwrap();
        assert!(script_text.contains("/control/session-open"));
        assert!(script_text.contains("QONTINUI_INSTALL_INTERCEPT_PORT"));
        assert!(script_text.contains("QONTINUI_TERMINAL_ID"));

        // The precompact script POSTs to the context-low route, reads the
        // seam env, and never blocks the compaction (exit 0 everywhere).
        let precompact_text = std::fs::read_to_string(&precompact_script_path).unwrap();
        assert!(precompact_text.contains("/context-low"));
        assert!(precompact_text.contains("QONTINUI_RUNNER_API_PORT"));
        assert!(precompact_text.contains("QONTINUI_TERMINAL_ID"));

        // The DELIVERY never writes to / reads from the user's config: every
        // materialized file lives under the runner's own app-data dir (the
        // tempdir here), NOT `~/.claude`. (The hook script's prose explains it
        // never touches `~/.claude`, so we assert on the materialized PATHS, the
        // load-bearing guarantee — not on the comment text.)
        let tmp_str = tmp.to_string_lossy();
        assert!(settings_path
            .to_string_lossy()
            .starts_with(tmp_str.as_ref()));
        assert!(script_path.to_string_lossy().starts_with(tmp_str.as_ref()));
        // …and nothing the MATERIALIZER chose — the components BELOW the base —
        // is a `.claude` dir. Checked below the base, never on the whole path:
        // the base is a tempdir under `$TMPDIR`, which this test does not own.
        // Under the Claude Code harness `$TMPDIR` is
        // `~/.qontinui/scratch/.claude-<account>/…`, so the old substring check
        // on the full path failed deterministically there while CI stayed green.
        for path in [
            settings_path,
            script_path.as_path(),
            stop_script_path.as_path(),
            precompact_script_path.as_path(),
            policy_script_path.as_path(),
            permission_request_script_path.as_path(),
        ] {
            let below = path.strip_prefix(tmp).unwrap_or_else(|_| {
                panic!("{} is not under the base {}", path.display(), tmp.display())
            });
            assert!(
                !below.components().any(|c| c.as_os_str() == ".claude"),
                "{} puts a `.claude` dir under the base {}",
                path.display(),
                tmp.display()
            );
        }

        v
    }

    #[test]
    fn stop_hook_registration_maps_mode_fail_safe() {
        assert_eq!(
            StopHookRegistration::from_mode(Mode::Off),
            StopHookRegistration::Omitted
        );
        assert_eq!(
            StopHookRegistration::from_mode(Mode::Observe),
            StopHookRegistration::Registered
        );
        assert_eq!(
            StopHookRegistration::from_mode(Mode::On),
            StopHookRegistration::Registered
        );
        // `Mode`'s own fail-safe parse carries through: unset/empty/unknown ⇒
        // `Off` ⇒ `Omitted` (we never re-parse the string here).
        for raw in [None, Some(""), Some("  "), Some("banana"), Some("OFF")] {
            assert_eq!(
                StopHookRegistration::from_mode(Mode::from_flag(raw)),
                StopHookRegistration::Omitted,
                "dark for {raw:?}"
            );
        }
        assert_eq!(
            StopHookRegistration::from_mode(Mode::from_flag(Some(" ON "))),
            StopHookRegistration::Registered
        );
    }

    #[test]
    fn materialize_registered_writes_all_files_and_registers_stop() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_path =
            materialize_with(tmp.path(), StopHookRegistration::Registered).expect("materialize ok");
        let v =
            assert_variant_invariants(tmp.path(), &settings_path, StopHookRegistration::Registered);

        // The SAME settings file registers the Stop continuation-verdict hook
        // (session-autonomy-fabric Phase 1) pointing at the materialized stop
        // script — one carrier delivers SessionStart + Stop + PreCompact +
        // pre-approval.
        let stop_cmd = v["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .expect("Stop registered when armed");
        assert!(
            stop_cmd.contains(STOP_HOOK_SCRIPT_NAME),
            "Stop command runs our stop-hook script"
        );

        // The stop script POSTs to the verdict route, reads the seam env, and
        // carries the fail-open loop guard (never re-block a hook-forced
        // continuation).
        let stop_text = std::fs::read_to_string(tmp.path().join(STOP_HOOK_SCRIPT_NAME)).unwrap();
        assert!(stop_text.contains("/continuation-verdict"));
        assert!(stop_text.contains("QONTINUI_RUNNER_API_PORT"));
        assert!(stop_text.contains("QONTINUI_TERMINAL_ID"));
        assert!(stop_text.contains("stop_hook_active"));
    }

    #[test]
    fn materialize_omitted_drops_the_stop_key_and_keeps_everything_else() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_path =
            materialize_with(tmp.path(), StopHookRegistration::Omitted).expect("materialize ok");
        let v =
            assert_variant_invariants(tmp.path(), &settings_path, StopHookRegistration::Omitted);

        // THE POINT: a dark session gets no `Stop` key at all, so Claude never
        // spawns `bash` for it once per assistant turn.
        assert!(
            v["hooks"]["Stop"].is_null(),
            "no Stop registration when the continuation flag is dark"
        );
        assert!(
            !v["hooks"].as_object().unwrap().contains_key("Stop"),
            "the Stop key is REMOVED, not merely nulled"
        );
    }

    /// FIX 1 — the hook dir is MACHINE-GLOBAL (every runner instance on the box
    /// shares it), so the two variants must not share a filename. If they did,
    /// a dark temp runner rewriting the file would silently disarm an armed
    /// primary whose own per-process cache still reports a hit (variant matches,
    /// all seven files exist) and therefore never rewrites. Distinct names make
    /// the
    /// collision impossible by construction.
    #[test]
    fn the_two_variants_write_distinct_settings_files_that_coexist() {
        let tmp = tempfile::tempdir().unwrap();
        let armed = materialize_with(tmp.path(), StopHookRegistration::Registered).unwrap();
        let dark = materialize_with(tmp.path(), StopHookRegistration::Omitted).unwrap();
        assert_ne!(
            armed, dark,
            "the two variants must not share one machine-global filename"
        );

        // BOTH survive on disk with their own content — the second materialize
        // did not overwrite the first's delivery.
        let armed_v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&armed).unwrap()).unwrap();
        let dark_v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&dark).unwrap()).unwrap();
        assert!(
            armed_v["hooks"]["Stop"][0]["hooks"][0]["command"].is_string(),
            "the ARMED file still registers Stop after a dark materialize ran in the same dir"
        );
        assert!(
            !dark_v["hooks"].as_object().unwrap().contains_key("Stop"),
            "the DARK file has no Stop key"
        );

        // Simulate the cross-instance case the shared dir makes possible: the
        // OTHER variant's file is clobbered by another process. The armed
        // instance's cached path is unaffected, because it is a different file.
        std::fs::write(&dark, "{}").unwrap();
        let armed_again = materialize_with(tmp.path(), StopHookRegistration::Registered).unwrap();
        assert_eq!(armed_again, armed);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&armed_again).unwrap()).unwrap();
        assert!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"].is_string(),
            "another instance's write cannot disarm this instance's settings"
        );

        // Both variants leave all six SCRIPTS on disk (materialization is not
        // gated, only registration is).
        for name in [
            HOOK_SCRIPT_NAME,
            STOP_HOOK_SCRIPT_NAME,
            PRECOMPACT_HOOK_SCRIPT_NAME,
            POLICY_HOOK_SCRIPT_NAME,
            PERMISSION_REQUEST_HOOK_SCRIPT_NAME,
            BASH_GUARD_HOOK_SCRIPT_NAME,
        ] {
            assert!(tmp.path().join(name).exists(), "{name} materialized");
        }

        // ...and both variants register PermissionRequest — the key is not a
        // variant dimension (D6).
        for v in [&armed_v, &dark_v] {
            assert!(
                v["hooks"]["PermissionRequest"][0]["hooks"][0]["command"].is_string(),
                "PermissionRequest registered in both variants"
            );
        }
    }

    /// The ROSTER-change twin of the per-variant-name rule: an OLDER runner
    /// sharing the machine-global dir writes a carrier with no
    /// `PermissionRequest` key under the PREVIOUS names. This build never
    /// writes or delivers those names, so such a write cannot replace the file
    /// this build hands its sessions — and this build never deletes them.
    #[test]
    fn an_older_rosters_carrier_cannot_overwrite_this_builds() {
        let tmp = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let ours = materialize_with(tmp.path(), reg).unwrap();
            assert!(
                !RETIRED_SETTINGS_NAMES
                    .contains(&ours.file_name().unwrap().to_string_lossy().as_ref()),
                "{reg:?} delivers a retired name: {}",
                ours.display()
            );
            assert!(is_current_carrier(&ours), "{}", ours.display());
        }
        for retired in RETIRED_SETTINGS_NAMES {
            assert!(
                !tmp.path().join(retired).exists(),
                "this build wrote the retired name {retired}"
            );
            assert!(!is_current_carrier(&tmp.path().join(retired)));
            // An older instance writes its hook-less carrier there...
            std::fs::write(tmp.path().join(retired), r#"{"hooks":{}}"#).unwrap();
        }
        // ...and ours is untouched and still served from the cache.
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let ours = materialize_with(tmp.path(), reg).unwrap();
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&ours).unwrap()).unwrap();
            assert!(
                v["hooks"]["PermissionRequest"].is_array(),
                "{reg:?}: an older roster's write reached this build's carrier"
            );
        }
        // The retired files are left in place (another process's delivery).
        for retired in RETIRED_SETTINGS_NAMES {
            assert!(tmp.path().join(retired).exists());
        }
    }

    /// ARMING (black box; compiles against the BASE 5571ce756 — only base-era
    /// symbols): the carrier `materialize_with` writes registers the
    /// PermissionRequest hook, pointing at a materialized script.
    #[test]
    fn arming_the_carrier_registers_the_permission_request_hook() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = materialize_with(tmp.path(), StopHookRegistration::Omitted).unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        let command = v["hooks"]["PermissionRequest"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap_or_default();
        assert!(
            command.contains("claude_permission_request_hook.sh"),
            "PermissionRequest registered: {v}"
        );
        assert!(tmp
            .path()
            .join("claude_permission_request_hook.sh")
            .exists());
    }

    /// The cache's real contract, not the tautology it replaced: `materialize`
    /// returns `base_dir.join(<name>)`, a pure function of its arguments, so
    /// `a == b` would hold with the cache deleted entirely. Observe the
    /// SHORT-CIRCUIT itself (a cached call does not rewrite) and the EXISTENCE
    /// check (a deleted file falls through to a full rewrite).
    #[test]
    fn a_cache_hit_skips_the_rewrite_and_a_deleted_file_forces_one() {
        let tmp = tempfile::tempdir().unwrap();
        let a = materialize_with(tmp.path(), StopHookRegistration::Registered).unwrap();
        let original = std::fs::read_to_string(&a).unwrap();

        // Cache HIT is observable: clobber the settings content, call again with
        // the same (base_dir, variant) — all seven files still exist, so the call
        // short-circuits and our clobbered bytes are still there.
        std::fs::write(&a, "{\"clobbered\":true}").unwrap();
        let b = materialize_with(tmp.path(), StopHookRegistration::Registered).unwrap();
        assert_eq!(a, b, "stable settings path across calls");
        assert_eq!(
            std::fs::read_to_string(&b).unwrap(),
            "{\"clobbered\":true}",
            "a cached call must not rewrite the seven files"
        );

        // Cache MISS on a missing file: delete the settings file and the next
        // call falls through to a full rewrite that restores it.
        std::fs::remove_file(&a).unwrap();
        let c = materialize_with(tmp.path(), StopHookRegistration::Registered).unwrap();
        assert_eq!(a, c);
        assert_eq!(
            std::fs::read_to_string(&c).unwrap(),
            original,
            "an externally deleted file forces a rewrite"
        );

        // Same for a deleted SCRIPT — the existence check covers all seven,
        // including the guard, which is the newest entry.
        for script in [
            STOP_HOOK_SCRIPT_NAME,
            PERMISSION_REQUEST_HOOK_SCRIPT_NAME,
            BASH_GUARD_HOOK_SCRIPT_NAME,
        ] {
            std::fs::write(&c, "{\"clobbered\":true}").unwrap();
            std::fs::remove_file(tmp.path().join(script)).unwrap();
            let d = materialize_with(tmp.path(), StopHookRegistration::Registered).unwrap();
            assert_eq!(
                std::fs::read_to_string(&d).unwrap(),
                original,
                "a deleted {script} forces the settings rewrite too"
            );
            assert!(tmp.path().join(script).exists());
        }
    }

    /// A gate continuation gets the Stop-registering carrier with the flag
    /// UNSET, the no-Stop one with the flag explicitly `off`; any other spawn
    /// is unchanged (dark unless the flag arms it).
    #[test]
    fn gate_continuation_spawns_get_the_stop_hook_unless_explicitly_off() {
        use crate::mcp::continuation_verdict::{FlagReading, Mode};
        assert_eq!(
            StopHookRegistration::for_spawn(FlagReading::Unset, true),
            StopHookRegistration::Registered
        );
        assert_eq!(
            StopHookRegistration::for_spawn(FlagReading::Explicit(Mode::Off), true),
            StopHookRegistration::Omitted
        );
        assert_eq!(
            StopHookRegistration::for_spawn(FlagReading::Unset, false),
            StopHookRegistration::Omitted
        );
        assert_eq!(
            StopHookRegistration::for_spawn(FlagReading::Explicit(Mode::On), false),
            StopHookRegistration::Registered
        );

        // And the carrier FILE that variant materializes is the armed one.
        let tmp = tempfile::tempdir().unwrap();
        let path = materialize_with(
            tmp.path(),
            StopHookRegistration::for_spawn(FlagReading::Unset, true),
        )
        .unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            v["hooks"].as_object().unwrap().contains_key("Stop"),
            "a gate continuation's carrier must register the Stop hook"
        );
    }

    /// The production entry point is the env wrapper, so pin that it picks the
    /// variant — and therefore the delivered FILE — from the live flag.
    #[test]
    fn materialize_reads_the_live_flag_and_delivers_that_variants_file() {
        use crate::mcp::continuation_verdict::FLAG_ENV;
        let _lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[FLAG_ENV]);
        // This test is about the Stop flag; the guard's dial has its own.
        let guard = crate::mcp::fleet_policy_poller::command_safety::pin_for_test();
        guard.set(crate::mcp::fleet_policy_poller::command_safety::CommandSafetyRewriteLevel::Off);
        // The lifecycle Stop event is an http hook in both variants; only the
        // turn-end COMMAND follows the flag.
        let stop_commands = |carrier: &Path| {
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(carrier).unwrap()).unwrap();
            v["hooks"]["Stop"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|block| block["hooks"].as_array().unwrap())
                .filter(|hook| hook["type"] == "command")
                .count()
        };

        let dark_dir = tempfile::tempdir().unwrap();
        std::env::remove_var(FLAG_ENV);
        let dark = materialize(dark_dir.path()).unwrap();
        assert_eq!(
            dark.file_name().unwrap().to_string_lossy(),
            settings_file_name(
                StopHookRegistration::Omitted,
                LifecycleHooks::from_env(),
                BashGuard::Omitted
            ),
            "the DEFAULT posture delivers the no-Stop settings file"
        );
        assert_eq!(stop_commands(&dark), 0);

        let armed_dir = tempfile::tempdir().unwrap();
        std::env::set_var(FLAG_ENV, "observe");
        let armed = materialize(armed_dir.path()).unwrap();
        assert_eq!(
            armed.file_name().unwrap().to_string_lossy(),
            settings_file_name(
                StopHookRegistration::Registered,
                LifecycleHooks::from_env(),
                BashGuard::Omitted
            ),
            "an armed flag delivers the Stop-registering settings file"
        );
        assert_eq!(stop_commands(&armed), 1);
    }

    /// ARMING (Phase 82; black box through the production entry point, so it
    /// builds against the base): whatever the Stop-hook flag says, the carrier
    /// [`materialize`] hands every spawn turns Claude Code's auto-updater off
    /// (`env.DISABLE_AUTOUPDATER = "1"`), and its only http hooks POST to this
    /// runner's own lifecycle route on loopback.
    #[test]
    fn every_spawned_session_carrier_turns_the_auto_updater_off() {
        use crate::mcp::continuation_verdict::FLAG_ENV;
        let _lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[FLAG_ENV]);
        let route = format!(
            "http://127.0.0.1:{}/lifecycle/hook/",
            crate::terminal::spawn_seam_api_port()
        );
        for flag in [None, Some("observe")] {
            match flag {
                Some(value) => std::env::set_var(FLAG_ENV, value),
                None => std::env::remove_var(FLAG_ENV),
            }
            let dir = tempfile::tempdir().unwrap();
            let carrier = materialize(dir.path()).expect("the carrier materializes");
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&carrier).unwrap()).unwrap();
            assert_eq!(v["env"]["DISABLE_AUTOUPDATER"], "1", "{flag:?}: {v}");
            for blocks in v["hooks"].as_object().unwrap().values() {
                for block in blocks.as_array().unwrap() {
                    for entry in block["hooks"].as_array().unwrap() {
                        if entry["type"] == "http" {
                            let url = entry["url"].as_str().unwrap();
                            assert!(url.starts_with(&route), "{flag:?}: {url}");
                        } else {
                            assert_eq!(entry["type"], "command", "{flag:?}: {entry}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn materialize_omitted_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let a = materialize_with(tmp.path(), StopHookRegistration::Omitted).unwrap();
        let before = std::fs::read_to_string(&a).unwrap();
        let b = materialize_with(tmp.path(), StopHookRegistration::Omitted).unwrap();
        assert_eq!(a, b, "stable settings path across calls");
        assert!(a.exists());
        assert_eq!(
            before,
            std::fs::read_to_string(&b).unwrap(),
            "second call does not thrash the file"
        );
    }

    /// The manual `.replace('\\', "\\\\")` is gone — serde_json now does the
    /// escaping. Assert on the PARSED value (round-trip + basename), never on
    /// the raw escaped bytes, which differ per platform.
    #[test]
    fn emitted_settings_round_trip_with_platform_native_paths() {
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let settings_path = materialize_with(tmp.path(), reg).unwrap();
            let text = std::fs::read_to_string(&settings_path).unwrap();
            let v: serde_json::Value =
                serde_json::from_str(&text).expect("emitted settings is valid JSON");

            let script_path = tmp.path().join(HOOK_SCRIPT_NAME);
            let expected = script_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string();
            let cmd = v["hooks"]["SessionStart"][0]["hooks"][0]["command"]
                .as_str()
                .unwrap();
            assert!(
                cmd.contains(&expected),
                "{reg:?}: parsed command carries the script file_name"
            );
            // The PARSED value is the real path — no doubled separators left
            // over from a hand-rolled escape.
            assert!(
                cmd.contains(&script_path.display().to_string()),
                "{reg:?}: parsed command is the platform-native absolute path"
            );
        }
    }

    /// Fail-open is the invariant the whole module rests on: a malformed or
    /// unexpected-shape template returns `None`, never a panic, so delivery
    /// degrades to "no `--settings`" and a session can always still start.
    #[test]
    fn build_settings_fails_open_on_malformed_templates() {
        let p = Path::new("/tmp/x.sh");
        let bad = [
            ("invalid json", "{ not json"),
            ("empty", ""),
            ("not an object", "[]"),
            ("hooks absent", r#"{"permissions":{"allow":[]}}"#),
            ("hooks not an object", r#"{"hooks":[]}"#),
            ("SessionStart absent", r#"{"hooks":{"Stop":[]}}"#),
            (
                "SessionStart inner hooks empty",
                r#"{"hooks":{"SessionStart":[{"hooks":[]}]}}"#,
            ),
            // A `command` carrying a placeholder this module does not know
            // would otherwise be emitted VERBATIM, registering a hook that
            // fails on every session start. Fail open instead.
            (
                "unknown placeholder",
                r##"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash '@@WHO_KNOWS@@'"}]}],"PreCompact":[{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}],"PermissionRequest":[{"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}]}}"##,
            ),
            (
                "command is not a string",
                r##"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":42}]}],"PreCompact":[{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}],"PermissionRequest":[{"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}]}}"##,
            ),
            // PreCompact is load-bearing in both variants; a template missing
            // it entirely is malformed, and generic iteration cannot notice an
            // event that was never there.
            (
                "PreCompact absent",
                r##"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]}],"PermissionRequest":[{"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}]}}"##,
            ),
            // PermissionRequest is load-bearing in both variants: a carrier
            // this build writes is REPORTED as registering it
            // (`permissionRequestHook`), so one without it must not exist.
            (
                "PermissionRequest absent",
                r##"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]}],"PreCompact":[{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}]}}"##,
            ),
            (
                "PermissionRequest inner hooks empty",
                r##"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]}],"PreCompact":[{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}],"PermissionRequest":[{"matcher":"*","hooks":[]}]}}"##,
            ),
            // A SECOND matcher block in one event, malformed. The first is
            // well-formed, so this fixture fails for the reason it NAMES rather
            // than tripping an earlier check.
            (
                "SessionStart second matcher malformed",
                r##"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]},{"hooks":[]}],"PreCompact":[{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}],"PermissionRequest":[{"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}]}}"##,
            ),
        ];
        for (name, template) in bad {
            for reg in [
                StopHookRegistration::Registered,
                StopHookRegistration::Omitted,
            ] {
                assert!(
                    build_settings(template, p, p, p, p, p, reg).is_none(),
                    "{name} ({reg:?}) must fail open with None, not panic or partial output"
                );
            }
        }

        // A malformed `Stop` BLOCK is fatal only when it must be REGISTERED.
        // When dark the key is dropped unread, so the settings still build —
        // the same rule as a template with no `Stop` key at all.
        let bad_stop_only = [
            (
                "Stop an empty array",
                r##"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]}],"PreCompact":[{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}],"PermissionRequest":[{"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}],"Stop":[]}}"##,
            ),
            (
                "Stop entry has no inner hooks array",
                r##"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]}],"PreCompact":[{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}],"PermissionRequest":[{"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}],"Stop":[{}]}}"##,
            ),
        ];
        for (name, template) in bad_stop_only {
            assert!(
                build_settings(template, p, p, p, p, p, StopHookRegistration::Registered).is_none(),
                "{name} must fail open when the Stop hook is being registered"
            );
            let out = build_settings(template, p, p, p, p, p, StopHookRegistration::Omitted)
                .unwrap_or_else(|| panic!("{name}: a dropped Stop key is not a build failure"));
            let v: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert!(!v["hooks"].as_object().unwrap().contains_key("Stop"));
        }
    }

    /// FIX 2 — the dark path must not require the very key it deletes. A
    /// template with NO `Stop` key is a valid DARK template: returning `None`
    /// there would drop the whole `--settings` file, taking the SessionStart
    /// identity hook and the coord-mcp pre-approval with it, for every session
    /// in the DEFAULT posture.
    #[test]
    fn a_stop_less_template_is_a_valid_dark_template() {
        const NO_STOP: &str = r#"{
            "hooks": {
              "SessionStart": [{"hooks":[{"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]}],
              "PreCompact": [{"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}],
              "PermissionRequest": [{"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}]
            },
            "permissions": { "allow": ["mcp__coord-mcp"] }
        }"#;
        let session = Path::new("/x/claude_session_hook.sh");
        let stop = Path::new("/x/claude_stop_hook.sh");
        let precompact = Path::new("/x/claude_precompact_hook.sh");
        let policy = Path::new("/x/claude_policy_hook.sh");
        let permission_request = Path::new("/x/claude_permission_request_hook.sh");

        let out = build_settings(
            NO_STOP,
            session,
            stop,
            precompact,
            policy,
            permission_request,
            StopHookRegistration::Omitted,
        )
        .expect("a Stop-less template builds in the dark variant");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();

        assert!(
            !v["hooks"].as_object().unwrap().contains_key("Stop"),
            "no Stop key appears out of nowhere"
        );
        assert_eq!(
            v["hooks"]["SessionStart"][0]["hooks"][0]["command"].as_str(),
            Some(format!("bash '{}'", session.display()).as_str()),
            "the identity-confirmation hook survives"
        );
        assert_eq!(
            v["hooks"]["PreCompact"][0]["hooks"][0]["command"].as_str(),
            Some(format!("bash '{}'", precompact.display()).as_str()),
            "the PreCompact hook survives"
        );
        assert_eq!(
            v["hooks"]["PermissionRequest"][0]["hooks"][0]["command"].as_str(),
            Some(format!("bash '{}'", permission_request.display()).as_str()),
            "the PermissionRequest hook survives"
        );
        assert!(
            v["permissions"]["allow"]
                .as_array()
                .expect("permissions.allow survives")
                .iter()
                .any(|a| a.as_str() == Some("mcp__coord-mcp")),
            "the coord-mcp pre-approval survives"
        );

        // The ARMED variant still fails open on it — there is nothing to
        // register, and delivering a settings file that claims to arm the hook
        // while not arming it would be worse than no `--settings`.
        assert!(
            build_settings(
                NO_STOP,
                session,
                stop,
                precompact,
                policy,
                permission_request,
                StopHookRegistration::Registered
            )
            .is_none(),
            "no Stop key to register ⇒ the armed build fails open"
        );
    }

    /// FIX 5(c) — the substitution→parse/serialize rewrite is exactly the change
    /// a snapshot guards. Assert on PARSED values (key order and whitespace are
    /// irrelevant): the armed output registers EXACTLY the four events, each
    /// pointing at its own script, with `permissions.allow` intact.
    #[test]
    fn armed_settings_registers_exactly_the_four_events_with_the_expected_commands() {
        let session = Path::new("/x/claude_session_hook.sh");
        let stop = Path::new("/x/claude_stop_hook.sh");
        let precompact = Path::new("/x/claude_precompact_hook.sh");
        let policy = Path::new("/x/claude_policy_hook.sh");
        let permission_request = Path::new("/x/claude_permission_request_hook.sh");
        let out = build_settings(
            HOOK_SETTINGS,
            session,
            stop,
            precompact,
            policy,
            permission_request,
            StopHookRegistration::Registered,
        )
        .expect("the bundled template builds when armed");
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();

        let hooks = v["hooks"].as_object().expect("hooks object");
        let mut events: Vec<&str> = hooks.keys().map(String::as_str).collect();
        events.sort_unstable();
        assert_eq!(
            events,
            ["PermissionRequest", "PreCompact", "SessionStart", "Stop"],
            "exactly the four events, no more and no fewer"
        );

        // Command COUNT per event, stated explicitly. `SessionStart` carries
        // TWO — the silent confirmation hook and the policy-injection hook that
        // rides beside it — while `Stop` and `PreCompact` carry one each. A
        // blanket "one command per event" would have been true before
        // `2026-08-08-runner-enforced-policy-pull` Phase 1 and is now exactly
        // the assumption this module must not make.
        for (event, commands) in [
            ("SessionStart", 2),
            ("Stop", 1),
            ("PreCompact", 1),
            ("PermissionRequest", 1),
        ] {
            let blocks = hooks[event].as_array().unwrap();
            assert_eq!(blocks.len(), 1, "{event}: one matcher block");
            let inner = blocks[0]["hooks"].as_array().unwrap();
            assert_eq!(inner.len(), commands, "{event}: command count");
            for entry in inner {
                assert_eq!(entry["type"].as_str(), Some("command"), "{event}: type");
            }
        }

        // ...and each command points at its OWN script — addressed by position,
        // because the two `SessionStart` siblings are the pair a per-event
        // substitution would silently collapse onto one path.
        for (event, index, script) in [
            ("SessionStart", 0, session),
            ("SessionStart", 1, policy),
            ("Stop", 0, stop),
            ("PreCompact", 0, precompact),
            ("PermissionRequest", 0, permission_request),
        ] {
            assert_eq!(
                hooks[event][0]["hooks"][index]["command"].as_str(),
                Some(format!("bash '{}'", script.display()).as_str()),
                "{event}[{index}]: command points at its OWN script"
            );
        }

        // The DARK variant drops `Stop` and nothing else — in particular it
        // keeps `PermissionRequest` (D6: not a variant dimension).
        let dark = build_settings(
            HOOK_SETTINGS,
            session,
            stop,
            precompact,
            policy,
            permission_request,
            StopHookRegistration::Omitted,
        )
        .expect("the bundled template builds when dark");
        let dark: serde_json::Value = serde_json::from_str(&dark).unwrap();
        let mut dark_events: Vec<&str> = dark["hooks"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        dark_events.sort_unstable();
        assert_eq!(
            dark_events,
            ["PermissionRequest", "PreCompact", "SessionStart"],
            "the dark variant registers PermissionRequest too"
        );

        assert_eq!(
            v["permissions"]["allow"].as_array(),
            Some(&vec![serde_json::Value::String("mcp__coord-mcp".into())]),
            "permissions.allow intact"
        );
    }

    /// FIX 3 — the old `String::replace` substituted EVERY occurrence. The
    /// parse-and-set rewrite must too: a second matcher block or a second inner
    /// hook would otherwise ship with its placeholder `command` intact, i.e. a
    /// registered hook that runs `bash '@@HOOK_SCRIPT@@'` and fails at runtime
    /// on every session start — the opposite of this module's fail-open design.
    #[test]
    fn every_matcher_and_every_inner_hook_gets_its_command_set() {
        const MULTI: &str = r#"{
            "hooks": {
              "SessionStart": [
                {"matcher":"startup","hooks":[
                   {"type":"command","command":"bash '@@HOOK_SCRIPT@@'"},
                   {"type":"command","command":"bash '@@POLICY_HOOK_SCRIPT@@'"}]},
                {"matcher":"resume","hooks":[
                   {"type":"command","command":"bash '@@HOOK_SCRIPT@@'"}]}
              ],
              "PreCompact": [
                {"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]},
                {"hooks":[{"type":"command","command":"bash '@@PRECOMPACT_HOOK_SCRIPT@@'"}]}
              ],
              "Stop": [
                {"hooks":[{"type":"command","command":"bash '@@STOP_HOOK_SCRIPT@@'"}]},
                {"hooks":[{"type":"command","command":"bash '@@STOP_HOOK_SCRIPT@@'"}]}
              ],
              "PermissionRequest": [
                {"matcher":"*","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]},
                {"matcher":"Bash","hooks":[{"type":"command","command":"bash '@@PERMISSION_REQUEST_HOOK_SCRIPT@@'"}]}
              ]
            }
        }"#;
        let session = Path::new("/x/claude_session_hook.sh");
        let stop = Path::new("/x/claude_stop_hook.sh");
        let precompact = Path::new("/x/claude_precompact_hook.sh");
        let policy = Path::new("/x/claude_policy_hook.sh");
        let permission_request = Path::new("/x/claude_permission_request_hook.sh");
        let out = build_settings(
            MULTI,
            session,
            stop,
            precompact,
            policy,
            permission_request,
            StopHookRegistration::Registered,
        )
        .expect("a multi-block template builds");
        assert!(
            !out.contains("@@"),
            "no placeholder survives into the delivered settings"
        );

        let v: serde_json::Value = serde_json::from_str(&out).unwrap();

        // Block COUNTS first, so a template that lost a matcher cannot pass the
        // per-entry checks below by simply not having the entry.
        for (event, blocks) in [
            ("SessionStart", 2),
            ("PreCompact", 2),
            ("Stop", 2),
            ("PermissionRequest", 2),
        ] {
            assert_eq!(
                v["hooks"][event].as_array().unwrap().len(),
                blocks,
                "{event}: every matcher block survives"
            );
        }

        // EVERY entry, addressed individually — including the two SIBLINGS in
        // one block that carry DIFFERENT placeholders. A loop that asserted one
        // script per EVENT would pass while those two were collapsed onto the
        // same path, which is precisely the bug this module has to not have.
        let want = |script: &Path| format!("bash '{}'", script.display());
        for (event, block, entry, script) in [
            ("SessionStart", 0, 0, session),
            ("SessionStart", 0, 1, policy),
            ("SessionStart", 1, 0, session),
            ("PreCompact", 0, 0, precompact),
            ("PreCompact", 1, 0, precompact),
            ("Stop", 0, 0, stop),
            ("Stop", 1, 0, stop),
            ("PermissionRequest", 0, 0, permission_request),
            ("PermissionRequest", 1, 0, permission_request),
        ] {
            assert_eq!(
                v["hooks"][event][block]["hooks"][entry]["command"].as_str(),
                Some(want(script).as_str()),
                "{event} block {block} entry {entry} resolves to its OWN script"
            );
        }
    }

    /// FIX 5(a) — the commit's HEADLINE behaviour is "default posture ⇒
    /// omitted", and `from_env` is the exact entry point production calls
    /// ([`materialize`]). Without this, a mutant `from_env() { Registered }`
    /// passes every other test in this module.
    #[test]
    fn stop_hook_registration_from_env_is_dark_by_default() {
        use crate::mcp::continuation_verdict::FLAG_ENV;
        let _lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[FLAG_ENV]);

        // UNSET — the shipped default posture.
        std::env::remove_var(FLAG_ENV);
        assert_eq!(
            StopHookRegistration::from_env(),
            StopHookRegistration::Omitted,
            "unset ⇒ dark"
        );

        // Empty, explicitly off, and garbage all fail SAFE to dark.
        for raw in ["", "   ", "off", "OFF", "banana", "1", "true"] {
            std::env::set_var(FLAG_ENV, raw);
            assert_eq!(
                StopHookRegistration::from_env(),
                StopHookRegistration::Omitted,
                "{raw:?} ⇒ dark"
            );
        }

        // ...and only the two armed values register the hook.
        for raw in ["observe", " ON ", "on", "OBSERVE"] {
            std::env::set_var(FLAG_ENV, raw);
            assert_eq!(
                StopHookRegistration::from_env(),
                StopHookRegistration::Registered,
                "{raw:?} ⇒ armed"
            );
        }
    }

    #[test]
    fn session_restore_dir_is_under_qontinui_runner_not_dot_claude() {
        let _amb = crate::test_env::isolated_ambient();
        let dir = session_restore_dir();
        let s = dir.to_string_lossy();
        assert!(s.contains("runner"), "lives under ~/.qontinui/runner");
        assert!(s.ends_with("session-restore"));
        // A path COMPONENT, not a substring: the isolated home lives under
        // the box's temp dir, and a `.claude-<account>` segment there (the
        // multi-account config-dir convention) is not the user's ~/.claude.
        assert!(
            !dir.components().any(|c| c.as_os_str() == ".claude"),
            "NEVER under the user's ~/.claude: {s}"
        );
    }

    /// Only [`STOP_HOOK_SCRIPT`] may name a carrier FILE in its own header.
    ///
    /// Splitting the carrier into two variant-named files made "the settings
    /// file" a posture-dependent fact, and **exactly one of the two names
    /// exists on a given box**: in the DEFAULT (dark) posture the file called
    /// `claude_hook_settings.json` is precisely the one that is never written.
    /// So a script header naming it is not merely imprecise — it sends an
    /// operator debugging "why did my SessionStart hook not run?" to `stat` a
    /// path that is absent by design, which reads as "the delivery never
    /// happened". That is the same question
    /// `config_report_cmd::claude_settings_carrier_reading` exists to answer,
    /// and it must not get two different answers.
    ///
    /// The `Stop` hook is the ONE exception, and for a structural reason rather
    /// than a stylistic one: its REGISTRATION is gated on the Stop flag, so it is
    /// only ever registered in the armed carrier. (The `Bash` guard is gated too,
    /// on a dial that is independent of the two names below.) Its carrier is
    /// fixed, so it is the only one that can name it and still be true — and the
    /// assertion below pins that it DOES, because that fact is what makes its
    /// own dark-mode short-circuit vestigial for runner-spawned sessions.
    ///
    /// Pure over `include_str!` constants, so it costs no IO and cannot go
    /// stale against the shipped resources the way a doc comment can.
    #[test]
    fn only_the_stop_script_may_name_a_carrier_file() {
        // Registered unconditionally ⇒ each of these rides WHICHEVER carrier
        // the flag selects, so neither name can be true for it.
        for (script_name, text) in [
            (HOOK_SCRIPT_NAME, HOOK_SCRIPT),
            (PRECOMPACT_HOOK_SCRIPT_NAME, PRECOMPACT_HOOK_SCRIPT),
            (POLICY_HOOK_SCRIPT_NAME, POLICY_HOOK_SCRIPT),
            (
                PERMISSION_REQUEST_HOOK_SCRIPT_NAME,
                PERMISSION_REQUEST_HOOK_SCRIPT,
            ),
            (BASH_GUARD_HOOK_SCRIPT_NAME, BASH_GUARD_HOOK_SCRIPT),
        ] {
            // Checked separately, NOT by a single `contains` on the shorter
            // name: `claude_hook_settings-nostop.json` does not contain
            // `claude_hook_settings.json` (the `-nostop` breaks the `.json`),
            // so one check would miss the other name entirely.
            for carrier in [HOOK_SETTINGS_NAME, HOOK_SETTINGS_NAME_NOSTOP] {
                assert!(
                    !text.contains(carrier),
                    "{script_name} rides EITHER carrier, so its header must not name `{carrier}`"
                );
            }
        }

        // The gated one: its carrier IS fixed, so naming it is the accurate
        // thing to do, and the header must keep saying so.
        assert!(
            STOP_HOOK_SCRIPT.contains(HOOK_SETTINGS_NAME),
            "{STOP_HOOK_SCRIPT_NAME} is armed-only, so its header must name `{HOOK_SETTINGS_NAME}`"
        );

        // ...and no script may name a RETIRED roster's carrier as its own: this
        // build never writes those names, so a header naming one sends an
        // operator to `stat` a file only an OLDER runner writes. Matched with
        // a closing backtick so the current names (which share the prefix) do
        // not satisfy it.
        for (script_name, text) in [
            (HOOK_SCRIPT_NAME, HOOK_SCRIPT),
            (STOP_HOOK_SCRIPT_NAME, STOP_HOOK_SCRIPT),
            (PRECOMPACT_HOOK_SCRIPT_NAME, PRECOMPACT_HOOK_SCRIPT),
            (POLICY_HOOK_SCRIPT_NAME, POLICY_HOOK_SCRIPT),
            (
                PERMISSION_REQUEST_HOOK_SCRIPT_NAME,
                PERMISSION_REQUEST_HOOK_SCRIPT,
            ),
            (BASH_GUARD_HOOK_SCRIPT_NAME, BASH_GUARD_HOOK_SCRIPT),
        ] {
            for retired in RETIRED_SETTINGS_NAMES {
                assert!(
                    !text.contains(&format!("`{retired}`")),
                    "{script_name} names the retired carrier `{retired}`"
                );
            }
        }
    }
}
