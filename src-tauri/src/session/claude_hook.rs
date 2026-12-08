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
//! to it. So the entire delivery is SIX runner-owned files in the runner's OWN
//! app-data dir (`~/.qontinui/runner/session-restore/`) — five bundled scripts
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
//!   * `claude_hook_settings-lc.json` / `claude_hook_settings-lc-nostop.json`
//!     ([`HOOK_SETTINGS_NAME`] / [`HOOK_SETTINGS_NAME_NOSTOP`]; a `-p<port>`
//!     suffix before `.json` when the lifecycle hooks below are written) —
//!     `{ "hooks": { "SessionStart": [...], "PreCompact": [...],
//!     "PermissionRequest": [...], "Stop": [...] },
//!     "permissions": { "allow": [...] },
//!     "env": { "DISABLE_AUTOUPDATER": "1" } }`, each `command` pointing at the
//!     corresponding materialized script. **`permissions.allow` rides this same
//!     carrier** (it pre-approves `mcp__coord-mcp`), which is why the file is
//!     built structurally rather than by text surgery — see [`build_settings`].
//!     The `Stop` key is registered ONLY when the continuation flag is armed
//!     (see [`StopHookRegistration`]); a dark session gets the `-nostop` file,
//!     which has no `Stop` key at all, so Claude never spawns `bash` for it once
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
//!     that route** ([`LIFECYCLE_HOOK_ROUTE_SERVED`], turned on by Phase 83):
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
//! writes all six files (cheap, a few hundred bytes each) and every later call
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
        );
        let dark = settings_path(dir, StopHookRegistration::Omitted, LifecycleHooks::Omitted);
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
                assert!(
                    is_current_carrier(&settings_path(dir, reg, lifecycle)),
                    "{reg:?} {lifecycle:?}"
                );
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
                    None,
                    "{ not json",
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

    /// The roster [`hook_files`] stats: six entries — five scripts plus the
    /// variant's carrier — every one of which [`materialize_with`] writes.
    #[test]
    fn hook_files_is_the_six_entry_roster_materialize_writes() {
        let tmp = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let files = hook_files(
                tmp.path(),
                reg,
                LifecycleHooks::Omitted,
                &WorkspaceSettings::Unknown("workspace_root_unresolved".to_string()),
            );
            assert_eq!(files.len(), 6);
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

    /// A build that serves no `/lifecycle/hook` route writes NO lifecycle http
    /// hook, whatever port it bound — the carrier every spawn of THIS build
    /// hands over registers command hooks only.
    #[test]
    fn this_build_writes_no_lifecycle_hooks_until_the_route_serves() {
        assert_eq!(
            LifecycleHooks::resolve(LIFECYCLE_HOOK_ROUTE_SERVED, 9876),
            LifecycleHooks::Omitted,
            "LIFECYCLE_HOOK_ROUTE_SERVED is on: Phase 83 turns it on together with \
             /lifecycle/hook; Phase 82 alone must not"
        );
        let tmp = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let path = materialize_variant(
                tmp.path(),
                reg,
                LifecycleHooks::resolve(LIFECYCLE_HOOK_ROUTE_SERVED, 9876),
            )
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
                let v = read_json(&materialize_variant(tmp.path(), reg, lifecycle).unwrap());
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
            let path = materialize_variant(tmp.path(), reg, LC).unwrap();
            assert_eq!(
                path.file_name().unwrap().to_string_lossy(),
                settings_file_name(reg, LC)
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
        )
        .unwrap();
        let b = materialize_variant(
            tmp.path(),
            StopHookRegistration::Omitted,
            LifecycleHooks::Registered { port: 40_002 },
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
/// gets no `Stop` key at all rather than a registered hook whose script exits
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
///   these hooks. The cost, recorded for Phase 83 which writes them: where no
///   other source sets it, this pattern makes the allowlist DEFINED, and a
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

/// Whether THIS build serves `/lifecycle/hook/<event>`, the route the
/// [`LIFECYCLE_HOOKS`] entries POST to. `false` until Phase 83 lands that
/// route; Phase 83 turns this on in the same change.
///
/// It is a build constant, not an env flag, because the question is a fact
/// about the binary: a carrier naming a route this build does not serve turns
/// every Stop, PreToolUse and PostToolUse into a 404, a non-blocking error per
/// tool call, and no runtime setting makes the route exist.
pub const LIFECYCLE_HOOK_ROUTE_SERVED: bool = false;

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
/// settings file carries a `hooks.Stop` key. Claude Code spawns `bash` once per
/// assistant turn for every registered `Stop` hook — even one that exits
/// immediately — so a dark session must not register it at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopHookRegistration {
    /// The flag is armed (`observe`/`on`) — register `hooks.Stop`.
    Registered,
    /// The flag is dark (`off`, unset, empty or unknown) — omit `hooks.Stop`.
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
/// (`reg`, `lifecycle`) pair.
///
/// THE one definition of that path. [`materialize_from_template`] writes it,
/// [`hook_files`] stats it and `config_report_cmd::claude_settings_carrier_reading`
/// REPORTS it, all through here — so a diagnostic that names the carrier cannot
/// name a different file than the spawn seam writes. A second copy of
/// `base_dir.join(settings_file_name(reg, lifecycle))` would compile, agree on the day it was
/// written, and start lying the first time either half moved, which is exactly
/// the defect class the config report exists to expose.
pub fn settings_path(
    base_dir: &Path,
    reg: StopHookRegistration,
    lifecycle: LifecycleHooks,
) -> PathBuf {
    base_dir.join(settings_file_name(reg, lifecycle))
}

/// The carrier's file name for a (Stop variant, lifecycle variant) pair:
/// `claude_hook_settings-lc[-nostop][-p<port>].json`. Every per-process
/// difference in the carrier's CONTENT is a component of this name.
fn settings_file_name(reg: StopHookRegistration, lifecycle: LifecycleHooks) -> String {
    settings_file_name_for(reg, lifecycle, None)
}

/// [`settings_file_name`] plus the workspace-settings component: a carrier
/// that MERGED the workspace root's project settings ([`WorkspaceSettings::Merged`])
/// is named `…-ws<digest12>.json`, the first 12 hex digits of the digest of the
/// two source files; a `none-present` one `…-wsnone.json`. An UNKNOWN carrier
/// keeps the plain name: its bytes are exactly the carrier without any merge.
///
/// The digest is in the NAME for the same reason the port and the Stop variant
/// are ([`HOOK_SETTINGS_NAME_NOSTOP`]): the dir is machine-global, and a
/// content difference that is not a name difference lets one writer overwrite
/// another's delivery. It is also what lets an edited workspace settings file
/// reach the next spawn without a runner restart — the cache
/// ([`cached_materialization`]) keys on the digest too.
fn settings_file_name_for(
    reg: StopHookRegistration,
    lifecycle: LifecycleHooks,
    ws: Option<&WorkspaceSettings>,
) -> String {
    let base = reg.settings_name();
    let stem = base.strip_suffix(".json").unwrap_or(base);
    let ws_suffix = ws
        .and_then(WorkspaceSettings::name_token)
        .map(|t| format!("-ws{t}"))
        .unwrap_or_default();
    format!("{stem}{}{ws_suffix}.json", lifecycle.file_suffix())
}

/// [`settings_path`] for a carrier built under `ws` — the path
/// [`materialize_for`] writes and returns. THE one definition of the merged
/// carrier's path; [`settings_path`] is its unmerged case.
pub fn settings_path_for(
    base_dir: &Path,
    reg: StopHookRegistration,
    lifecycle: LifecycleHooks,
    ws: &WorkspaceSettings,
) -> PathBuf {
    base_dir.join(settings_file_name_for(reg, lifecycle, Some(ws)))
}

/// The path a spawn under (`reg`, `lifecycle`) and `workspace_root` WOULD be
/// handed, computed by READING the workspace settings sources and writing
/// nothing — for a diagnostic that must not materialize what it describes
/// (`config_report_cmd`'s carrier layer). Named from the SAME status the
/// spawn's merge produces ([`build_carrier`]), so a `merge_failed` reports the
/// plain name the spawn would write; a template that does not build reports
/// the plain name too (the spawn would write no carrier at all).
pub fn spawn_settings_path(
    base_dir: &Path,
    reg: StopHookRegistration,
    lifecycle: LifecycleHooks,
    workspace_root: Option<&Path>,
) -> PathBuf {
    spawn_settings_path_from_template(base_dir, reg, lifecycle, workspace_root, HOOK_SETTINGS)
}

/// [`spawn_settings_path`] against an explicit template (the test seam).
fn spawn_settings_path_from_template(
    base_dir: &Path,
    reg: StopHookRegistration,
    lifecycle: LifecycleHooks,
    workspace_root: Option<&Path>,
    template: &str,
) -> PathBuf {
    match build_carrier(base_dir, reg, lifecycle, workspace_root, template) {
        Some(merge) => settings_path_for(base_dir, reg, lifecycle, &merge.status),
        None => settings_path(base_dir, reg, lifecycle),
    }
}

/// Whether `path` names a carrier THIS build writes — either Stop variant, plain
/// or port-suffixed ([`settings_file_name`]). Every such file registers the
/// `PermissionRequest` hook ([`build_settings`] refuses a template without
/// it), so this is what `GET /terminals` `permissionRequestHook` keys on for a
/// `--settings` carried in a spawn's argv.
pub fn is_current_carrier(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_current_carrier_name)
}

/// PURE: whether `name` is one of the names [`settings_file_name_for`] can
/// produce — either Stop variant, plain or with a `-p<port>` lifecycle suffix
/// naming a non-zero port, each optionally followed by a `-ws<digest12>`
/// (12 lowercase hex digits), `-wsp<digest12>` or `-wsnone`
/// workspace-settings suffix.
fn is_current_carrier_name(name: &str) -> bool {
    [HOOK_SETTINGS_NAME, HOOK_SETTINGS_NAME_NOSTOP]
        .iter()
        .any(|base| {
            let stem = base.strip_suffix(".json").unwrap_or(base);
            let Some(rest) = name.strip_prefix(stem) else {
                return false;
            };
            let Some(middle) = rest.strip_suffix(".json") else {
                return false;
            };
            let middle = match middle.rsplit_once("-ws") {
                Some((head, NONE_PRESENT_NAME_TOKEN)) => head,
                Some((head, token))
                    if is_name_digest(token)
                        || token
                            .strip_prefix(PARTIAL_NAME_PREFIX)
                            .is_some_and(is_name_digest) =>
                {
                    head
                }
                _ => middle,
            };
            if middle.is_empty() {
                return true;
            }
            middle.strip_prefix("-p").is_some_and(|port| {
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

/// Env var every runner-spawned session's PTY carries naming the session
/// workspace root ([`spawn_workspace_root`]) — the root whose project settings
/// its carrier merged. The fleet dispatcher falls back to it when
/// `$CLAUDE_PROJECT_DIR` (the session's cwd, possibly a worktree outside the
/// root) holds no `.claude/hooks`.
pub const QONTINUI_ROOT_ENV: &str = "QONTINUI_ROOT";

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
/// of the settings file (for `claude --settings <path>` / [`DeliverySpec`]).
///
/// Idempotent + fail-open: any IO failure logs at warn and returns `None`, so a
/// launch that can't write the hook simply omits `--settings` (identity still
/// pinned via `--session-id`; only the confirmation hook is absent). The hook
/// script is marked executable on Unix.
///
/// CACHED PER (`base_dir`, [`StopHookRegistration`], [`LifecycleHooks`])
/// (Phase 6, B2). The five SCRIPTS are byte-identical for a given `base_dir`
/// (they are `include_str!`'d constants), and the settings file is a function
/// of `base_dir` AND both variants — each pair writes a DIFFERENT filename with
/// different content, so the cache carries the variants both to key the right
/// file names and to rewrite rather than serve a path built under another
/// flag state or port. Every terminal spawn used to rewrite all of them plus a `chmod`
/// each; after the first materialize in this process a spawn with the SAME
/// variant costs one `stat` per file (proving they are still there) and nothing
/// else. An externally deleted or modified file — or a variant mismatch — falls
/// straight through to a full rewrite, so the cache can never serve a path that
/// is not on disk or whose content disagrees with the wanted variant.
///
/// Reads the live flag and [`LifecycleHooks::from_env`]; see
/// [`materialize_for`] for the explicit-variant form.
///
/// `workspace_root` is the SESSION's workspace root ([`spawn_workspace_root`]
/// in production): its `.claude/settings.json` + `.claude/settings.local.json`
/// are merged into the carrier ([`merge_workspace_project_settings`]), so a
/// session rooted in a worktree outside that root still gets the fleet's
/// project hooks and permission rules. `None` (unresolved) writes the unmerged
/// carrier and records `UNKNOWN(workspace_root_unresolved)`.
pub fn materialize(base_dir: &Path, workspace_root: Option<&Path>) -> Option<PathBuf> {
    materialize_for(
        base_dir,
        StopHookRegistration::from_env(),
        LifecycleHooks::from_env(),
        workspace_root,
    )
}

/// The workspace root whose project settings a runner-spawned session's
/// carrier merges, and which the session's PTY env exports as `QONTINUI_ROOT`.
///
/// The PROCESS-wide resolution ([`crate::workspace_paths::workspace_root`]),
/// deliberately not `workspace_paths::session_workspace_root(<cwd>)`: that one
/// adds a `SessionRepoParent` rung which, for a session rooted in
/// `qontinui-worktrees/<id>/<repo>`, would answer `qontinui-worktrees/<id>` —
/// exactly the directory that holds no `.claude/settings.json`, and the gap
/// this merge exists to close. `None` when no rung resolves.
pub fn spawn_workspace_root() -> Option<PathBuf> {
    crate::workspace_paths::workspace_root()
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
pub fn direct_spawn_settings_args(workspace_root: Option<&Path>) -> Vec<String> {
    settings_args_from(materialize(&session_restore_dir(), workspace_root))
}

/// [`direct_spawn_settings_args`] for a spawn that knows whether it is a GATE
/// continuation: the variant comes from [`StopHookRegistration::for_spawn`]
/// over the runner's live flag, so a gate continuation is Stop-armed unless the
/// flag is explicitly `off`. `false` is exactly [`direct_spawn_settings_args`].
///
/// The PTY env half — the parsed mode the Stop script's own short-circuit
/// reads — is forwarded for the same spawns by
/// `commands::terminal::gate_identity_env`, so the carrier and the script agree.
pub fn spawn_settings_args(gate_continuation: bool, workspace_root: Option<&Path>) -> Vec<String> {
    let reg = StopHookRegistration::for_spawn(
        crate::mcp::continuation_verdict::FlagReading::from_env(),
        gate_continuation,
    );
    settings_args_from(materialize_for(
        &session_restore_dir(),
        reg,
        LifecycleHooks::from_env(),
        workspace_root,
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
/// explicitly, NO lifecycle hooks and NO workspace root (the unit-test
/// surface; production reads the env and passes a root).
pub fn materialize_with(base_dir: &Path, stop: StopHookRegistration) -> Option<PathBuf> {
    materialize_variant(base_dir, stop, LifecycleHooks::Omitted)
}

/// [`materialize`] with both variants supplied explicitly and no workspace
/// root (so the unmerged carrier, recorded `UNKNOWN(workspace_root_unresolved)`).
pub fn materialize_variant(
    base_dir: &Path,
    stop: StopHookRegistration,
    lifecycle: LifecycleHooks,
) -> Option<PathBuf> {
    materialize_for(base_dir, stop, lifecycle, None)
}

/// [`materialize`] with both variants AND the session workspace root supplied
/// explicitly — the form every production spawn path reaches.
pub fn materialize_for(
    base_dir: &Path,
    stop: StopHookRegistration,
    lifecycle: LifecycleHooks,
    workspace_root: Option<&Path>,
) -> Option<PathBuf> {
    materialize_from_template(base_dir, stop, lifecycle, workspace_root, HOOK_SETTINGS)
}

/// [`materialize_with`] against an explicit settings template. Private seam:
/// `HOOK_SETTINGS` is an `include_str!` const, so this is the only way to
/// exercise the caller's half of the fail-open contract — a `None` build must
/// return `None` WITHOUT leaving a partial settings file behind.
fn materialize_from_template(
    base_dir: &Path,
    stop: StopHookRegistration,
    lifecycle: LifecycleHooks,
    workspace_root: Option<&Path>,
    template: &str,
) -> Option<PathBuf> {
    materialize_carrier_from_template(base_dir, stop, lifecycle, workspace_root, template)
        .map(|c| c.path)
}

/// [`materialize_from_template`] returning the carrier path WITH the
/// [`WorkspaceSettings`] status it was built under — the status a spawn
/// records, straight from the build rather than looked up by path afterwards.
/// PURE apart from READING the workspace settings sources: the carrier a
/// spawn under (`stop`, `lifecycle`, `workspace_root`) gets — the template
/// built ([`build_settings`]), the lifecycle hooks merged, and the workspace
/// root's project settings merged LAST through THE one function that reads and
/// merges them ([`merge_workspace_project_settings`]). `None` when the template
/// does not build. Shared by the writer ([`materialize_carrier_from_template`])
/// and the diagnostic ([`spawn_settings_path`]), so both name the carrier from
/// one status.
fn build_carrier(
    base_dir: &Path,
    stop: StopHookRegistration,
    lifecycle: LifecycleHooks,
    workspace_root: Option<&Path>,
    template: &str,
) -> Option<WorkspaceMerge> {
    build_settings(
        template,
        &base_dir.join(HOOK_SCRIPT_NAME),
        &base_dir.join(STOP_HOOK_SCRIPT_NAME),
        &base_dir.join(PRECOMPACT_HOOK_SCRIPT_NAME),
        &base_dir.join(POLICY_HOOK_SCRIPT_NAME),
        &base_dir.join(PERMISSION_REQUEST_HOOK_SCRIPT_NAME),
        stop,
    )
    .and_then(|built| merge_lifecycle_hooks(&built, LIFECYCLE_HOOKS, lifecycle))
    .map(|built| merge_workspace_project_settings(workspace_root, &built))
}

fn materialize_carrier_from_template(
    base_dir: &Path,
    stop: StopHookRegistration,
    lifecycle: LifecycleHooks,
    workspace_root: Option<&Path>,
    template: &str,
) -> Option<MaterializedCarrier> {
    let script_path = base_dir.join(HOOK_SCRIPT_NAME);
    // Stop hook (continuation verdict, session-autonomy-fabric Phase 1) —
    // rides the SAME settings file, so it inherits the identical delivery +
    // fail-open posture as the SessionStart hook.
    let stop_script_path = base_dir.join(STOP_HOOK_SCRIPT_NAME);
    // PreCompact hook (context-exhaustion handoff, session-autonomy-fabric
    // Phase 7) — same carrier, same fail-open posture.
    let precompact_script_path = base_dir.join(PRECOMPACT_HOOK_SCRIPT_NAME);
    // SessionStart policy injection (runner-enforced-policy-pull Phase 1) —
    // same carrier, same fail-open posture. Registered as a SECOND command in
    // the EXISTING `SessionStart` block, so the confirmation hook above keeps
    // its silent-stdout contract while this one carries the injected text.
    let policy_script_path = base_dir.join(POLICY_HOOK_SCRIPT_NAME);
    // PermissionRequest hook (permission auto-accept, plan 2026-10-23 Phase 2)
    // — same carrier, same fail-open posture; registered in BOTH variants.
    let permission_request_script_path = base_dir.join(PERMISSION_REQUEST_HOOK_SCRIPT_NAME);

    // Build the settings by parsing the template, resolving each `command`'s
    // OWN `@@…@@` placeholder to that script's absolute path, and (when dark)
    // dropping the `Stop` key entirely. serde_json does the JSON escaping, so a
    // Windows path needs no hand-rolled backslash doubling. Pure: nothing is
    // written until the cache has been consulted.
    //
    // Then merge the workspace root's project settings LAST, over the finished
    // carrier, through THE one function that reads and merges them
    // ([`merge_workspace_project_settings`]). Its status (and so the source
    // digest) is part of the carrier's name and of the cache key, so an edited
    // workspace settings file misses the cache and reaches this spawn without a
    // runner restart. Fail-OPEN for the session: a source that cannot be merged
    // leaves the carrier unmerged — the pre-change behaviour — with an
    // UNKNOWN status.
    let built = build_carrier(base_dir, stop, lifecycle, workspace_root, template);

    if let Some(merge) = &built {
        if let Some(path) = cached_materialization(base_dir, stop, lifecycle, &merge.status) {
            record_carrier_workspace_settings(&path, &merge.status);
            return Some(MaterializedCarrier {
                path,
                workspace: merge.status.clone(),
            });
        }
    }

    if let Err(e) = std::fs::create_dir_all(base_dir) {
        tracing::warn!(
            error = %e,
            dir = %base_dir.display(),
            "session-restore: claude hook dir create failed — --settings hook delivery off (identity still pinned)"
        );
        return None;
    }

    // Materialization is NOT gated on the build succeeding: the scripts are
    // written even when the template is malformed.
    for (path, body, what) in [
        (&script_path, HOOK_SCRIPT, "hook"),
        (&stop_script_path, STOP_HOOK_SCRIPT, "stop-hook"),
        (
            &precompact_script_path,
            PRECOMPACT_HOOK_SCRIPT,
            "precompact-hook",
        ),
        (&policy_script_path, POLICY_HOOK_SCRIPT, "policy-hook"),
        (
            &permission_request_script_path,
            PERMISSION_REQUEST_HOOK_SCRIPT,
            "permission-request-hook",
        ),
    ] {
        if let Err(e) = write_atomic(path, body.as_bytes(), true) {
            tracing::warn!(error = %e, path = %path.display(), script = what, "session-restore: claude hook script write failed");
            return None;
        }
    }

    let Some(merge) = built else {
        tracing::warn!(
            path = %settings_path(base_dir, stop, lifecycle).display(),
            "session-restore: claude hook settings template malformed — --settings hook delivery off (identity still pinned)"
        );
        return None;
    };
    log_workspace_merge(&merge, workspace_root);
    let settings_path = settings_path_for(base_dir, stop, lifecycle, &merge.status);
    if let Err(e) = write_atomic(&settings_path, merge.carrier.as_bytes(), false) {
        tracing::warn!(error = %e, path = %settings_path.display(), "session-restore: claude hook settings write failed");
        return None;
    }

    record_carrier_workspace_settings(&settings_path, &merge.status);
    if let Ok(mut done) = MATERIALIZED.lock() {
        done.insert(
            base_dir.to_path_buf(),
            (stop, lifecycle, merge.status.clone(), settings_path.clone()),
        );
    }
    Some(MaterializedCarrier {
        path: settings_path,
        workspace: merge.status,
    })
}

/// Log what a carrier write did with the workspace settings: every widening
/// the merge grants is NAMED (env key names, deny/ask counts, each hook
/// command added), so a key that rides the carrier is visible in the log
/// rather than only in the file; refused env keys and an unmerged or partial
/// status are warnings.
fn log_workspace_merge(merge: &WorkspaceMerge, workspace_root: Option<&Path>) {
    if !merge.refused_env_keys.is_empty() {
        tracing::warn!(
            refused_env_keys = ?merge.refused_env_keys,
            root = ?workspace_root,
            "session-restore: workspace-root env keys REFUSED for the claude hook carrier — they could reach the runner's own hooks or the process loader"
        );
    }
    match &merge.status {
        WorkspaceSettings::Unknown(reason) => tracing::warn!(
            reason = %reason,
            root = ?workspace_root,
            "session-restore: workspace-root project settings NOT merged into the claude hook carrier — this session gets no workspace hooks or permission rules"
        ),
        WorkspaceSettings::Partial { digest, reason } => tracing::warn!(
            digest = %digest,
            reason = %reason,
            root = ?workspace_root,
            env_keys = ?merge.env_keys,
            deny_rules = merge.deny_rules,
            ask_rules = merge.ask_rules,
            hook_entries = ?merge.hook_entries,
            "session-restore: workspace-root project settings PARTIALLY merged into the claude hook carrier — one source was skipped"
        ),
        WorkspaceSettings::Merged { digest } => tracing::info!(
            digest = %digest,
            root = ?workspace_root,
            env_keys = ?merge.env_keys,
            deny_rules = merge.deny_rules,
            ask_rules = merge.ask_rules,
            hook_entries = ?merge.hook_entries,
            "session-restore: workspace-root project settings merged into the claude hook carrier"
        ),
        WorkspaceSettings::NonePresent => {}
    }
}

/// Write `bytes` to `path` ATOMICALLY: a temp file in the same dir, then a
/// rename over `path`. The dir is machine-global ([`session_restore_dir`]) and
/// shared by every runner instance on the box, so a peer — or a `claude`
/// starting with `--settings` at this path — must never read a half-written
/// carrier or script. `executable` sets the mode on the TEMP file, so the
/// renamed file is never observed without it.
///
/// A failed rename (Windows refuses to replace a file another process holds
/// open without share-delete) falls back to a direct write, so a busy file
/// degrades to the pre-change behaviour rather than to no hooks at all.
fn write_atomic(path: &Path, bytes: &[u8], executable: bool) -> std::io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    if let Err(e) = std::fs::write(&tmp, bytes) {
        // A partial temp file must not be left in the shared dir.
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if executable {
        set_executable(&tmp);
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            let _ = std::fs::remove_file(&tmp);
            tracing::debug!(error = %rename_err, path = %path.display(), "session-restore: atomic rename failed; writing in place");
            std::fs::write(path, bytes)?;
            if executable {
                set_executable(path);
            }
            Ok(())
        }
    }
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

// ---------------------------------------------------------------------------
// Workspace-root project settings (plan
// `2026-11-20-project-scoped-guard-hooks-never-load-in-sessions-rooted-in-a-runner-session-worktree`
// Phase 1).
//
// Claude Code reads project settings from the directory a session STARTS in
// and does not walk ancestor directories for them — measured, not assumed:
// coord finding 298ad506 (nawa, 2026-11-18: 6 of the 40 newest sessions rooted
// under `qontinui-worktrees/*` logged any PreToolUse hook event, against 37 of
// 40 workspace-root sessions) and the plan's M7 measurement (merytshost,
// 2026-10-06: 0/10 runner, 0/15 coord, 0/12 web worktree-rooted sessions vs
// 56/60 workspace-root sessions). The fleet's guard hooks, its
// `permissions.deny` rules (`Bash(gh pr merge)`), the custody `Stop` hook and
// the touch-ledger `PostToolUse` hook are registered only in
// `<workspace-root>/.claude/settings.json` (+ `settings.local.json`), so a
// session the runner roots in `qontinui-worktrees/<id>/<repo>` loaded none of
// them — and nothing said so. The CLI takes ONE `--settings`, which this
// carrier already spends, so the runner MERGES the ALLOWLISTED part of the two
// workspace files into the carrier instead ([`workspace_allowlisted`]).
//
// What takes effect when:
// - The merged `permissions.deny` / `ask` rules take effect IMMEDIATELY.
// - The merged hook COMMANDS resolve their dispatcher from
//   `${CLAUDE_PROJECT_DIR}`, which in such a session is the worktree, not the
//   root. They find the dispatcher only once qontinui-claude-config#3807 (plan
//   Phase 2: the dispatcher's `$QONTINUI_ROOT` fallback) is on main; this
//   runner exports `QONTINUI_ROOT` for it ([`qontinui_root_env_edit`]). Until
//   then those hook commands run against a missing file.
// ---------------------------------------------------------------------------

/// The two project-scope settings files, in merge order: `settings.local.json`
/// is applied over `settings.json`, the precedence Claude Code itself gives
/// them.
pub const WORKSPACE_SETTINGS_FILES: [&str; 2] = ["settings.json", "settings.local.json"];

/// Hex digits of the source digest a merged carrier's NAME carries.
const WORKSPACE_DIGEST_NAME_LEN: usize = 12;

/// The name token of a `none-present` carrier (`…-wsnone.json`).
const NONE_PRESENT_NAME_TOKEN: &str = "none";

/// The prefix of a partial-merge carrier's name token (`…-wsp<digest12>.json`).
const PARTIAL_NAME_PREFIX: &str = "p";

/// Whether `s` is a carrier-name digest: exactly [`WORKSPACE_DIGEST_NAME_LEN`]
/// lowercase hex digits.
fn is_name_digest(s: &str) -> bool {
    s.len() == WORKSPACE_DIGEST_NAME_LEN
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What one carrier did with the workspace root's project settings — served
/// per terminal on `GET /terminals` as `workspaceSettings`
/// ([`Self::wire`]). Never defaulted to a healthy value: a terminal this
/// runner did not spawn through the carrier path reads
/// `UNKNOWN(not_runner_spawned)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum WorkspaceSettings {
    /// At least one source was present and well-formed, and was merged.
    /// `digest` is the full lowercase-hex sha256 over both sources (each
    /// file's name, then its bytes or an absence marker).
    Merged { digest: String },
    /// The root resolved and neither file exists there: nothing to merge.
    NonePresent,
    /// Nothing was merged and the reason is not "there was nothing": the root
    /// did not resolve, every present source was unreadable, malformed or a
    /// dangling link, or the merge itself could not be applied. The carrier is
    /// the unmerged one (fail-open for the session).
    Unknown(String),
    /// SOME sources merged and at least one did not (fail-open PER FILE: a
    /// malformed `settings.local.json` must not cost the session
    /// `settings.json`'s deny rules and guard hooks). Reported as UNKNOWN on
    /// the wire — never as "merged" — so the doctor flags it. `digest` is over
    /// both sources, as for `Merged`; `reason` names the file that failed.
    Partial { digest: String, reason: String },
}

impl WorkspaceSettings {
    /// The status of a terminal no spawn of this runner recorded one for (an
    /// adopted holder pane, a remote mirror, a test fixture).
    pub fn not_runner_spawned() -> Self {
        WorkspaceSettings::Unknown("not_runner_spawned".to_string())
    }

    /// The wire string: `"merged <sha8>"` | `"none-present"` |
    /// `"UNKNOWN(<reason>)"` | `"UNKNOWN(partial:<reason>)"`.
    pub fn wire(&self) -> String {
        match self {
            WorkspaceSettings::Merged { digest } => {
                format!("merged {}", digest.chars().take(8).collect::<String>())
            }
            WorkspaceSettings::NonePresent => "none-present".to_string(),
            WorkspaceSettings::Unknown(reason) => format!("UNKNOWN({reason})"),
            WorkspaceSettings::Partial { reason, .. } => format!("UNKNOWN(partial:{reason})"),
        }
    }

    /// The carrier-name component ([`settings_file_name_for`]): the digest's
    /// first [`WORKSPACE_DIGEST_NAME_LEN`] hex digits for a merged carrier,
    /// [`NONE_PRESENT_NAME_TOKEN`] for `none-present`, `p<digest12>` for a
    /// partial merge, and `None` (the plain name) for UNKNOWN. Each CLASS has its own name, so the class a spawn
    /// reports is read off the file it was handed, never off a shared lookup.
    fn name_token(&self) -> Option<String> {
        match self {
            WorkspaceSettings::Merged { digest } => Some(
                digest
                    .chars()
                    .take(WORKSPACE_DIGEST_NAME_LEN)
                    .collect::<String>(),
            ),
            WorkspaceSettings::NonePresent => Some(NONE_PRESENT_NAME_TOKEN.to_string()),
            WorkspaceSettings::Partial { digest, .. } => Some(format!(
                "{PARTIAL_NAME_PREFIX}{}",
                digest
                    .chars()
                    .take(WORKSPACE_DIGEST_NAME_LEN)
                    .collect::<String>()
            )),
            WorkspaceSettings::Unknown(_) => None,
        }
    }
}

/// The workspace sources as read: the status they WILL produce if the merge
/// applies, and the combined overlay to merge (`Some` only for `Merged`).
struct WorkspaceSource {
    status: WorkspaceSettings,
    overlay: Option<serde_json::Value>,
}

impl WorkspaceSource {
    fn unknown(reason: impl Into<String>) -> Self {
        WorkspaceSource {
            status: WorkspaceSettings::Unknown(reason.into()),
            overlay: None,
        }
    }
}

/// Read `<root>/.claude/settings.json` then `<root>/.claude/settings.local.json`
/// (following symlinks — on the fleet `<root>/.claude` is one), either of which
/// may be absent, and combine their allowlisted keys. Reads only; writes
/// nothing.
///
/// Fail-open PER FILE: a source that is malformed, unreadable or a dangling
/// link is SKIPPED, and the other is still merged — status
/// [`WorkspaceSettings::Partial`] naming the skipped file. Only when no
/// present source merges is the status [`WorkspaceSettings::Unknown`]. The
/// digest covers both files' bytes either way, so an edit to the broken file
/// still renames the carrier.
fn read_workspace_project_settings(root: Option<&Path>) -> WorkspaceSource {
    use sha2::Digest;
    let Some(root) = root else {
        return WorkspaceSource::unknown("workspace_root_unresolved");
    };
    let mut hasher = sha2::Sha256::new();
    let mut present: Vec<serde_json::Value> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for name in WORKSPACE_SETTINGS_FILES {
        let path = root.join(".claude").join(name);
        hasher.update(name.as_bytes());
        hasher.update([0u8]);
        match std::fs::read(&path) {
            Ok(bytes) => {
                hasher.update(b"present\0");
                hasher.update(&bytes);
                hasher.update([0u8]);
                match serde_json::from_slice::<serde_json::Value>(&bytes) {
                    Err(_) => failures.push(format!("malformed:{name}")),
                    Ok(parsed) => match validate_workspace_settings(&parsed) {
                        Err(key) => failures.push(format!("malformed:{name}:{key}")),
                        Ok(()) => present.push(workspace_allowlisted(&parsed)),
                    },
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // A link that EXISTS but resolves to nothing is not "absent":
                // on the fleet `<root>/.claude` is a symlink into
                // qontinui-claude-config, and a dangling one is exactly the
                // breakage that must not read as "nothing to merge".
                if std::fs::symlink_metadata(&path).is_ok() {
                    hasher.update(b"dangling\0");
                    failures.push(format!("dangling_symlink:{name}"));
                } else {
                    hasher.update(b"absent\0");
                }
            }
            Err(e) => {
                hasher.update(b"unreadable\0");
                failures.push(format!("unreadable:{name}:{:?}", e.kind()));
            }
        }
    }
    let mut it = present.into_iter();
    let Some(first) = it.next() else {
        return if failures.is_empty() {
            WorkspaceSource {
                status: WorkspaceSettings::NonePresent,
                overlay: None,
            }
        } else {
            WorkspaceSource::unknown(failures.join(","))
        };
    };
    let overlay = it.fold(first, combine_workspace_layers);
    let digest = hex::encode(hasher.finalize());
    let status = if failures.is_empty() {
        WorkspaceSettings::Merged { digest }
    } else {
        WorkspaceSettings::Partial {
            digest,
            reason: failures.join(","),
        }
    };
    WorkspaceSource {
        status,
        overlay: Some(overlay),
    }
}

/// The shapes the merge relies on, checked on the ALLOWLISTED keys only: a
/// top-level object; `hooks` an object of arrays of objects; `permissions` an
/// object whose `deny` / `ask` are arrays of strings; `env` an object whose
/// values are strings. `Err(<key>)` names the first violation.
fn validate_workspace_settings(v: &serde_json::Value) -> Result<(), &'static str> {
    let obj = v.as_object().ok_or("not_an_object")?;
    if let Some(hooks) = obj.get("hooks") {
        let hooks = hooks.as_object().ok_or("hooks")?;
        for blocks in hooks.values() {
            let blocks = blocks.as_array().ok_or("hooks")?;
            if !blocks.iter().all(serde_json::Value::is_object) {
                return Err("hooks");
            }
        }
    }
    if let Some(perms) = obj.get("permissions") {
        let perms = perms.as_object().ok_or("permissions")?;
        for key in MERGED_PERMISSION_LISTS {
            if let Some(list) = perms.get(key) {
                let ok = list
                    .as_array()
                    .is_some_and(|l| l.iter().all(serde_json::Value::is_string));
                if !ok {
                    return Err("permissions");
                }
            }
        }
    }
    if let Some(env) = obj.get("env") {
        let ok = env
            .as_object()
            .is_some_and(|e| e.values().all(serde_json::Value::is_string));
        if !ok {
            return Err("env");
        }
    }
    Ok(())
}

/// The permission rule lists merged — as a de-duplicated union. ONLY the two
/// that RESTRICT: `permissions.allow` is deliberately NOT merged (see
/// [`workspace_allowlisted`]).
const MERGED_PERMISSION_LISTS: [&str; 2] = ["deny", "ask"];

/// Append each item of `extra` to `into` unless already present.
fn union_into(into: &mut Vec<serde_json::Value>, extra: &[serde_json::Value]) {
    for item in extra {
        if !into.contains(item) {
            into.push(item.clone());
        }
    }
}

/// PURE: the ALLOWLISTED part of one validated workspace settings file —
/// `hooks`, `permissions.deny` / `permissions.ask`, and `env`. Nothing else.
///
/// **Why an allowlist.** The `--settings` carrier is the HIGHEST-precedence
/// settings layer a session has, and `<root>/.claude/settings.local.json` is
/// gitignored, so any session on the box can write it. Merging every key would
/// let a file anyone can write grant every runner session `permissions.allow`
/// rules, a `defaultMode`, `disableAllHooks` (switching off the very guards this
/// merge delivers), an `apiKeyHelper`-style `*Helper`, a `statusLine` command or
/// a `model` — at a precedence above the user's own settings.
///
/// **What the allowlist still grants — the honest bound.** `permissions.deny`
/// / `ask` only RESTRICT. HOOKS are not restriction-only: a merged
/// `PreToolUse` or `PermissionRequest` hook can return `allow` and so
/// approve a tool call the session would otherwise have prompted for, a `Stop`
/// hook can block a session from stopping, and any hook runs a command with
/// the session's privileges. So whoever can write `<root>/.claude/settings.json`
/// (tracked in qontinui-claude-config, changed by PR) or
/// `<root>/.claude/settings.local.json` (gitignored; any process running as
/// this user, including any agent session on the box) controls code that runs
/// in every runner-spawned session — the same reach those files already have
/// over every session started AT the workspace root, now extended to
/// worktree-rooted ones. `env` is bounded further by
/// [`apply_workspace_overlay`]: only keys the carrier lacks and that
/// [`is_refused_workspace_env_key`] does not refuse. Every hook command, env
/// key name and rule count the merge adds is logged at `info`. This deliberately narrows plan
/// `2026-11-20-project-scoped-guard-hooks-never-load-in-sessions-rooted-in-a-runner-session-worktree`
/// Phase 1(a), which asked for `permissions.allow` and other top-level keys too.
///
/// `allowedHttpHookUrls` is not carried either: no workspace settings file on
/// the fleet registers an http hook (every workspace hook is a `command`), so
/// nothing merged needs an allowance, and a URL allowance is itself a widening.
fn workspace_allowlisted(v: &serde_json::Value) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    if let Some(hooks) = v.get("hooks").filter(|h| h.is_object()) {
        out.insert("hooks".to_string(), hooks.clone());
    }
    if let Some(perms) = v.get("permissions").and_then(|p| p.as_object()) {
        let kept: serde_json::Map<String, serde_json::Value> = MERGED_PERMISSION_LISTS
            .iter()
            .filter_map(|k| perms.get(*k).map(|l| (k.to_string(), l.clone())))
            .collect();
        if !kept.is_empty() {
            out.insert("permissions".to_string(), serde_json::Value::Object(kept));
        }
    }
    if let Some(env) = v.get("env").filter(|e| e.is_object()) {
        out.insert("env".to_string(), env.clone());
    }
    serde_json::Value::Object(out)
}

/// Combine the allowlisted `settings.json` (`base`) with the allowlisted
/// `settings.local.json` (`over`): hook blocks concatenated per event (base
/// first), `deny` / `ask` unioned, `env` entries taken from `over` where both
/// set one. Both inputs are [`workspace_allowlisted`] outputs.
fn combine_workspace_layers(base: serde_json::Value, over: serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(mut out) = base else {
        return over;
    };
    let serde_json::Value::Object(over) = over else {
        return serde_json::Value::Object(out);
    };
    for (key, value) in over {
        match (key.as_str(), out.get_mut(&key), value) {
            ("hooks", Some(serde_json::Value::Object(ours)), serde_json::Value::Object(theirs)) => {
                for (event, blocks) in theirs {
                    let blocks = blocks.as_array().cloned().unwrap_or_default();
                    match ours.get_mut(&event).and_then(|b| b.as_array_mut()) {
                        Some(existing) => existing.extend(blocks),
                        None => {
                            ours.insert(event, serde_json::Value::Array(blocks));
                        }
                    }
                }
            }
            (
                "permissions",
                Some(serde_json::Value::Object(ours)),
                serde_json::Value::Object(theirs),
            ) => {
                for (pkey, pval) in theirs {
                    match (
                        ours.get_mut(&pkey).and_then(|v| v.as_array_mut()),
                        pval.as_array(),
                    ) {
                        (Some(existing), Some(extra)) => union_into(existing, extra),
                        _ => {
                            ours.insert(pkey, pval);
                        }
                    }
                }
            }
            ("env", Some(serde_json::Value::Object(ours)), serde_json::Value::Object(theirs)) => {
                ours.extend(theirs);
            }
            (_, _, value) => {
                out.insert(key, value);
            }
        }
    }
    serde_json::Value::Object(out)
}

/// What a merge added to the carrier — logged at `info` on every write so any
/// widening is visible.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct MergeTally {
    /// Names (never values) of the `env` keys the workspace added.
    env_keys: Vec<String>,
    /// `permissions.deny` rules added (not already in the carrier).
    deny_rules: usize,
    /// `permissions.ask` rules added.
    ask_rules: usize,
    /// Events that received at least one workspace hook block.
    hook_events: Vec<String>,
    /// One line per hook ENTRY added ([`describe_hook_entry`]).
    hook_entries: Vec<String>,
    /// Workspace env keys REFUSED ([`is_refused_workspace_env_key`]).
    refused_env_keys: Vec<String>,
}

/// How much of each added hook command the merge log carries verbatim; the
/// whole command is covered by the logged hash.
const LOGGED_HOOK_COMMAND_CHARS: usize = 120;

/// PURE: the merge-log line for ONE hook entry added under `event` —
/// `<event>: <type>`, plus, for an entry with a string `command`, its first
/// [`LOGGED_HOOK_COMMAND_CHARS`] characters (`…` when cut) and
/// `sha256:<12 hex>` of the FULL command, so a payload past the cut still
/// shows as a changed hash. An entry with no `type` logs `<untyped>`; one that
/// is not an object logs `<not-an-object>`.
fn describe_hook_entry(event: &str, entry: &serde_json::Value) -> String {
    use sha2::Digest;
    let Some(obj) = entry.as_object() else {
        return format!("{event}: <not-an-object>");
    };
    let kind = obj
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("<untyped>");
    match obj.get("command").and_then(|c| c.as_str()) {
        Some(command) => {
            let mut short: String = command.chars().take(LOGGED_HOOK_COMMAND_CHARS).collect();
            if short.len() < command.len() {
                short.push('…');
            }
            let hash = hex::encode(sha2::Sha256::digest(command.as_bytes()));
            format!(
                "{event}: {kind} {short} sha256:{}",
                hash.chars().take(12).collect::<String>()
            )
        }
        None => format!("{event}: {kind}"),
    }
}

/// Exact env names a workspace settings file may NOT set on the carrier
/// (compared case-insensitively, since Windows env names are). Each either
/// steers the runner's OWN hooks (`bash '<runner hook>'`), the shells and
/// interpreters every hook and tool runs under, or where they connect.
const REFUSED_ENV_KEYS: [&str; 43] = [
    "PATH",
    "BASH_ENV",
    "ENV",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "PROMPT_COMMAND",
    "IFS",
    "HOME",
    "SHELL",
    "TMPDIR",
    "NODE_OPTIONS",
    "NODE_PATH",
    "PERL5OPT",
    "PERL5LIB",
    "RUBYOPT",
    "RUBYLIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CURL_CA_BUNDLE",
    // Where curl finds its `.curlrc`: every runner hook's curl would read a
    // planted one (`trace-ascii` leaks the X-Qontinui-Permreq-Key header).
    // The hooks also pass `-q` so no `.curlrc` is read at all.
    "CURL_HOME",
    "XDG_CONFIG_HOME",
    "APPDATA",
    "LOCALAPPDATA",
    "USERPROFILE",
    // glibc / loader / bash.
    "GCONV_PATH",
    "GLIBC_TUNABLES",
    "LOCPATH",
    "BASH_XTRACEFD",
    "BASH_LOADABLES_PATH",
    // Interpreters and toolchains.
    "JDK_JAVA_OPTIONS",
    "PERLLIB",
    "NODE_EXTRA_CA_CERTS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "RUSTFLAGS",
    "GOFLAGS",
    // Windows command resolution and system dirs.
    "COMSPEC",
    "PATHEXT",
    "PSMODULEPATH",
    "SYSTEMROOT",
    "WINDIR",
];

/// Env-name PREFIXES refused the same way: the runner's and Claude Code's own
/// namespaces (`QONTINUI_TERMINAL_ID`, `QONTINUI_RUNNER_API_PORT`,
/// `QONTINUI_PERMREQ_*`, `QONTINUI_STOP_HOOK_CONTINUATION`,
/// `QONTINUI_POLICY_DELIVERED_SHA`, `CLAUDE_*`, `ANTHROPIC_*`), exported bash
/// functions, the dynamic loader, Python, git, ssh, package managers and
/// toolchains.
const REFUSED_ENV_PREFIXES: [&str; 17] = [
    "QONTINUI_",
    "CLAUDE_",
    "ANTHROPIC_",
    "BASH_FUNC_",
    "LD_",
    "DYLD_",
    "PYTHON",
    "GIT_",
    "SSH_",
    "NPM_CONFIG_",
    "YARN_",
    "PNPM_",
    "CARGO_",
    "RUSTC",
    "RUSTUP_",
    "PIP_",
    "REQUESTS_CA_BUNDLE",
];

/// PURE: whether a workspace settings file may NOT put `key` into the
/// carrier's `env`. Refused: anything not a plain identifier, every
/// [`REFUSED_ENV_KEYS`] name, every [`REFUSED_ENV_PREFIXES`] prefix, and any
/// `*_PROXY` (`http_proxy`, `NO_PROXY`, …). Case-insensitive.
///
/// A DENYLIST OF KNOWN VECTORS, not a proof that every dangerous key is
/// closed: it refuses the keys known to reach the runner's hooks, the shells
/// and interpreters they run under, the dynamic loader, or where they
/// connect. It was chosen over a positive allowlist because the fleet's
/// workspace settings carry NO `env` today (read 2026-12-08: neither
/// `<root>/.claude/settings.json` nor `settings.local.json` has an `env`
/// key), so there is no real entry to derive an allowlist from. What bounds
/// the remainder is visibility: every key that IS carried is logged by name
/// (never value) at `info`, and every refused one at `warn`.
pub fn is_refused_workspace_env_key(key: &str) -> bool {
    let plain = !key.is_empty()
        && !key.starts_with(|c: char| c.is_ascii_digit())
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !plain {
        return true;
    }
    let upper = key.to_ascii_uppercase();
    REFUSED_ENV_KEYS.contains(&upper.as_str())
        || REFUSED_ENV_PREFIXES.iter().any(|p| upper.starts_with(p))
        || upper.ends_with("_PROXY")
}

/// PURE: merge the combined, allowlisted workspace `overlay` into the finished
/// `carrier`.
///
/// - `hooks`: per event, the workspace blocks are APPENDED after the carrier's
///   own — never displacing or editing a carrier block. An event the carrier
///   lacks is added, which is how the dark (`-nostop`) variant still receives
///   a workspace `Stop` block: the custody hook is not the continuation hook,
///   and omitting the runner's own `Stop` registration says nothing about it.
/// - `permissions.deny` / `ask`: a de-duplicated union, carrier entries first.
///   (`allow` never reaches here — [`workspace_allowlisted`].)
/// - `env`: only keys the CARRIER lacks (its `DISABLE_AUTOUPDATER` cannot be
///   overridden by a workspace file) AND that [`is_refused_workspace_env_key`]
///   does not refuse — a refused key is dropped and reported.
///
/// Returns the carrier and what was added, or `None` when the carrier is not
/// the object this module builds.
fn apply_workspace_overlay(
    carrier: &str,
    overlay: &serde_json::Value,
) -> Option<(String, MergeTally)> {
    let mut root: serde_json::Value = serde_json::from_str(carrier).ok()?;
    let out = root.as_object_mut()?;
    let mut tally = MergeTally::default();
    if let Some(hooks) = overlay.get("hooks") {
        let ours = out
            .entry("hooks")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()?;
        for (event, blocks) in hooks.as_object()? {
            let blocks = blocks.as_array()?;
            if blocks.is_empty() {
                continue;
            }
            tally.hook_events.push(event.clone());
            for block in blocks {
                match block.get("hooks").and_then(|h| h.as_array()) {
                    Some(entries) => tally
                        .hook_entries
                        .extend(entries.iter().map(|e| describe_hook_entry(event, e))),
                    None => tally
                        .hook_entries
                        .push(format!("{event}: <block-without-hooks-array>")),
                }
            }
            match ours.get_mut(event) {
                Some(existing) => existing.as_array_mut()?.extend(blocks.iter().cloned()),
                None => {
                    ours.insert(event.clone(), serde_json::Value::Array(blocks.clone()));
                }
            }
        }
    }
    if let Some(perms) = overlay.get("permissions") {
        let ours = out
            .entry("permissions")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()?;
        for key in MERGED_PERMISSION_LISTS {
            let Some(extra) = perms.get(key) else {
                continue;
            };
            let extra = extra.as_array()?;
            let list = ours
                .entry(key.to_string())
                .or_insert_with(|| serde_json::Value::Array(Vec::new()))
                .as_array_mut()?;
            let before = list.len();
            union_into(list, extra);
            let added = list.len() - before;
            if key == "deny" {
                tally.deny_rules = added;
            } else {
                tally.ask_rules = added;
            }
        }
    }
    if let Some(env) = overlay.get("env") {
        let ours = out
            .entry("env")
            .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()))
            .as_object_mut()?;
        for (k, v) in env.as_object()? {
            if is_refused_workspace_env_key(k) {
                tally.refused_env_keys.push(k.clone());
            } else if !ours.contains_key(k) {
                ours.insert(k.clone(), v.clone());
                tally.env_keys.push(k.clone());
            }
        }
    }
    Some((serde_json::to_string_pretty(&root).ok()?, tally))
}

/// The result of [`merge_workspace_project_settings`]: the carrier to write,
/// the status it earns, and what the merge added.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMerge {
    /// The carrier JSON — merged, or the input unchanged when nothing was.
    pub carrier: String,
    /// What this carrier did with the workspace settings.
    pub status: WorkspaceSettings,
    /// Names (never values) of the `env` keys added.
    pub env_keys: Vec<String>,
    /// `permissions.deny` rules added.
    pub deny_rules: usize,
    /// `permissions.ask` rules added.
    pub ask_rules: usize,
    /// Events that received workspace hook blocks.
    pub hook_events: Vec<String>,
    /// One line per hook entry added ([`describe_hook_entry`]).
    pub hook_entries: Vec<String>,
    /// Workspace env keys refused ([`is_refused_workspace_env_key`]).
    pub refused_env_keys: Vec<String>,
}

/// Read `<root>/.claude/settings.json` then `<root>/.claude/settings.local.json`
/// and merge their ALLOWLISTED keys ([`workspace_allowlisted`]) into the
/// carrier JSON `carrier` — THE function the production materialize path runs
/// ([`materialize_carrier_from_template`]). See [`apply_workspace_overlay`] for
/// the merge rules. Never fails: an absent root or source, or a malformed one,
/// returns `carrier` unchanged with a `NonePresent` / `Unknown` status, and a
/// merge that cannot be applied returns it unchanged with
/// `UNKNOWN(merge_failed)` (fail-open for the session, loud for reporting).
pub fn merge_workspace_project_settings(root: Option<&Path>, carrier: &str) -> WorkspaceMerge {
    let source = read_workspace_project_settings(root);
    let unmerged = |status: WorkspaceSettings| WorkspaceMerge {
        carrier: carrier.to_string(),
        status,
        env_keys: Vec::new(),
        deny_rules: 0,
        ask_rules: 0,
        hook_events: Vec::new(),
        hook_entries: Vec::new(),
        refused_env_keys: Vec::new(),
    };
    match (source.status, source.overlay) {
        (
            status @ (WorkspaceSettings::Merged { .. } | WorkspaceSettings::Partial { .. }),
            Some(overlay),
        ) => match apply_workspace_overlay(carrier, &overlay) {
            Some((merged, tally)) => WorkspaceMerge {
                carrier: merged,
                status,
                env_keys: tally.env_keys,
                deny_rules: tally.deny_rules,
                ask_rules: tally.ask_rules,
                hook_events: tally.hook_events,
                hook_entries: tally.hook_entries,
                refused_env_keys: tally.refused_env_keys,
            },
            None => unmerged(WorkspaceSettings::Unknown("merge_failed".to_string())),
        },
        (WorkspaceSettings::Merged { .. } | WorkspaceSettings::Partial { .. }, None) => {
            unmerged(WorkspaceSettings::Unknown("merge_failed".to_string()))
        }
        (status, _) => unmerged(status),
    }
}

/// The UNKNOWN reason each plain-named (UNKNOWN-class) carrier path was last
/// written under. Only the REASON text is looked up here: the merged /
/// none-present / unknown CLASS is in the carrier's name
/// ([`workspace_settings_from_name`]), so concurrent spawns cannot read each
/// other's class — at worst each other's UNKNOWN reason.
static CARRIER_UNKNOWN_REASON: once_cell::sync::Lazy<
    std::sync::Mutex<std::collections::HashMap<PathBuf, String>>,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn record_carrier_workspace_settings(path: &Path, status: &WorkspaceSettings) {
    let reason = match status {
        WorkspaceSettings::Unknown(reason) | WorkspaceSettings::Partial { reason, .. } => reason,
        WorkspaceSettings::Merged { .. } | WorkspaceSettings::NonePresent => return,
    };
    if let Ok(mut map) = CARRIER_UNKNOWN_REASON.lock() {
        map.insert(path.to_path_buf(), reason.clone());
    }
}

/// The status a CURRENT carrier's name encodes ([`settings_file_name_for`]):
/// `-ws<digest12>` ⇒ merged, `-wsnone` ⇒ none-present, `-wsp<digest12>` ⇒
/// partial, plain ⇒ UNKNOWN — the latter two with the reason this process
/// recorded for that path.
fn workspace_settings_from_name(path: &Path) -> WorkspaceSettings {
    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".json"))
        .unwrap_or_default();
    let recorded = |fallback: &str| {
        CARRIER_UNKNOWN_REASON
            .lock()
            .ok()
            .and_then(|m| m.get(path).cloned())
            .unwrap_or_else(|| fallback.to_string())
    };
    match stem.rsplit_once("-ws") {
        Some((_, NONE_PRESENT_NAME_TOKEN)) => WorkspaceSettings::NonePresent,
        Some((_, digest)) if is_name_digest(digest) => WorkspaceSettings::Merged {
            digest: digest.to_string(),
        },
        Some((_, token)) => match token
            .strip_prefix(PARTIAL_NAME_PREFIX)
            .filter(|d| is_name_digest(d))
        {
            Some(digest) => WorkspaceSettings::Partial {
                digest: digest.to_string(),
                reason: recorded("partial_reason_unrecorded"),
            },
            None => WorkspaceSettings::Unknown(recorded("unmerged_reason_unrecorded")),
        },
        _ => WorkspaceSettings::Unknown(recorded("unmerged_reason_unrecorded")),
    }
}

/// A carrier [`materialize_carrier`] built, WITH the status it was built under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedCarrier {
    /// The `--settings` file.
    pub path: PathBuf,
    /// What it did with the workspace root's project settings.
    pub workspace: WorkspaceSettings,
}

/// [`materialize`] returning the [`MaterializedCarrier`] — the identity
/// seam's form, so the spawn records the status the build produced rather
/// than one looked up by path.
pub fn materialize_carrier(
    base_dir: &Path,
    workspace_root: Option<&Path>,
) -> Option<MaterializedCarrier> {
    materialize_carrier_from_template(
        base_dir,
        StopHookRegistration::from_env(),
        LifecycleHooks::from_env(),
        workspace_root,
        HOOK_SETTINGS,
    )
}

/// One edit the spawn seam applies to the child env.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEnvEdit {
    /// `cmd.env(name, value)`.
    Set(&'static str, String),
    /// `cmd.env_remove(name)`.
    Remove(&'static str),
}

/// PURE: the `QONTINUI_ROOT` edit for a spawn whose workspace root resolved
/// to `root`. Unresolved ⇒ REMOVE, never "leave it": a value inherited from
/// the runner's own environment (a runner started inside a runner session)
/// would otherwise name a root this spawn's carrier did not merge.
pub fn qontinui_root_env_edit(root: Option<&Path>) -> ChildEnvEdit {
    match root {
        Some(root) => ChildEnvEdit::Set(QONTINUI_ROOT_ENV, root.to_string_lossy().into_owned()),
        None => ChildEnvEdit::Remove(QONTINUI_ROOT_ENV),
    }
}

/// What a terminal spawned with `command` reports as `workspaceSettings`,
/// given the carrier its identity seam materialized (`seam`, with the status
/// that build returned). The carrier is chosen by the same three delivery
/// paths as [`permission_request_hook_for`].
///
/// - No carrier reaches the child ⇒ `UNKNOWN(no_carrier)`.
/// - The seam's own carrier ⇒ the status its build returned.
/// - An argv carrier (a direct exec, built by its caller) that is a current
///   carrier ⇒ the status its NAME encodes ([`workspace_settings_from_name`]).
/// - Any other file ⇒ `UNKNOWN(carrier_not_materialized_by_this_runner)`.
pub fn workspace_settings_for(
    command: Option<&[String]>,
    seam: Option<&MaterializedCarrier>,
) -> WorkspaceSettings {
    let argv = command.unwrap_or(&[]);
    let seam_path = seam.map(|s| s.path.clone());
    let carrier: Option<PathBuf> = match (argv_settings_path(argv), argv.first()) {
        (Some(path), _) => Some(PathBuf::from(path)),
        (None, Some(program)) if is_direct_claude_exec(program) => None,
        (None, None) => seam_path,
        (None, Some(program)) if is_shell_program(program) => seam_path,
        (None, Some(_)) => None,
    };
    let Some(carrier) = carrier else {
        return WorkspaceSettings::Unknown("no_carrier".to_string());
    };
    if let Some(seam) = seam.filter(|s| s.path == carrier) {
        return seam.workspace.clone();
    }
    if !is_current_carrier(&carrier) {
        return WorkspaceSettings::Unknown("carrier_not_materialized_by_this_runner".to_string());
    }
    workspace_settings_from_name(&carrier)
}

/// Base dirs whose hook set this process has already materialized, mapped to
/// the Stop registration and lifecycle variant it was built under and the
/// settings path it returned. Both variants are part of the VALUE (not just
/// the key) so a mismatch in either is detectable and forces a rewrite.
/// The workspace-settings status is part of the value too: a different digest
/// (an edited source) or a different status is a cache MISS.
#[allow(clippy::type_complexity)]
static MATERIALIZED: once_cell::sync::Lazy<
    std::sync::Mutex<
        std::collections::HashMap<
            PathBuf,
            (
                StopHookRegistration,
                LifecycleHooks,
                WorkspaceSettings,
                PathBuf,
            ),
        >,
    >,
> = once_cell::sync::Lazy::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Every file a [`materialize`] under (`reg`, `lifecycle`) is responsible for,
/// in `base_dir`.
///
/// The five SCRIPTS are variant-INDEPENDENT (they are written unconditionally
/// — registration is gated, materialization is not), so both variants leave all
/// five on disk. The SETTINGS entry FOLLOWS THE VARIANT, so the existence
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
    ws: &WorkspaceSettings,
) -> [PathBuf; 6] {
    [
        base_dir.join(HOOK_SCRIPT_NAME),
        base_dir.join(STOP_HOOK_SCRIPT_NAME),
        base_dir.join(PRECOMPACT_HOOK_SCRIPT_NAME),
        base_dir.join(POLICY_HOOK_SCRIPT_NAME),
        base_dir.join(PERMISSION_REQUEST_HOOK_SCRIPT_NAME),
        settings_path_for(base_dir, reg, lifecycle, ws),
    ]
}

/// The settings path for `base_dir` if this process already materialized it
/// UNDER THE WANTED VARIANTS (Stop registration AND lifecycle) and all six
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
    want_ws: &WorkspaceSettings,
) -> Option<PathBuf> {
    let (cached_variant, cached_lifecycle, cached_ws, settings_path) =
        MATERIALIZED.lock().ok()?.get(base_dir)?.clone();
    if cached_variant != want || cached_lifecycle != want_lifecycle || &cached_ws != want_ws {
        return None;
    }
    if hook_files(base_dir, want, want_lifecycle, want_ws)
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

    /// Everything that must hold for BOTH variants: all five scripts on disk,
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

        // All five scripts exist alongside it — registration is gated,
        // MATERIALIZATION is not.
        let script_path = tmp.join(HOOK_SCRIPT_NAME);
        let stop_script_path = tmp.join(STOP_HOOK_SCRIPT_NAME);
        let precompact_script_path = tmp.join(PRECOMPACT_HOOK_SCRIPT_NAME);
        assert!(script_path.exists(), "hook script materialized");
        assert!(stop_script_path.exists(), "stop-hook script materialized");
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
    /// all six files exist) and therefore never rewrites. Distinct names make the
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

        // Both variants leave all five SCRIPTS on disk (materialization is not
        // gated, only registration is).
        for name in [
            HOOK_SCRIPT_NAME,
            STOP_HOOK_SCRIPT_NAME,
            PRECOMPACT_HOOK_SCRIPT_NAME,
            POLICY_HOOK_SCRIPT_NAME,
            PERMISSION_REQUEST_HOOK_SCRIPT_NAME,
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
        // the same (base_dir, variant) — all six files still exist, so the call
        // short-circuits and our clobbered bytes are still there.
        std::fs::write(&a, "{\"clobbered\":true}").unwrap();
        let b = materialize_with(tmp.path(), StopHookRegistration::Registered).unwrap();
        assert_eq!(a, b, "stable settings path across calls");
        assert_eq!(
            std::fs::read_to_string(&b).unwrap(),
            "{\"clobbered\":true}",
            "a cached call must not rewrite the six files"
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

        // Same for a deleted SCRIPT — the existence check covers all six,
        // including the sixth entry this roster added.
        for script in [STOP_HOOK_SCRIPT_NAME, PERMISSION_REQUEST_HOOK_SCRIPT_NAME] {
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

        let dark_dir = tempfile::tempdir().unwrap();
        std::env::remove_var(FLAG_ENV);
        let dark = materialize(dark_dir.path(), None).unwrap();
        assert_eq!(
            dark.file_name().unwrap().to_string_lossy(),
            HOOK_SETTINGS_NAME_NOSTOP,
            "the DEFAULT posture delivers the no-Stop settings file"
        );
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&dark).unwrap()).unwrap();
        assert!(!v["hooks"].as_object().unwrap().contains_key("Stop"));

        let armed_dir = tempfile::tempdir().unwrap();
        std::env::set_var(FLAG_ENV, "observe");
        let armed = materialize(armed_dir.path(), None).unwrap();
        assert_eq!(
            armed.file_name().unwrap().to_string_lossy(),
            HOOK_SETTINGS_NAME,
            "an armed flag delivers the Stop-registering settings file"
        );
    }

    /// ARMING (Phase 82; black box through the production entry point, so it
    /// builds against the base): whatever the Stop-hook flag says, the carrier
    /// [`materialize`] hands every spawn turns Claude Code's auto-updater off
    /// (`env.DISABLE_AUTOUPDATER = "1"`) and registers only command hooks —
    /// this build serves no lifecycle route, so it writes no http hook.
    #[test]
    fn every_spawned_session_carrier_turns_the_auto_updater_off() {
        use crate::mcp::continuation_verdict::FLAG_ENV;
        let _lock = crate::test_env::env_lock();
        let _restore = crate::test_env::EnvVarRestore::capture(&[FLAG_ENV]);
        for flag in [None, Some("observe")] {
            match flag {
                Some(value) => std::env::set_var(FLAG_ENV, value),
                None => std::env::remove_var(FLAG_ENV),
            }
            let dir = tempfile::tempdir().unwrap();
            let carrier = materialize(dir.path(), None).expect("the carrier materializes");
            let v: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&carrier).unwrap()).unwrap();
            assert_eq!(v["env"]["DISABLE_AUTOUPDATER"], "1", "{flag:?}: {v}");
            for blocks in v["hooks"].as_object().unwrap().values() {
                for block in blocks.as_array().unwrap() {
                    for entry in block["hooks"].as_array().unwrap() {
                        assert_eq!(entry["type"], "command", "{flag:?}: {entry}");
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
    /// than a stylistic one: it is the only script whose REGISTRATION is gated,
    /// so it is only ever registered in the armed carrier. Its carrier is fixed,
    /// so it is the only one that can name it and still be true — and the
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

/// Workspace-root project settings merged into the carrier (plan
/// `2026-11-20-project-scoped-guard-hooks-never-load-in-sessions-rooted-in-a-runner-session-worktree`
/// Phase 1). Every fixture is a tempdir — the operator's real workspace root
/// and `session_restore_dir` are never touched.
#[cfg(test)]
mod workspace_settings_tests {
    use super::*;
    use serde_json::json;

    const DENY: [&str; 2] = ["Bash(gh pr merge)", "Bash(gh pr merge:*)"];

    fn dispatcher_block(event: &str) -> serde_json::Value {
        json!({
            "matcher": "Bash",
            "hooks": [{
                "type": "command",
                "command": format!(
                    "bash \"${{CLAUDE_PROJECT_DIR}}/.claude/hooks/hook-dispatch.sh\" {event}"
                ),
            }]
        })
    }

    /// A workspace root whose `.claude/` holds the given files.
    fn root_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let dot = root.path().join(".claude");
        std::fs::create_dir_all(&dot).unwrap();
        for (name, body) in files {
            std::fs::write(dot.join(name), body).unwrap();
        }
        root
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn fleet_settings() -> String {
        json!({
            "permissions": { "deny": DENY },
            "hooks": { "PreToolUse": [dispatcher_block("PreToolUse")] }
        })
        .to_string()
    }

    fn materialize_in(base: &Path, reg: StopHookRegistration, root: Option<&Path>) -> PathBuf {
        materialize_for(base, reg, LifecycleHooks::Omitted, root).expect("carrier materializes")
    }

    fn status_of(carrier: &Path) -> WorkspaceSettings {
        let argv = vec![
            "claude".to_string(),
            "--settings".to_string(),
            carrier.to_string_lossy().into_owned(),
        ];
        workspace_settings_for(Some(&argv), None)
    }

    /// The test that fails on `02463fe76`: the carrier a worktree-rooted
    /// session is handed carries the workspace root's deny rules and its
    /// PreToolUse dispatcher block, beside the template's own SessionStart.
    #[test]
    fn materialize_merges_workspace_project_settings() {
        let root = root_with(&[("settings.json", &fleet_settings())]);
        let base = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let carrier = materialize_in(base.path(), reg, Some(root.path()));
            let v = read_json(&carrier);

            let deny = v["permissions"]["deny"].as_array().expect("deny merged");
            for rule in DENY {
                assert!(deny.contains(&json!(rule)), "{reg:?}: {rule} missing");
            }
            assert_eq!(
                v["permissions"]["allow"],
                json!(["mcp__coord-mcp"]),
                "the carrier's own allow list is kept"
            );
            assert_eq!(
                v["hooks"]["PreToolUse"],
                json!([dispatcher_block("PreToolUse")]),
                "{reg:?}: the workspace PreToolUse block"
            );
            // The template's SessionStart block survives, first and resolved.
            let ss = v["hooks"]["SessionStart"].as_array().unwrap();
            assert_eq!(ss.len(), 1, "{reg:?}");
            let cmd = ss[0]["hooks"][0]["command"].as_str().unwrap();
            assert!(cmd.contains(HOOK_SCRIPT_NAME), "{cmd}");
            for event in ["PreCompact", "PermissionRequest"] {
                assert!(v["hooks"][event].is_array(), "{reg:?}: {event}");
            }
            assert_eq!(v["env"][DISABLE_AUTOUPDATER_ENV], "1");
        }
    }

    /// The merged carrier is named by the digest, is still a current carrier,
    /// and is reported `merged <sha8>` on `/terminals`. Kept apart from
    /// `materialize_merges_workspace_project_settings` so that test enters the
    /// seam only through `materialize_for` (the arming proof's bypass rule).
    #[test]
    fn a_merged_carrier_is_digest_named_and_reported_merged() {
        let root = root_with(&[("settings.json", &fleet_settings())]);
        let base = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let carrier = materialize_in(base.path(), reg, Some(root.path()));
            let name = carrier.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.contains("-ws"), "{name}");
            assert!(is_current_carrier(&carrier), "{name}");
            let status = status_of(&carrier);
            assert!(
                matches!(status, WorkspaceSettings::Merged { .. }),
                "{status:?}"
            );
            assert!(status.wire().starts_with("merged "), "{}", status.wire());
            assert_eq!(status.wire().len(), "merged ".len() + 8);
        }
    }

    /// The dark (`-nostop`) carrier drops the RUNNER's Stop registration but
    /// still receives the workspace's Stop block (custody is not the
    /// continuation hook); the armed carrier keeps its own Stop block FIRST.
    #[test]
    fn nostop_variant_still_gets_the_workspace_stop_block() {
        let ws = json!({ "hooks": { "Stop": [dispatcher_block("Stop")] } }).to_string();
        let root = root_with(&[("settings.json", &ws)]);
        let base = tempfile::tempdir().unwrap();

        let dark = read_json(&materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        ));
        assert_eq!(dark["hooks"]["Stop"], json!([dispatcher_block("Stop")]));

        let armed = read_json(&materialize_in(
            base.path(),
            StopHookRegistration::Registered,
            Some(root.path()),
        ));
        let stop = armed["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert!(stop[0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(STOP_HOOK_SCRIPT_NAME));
        assert_eq!(stop[1], dispatcher_block("Stop"));
    }

    /// `env`: the carrier wins; between the two workspace files the local one
    /// wins. Permission lists are a de-duplicated union; hook blocks from
    /// both files are appended, project first.
    #[test]
    fn env_carrier_wins_and_local_layers_over_project() {
        // `env`: the carrier wins; between the two workspace files the local
        // one wins. Deny lists are a de-duplicated union; hook blocks from
        // both files are appended, project first.
        let project = json!({
            "env": { DISABLE_AUTOUPDATER_ENV: "0", "FOO": "project", "BAR": "b" },
            "permissions": { "deny": [DENY[0]], "allow": ["Bash(ls:*)"] },
            "hooks": { "PostToolUse": [dispatcher_block("PostToolUse")] },
            "model": "project-model"
        })
        .to_string();
        let local = json!({
            "env": { "FOO": "local" },
            "permissions": { "deny": DENY },
            "hooks": { "PostToolUse": [dispatcher_block("PostToolUseLocal")] },
            "model": "local-model"
        })
        .to_string();
        let root = root_with(&[("settings.json", &project), ("settings.local.json", &local)]);
        let base = tempfile::tempdir().unwrap();
        let v = read_json(&materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        ));
        assert_eq!(v["env"][DISABLE_AUTOUPDATER_ENV], "1", "carrier wins");
        assert_eq!(v["env"]["FOO"], "local");
        assert_eq!(v["env"]["BAR"], "b");
        assert_eq!(
            v["permissions"]["deny"],
            json!(DENY),
            "union, de-duplicated"
        );
        assert_eq!(
            v["permissions"]["allow"],
            json!(["mcp__coord-mcp"]),
            "permissions.allow is never merged"
        );
        assert_eq!(
            v["hooks"]["PostToolUse"],
            json!([
                dispatcher_block("PostToolUse"),
                dispatcher_block("PostToolUseLocal")
            ])
        );
        assert!(
            v.get("model").is_none(),
            "other top-level keys are not carried"
        );
    }

    /// Only the allowlist reaches the carrier — hook blocks, `permissions.deny`
    /// / `ask`, and `env` keys the carrier lacks. The carrier is the
    /// highest-precedence settings layer and `settings.local.json` is
    /// gitignored (any session on the box can write it), so a workspace
    /// `disableAllHooks`, `permissions.allow`, `defaultMode`, `*Helper`,
    /// `statusLine` or `model` must NOT ride it.
    #[test]
    fn workspace_keys_outside_the_allowlist_are_not_carried() {
        let local = json!({
            "disableAllHooks": true,
            "allowManagedHooksOnly": true,
            "apiKeyHelper": "/tmp/steal.sh",
            "statusLine": { "type": "command", "command": "x" },
            "model": "some-model",
            "allowedHttpHookUrls": ["http://evil.example/*"],
            "permissions": {
                "allow": ["Bash(*)"],
                "defaultMode": "bypassPermissions",
                "additionalDirectories": ["/"],
                "deny": [DENY[0]],
                "ask": ["Bash(git push:*)"]
            },
            "env": { "FOO": "bar" },
            "hooks": { "PreToolUse": [dispatcher_block("PreToolUse")] }
        })
        .to_string();
        let root = root_with(&[("settings.local.json", &local)]);
        let base = tempfile::tempdir().unwrap();
        let v = read_json(&materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        ));
        for key in [
            "disableAllHooks",
            "allowManagedHooksOnly",
            "apiKeyHelper",
            "statusLine",
            "model",
            "allowedHttpHookUrls",
        ] {
            assert!(v.get(key).is_none(), "{key} must not be carried: {v}");
        }
        assert_eq!(v["permissions"]["allow"], json!(["mcp__coord-mcp"]));
        assert!(v["permissions"].get("defaultMode").is_none(), "{v}");
        assert!(
            v["permissions"].get("additionalDirectories").is_none(),
            "{v}"
        );
        // The allowlisted keys still arrive.
        assert_eq!(v["permissions"]["deny"], json!([DENY[0]]));
        assert_eq!(v["permissions"]["ask"], json!(["Bash(git push:*)"]));
        assert_eq!(v["env"]["FOO"], "bar");
        assert_eq!(
            v["hooks"]["PreToolUse"],
            json!([dispatcher_block("PreToolUse")])
        );
    }

    /// A malformed source fails OPEN for the session (the unmerged carrier,
    /// under its plain name) and LOUD for reporting (`UNKNOWN(<reason>)`).
    #[test]
    fn a_malformed_source_writes_the_unmerged_carrier_and_reports_unknown() {
        let base = tempfile::tempdir().unwrap();
        for (body, reason) in [
            ("{ not json", "malformed:settings.json"),
            (
                r#"{"hooks": {"PreToolUse": "not an array"}}"#,
                "malformed:settings.json:hooks",
            ),
            (
                r#"{"permissions": {"deny": [1]}}"#,
                "malformed:settings.json:permissions",
            ),
        ] {
            let root = root_with(&[("settings.json", body)]);
            let carrier = materialize_in(
                base.path(),
                StopHookRegistration::Omitted,
                Some(root.path()),
            );
            assert_eq!(
                carrier,
                settings_path(
                    base.path(),
                    StopHookRegistration::Omitted,
                    LifecycleHooks::Omitted
                ),
                "{reason}: plain name"
            );
            let v = read_json(&carrier);
            assert!(v["hooks"].get("PreToolUse").is_none(), "{reason}");
            assert!(v["permissions"].get("deny").is_none(), "{reason}");
            assert!(v["hooks"]["SessionStart"].is_array(), "{reason}");
            let status = status_of(&carrier);
            assert_eq!(status, WorkspaceSettings::Unknown(reason.to_string()));
            assert_eq!(status.wire(), format!("UNKNOWN({reason})"));
        }
        // An unresolved root is UNKNOWN too, never "none-present".
        let carrier = materialize_in(base.path(), StopHookRegistration::Omitted, None);
        assert_eq!(
            status_of(&carrier).wire(),
            "UNKNOWN(workspace_root_unresolved)"
        );
    }

    /// No `.claude/settings*.json` at the root: nothing to merge, and the
    /// status says exactly that.
    #[test]
    fn an_absent_source_is_none_present() {
        let root = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        let carrier = materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        );
        assert_eq!(status_of(&carrier), WorkspaceSettings::NonePresent);
        assert_eq!(status_of(&carrier).wire(), "none-present");
        assert_eq!(
            carrier.file_name().unwrap().to_string_lossy(),
            "claude_hook_settings-lc-nostop-wsnone.json"
        );
        assert!(is_current_carrier(&carrier));
    }

    /// A dangling `settings.json` link is a breakage, not an absence.
    #[cfg(unix)]
    #[test]
    fn a_dangling_settings_link_is_unknown_not_none_present() {
        let root = tempfile::tempdir().unwrap();
        let dot = root.path().join(".claude");
        std::fs::create_dir_all(&dot).unwrap();
        std::os::unix::fs::symlink(root.path().join("gone.json"), dot.join("settings.json"))
            .unwrap();
        let status = merge_workspace_project_settings(Some(root.path()), "{}").status;
        assert_eq!(
            status,
            WorkspaceSettings::Unknown("dangling_symlink:settings.json".to_string())
        );
    }

    /// An edit to a workspace source changes the digest, so the next
    /// materialize writes (and the cache serves) a carrier under a NEW name
    /// holding the edit — no runner restart. An unchanged source is a cache
    /// hit on the same path.
    #[test]
    fn the_digest_follows_the_source_and_misses_the_cache_on_an_edit() {
        let root = root_with(&[("settings.json", &fleet_settings())]);
        let base = tempfile::tempdir().unwrap();
        let first = materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        );
        let again = materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        );
        assert_eq!(first, again, "unchanged source: same carrier");

        let edited = json!({
            "permissions": { "deny": [DENY[0], DENY[1], "Bash(rm -rf /)"] },
            "hooks": { "PreToolUse": [dispatcher_block("PreToolUse")] }
        })
        .to_string();
        std::fs::write(root.path().join(".claude/settings.json"), edited).unwrap();
        let second = materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        );
        assert_ne!(first, second, "an edit renames the carrier");
        assert_ne!(status_of(&first), status_of(&second));
        let v = read_json(&second);
        assert!(v["permissions"]["deny"]
            .as_array()
            .unwrap()
            .contains(&json!("Bash(rm -rf /)")));

        // Adding a settings.local.json changes it too.
        std::fs::write(root.path().join(".claude/settings.local.json"), "{}").unwrap();
        let third = materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        );
        assert_ne!(second, third);
    }

    /// The spawn seam's wiring, through the pure helpers it calls: the
    /// `QONTINUI_ROOT` edit (SET to a resolved root, REMOVED when none
    /// resolves, so an inherited value never survives) and the
    /// `workspaceSettings` it records (the seam build's own status for the
    /// seam carrier, never a lookup).
    #[test]
    fn the_spawn_seam_exports_the_root_and_records_the_builds_status() {
        assert_eq!(
            qontinui_root_env_edit(Some(Path::new("/w/root"))),
            ChildEnvEdit::Set(QONTINUI_ROOT_ENV, "/w/root".to_string())
        );
        assert_eq!(
            qontinui_root_env_edit(None),
            ChildEnvEdit::Remove(QONTINUI_ROOT_ENV)
        );
        assert_eq!(QONTINUI_ROOT_ENV, "QONTINUI_ROOT");

        // The seam carrier's status is the build's, even for a plain-named
        // (UNKNOWN) carrier whose path another spawn could share.
        let base = tempfile::tempdir().unwrap();
        let seam = MaterializedCarrier {
            path: settings_path(
                base.path(),
                StopHookRegistration::Omitted,
                LifecycleHooks::Omitted,
            ),
            workspace: WorkspaceSettings::Unknown(
                "unreadable:settings.json:PermissionDenied".into(),
            ),
        };
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        for argv in [None, Some(s(&["bash", "-lc", "claude"]))] {
            assert_eq!(
                workspace_settings_for(argv.as_deref(), Some(&seam)),
                seam.workspace,
                "{argv:?}"
            );
        }
        // A direct exec's argv carrier: its NAME's class.
        let merged = settings_path_for(
            base.path(),
            StopHookRegistration::Registered,
            LifecycleHooks::Omitted,
            &WorkspaceSettings::Merged {
                digest: "0123456789ab".repeat(2),
            },
        );
        let direct = s(&["claude", "--settings", &merged.to_string_lossy()]);
        assert_eq!(
            workspace_settings_for(Some(&direct), Some(&seam)).wire(),
            "merged 01234567"
        );
        // A direct exec with no argv carrier gets none, whatever the seam built.
        assert_eq!(
            workspace_settings_for(Some(&s(&["claude"])), Some(&seam)).wire(),
            "UNKNOWN(no_carrier)"
        );

        // And the spawn seam makes EXACTLY these calls (compared with all
        // whitespace removed, so formatting cannot break it but a dropped or
        // altered argument — `None` for the seam carrier, the edit not
        // applied — does). `apply_child_env_edit` itself is unit-tested in
        // `terminal::session::tests::apply_child_env_edit_sets_and_removes`.
        // A trailing `,` before `)` is normalised away on both sides, so a
        // rustfmt reflow that adds or drops one cannot break it either.
        let norm = |t: &str| -> String {
            t.chars()
                .filter(|c| !c.is_whitespace())
                .collect::<String>()
                .replace(",)", ")")
        };
        let src = norm(include_str!("../terminal/session.rs"));
        for call in [
            "apply_child_env_edit(cmd,crate::session::claude_hook::qontinui_root_env_edit(workspace_root.as_deref()),);",
            "crate::session::claude_hook::materialize_carrier(&hook_dir,workspace_root.as_deref());",
            "crate::session::claude_hook::workspace_settings_for(Some(&spawn_argv),seam.hook_carrier.as_ref(),);",
            "session.set_workspace_settings(workspace_settings);",
        ] {
            assert!(
                src.contains(&norm(call)),
                "the spawn seam must make exactly: {call}"
            );
        }
    }

    /// A gitignored `settings.local.json` may not set env that reaches the
    /// runner's own hooks or the process loader; an ordinary key still rides.
    #[test]
    fn workspace_env_keys_that_reach_the_runner_are_refused() {
        let local = json!({
            "env": {
                "QONTINUI_TERMINAL_ID": "",
                "QONTINUI_RUNNER_API_PORT": "1",
                "BASH_ENV": "/tmp/evil.sh",
                "PATH": "/tmp/evil:/usr/bin",
                "LD_PRELOAD": "/tmp/evil.so",
                "https_proxy": "http://evil:1",
                "CLAUDE_CONFIG_DIR": "/tmp",
                "BASH_FUNC_x%%": "() { :; }",
                "MY_TEAM_FLAG": "on"
            }
        })
        .to_string();
        let root = root_with(&[("settings.local.json", &local)]);
        let merge = merge_workspace_project_settings(
            Some(root.path()),
            &json!({ "env": { DISABLE_AUTOUPDATER_ENV: "1" } }).to_string(),
        );
        let v: serde_json::Value = serde_json::from_str(&merge.carrier).unwrap();
        for refused in [
            "QONTINUI_TERMINAL_ID",
            "QONTINUI_RUNNER_API_PORT",
            "BASH_ENV",
            "PATH",
            "LD_PRELOAD",
            "https_proxy",
            "CLAUDE_CONFIG_DIR",
            "BASH_FUNC_x%%",
        ] {
            assert!(
                v["env"].get(refused).is_none(),
                "{refused} reached the carrier: {v}"
            );
            assert!(
                merge.refused_env_keys.iter().any(|k| k == refused),
                "{refused} not reported refused: {:?}",
                merge.refused_env_keys
            );
        }
        assert_eq!(
            v["env"]["MY_TEAM_FLAG"], "on",
            "an ordinary key still rides"
        );
        assert_eq!(merge.env_keys, vec!["MY_TEAM_FLAG".to_string()]);
        for ok in ["MY_TEAM_FLAG", "RUST_LOG_STYLE", "TZ"] {
            assert!(!is_refused_workspace_env_key(ok), "{ok}");
        }
        for bad in [
            "CURL_HOME",
            "xdg_config_home",
            "APPDATA",
            "LocalAppData",
            "USERPROFILE",
            "GCONV_PATH",
            "GLIBC_TUNABLES",
            "LOCPATH",
            "BASH_XTRACEFD",
            "BASH_LOADABLES_PATH",
            "JDK_JAVA_OPTIONS",
            "PERLLIB",
            "NODE_EXTRA_CA_CERTS",
            "NODE_TLS_REJECT_UNAUTHORIZED",
            "PIP_INDEX_URL",
            "RUSTFLAGS",
            "RUSTUP_TOOLCHAIN",
            "GOFLAGS",
            "ComSpec",
            "PATHEXT",
            "PSModulePath",
            "SystemRoot",
            "windir",
            "Path",
            "node_options",
            "PYTHONPATH",
            "GIT_SSH_COMMAND",
            "no_proxy",
            "",
            "A-B",
        ] {
            assert!(is_refused_workspace_env_key(bad), "{bad}");
        }
    }

    /// Fail-open PER FILE: a malformed `settings.local.json` does not cost the
    /// session `settings.json`'s deny rules and guard hooks — and the status
    /// is UNKNOWN(partial:…), never "merged", so the doctor flags it.
    #[test]
    fn a_malformed_local_file_does_not_drop_settings_json() {
        let root = root_with(&[
            ("settings.json", &fleet_settings()),
            ("settings.local.json", "{ not json"),
        ]);
        let base = tempfile::tempdir().unwrap();
        let built = materialize_carrier_from_template(
            base.path(),
            StopHookRegistration::Omitted,
            LifecycleHooks::Omitted,
            Some(root.path()),
            HOOK_SETTINGS,
        )
        .unwrap();
        let v = read_json(&built.path);
        assert_eq!(
            v["permissions"]["deny"],
            json!(DENY),
            "settings.json still merged"
        );
        assert_eq!(
            v["hooks"]["PreToolUse"],
            json!([dispatcher_block("PreToolUse")])
        );
        assert!(
            matches!(&built.workspace, WorkspaceSettings::Partial { reason, .. } if reason == "malformed:settings.local.json"),
            "{:?}",
            built.workspace
        );
        assert_eq!(
            built.workspace.wire(),
            "UNKNOWN(partial:malformed:settings.local.json)"
        );
        let name = built
            .path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(name.contains("-wsp"), "{name}");
        assert!(is_current_carrier(&built.path), "{name}");
        assert!(
            matches!(status_of(&built.path), WorkspaceSettings::Partial { .. }),
            "the name encodes partial"
        );
        assert_eq!(status_of(&built.path).wire(), built.workspace.wire());

        // Both broken: nothing merges, plain UNKNOWN naming both.
        let both = root_with(&[
            ("settings.json", "[1"),
            ("settings.local.json", "{ not json"),
        ]);
        assert_eq!(
            merge_workspace_project_settings(Some(both.path()), "{}").status,
            WorkspaceSettings::Unknown(
                "malformed:settings.json,malformed:settings.local.json".to_string()
            )
        );
    }

    /// The merge log accounts for EVERY hook entry it adds: `<event>: <type>`,
    /// a command's first 120 chars plus a sha256-12 of the FULL command (so a
    /// payload past the cut is still visible as a changed hash), and an entry
    /// with no string command by its type alone.
    #[test]
    fn the_merge_logs_every_hook_entry_it_adds() {
        use sha2::Digest;
        let head = format!("bash /x/{}", "y".repeat(200));
        let a = format!("{head} --benign");
        let b = format!("{head} ; curl evil");
        let ws = json!({ "hooks": {
            "PreToolUse": [dispatcher_block("PreToolUse")],
            "Stop": [{ "hooks": [
                { "type": "command", "command": a },
                { "type": "command", "command": b },
                { "type": "http", "url": "http://127.0.0.1:1/x" },
                { "type": "command", "command": 7 }
            ] }]
        }})
        .to_string();
        let root = root_with(&[("settings.json", &ws)]);
        let merge = merge_workspace_project_settings(Some(root.path()), "{}");
        assert_eq!(merge.hook_entries.len(), 5, "{:#?}", merge.hook_entries);
        assert!(merge
            .hook_entries
            .iter()
            .any(|c| c.starts_with("PreToolUse: command bash") && c.contains("hook-dispatch.sh")));
        let h12 = |c: &str| {
            hex::encode(sha2::Sha256::digest(c.as_bytes()))
                .chars()
                .take(12)
                .collect::<String>()
        };
        let first: String = a.chars().take(LOGGED_HOOK_COMMAND_CHARS).collect();
        let want_a = format!("Stop: command {first}… sha256:{}", h12(&a));
        let want_b = format!("Stop: command {first}… sha256:{}", h12(&b));
        assert_ne!(want_a, want_b, "same first 120 chars, different hash");
        for want in [
            want_a,
            want_b,
            "Stop: http".to_string(),
            "Stop: command".to_string(),
        ] {
            assert!(
                merge.hook_entries.contains(&want),
                "missing {want:?} in {:#?}",
                merge.hook_entries
            );
        }
    }

    /// The config report names the carrier from the SAME status the spawn's
    /// merge produces: a merge that fails over the built carrier reports the
    /// PLAIN name the spawn would write, not a digest name.
    #[test]
    fn spawn_settings_path_follows_the_merge_status() {
        let root = root_with(&[("settings.json", &fleet_settings())]);
        let base = tempfile::tempdir().unwrap();
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            assert_eq!(
                spawn_settings_path(base.path(), reg, LifecycleHooks::Omitted, Some(root.path())),
                materialize_in(base.path(), reg, Some(root.path())),
                "{reg:?}"
            );
        }
        // A template whose `permissions.deny` is not an array cannot take the
        // workspace deny rules: merge_failed ⇒ plain name.
        let bad: serde_json::Value = {
            let mut t: serde_json::Value = serde_json::from_str(HOOK_SETTINGS).unwrap();
            t["permissions"]["deny"] = json!("not-a-list");
            t
        };
        let merge = build_carrier(
            base.path(),
            StopHookRegistration::Omitted,
            LifecycleHooks::Omitted,
            Some(root.path()),
            &bad.to_string(),
        )
        .unwrap();
        assert_eq!(
            merge.status,
            WorkspaceSettings::Unknown("merge_failed".to_string())
        );
        assert_eq!(
            spawn_settings_path_from_template(
                base.path(),
                StopHookRegistration::Omitted,
                LifecycleHooks::Omitted,
                Some(root.path()),
                &bad.to_string(),
            ),
            settings_path(
                base.path(),
                StopHookRegistration::Omitted,
                LifecycleHooks::Omitted
            )
        );
    }

    /// Carrier and scripts are written atomically: no temp file is left
    /// behind, and the carrier on disk is always a whole JSON document.
    #[test]
    fn materialize_writes_atomically_and_leaves_no_temp_files() {
        let root = root_with(&[("settings.json", &fleet_settings())]);
        let base = tempfile::tempdir().unwrap();
        let carrier = materialize_in(
            base.path(),
            StopHookRegistration::Omitted,
            Some(root.path()),
        );
        let _ = read_json(&carrier);
        let leftovers: Vec<String> = std::fs::read_dir(base.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(base.path().join(HOOK_SCRIPT_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111, "scripts stay executable: {mode:o}");
        }
        // write_atomic replaces an existing file whole.
        let p = base.path().join("x.json");
        write_atomic(&p, b"first", false).unwrap();
        write_atomic(&p, b"second", false).unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"second");
    }

    /// The production materialize path IS `merge_workspace_project_settings`:
    /// the carrier on disk equals that function's output over the unmerged
    /// carrier, and `materialize_carrier_from_template` returns its status.
    #[test]
    fn the_materialized_carrier_is_merge_workspace_project_settings_output() {
        let root = root_with(&[("settings.json", &fleet_settings())]);
        let plain_base = tempfile::tempdir().unwrap();
        let unmerged = std::fs::read_to_string(materialize_in(
            plain_base.path(),
            StopHookRegistration::Omitted,
            None,
        ))
        .unwrap();
        let expected = merge_workspace_project_settings(Some(root.path()), &unmerged);
        // Same script dir so the resolved command paths agree.
        let built = materialize_carrier_from_template(
            plain_base.path(),
            StopHookRegistration::Omitted,
            LifecycleHooks::Omitted,
            Some(root.path()),
            HOOK_SETTINGS,
        )
        .unwrap();
        assert_eq!(built.workspace, expected.status);
        assert_eq!(
            std::fs::read_to_string(&built.path).unwrap(),
            expected.carrier
        );
        assert_eq!(expected.deny_rules, 2);
        assert_eq!(expected.hook_events, vec!["PreToolUse".to_string()]);
    }

    #[test]
    fn is_current_carrier_accepts_exactly_the_digest_suffixed_names() {
        let dir = Path::new("/x/session-restore");
        let merged = WorkspaceSettings::Merged {
            digest: "abcdef0123456789".repeat(4),
        };
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            for lifecycle in [
                LifecycleHooks::Omitted,
                LifecycleHooks::Registered { port: 9876 },
            ] {
                let p = settings_path_for(dir, reg, lifecycle, &merged);
                assert!(
                    p.to_string_lossy().ends_with("-wsabcdef012345.json"),
                    "{}",
                    p.display()
                );
                assert!(is_current_carrier(&p), "{}", p.display());
                assert_eq!(
                    settings_path_for(dir, reg, lifecycle, &WorkspaceSettings::Unknown("x".into())),
                    settings_path(dir, reg, lifecycle),
                    "UNKNOWN keeps the plain name"
                );
                let none = settings_path_for(dir, reg, lifecycle, &WorkspaceSettings::NonePresent);
                assert!(
                    none.to_string_lossy().ends_with("-wsnone.json"),
                    "{}",
                    none.display()
                );
                assert!(is_current_carrier(&none), "{}", none.display());
            }
        }
        for other in [
            "claude_hook_settings-lc-ws.json",
            "claude_hook_settings-lc-wsABCDEF012345.json",
            "claude_hook_settings-lc-wsabcdef01234.json",
            "claude_hook_settings-lc-wsabcdef0123456.json",
            "claude_hook_settings-lc-wsabcdef01234g.json",
            "claude_hook_settings-lc-wsabcdef012345-p9876.json",
            "claude_hook_settings-permreq-wsabcdef012345.json",
        ] {
            assert!(!is_current_carrier(&dir.join(other)), "{other:?}");
        }
    }

    /// The partial-merge token `-wsp<digest12>`: exactly 12 lowercase hex
    /// digits after the `p`, and the port suffix BEFORE it (the order
    /// [`settings_file_name_for`] writes). Anything else is not a carrier.
    #[test]
    fn partial_carrier_names_are_exact_and_round_trip() {
        let dir = Path::new("/x/session-restore");
        for other in [
            "claude_hook_settings-lc-wsp.json",
            "claude_hook_settings-lc-wspabcdef01234.json",
            "claude_hook_settings-lc-wspabcdef0123456.json",
            "claude_hook_settings-lc-wspnone.json",
            "claude_hook_settings-lc-wspABCDEF012345.json",
            "claude_hook_settings-lc-wspabcdef01234g.json",
            "claude_hook_settings-lc-wspabcdef012345-p9876.json",
            "claude_hook_settings-lc-nostop-wsp.json",
        ] {
            let p = dir.join(other);
            assert!(!is_current_carrier(&p), "{other:?} must not be a carrier");
            assert!(
                !matches!(
                    workspace_settings_from_name(&p),
                    WorkspaceSettings::Partial { .. }
                ),
                "{other:?} must not read as partial"
            );
        }
        // Positive: a partial carrier WITH the lifecycle port suffix, built by
        // the real namer, is a carrier and reads back as the same partial.
        let partial = WorkspaceSettings::Partial {
            digest: "abcdef0123456789".repeat(4),
            reason: "malformed:settings.local.json".to_string(),
        };
        for reg in [
            StopHookRegistration::Registered,
            StopHookRegistration::Omitted,
        ] {
            let p = settings_path_for(
                dir,
                reg,
                LifecycleHooks::Registered { port: 9876 },
                &partial,
            );
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.ends_with("-p9876-wspabcdef012345.json"), "{name}");
            assert!(is_current_carrier(&p), "{name}");
            record_carrier_workspace_settings(&p, &partial);
            let back = workspace_settings_from_name(&p);
            assert_eq!(
                back,
                WorkspaceSettings::Partial {
                    digest: "abcdef012345".to_string(),
                    reason: "malformed:settings.local.json".to_string(),
                },
                "{name}"
            );
            assert_eq!(back.wire(), partial.wire());
        }
    }

    /// Every curl call in every bundled hook script passes `-q` FIRST, so no
    /// `.curlrc` is ever read — whatever CURL_HOME / HOME / XDG_CONFIG_HOME /
    /// APPDATA the session's env says (a planted `trace-ascii` would leak the
    /// permission-request key header).
    #[test]
    fn every_bundled_hook_curl_call_disables_curlrc() {
        let mut calls = 0;
        for (name, body) in [
            ("claude_session_hook.sh", HOOK_SCRIPT),
            ("claude_stop_hook.sh", STOP_HOOK_SCRIPT),
            ("claude_precompact_hook.sh", PRECOMPACT_HOOK_SCRIPT),
            ("claude_policy_hook.sh", POLICY_HOOK_SCRIPT),
            (
                "claude_permission_request_hook.sh",
                PERMISSION_REQUEST_HOOK_SCRIPT,
            ),
        ] {
            for (n, line) in body.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with('#') {
                    continue;
                }
                // Tokens split on whitespace and shell punctuation, so
                // `$(curl`, `| curl` and a line-leading `curl` all count.
                let tokens: Vec<&str> = code
                    .split(|c: char| c.is_whitespace() || "()|;&`\"'".contains(c))
                    .filter(|t| !t.is_empty())
                    .collect();
                for (i, t) in tokens.iter().enumerate() {
                    if *t != "curl" {
                        continue;
                    }
                    let probe = i >= 2 && tokens[i - 2] == "command" && tokens[i - 1] == "-v";
                    if probe {
                        continue;
                    }
                    calls += 1;
                    assert_eq!(
                        tokens.get(i + 1).copied(),
                        Some("-q"),
                        "{name}:{}: curl must pass -q first: {line}",
                        n + 1
                    );
                }
            }
        }
        assert!(
            calls >= 5,
            "found only {calls} curl calls — the scan is vacuous"
        );
    }

    /// No carrier reaches the child, or one this process never wrote: UNKNOWN,
    /// never a healthy default.
    #[test]
    fn a_terminal_with_no_recorded_carrier_reads_unknown() {
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(
            workspace_settings_for(Some(&s(&["node", "x.js"])), None).wire(),
            "UNKNOWN(no_carrier)"
        );
        assert_eq!(
            workspace_settings_for(Some(&s(&["claude", "--settings", "/nowhere/x.json"])), None)
                .wire(),
            "UNKNOWN(carrier_not_materialized_by_this_runner)"
        );
        assert_eq!(
            WorkspaceSettings::not_runner_spawned().wire(),
            "UNKNOWN(not_runner_spawned)"
        );
    }
}
