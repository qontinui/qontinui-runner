@echo off
setlocal EnableDelayedExpansion
rem qontinui session-restore IDENTITY shim (Windows cmd / PowerShell).
rem
rem Always-on (NOT gated by QONTINUI_INSTALL_INTERCEPT_ENABLED — the out-of-box
rem session-restore guarantee, plan SECTION 3b). TEMPLATE materialized
rem per-terminal by the runner; the runner substitutes the @@...@@ placeholders.
rem Do NOT run it raw.
rem
rem Job: append --session-id %%QONTINUI_PINNED_SESSION_ID%% to a hand-started
rem claude/gemini so it pins to the runner-known id. The runner already recorded
rem the session authoritatively at spawn; the confirmation POST is liveness only.
rem
rem Hard invariants (mirrored from the install shim, plan SECTION 6):
rem   * FAIL-OPEN: any failure -> run the REAL provider unchanged.
rem   * TRANSPARENT: stdio inherited; the user sees the real exit code.
rem   * RECURSION-GUARD: QONTINUI_INSTALL_INTERCEPT_GUARD=1 -> pure passthrough.
rem   * DON'T DOUBLE-PIN: user already passed --session-id/--resume -> passthrough.
rem
rem Placeholders:
rem   @@TOOL@@      the wrapped provider program name (claude/gemini)
rem   @@SHIM_DIR@@  absolute path of this shim's own bin dir

set "TOOL=@@TOOL@@"
set "SHIM_DIR=@@SHIM_DIR@@"
rem ARGS_END is never defined: the scan's bare read of %%1 ends in a blank and
rem ` %%ARGS_END%%`, so an argument ending in an unquoted caret escapes that
rem blank rather than the line break (see the scan below).
set "ARGS_END="

