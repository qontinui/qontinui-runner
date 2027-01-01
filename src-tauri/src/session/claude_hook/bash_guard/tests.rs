use std::path::Path;

use super::super::{
    build_settings, is_current_carrier, materialize, materialize_variant, settings_file_name,
    spawn_settings_args, BashGuard, LifecycleHooks, StopHookRegistration,
    BASH_GUARD_HOOK_SCRIPT_NAME, HOOK_SETTINGS, HOOK_SETTINGS_NAME_NOSTOP,
};
use super::{merge_bash_guard, shell_quote, BASH_GUARD_HOOK_SCRIPT};

/// The lifecycle variant the composition tests write.
const LC: LifecycleHooks = LifecycleHooks::Registered { port: 49_876 };

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// How many `type: "http"` lifecycle entries a parsed carrier registers.
fn http_entry_count(v: &serde_json::Value) -> usize {
    v["hooks"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|blocks| blocks.as_array().unwrap())
        .flat_map(|block| block["hooks"].as_array().unwrap())
        .filter(|entry| entry["type"] == "http")
        .count()
}

/// Every `PreToolUse` COMMAND entry in a parsed carrier, with its matcher.
fn guard_entries(v: &serde_json::Value) -> Vec<(serde_json::Value, serde_json::Value)> {
    let blocks = v["hooks"]["PreToolUse"].as_array().cloned();
    blocks
        .unwrap_or_default()
        .iter()
        .flat_map(|b| {
            let matcher = b["matcher"].clone();
            b["hooks"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|e| e["type"] == "command")
                .map(move |e| (matcher.clone(), e.clone()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The guard composes independently of the Stop and lifecycle switches:
/// registered ⇒ exactly one `if`-filtered entry naming the materialized
/// script, omitted ⇒ none; and no two variants share a file.
#[test]
fn the_bash_guard_composes_with_the_stop_and_lifecycle_switches() {
    let tmp = tempfile::tempdir().unwrap();
    let mut names = std::collections::HashSet::new();
    for reg in [
        StopHookRegistration::Registered,
        StopHookRegistration::Omitted,
    ] {
        for lifecycle in [LifecycleHooks::Omitted, LC] {
            for guard in [BashGuard::Registered, BashGuard::Omitted] {
                let case = format!("{reg:?} {lifecycle:?} {guard:?}");
                let path = materialize_variant(tmp.path(), reg, lifecycle, guard).unwrap();
                assert!(names.insert(path.clone()), "{case}: shares {path:?}");
                assert!(is_current_carrier(&path), "{case}");
                let v = read_json(&path);
                let entries = guard_entries(&v);
                if guard == BashGuard::Omitted {
                    assert!(entries.is_empty(), "{case}");
                    assert_eq!(
                        v["hooks"].get("PreToolUse").is_some(),
                        lifecycle == LC,
                        "{case}: no PreToolUse key of the guard's own"
                    );
                } else {
                    let [(matcher, entry)] = entries.as_slice() else {
                        panic!("{case}: one guard entry, got {entries:?}");
                    };
                    let script = tmp.path().join(BASH_GUARD_HOOK_SCRIPT_NAME);
                    assert!(script.exists(), "{case}");
                    assert_eq!(matcher, "Bash", "{case}");
                    assert_eq!(entry["if"], "Bash(*rm *)", "{case}");
                    assert_eq!(entry["timeout"], 10, "{case}");
                    assert_eq!(
                        entry["command"],
                        format!("bash '{}'", script.display()),
                        "{case}"
                    );
                }
                assert_eq!(v["hooks"].get("Stop").is_some(), {
                    reg == StopHookRegistration::Registered || lifecycle == LC
                });
                assert_eq!(http_entry_count(&v) > 0, lifecycle == LC, "{case}");
            }
        }
    }
}

/// A guardless carrier must stay byte-identical to what [`build_settings`]
/// produced: it keeps the plain `-lc` name an older build also writes.
#[test]
fn a_guardless_carrier_is_the_unmodified_build() {
    let p = Path::new("/tmp/x.sh");
    let built =
        build_settings(HOOK_SETTINGS, p, p, p, p, p, StopHookRegistration::Omitted).unwrap();
    assert_eq!(
        merge_bash_guard(&built, p, BashGuard::Omitted).as_deref(),
        Some(built.as_str())
    );
    assert_eq!(merge_bash_guard("[]", p, BashGuard::Registered), None);
    assert_eq!(
        settings_file_name(
            StopHookRegistration::Omitted,
            LifecycleHooks::Omitted,
            BashGuard::Omitted
        ),
        HOOK_SETTINGS_NAME_NOSTOP
    );
    assert_eq!(
        settings_file_name(StopHookRegistration::Registered, LC, BashGuard::Registered),
        "claude_hook_settings-lc-bg-p49876.json"
    );
}

/// The guard is optional: a script that cannot be written costs the guard, not
/// the identity and policy hooks in the same carrier, and the next call retries.
#[test]
fn an_unwritable_guard_script_drops_the_guard_and_keeps_the_carrier() {
    let tmp = tempfile::tempdir().unwrap();
    let blocker = tmp.path().join(BASH_GUARD_HOOK_SCRIPT_NAME);
    std::fs::create_dir(&blocker).unwrap();
    let write = || {
        let path = materialize_variant(
            tmp.path(),
            StopHookRegistration::Omitted,
            LifecycleHooks::Omitted,
            BashGuard::Registered,
        );
        read_json(&path.expect("the carrier survives"))
    };
    let v = write();
    assert!(guard_entries(&v).is_empty());
    assert!(v["hooks"].get("SessionStart").is_some());
    std::fs::remove_dir(&blocker).unwrap();
    assert_eq!(guard_entries(&write()).len(), 1);
}

/// D6, through the production read: unanswered and unrecognised register
/// the guard, only an explicit `off` removes it — and a flip is picked up
/// by the next materialize despite the per-dir cache.
#[test]
fn materialize_follows_the_command_safety_rewrite_dial() {
    use crate::mcp::fleet_policy_poller::command_safety::{
        pin_for_test, CommandSafetyRewriteLevel,
    };
    let pin = pin_for_test();
    let tmp = tempfile::tempdir().unwrap();
    let guarded = || {
        !guard_entries(&read_json(
            &materialize(tmp.path()).expect("materialize ok"),
        ))
        .is_empty()
    };
    assert!(guarded(), "coord has not answered: on is the safe side");
    pin.set(CommandSafetyRewriteLevel::Off);
    assert!(!guarded(), "an explicit off");
    pin.set(CommandSafetyRewriteLevel::Unrecognised);
    assert!(guarded(), "a level the runner cannot read");
    pin.set(CommandSafetyRewriteLevel::On);
    assert!(guarded());
    assert_eq!(BashGuard::Registered.as_str(), "registered");
    assert_eq!(BashGuard::Omitted.as_str(), "omitted");
}

/// Every path a spawned `claude` gets its carrier through resolves the dial:
/// [`materialize`] (the shim's env var, a direct spawn, the config report) is
/// covered above, and [`spawn_settings_args`] (gate continuations, account
/// migration, resume) here.
#[test]
fn a_spawn_that_picks_its_own_stop_variant_still_follows_the_dial() {
    use crate::mcp::fleet_policy_poller::command_safety::{
        pin_for_test, CommandSafetyRewriteLevel,
    };
    let _amb = crate::test_env::isolated_ambient();
    let pin = pin_for_test();
    for (level, want) in [
        (CommandSafetyRewriteLevel::On, 1),
        (CommandSafetyRewriteLevel::Off, 0),
    ] {
        pin.set(level);
        for gate in [true, false] {
            let args = spawn_settings_args(gate);
            let v = read_json(Path::new(&args[1]));
            assert_eq!(guard_entries(&v).len(), want, "{level:?} gate={gate}");
        }
    }
}

/// The home directory may hold a `'`; the hook command must stay one word.
#[test]
fn the_script_path_is_quoted_for_the_shell() {
    assert_eq!(shell_quote(Path::new("/h/o'k/x.sh")), r"'/h/o'\''k/x.sh'");
}

/// `/permission-prompts` reads the script's `rule_class` table to say which
/// captured prompt classes are covered, so each entry must be the class the
/// runner's own classifier gives that rule's observed command.
#[test]
fn the_rule_table_names_the_captured_prompt_classes_it_covers() {
    let array = |name: &str| -> Vec<&str> {
        let open = format!("\n{name}=(\n");
        let (_, rows) = BASH_GUARD_HOOK_SCRIPT.split_once(&open).unwrap();
        rows.lines()
            .take_while(|l| *l != ")")
            .map(|l| l.trim().trim_matches('\''))
            .collect()
    };
    let classes = array("rule_class");
    assert_eq!(classes.len(), array("rule_observed_prompt").len());
    assert_eq!(classes, ["permission-prompt-bash-rm"]);
}

/// The fixtures below run on unix only, where glibc compiles an empty regex
/// alternative. The regex library of Git Bash does not: `=~` returns 2, which
/// the script reads as "no match", so on Windows the guard let through every
/// command that builds the path in a variable first. No pattern may have one.
#[test]
fn no_pattern_has_an_alternative_git_bash_cannot_compile() {
    let patterns: Vec<&str> = BASH_GUARD_HOOK_SCRIPT
        .lines()
        .map(str::trim_start)
        .filter(|l| {
            l.split_once('=').is_some_and(|(name, _)| {
                name.ends_with("_re") || matches!(name, "N" | "V" | "op" | "start")
            })
        })
        .collect();
    assert!(
        patterns.iter().any(|l| l.starts_with("assign_re=")),
        "{patterns:?}"
    );
    for pattern in patterns {
        for empty in ["(|", "|)", "||"] {
            assert!(!pattern.contains(empty), "`{empty}` in {pattern}");
        }
    }
}

/// Run the bundled script with `payload` on stdin and an EMPTY `PATH`, so a
/// child process it tried to start would be a visible `command not found`
/// rather than a hidden cost. Asserts the fail-open contract every run shares:
/// exit 0 and nothing on stderr.
///
/// `bash` READS the script file rather than exec'ing it, so a concurrent fork
/// cannot make this ETXTBSY, and the script bounds its own stdin read.
#[cfg(unix)]
fn run_bash_guard(payload: &str) -> String {
    let tmp = tempfile::tempdir().unwrap();
    let empty = tmp.path().join("empty-path");
    std::fs::create_dir(&empty).unwrap();
    let script = tmp.path().join(BASH_GUARD_HOOK_SCRIPT_NAME);
    std::fs::write(&script, BASH_GUARD_HOOK_SCRIPT).unwrap();
    let stdin = tmp.path().join("payload.json");
    std::fs::write(&stdin, payload).unwrap();
    let bash = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("bash"))
        .find(|p| p.is_file())
        .expect("bash is on PATH");
    // console-ok: this helper compiles only on unix.
    let mut cmd = std::process::Command::new(&bash);
    // The bounded runner closes stdin, so the shell opens the payload itself. A
    // file, not a pipe: the script waits one second for a slow writer.
    cmd.args(["-c", "exec \"$0\" \"$1\" <\"$2\""])
        .args([&bash, &script, &stdin])
        .env_clear()
        .env("PATH", &empty);
    let res = crate::process_helpers::output_with_timeout(cmd, std::time::Duration::from_secs(60))
        .expect("the guard finishes");
    let stderr = String::from_utf8_lossy(&res.stderr);
    assert!(res.status.success(), "{payload:.200}: {:?}", res.status);
    assert!(stderr.is_empty(), "{payload:.200}: stderr {stderr:?}");
    String::from_utf8_lossy(&res.stdout).into_owned()
}

/// The guard's deny reason for `command`, or `None` when it stayed silent. Any
/// other output shape — an `allow` above all — fails here.
#[cfg(unix)]
fn bash_guard_reason(command: &str) -> Option<String> {
    let payload = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": command, "description": "Clean up"},
    });
    let out = run_bash_guard(&payload.to_string());
    if out.is_empty() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(&out).expect("one valid JSON object");
    let o = &v["hookSpecificOutput"];
    assert_eq!(o["hookEventName"], "PreToolUse", "{command}");
    assert_eq!(o["permissionDecision"], "deny", "{command}: never `allow`");
    Some(o["permissionDecisionReason"].as_str().unwrap().to_string())
}

/// Commands the built-in check stopped on when probed (Claude Code 2.1.358,
/// 2026-12-30; the first is the plan's incident on 2.1.288), plus shapes
/// that only exercise this script's own reading of shell text.
#[cfg(unix)]
#[test]
fn the_bash_guard_denies_a_path_that_collapses_toward_root() {
    for (command, lead) in [
        (
            "for p in a/b c/d; do f=$S/$d/$(echo $p | tr / _); if git show $ref:$p > $f \
             2>/dev/null; then :; else echo \"MISSING $ref $p\"; rm -f $f; fi; done",
            "S",
        ),
        ("f=$S/$d; rm -f \"$f\"", "S"),
        // The two "guards" the check does not accept at the `rm`.
        ("f=$S/$d; rm -f \"${f:?}\"", "S"),
        ("f=$S/$d; [ -n \"$f\" ] && rm -f \"$f\"", "S"),
        ("f=$S/${d:?}/a; rm -f \"$f\"", "S"),
        ("f=\"${S}/${d}\"; rm -f \"$f\"", "S"),
        ("f=$S/$d.txt; rm -f -- \"$f\"", "S"),
        ("f=$S/*; rm -f $f", "S"),
        ("f=$HOME/$d; rm -f \"$f\"", "HOME"),
        ("S=/tmp/a; d=x; f=$S/$d; rm -f \"$f\"", "S"),
        ("f=$S/$d; g=$f; rm -f \"$g\"", "S"),
        ("export f=$S/$d; rm -f \"$f\"", "S"),
        ("f=$S/$d; sudo rm -f \"$f\"", "S"),
        ("f=$S/$d; echo hi | xargs -r rm -f \"$f\"", "S"),
        ("rm -f \"$S/$d\"", "S"),
        ("rm -rf $S/$d/a", "S"),
        ("rm -rf \"$S/${d:?}\"", "S"),
        ("rm -f \"${S%/}/$d\"", "S"),
        ("rm -f ${S%%/}/$d", "S"),
        ("rm -f \"$S\"/*.tmp", "S"),
        ("rm -f a.txt \"$S/$d\"", "S"),
        ("rm -rf \"$D/\"", "D"),
        ("f=$D/; rm -rf $f", "D"),
        ("rm -rf \"$1/$2\"", "1"),
        ("rm -rf $S/{a,b}", "S"),
        ("rm -rf $S/?a", "S"),
        ("rm -rf \"${S:-}/$d\"", "S"),
        ("rm -rf \"${S:-$T}/$d\"", "S"),
        ("rm -rf \"${S:+/tmp}/$d\"", "S"),
        ("rm -rf \"${S?}/$d\"", "S"),
        ("f=$S/$d; read -r f; rm -f \"$f\"", "S"),
        ("rm -rf \"$S//$d\"", "S"),
        ("S=$(mktemp -d); rm -rf \"$S/$d\"", "S"),
        // Shell text this script must read past: line breaks, a comment
        // holding a quote, a nested substitution, a `case` arm.
        ("f=$S/$d\nif t; then :\nelse\n\trm -f $f\nfi", "S"),
        ("# don't stop here\nrm -f \"$S/$d\"", "S"),
        ("rm -f a \\\n  \"$S/$d\"", "S"),
        ("rm -f \"$S/$(basename \"$(pwd)\")\"", "S"),
        ("case a in a) rm \"$S/$d\";; esac", "S"),
    ] {
        let reason = bash_guard_reason(command).unwrap_or_else(|| panic!("not denied: {command}"));
        // It names the variable to guard and the form that clears the
        // check, and nothing from the rest of the command.
        assert!(
            reason.contains(&format!("${{{lead}:?}} in place of ${lead}")),
            "{command}: {reason}"
        );
        assert!(!reason.contains("MISSING"), "{command}: {reason}");
    }
}

/// Commands the built-in check lets through (same probe), and text that
/// only looks like an `rm`. Every one of these must be silent: a deny here
/// would cost a turn for nothing.
#[cfg(unix)]
#[test]
fn the_bash_guard_is_silent_where_the_builtin_check_is() {
    for command in [
        // The rewrites the deny reason offers.
        "f=${S:?}/$d/a; rm -f \"$f\"",
        "f=${S:?}/${d:?}/$(echo a); rm -f \"$f\"",
        "rm -rf \"${S:?}/$d\"",
        "rm -rf \"${TMPDIR:-/tmp}/$x\"",
        "rm -rf \"${S-/tmp}/$d\"",
        "rm -rf \"${XDG_CACHE_HOME:-$HOME/.cache}/$x\"",
        "rm -rf \"${S:-$(pwd)}/$d\"",
        "f=$S/$d; unset -v f; rm -f \"$f\"",
        "rm -rf \"${S:=/tmp}\"/*",
        "f=$S/$d; for f in a b; do rm -f \"$f\"; done",
        "f=$S/$d; unset f; rm -f \"$f\"",
        "rm -rf $S/\\\nbuild",
        "T=$(mktemp -d); rm -rf \"$T/out\"",
        "rm -f out/x/a_b",
        "rm -f $f",
        "rm -rf -- $1",
        "rm -f /tmp/.rows.$$",
        "rm -rf \"$S/a/$d\"",
        "f=$S/$d; rm -f \"$f\".bak",
        "f=$S/$d; rm -f \"$f/a\"",
        "f=$S; rm -f \"$f\"",
        "f=$S/a; rm -f \"$f\"",
        "f=$S/x-$d; rm -f \"$f\"",
        "f=$S$d; rm -f \"$f\"",
        "f=$(pwd)/$d; rm -f \"$f\"",
        "f=$(mktemp); rm -f \"$f\"",
        "x=a; rm -f /tmp/zz-$x",
        "for f in \"$S/$d\"; do rm -f \"$f\"; done",
        "f=$S/$d; git rm -f \"$f\"",
        "f=$S/$d; unlink \"$f\"",
        // The `rm`'s own variable was reassigned, or assigned only later.
        "f=$S/$d; f=out/a; rm -f \"$f\"",
        "rm -f \"$f\"; f=$S/$d",
        "f=$f; rm -f \"$f\"",
        // The reason's `${a:?}` would be a different path than these.
        "rm -rf \"${a[2]}/$d\"",
        "rm -rf \"${S/a/b}/$d\"",
        "rm -rf \"${S%/*}/$d\"",
        "rm -rf \"${S#x}/$d\"",
        "rm -rf \"${S:1}/$d\"",
        "f=${S%/*}/$d; rm -f \"$f\"",
        "rm -rf \"${S=/tmp}/$d\"",
        "f=$S/$d; rm -f \"${f[1]}\"",
        // Not an `rm` command at all.
        "echo rm $S/$d",
        "echo 'x; rm $S/$d'",
        "git commit -m \"drop it\nrm $S/$d\"",
        "# rm $S/$d\nls",
        "rm -f \\$S/$d",
        "cat <<EOF\nrm -f $S/$d\nEOF",
        "rm *",
        "ls \"unterminated; rm $S/$d",
    ] {
        assert_eq!(bash_guard_reason(command), None, "{command}");
    }
}

/// A long run of line breaks does not stall the tool call. Without the script's
/// whitespace squeeze this command takes longer than the hook's 10 s timeout.
#[cfg(unix)]
#[test]
fn the_bash_guard_reads_a_long_run_of_line_breaks_quickly() {
    let started = std::time::Instant::now();
    let command = format!("a{}rm \"$S/$d\"", "\n".repeat(4_000));
    assert!(bash_guard_reason(&command).is_some());
    let took = started.elapsed();
    assert!(took < std::time::Duration::from_secs(9), "{took:?}");
}

/// Fail open: a payload that is not a `Bash` command stays silent, and the
/// `description` beside a command is never judged as the command.
#[cfg(unix)]
#[test]
fn the_bash_guard_fails_open_on_anything_that_is_not_a_bash_command() {
    let bad = "rm -f $S/$d";
    for payload in [
        String::new(),
        "not json".to_string(),
        "{\"tool_name\":\"Bash\",\"tool_input\":{\"comm".to_string(),
        serde_json::json!({"tool_name": "Bash", "tool_input": {}}).to_string(),
        serde_json::json!({"tool_name": "BashOutput", "tool_input": {"command": bad}}).to_string(),
        serde_json::json!({"tool_name": "Write", "tool_input": {"command": bad}}).to_string(),
        serde_json::json!({"tool_name": "Bash", "tool_input": {
            "description": format!("\"command\":\"{bad}\""),
            "command": "ls",
        }})
        .to_string(),
        // Over the length the script will read.
        serde_json::json!({"tool_name": "Bash", "tool_input": {
            "command": format!("echo {}; {bad}", "a".repeat(17_000)),
        }})
        .to_string(),
    ] {
        assert_eq!(run_bash_guard(&payload), "", "{payload:.120}");
    }
    assert!(
        bash_guard_reason(bad).is_some(),
        "the control must be denied"
    );
}