rem ---- resolve the REAL provider: first PATH match not inside SHIM_DIR -------
set "REAL="
rem Bounded wait on a MISS (same rule as the bash shim and qontinui-shim.exe):
rem a package manager reinstalling the tool (npm's reify renames the bin aside)
rem leaves it on NO PATH entry for a second or two, and one scan inside that
rem window used to fall straight through to a `not found`. Re-scan about once a
rem second for up to QONTINUI_SHIM_RESOLVE_WAIT_SECS (default 10; 0 disables).
rem A hit never waits; the only output added is on STDERR, on the miss path.
set "RESOLVE_WAIT=%QONTINUI_SHIM_RESOLVE_WAIT_SECS%"
if not defined RESOLVE_WAIT set "RESOLVE_WAIT=10"
rem Non-numeric (or signed/octal-looking) -> the default. No pipe: a piped
rem command runs in a child cmd without delayed expansion.
set "RW_NUM="
set /a "RW_NUM=RESOLVE_WAIT" >nul 2>nul
if not "%RW_NUM%"=="%RESOLVE_WAIT%" set "RESOLVE_WAIT=10"
set "RESOLVE_TRIES=0"
:resolve_real
for %%X in (cmd exe bat) do (
  if not defined REAL (
    for %%D in ("%PATH:;=" "%") do (
      if not defined REAL (
        set "DENTRY=%%~D"
        call :is_qontinui_shim_dir
        if "!DSKIP!"=="0" (
          if exist "!DENTRY!\%TOOL%.%%X" set "REAL=!DENTRY!\%TOOL%.%%X"
        )
      )
    )
  )
)
if defined REAL goto :resolved
if !RESOLVE_TRIES! GEQ !RESOLVE_WAIT! goto :unresolved
if "!RESOLVE_TRIES!"=="0" >&2 echo qontinui shim: !TOOL! not found on PATH ^(excluding !SHIM_DIR!^); waiting up to !RESOLVE_WAIT!s for it to reappear ^(a package-manager reinstall briefly removes it^)
set /a RESOLVE_TRIES+=1
ping -n 2 127.0.0.1 >nul 2>nul
goto :resolve_real
:unresolved
rem Whatever answers the bare-name dispatch below may be this very shim (cmd
rem searches the shim dir again); it must not wait a second time.
set "QONTINUI_SHIM_RESOLVE_WAIT_SECS=0"
>&2 echo qontinui shim: the real !TOOL! was not found on PATH after waiting !RESOLVE_WAIT!s; falling back to PATH dispatch. PATH searched ^(excluding !SHIM_DIR!^): !PATH!
rem Already nested (guard set) and still unresolved: a by-name dispatch could
rem only re-enter a shim of ours. Command-not-found instead of recursing.
if "%QONTINUI_INSTALL_INTERCEPT_GUARD%"=="1" (
  endlocal
  exit /b 127
)
:resolved
rem The PATH-walk scratch variables must not reach the real tool's env.
for %%V in (DENTRY DTRIM DNAME DSKIP) do set "%%V="

rem ---- recursion guard: a nested invocation never re-pins -------------------
if "%QONTINUI_INSTALL_INTERCEPT_GUARD%"=="1" goto :passthrough

set "PINNED=%QONTINUI_PINNED_SESSION_ID%"

rem ---- Claude SessionStart hook delivery (plan SECTION 4, Phase 2) ----------
rem For TOOL=claude ONLY, append --settings <runner-app-data hook file> so the
rem confirmation hook is delivered ADDITIVELY (Claude merges it on top of any
rem ~/.claude config WITHOUT writing to it). Empty/unset or non-claude => none.
set "SETTINGS_ARGS="
if /I "%TOOL%"=="claude" if defined QONTINUI_CLAUDE_HOOK_SETTINGS (
  if exist "%QONTINUI_CLAUDE_HOOK_SETTINGS%" set "SETTINGS_ARGS=--settings "%QONTINUI_CLAUDE_HOOK_SETTINGS%""
)

rem ---- Universal coord-mcp delivery (--mcp-config) --------------------------
rem For TOOL=claude ONLY, append --mcp-config <runner-app-data file> so a
rem hand-typed claude in ANY cwd (or a fresh install with no .mcp.json) still
rem gets coord-mcp. Empty/unset or non-claude => none (fail-open). --mcp-config
rem is VARIADIC, so it MUST precede --session-id in the pin path below.
set "MCPCFG_ARGS="
if /I "%TOOL%"=="claude" if defined QONTINUI_MCP_CONFIG (
  if exist "%QONTINUI_MCP_CONFIG%" set "MCPCFG_ARGS=--mcp-config "%QONTINUI_MCP_CONFIG%""
)

rem ---- did the user already choose a session? then don't double-pin --------
set "USER_CHOSE=0"
set "KEEP_POLICY_SHA=0"
set "PREV_APF=0"
set "REPLACEMENT_PROMPT=0"
rem The VALUE of a Claude Code option is not a session choice (--name resume,
rem --model -c), so it is skipped. A single-value option takes its next token
rem unconditionally, even -- or -c, as commander does (SKIP_VALUES 1). A
rem variadic one takes tokens up to the next option-looking one, longer than
rem "-" and starting with - (SKIP_VALUES 2). That is NOT commander's whole
rem rule: commander takes a variadic option's FIRST value unconditionally too
rem (`--add-dir -c` is a directory named -c), and the Rust and bash scans do.
rem This cmd scan keeps the previous release's variadic handling on purpose:
rem cmd splits `--add-dir= -c` into `--add-dir -c`, so taking the first value
rem unconditionally here would read that --continue as a value and pin a run
rem Claude Code then refuses. The cost, as in the previous release: a
rem variadic option whose first value looks like an option (`--add-dir -c`,
rem `--betas -r x`) reads that value as a choice and leaves the run unpinned,
rem and `--add-dir -- -c` stops at the -- and pins a --continue.
rem Nothing after a bare -- is a choice.
rem A short-option cluster (one dash, two or more letters, not a whole option
rem compared above) is read as commander reads it, letter by letter: c p v
rem are boolean (the Rust CLAUDE_SHORT_FLAGS), so the walk goes on to the
rem next letter, and c is a session choice; the first other letter ends the
rem walk. An r there is a session choice (it takes the rest of the cluster,
rem or the next token, as its value: -rabc, -pr abc, -pc and -cp all choose);
rem d n w take a value too, so -nc and -dc choose nothing. A LAST n takes
rem the next token as its value (-pn x), and a last - is the terminator
rem (commander re-reads -p- as --). Only !TOK! substrings are compared, case
rem as commander reads it; no argument is expanded again for this. A test
rem pins the letters to the Rust lists.
rem These two lists are the Rust CLAUDE_VALUE_FLAGS / CLAUDE_VARIADIC_FLAGS in
rem src/claude_env.rs, and a test there pins them together: keep each on its
rem one `set` line, space-separated, with a space after = and before the quote.
rem The scan walks %%1 with SHIFT rather than `for %%A in (%%*)`, which treats a
rem token holding * or ? as a file pattern and DROPS it when nothing matches
rem (`--name "Why?" -c` would then read -c as the name). SHIFT leaves %%* intact
rem for the exec lines below. Residual: cmd splits arguments on = , ; so an
rem inline `--add-dir=a` reads as `--add-dir a` here, unlike the Rust and bash
rem scans, and a variadic run then swallows what follows. No session choice
rem can be swallowed that way (-c, -r and every other choice start with - and
rem end the run, empty inline value included; a bare `resume` is a prompt, as
rem Claude Code has no `resume` command). The same split runs the other way inside an unquoted single
rem value: `--name a,-c`, `--name a=-c` or `--model o;-r` leave a
rem session-looking piece behind, so the pane is NOT pinned here where the Rust
rem and bash scans pin it. Quote such a value. `--append-system-prompt-file=x`
rem relies on that split (below).
rem Each pass reads %%1 twice, both BARE: the `[%%1]` end test, unchanged from
rem the previous release, and then `set TOK=%%1 %%ARGS_END%%`, its quotes
rem stripped after. A bare %%1 keeps the caller's own quote state, so a
rem partly-quoted argument (C:\"a&b"\x) stays text; the old `set "TOK=%%~1"`
rem flipped that state and RAN the text after the `&`. Do not put %%~1 inside
rem quotes anywhere in this scan, and do not expand %%1 anywhere but these two
rem lines: each new expansion of an argument is a new way for cmd to parse it
rem as command text.
rem An argument ending in an unquoted caret (`claude -c^^` typed at a prompt
rem reaches %%1 as `-c^`) escaped the line break of a plain `set TOK=%%1`, so
rem cmd joined the NEXT line onto TOK's value: the token was never read as
rem `-c`. So the read ends in a blank and ` %%ARGS_END%%` (never defined): a
rem trailing caret escapes that blank, and the next line drops the one
rem character the blank always leaves at the end. Every compare of argument
rem text below goes through delayed expansion (!TOK!), which never parses a
rem value as command text; keep it that way.
rem KNOWN LIMITATIONS, all as in the previous release:
rem   * `[%%1]` reads `[]` for a lone caret (`claude ^^ --resume abc` typed at
rem     a prompt) and for a token that delayed expansion empties (`!`, `!!`),
rem     and the scan takes either for the end of the list. A session choice
rem     after it is then not seen, and the run is pinned beside it
rem     (`claude ! --resume abc`). The real tool still receives every argument
rem     the dispatch below passes on.
rem   * the dispatch below runs under delayed expansion, so a `!` in an
rem     argument eats text: measured with hook settings set, `claude "fix it!"`
rem     loses everything from the `!` to the `C:` of the appended --settings
rem     path, so the prompt reaches the tool with the rest of the hook path
rem     glued on and --settings is lost; unquoted, --mcp-config and
rem     --session-id are lost too. The same on main. A dispatch with
rem     delayed expansion OFF was measured (review round 12) to hand the tool
rem     arguments this scan never read, so it is not used: scan and dispatch
rem     must read the same text.
rem   * %%* sits inside the dispatch's parenthesised blocks, so an unquoted `)`
rem     in an argument closes a block early. In the pinned block the text
rem     written after %%* then aborts the batch (`) was unexpected`, exit 255,
rem     nothing run) unless an operator group follows the `)` in the
rem     arguments: `claude fix !` then a caret-escaped `)` and `&` and
rem     `(echo X`, in a batch file, runs that group, here and in the previous
rem     release alike. The :passthrough block has
rem     nothing after %%*: the real tool runs with the arguments before the
rem     `)`, and the `else` arm's `call %%TOOL%% %%*` then runs as a line of
rem     its own and re-enters this shim by name until cmd's nesting limit
rem     (`claude --resume abc x)`: about 333 runs, exit 255).
rem     A dispatch outside the parentheses (bare lines chosen by a goto) was
rem     measured (review round 12) to RUN a caret-escaped operator after a
rem     scan-ending `!` in a batch file's `claude fix it !! ^& echo X (twice)`,
rem     a spelling the block aborts on, so it is not used. The block aborts
rem     only that spelling: without the parenthesis, `claude fix it !! ^& echo
rem     X twice` runs the echo on the previous release and here alike. Quote
rem     an argument holding `)`.
set "VALUE_FLAGS= --name -n --model --fallback-model --permission-mode --permission-prompt-tool --append-system-prompt --append-system-prompt-file --system-prompt --system-prompt-file --output-format --input-format --settings --setting-sources --agent --agents --effort --max-turns --max-budget-usd --json-schema --plugin-dir --autocompact --debug-file --environment --permission-prompts --plugin-url --remote-control-session-name-prefix --system-prompt-snapshot --prefill --prefill-b64 --deep-link-cwd-b64 --thinking --thinking-display --max-thinking-tokens --task-budget --advisor --agent-name --agent-id --agent-color --agent-type --team-name --teammate-mode --parent-session-id --lead-verify-key --append-subagent-system-prompt --append-subagent-system-prompt-file --plan-mode-instructions --inherit-permission-mode --launch-model-request --watch-artifact --watch-artifact-no-autoreact --deep-link-repo --deep-link-last-fetch --resume-session-at --resume-drops-turn --rewind-files --fast-mode --workload --client-data-url --managed-settings --project-config-root --plugin-dir-no-mcp --proactivity --messaging-socket-path --sdk-url --runner-declares --session-began-as-copy --initialize-fields --instruction-dirs --forward-home-settings --attach-serve --pool --correlation-id --metadata --ref --on-branch "
set "VARIADIC_FLAGS= --add-dir --allowedTools --allowed-tools --disallowedTools --disallowed-tools --mcp-config --tools --betas --file --channels --dangerously-load-development-channels "
rem The read then strips ONE leading and ONE trailing quote, as main's %%~1
rem did (C1 holds the end character with its quotes removed, so it is empty
rem exactly when that character was a quote). A token that STILL holds a quote
rem is not an option or a choice word as Claude Code reads it: the CRT argv of
rem `"""--continue"` is `"--continue`, a prompt, and of `"""--model" -c` is a
rem prompt and then -c. Stripping every quote read those as --continue and
rem --model. So such a token becomes the plain word `quoted`: not an option,
rem not a choice, and still consumed as the VALUE a preceding value option is
rem waiting for. (A token whose quotes CRT would drop, `-"c"`, is read as that
rem word too, as main read it as `-"c`, no choice.)
set "SKIP_VALUES=0"
set "OPTS_ENDED=0"
:scan_args
if [%1]==[] goto :scan_args_done
set TOK=%1 %ARGS_END%
set "TOK=!TOK:~0,-1!"
if defined TOK set "C1=!TOK:~0,1!"
if defined TOK set "C1=!C1:"=!"
if defined TOK if not defined C1 set "TOK=!TOK:~1!"
if defined TOK set "C1=!TOK:~-1!"
if defined TOK set "C1=!C1:"=!"
if defined TOK if not defined C1 set "TOK=!TOK:~0,-1!"
if defined TOK set "TNQ=!TOK:"=!"
if defined TOK if not "!TNQ!"=="!TOK!" set "TOK=quoted"
set "IS_VALUE=0"
set "IS_OPTION=0"
if "!TOK:~0,1!"=="-" if not "!TOK!"=="-" set "IS_OPTION=1"
if "!SKIP_VALUES!"=="2" if "!IS_OPTION!"=="1" set "SKIP_VALUES=0"
if "!SKIP_VALUES!"=="2" set "IS_VALUE=1"
if "!SKIP_VALUES!"=="1" (
  set "SKIP_VALUES=0"
  set "IS_VALUE=1"
)
if "!IS_VALUE!"=="0" if "!OPTS_ENDED!"=="0" (
  if "!TOK!"=="--" set "OPTS_ENDED=1"
  if /I "!TOK!"=="--session-id" set "USER_CHOSE=1"
  if /I "!TOK!"=="--resume" set "USER_CHOSE=1"
  if /I "!TOK!"=="-r" set "USER_CHOSE=1"
  if /I "!TOK!"=="--continue" set "USER_CHOSE=1"
  if /I "!TOK!"=="-c" set "USER_CHOSE=1"
  for %%F in (!VALUE_FLAGS!) do if "!TOK!"=="%%F" set "SKIP_VALUES=1"
  for %%F in (!VARIADIC_FLAGS!) do if "!TOK!"=="%%F" set "SKIP_VALUES=2"
)
if "!IS_VALUE!"=="0" if "!OPTS_ENDED!"=="0" if "!TOK:~0,1!"=="-" if not "!TOK:~1,1!"=="-" if not "!TOK:~2!"=="" (
  set "CL_DONE=0"
  for /L %%I in (1,1,64) do if "!CL_DONE!"=="0" (
    set "CL=!TOK:~%%I,1!"
    set "CL_REST=!TOK:~%%I!"
    set "CL_DONE=1"
    if "!CL!"=="c" set "CL_DONE=0"
    if "!CL!"=="p" set "CL_DONE=0"
    if "!CL!"=="v" set "CL_DONE=0"
    if "!CL!"=="c" set "USER_CHOSE=1"
    if "!CL!"=="r" set "USER_CHOSE=1"
    if "!CL_REST!"=="n" set "SKIP_VALUES=1"
    if "!CL_REST!"=="-" set "OPTS_ENDED=1"
  )
)
if "!PREV_APF!"=="1" if defined QONTINUI_POLICY_DELIVERED_FILE if /I "!TOK!"=="!QONTINUI_POLICY_DELIVERED_FILE!" set "KEEP_POLICY_SHA=1"
set "PREV_APF=0"
if /I "!TOK!"=="--append-system-prompt-file" set "PREV_APF=1"
if /I "!TOK!"=="--system-prompt" set "REPLACEMENT_PROMPT=1"
if /I "!TOK!"=="--system-prompt-file" set "REPLACEMENT_PROMPT=1"
shift
goto :scan_args
:scan_args_done
set "C1="
set "TNQ="
set "CL="
set "CL_REST="
set "CL_DONE="

rem ---- non-session invocations are NOT classified here ----------------------
rem The exe shim and the bash shim pass `claude --version` / `claude --help` and
rem the management subcommands (`claude mcp list`) through unpinned, through
rem `non_session_invocation` in src/bin/qontinui_shim.rs, the SOURCE OF TRUTH.
rem This cmd.exe FALLBACK deliberately mirrors NEITHER half, and a test there
rem pins that it carries no such classifier. cmd splits an argument on , ; =
rem as well as blanks, so a cmd-side classifier unpins sessions Claude Code
rem reads as prompts (`claude fix,-h`, `claude x=--version`, `claude --name
rem a=-h`, or a first token `install,` / `stop;`). And a token that ends the
rem scan (`!`, a lone caret, `!x!`) hides the rest of the list from it, so a
rem second dispatch route RAN a caret-escaped operator group written after
rem such a token (`claude --version !` then an escaped `&` and `(echo X`), a
rem line the pinned block below aborts on.
rem The fallback fails toward PINNED: an info call or a management command
rem started through it gets --session-id like any run, as the previous release
rem did. The exe classifies from the CRT argv, which has neither hazard.

rem ---- spawn-time policy delivery marker -------------------------------------
rem QONTINUI_POLICY_DELIVERED_SHA says THIS claude received the policy body in
rem its system prompt, and QONTINUI_POLICY_DELIVERED_FILE names the composed
rem file it rode in. Only a claude whose argv passes THAT file to
rem --append-system-prompt-file did; an inherited marker on a nested claude
rem (bare, or with its own --append-system-prompt-file) would make the policy
rem hook skip a body that session never got. (cmd's argument parsing splits
rem `--append-system-prompt-file=x` on `=`, so the file is the token after the
rem flag in both spellings.) A REPLACEMENT prompt (--system-prompt[-file])
rem withholds it as well: whether Claude Code still applies the append file
rem beside one is not behaviourally verified. (This batch scan does not stop at
rem `--`, so a prompt token spelled like the flag also withholds it — the
rem conservative direction.)
if /I "%TOOL%"=="claude" if "%REPLACEMENT_PROMPT%"=="1" set "KEEP_POLICY_SHA=0"
if /I "%TOOL%"=="claude" if not "%KEEP_POLICY_SHA%"=="1" (
  set "QONTINUI_POLICY_DELIVERED_SHA="
  set "QONTINUI_POLICY_DELIVERED_FILE="
)

rem ---- best-effort confirmation/liveness POST (never load-bearing) ----------
if not "%USER_CHOSE%"=="1" if defined PINNED if defined QONTINUI_INSTALL_INTERCEPT_PORT (
  where curl >nul 2>nul
  if not errorlevel 1 (
    set "CWDJSON=%CD:\=\\%"
    curl -fsS --connect-timeout 3 --max-time 10 -X POST "http://127.0.0.1:%QONTINUI_INSTALL_INTERCEPT_PORT%/control/session-open" -H "Content-Type: application/json" -d "{\"terminal_id\":\"%QONTINUI_TERMINAL_ID%\",\"session_id\":\"%PINNED%\",\"source\":\"startup\",\"provider\":\"%TOOL%\",\"cwd\":\"!CWDJSON!\"}" >nul 2>nul
  )
)

rem ---- diagnostic beacon: fires on EVERY real invocation (log-only runner) ---
rem Makes "did the shim run for this terminal, will it deliver --session-id /
rem --settings?" observable in the runner logs — including the passthrough path
rem that sends no session-open. Never blocks.
if defined QONTINUI_INSTALL_INTERCEPT_PORT (
  where curl >nul 2>nul
  if not errorlevel 1 (
    set "BSET=false"
    if defined SETTINGS_ARGS set "BSET=true"
    set "BMCP=false"
    if defined MCPCFG_ARGS set "BMCP=true"
    set "BPIN=false"
    if defined PINNED set "BPIN=true"
    set "BUSR=false"
    if "%USER_CHOSE%"=="1" set "BUSR=true"
    curl -fsS --connect-timeout 3 --max-time 10 -X POST "http://127.0.0.1:%QONTINUI_INSTALL_INTERCEPT_PORT%/control/shim-beacon" -H "Content-Type: application/json" -d "{\"terminal_id\":\"%QONTINUI_TERMINAL_ID%\",\"tool\":\"%TOOL%\",\"event\":\"invoked\",\"detail\":\"user_session_id=!BUSR! settings=!BSET! mcp_config=!BMCP! pinned=!BPIN!\"}" >nul 2>nul
  )
)

set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
if "%USER_CHOSE%"=="1" goto :passthrough
if not defined PINNED goto :passthrough

rem ---- append the runner-pinned session id (+ claude --settings hook) -------
if defined REAL (
  call "%REAL%" %* %SETTINGS_ARGS% %MCPCFG_ARGS% --session-id %PINNED%
) else (
  call %TOOL% %* %SETTINGS_ARGS% %MCPCFG_ARGS% --session-id %PINNED%
)
endlocal & exit /b %ERRORLEVEL%

:passthrough
rem User chose their own session (or no pin) — still deliver the claude
rem --settings hook so a --resume/--continue confirms via SessionStart.
set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
if defined REAL (
  call "%REAL%" %* %SETTINGS_ARGS% %MCPCFG_ARGS%
) else (
  call %TOOL% %* %SETTINGS_ARGS% %MCPCFG_ARGS%
)
endlocal & exit /b %ERRORLEVEL%

rem ---- is_qontinui_shim_dir: DSKIP=1 when DENTRY is ANY qontinui shim dir ---
rem Not only our own SHIM_DIR: a PATH inherited from another runner session
rem carries THAT session's qontinui-identity-*/qontinui-shim-* dir too, and
rem resolving its shim as the "real" tool made two shims dispatch to each other
rem for ever (plan 2026-11-04-identity-shim-foreign-shim-ping-pong-and-
rem secondary-runner-pty-socket-overflow, Phase 1). The same predicate as
rem intercept_core::shim_dir::is_qontinui_shim_dir: the dir's final name starts
rem with qontinui-identity- or qontinui-shim-, or it holds the identity-build
rem marker. Trailing separators are ignored. An EMPTY entry (a doubled or
rem trailing `;`) is skipped, as the bash templates and the native stub skip
rem it: probing it would test `\<tool>.cmd` at the root of the current drive.
:is_qontinui_shim_dir
set "DSKIP=0"
if not defined DENTRY (
  set "DSKIP=1"
  exit /b 0
)
if /I "!DENTRY!"=="%SHIM_DIR%" set "DSKIP=1"
set "DTRIM=!DENTRY!"
:is_qontinui_shim_dir_trim
if not defined DTRIM exit /b 0
if "!DTRIM:~-1!"=="\" (
  set "DTRIM=!DTRIM:~0,-1!"
  goto :is_qontinui_shim_dir_trim
)
if "!DTRIM:~-1!"=="/" (
  set "DTRIM=!DTRIM:~0,-1!"
  goto :is_qontinui_shim_dir_trim
)
rem A drive root (C:\ trimmed to C:) has no final name; %%~nx of C: would
rem name the CURRENT directory on that drive instead.
if "!DTRIM:~1!"==":" goto :is_qontinui_shim_dir_marker
set "DNAME="
for %%N in ("!DTRIM!") do set "DNAME=%%~nxN"
if /I "!DNAME:~0,18!"=="qontinui-identity-" set "DSKIP=1"
if /I "!DNAME:~0,14!"=="qontinui-shim-" set "DSKIP=1"
:is_qontinui_shim_dir_marker
if exist "!DTRIM!\.qontinui-identity-build" set "DSKIP=1"
exit /b 0
