@echo off
setlocal EnableDelayedExpansion
rem qontinui session-restore IDENTITY shim (Windows cmd / PowerShell).
rem
rem Always-on (NOT gated by QONTINUI_INSTALL_INTERCEPT_ENABLED — the out-of-box
rem session-restore guarantee, plan SECTION 3b). TEMPLATE materialized
rem per-terminal by the runner; the runner substitutes the @@...@@ placeholders.
rem Do NOT run it raw.
rem
rem Job: append --session-id %QONTINUI_PINNED_SESSION_ID% to a hand-started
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

rem ---- resolve the REAL provider: first PATH match outside every shim dir --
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
rem Every runner shim dir is skipped, not only SHIM_DIR: the dir itself by
rem string, and any qontinui-identity-* / qontinui-shim-* dir by name, such as
rem one an older runner build prepended for an outer pane. Two such dirs on one
rem PATH resolve each other's %TOOL%.cmd and CALL back and forth until cmd's
rem recursion limit; no real tool ever lives in one.
:resolve_real
for %%X in (cmd exe bat) do (
  if not defined REAL (
    for %%D in ("%PATH:;=" "%") do (
      if not defined REAL (
        set "DENTRY=%%~D"
        set "DSKIP=0"
        if /I "!DENTRY!"=="%SHIM_DIR%" set "DSKIP=1"
        set "DBASE="
        set "DTRIM=!DENTRY!"
        if defined DTRIM for %%B in ("!DTRIM!\.") do set "DBASE=%%~nxB"
        if defined DBASE if /I "!DBASE:~0,18!"=="qontinui-identity-" set "DSKIP=1"
        if defined DBASE if /I "!DBASE:~0,14!"=="qontinui-shim-" set "DSKIP=1"
        if "!DSKIP!"=="0" (
          if exist "!DENTRY!\%TOOL%.%%X" set "REAL=!DENTRY!\%TOOL%.%%X"
        )
      )
    )
  )
)
if defined REAL goto :resolved
if !RESOLVE_TRIES! GEQ !RESOLVE_WAIT! goto :unresolved
if "!RESOLVE_TRIES!"=="0" >&2 echo qontinui shim: !TOOL! not found on PATH ^(excluding the runner's qontinui-identity-* and qontinui-shim-* dirs, this one being !SHIM_DIR!^); waiting up to !RESOLVE_WAIT!s for it to reappear ^(a package-manager reinstall briefly removes it^)
set /a RESOLVE_TRIES+=1
ping -n 2 127.0.0.1 >nul 2>nul
goto :resolve_real
:unresolved
rem Whatever answers the bare-name dispatch below may be this very shim (cmd
rem searches the shim dir again); it must not wait a second time.
set "QONTINUI_SHIM_RESOLVE_WAIT_SECS=0"
>&2 echo qontinui shim: the real !TOOL! was not found on PATH after waiting !RESOLVE_WAIT!s; falling back to PATH dispatch. PATH searched ^(excluding the runner's qontinui-identity-* and qontinui-shim-* dirs, this one being !SHIM_DIR!^): !PATH!
rem Already nested (guard set) and still unresolved: a by-name dispatch could
rem only re-enter a shim of ours. Command-not-found instead of recursing.
if "%QONTINUI_INSTALL_INTERCEPT_GUARD%"=="1" (
  endlocal
  exit /b 127
)
:resolved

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
rem The ONE parse of the argument list. It also reads a non-session invocation
rem (NS_*, below), so nothing between it and the dispatch expands %* or a bare
rem %1: an operator the caller caret-escaped without quoting
rem (`claude a^&echo X`) reaches %* with its caret gone, and a second
rem expansion would be a second place for it to run (round-5 and round-6
rem reviews). The dispatch's own %* (under CALL, at the end) is safe only
rem because this FOR aborts the batch first on such an operator. A FOR
rem variable is substituted after the line is parsed, so its text is never
rem read as an operator; the IN set `(%*)` itself is not, which is why the
rem body must stay free of parentheses (next comment).
set "USER_CHOSE=0"
set "KEEP_POLICY_SHA=0"
set "PREV_APF=0"
set "REPLACEMENT_PROMPT=0"
set "NON_SESSION=0"
set "NS_FIRST=1"
set "NS_DD=0"
set "NS_FIRST_TOK="
rem The loop body below must stay free of parentheses: an argument list with
rem an ODD number of quotes leaves this IN set open, cmd then closes it at the
rem first unquoted `)` in the body, and the scan silently never runs (so a
rem `--resume` went unseen and a second --session-id was appended; round-7
rem review A1). With no `)` in the body the batch aborts instead, as before.
for %%A in (%*) do (
  set "TOK=%%~A"
  set "NS_TOK=%%A"
  if defined NS_TOK set "NS_TOK=!NS_TOK:"=!"
  if "!NS_FIRST!"=="1" set "NS_FIRST_TOK=!NS_TOK!"
  set "NS_FIRST=0"
  if "!NS_TOK!"=="--" set "NS_DD=1"
  if "!NS_DD!"=="0" if "!NS_TOK!"=="--version" set "NON_SESSION=1"
  if "!NS_DD!"=="0" if "!NS_TOK!"=="-v" set "NON_SESSION=1"
  if "!NS_DD!"=="0" if "!NS_TOK!"=="--help" set "NON_SESSION=1"
  if "!NS_DD!"=="0" if "!NS_TOK!"=="-h" set "NON_SESSION=1"
  if /I "!TOK!"=="--session-id" set "USER_CHOSE=1"
  if /I "!TOK!"=="--resume" set "USER_CHOSE=1"
  if /I "!TOK!"=="-r" set "USER_CHOSE=1"
  if /I "!TOK!"=="resume" set "USER_CHOSE=1"
  if /I "!TOK!"=="--continue" set "USER_CHOSE=1"
  if /I "!TOK!"=="-c" set "USER_CHOSE=1"
  if "!PREV_APF!"=="1" if defined QONTINUI_POLICY_DELIVERED_FILE if /I "!TOK!"=="!QONTINUI_POLICY_DELIVERED_FILE!" set "KEEP_POLICY_SHA=1"
  set "PREV_APF=0"
  if /I "!TOK!"=="--append-system-prompt-file" set "PREV_APF=1"
  if /I "!TOK!"=="--system-prompt" set "REPLACEMENT_PROMPT=1"
  if /I "!TOK!"=="--system-prompt-file" set "REPLACEMENT_PROMPT=1"
)

for %%S in (mcp doctor update upgrade install setup-token plugin plugins auth auto-mode agents logs rm stop kill purge import project) do if "!NS_FIRST_TOK!"=="%%S" set "NON_SESSION=1"

rem ---- non-session invocation: the same pure passthrough --------------------
rem claude --version / --help / a management subcommand (claude mcp list) is
rem NOT a session, so it gets no --settings / --mcp-config / --session-id and
rem no session-open, and it drops the inherited policy-delivered marker (see
rem below). Read in the scan above: the first argument against the subcommand
rem list, and every argument before a `--` (what follows is a prompt) against
rem the version/help flags, its quotes stripped as the CRT argv parser reads
rem `"--ver"sion`. Mirrors `non_session_invocation` in
rem src/bin/qontinui_shim.rs, the SOURCE OF TRUTH for both lists; keep the
rem three surfaces in step. Exact case: Claude Code's own lookup is exact, so
rem `claude Update the README` is a PROMPT. Known divergences, all from reading
rem the arguments through FOR (a bare %1 would be a second expansion, above):
rem FOR splits on `=`, `,` and `;` (`--model=-v`, `fix,-h`, `-p;-h`,
rem `mcp=x`), drops a `*`/`?` token that matches no file (`"why?" mcp`), and
rem delayed expansion strips `!` (`"update!"`); each passes through unpinned
rem here only. Accepted: a miss costs one unpinned session, never an injection.
if /I "%TOOL%"=="claude" if "%NON_SESSION%"=="1" (
  set "SETTINGS_ARGS="
  set "MCPCFG_ARGS="
  set "QONTINUI_POLICY_DELIVERED_SHA="
  set "QONTINUI_POLICY_DELIVERED_FILE="
  goto :passthrough
)

rem ---- spawn-time policy delivery marker -------------------------------------
rem QONTINUI_POLICY_DELIVERED_SHA says THIS claude received the policy body in
rem its system prompt, and QONTINUI_POLICY_DELIVERED_FILE names the composed
rem file it rode in. Only a claude whose argv passes THAT file to
rem --append-system-prompt-file did; an inherited marker on a nested claude
rem (bare, or with its own --append-system-prompt-file) would make the policy
rem hook skip a body that session never got. (The `for` above splits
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
rem Delayed expansion OFF for the dispatch: under it a `!` in an argument is
rem stripped, or pairs with a later `!` and swallows the text between, so
rem `claude "fix it!"` lost its `!` and fused with the appended args (round-7
rem review A3). Everything below is %-expanded.
setlocal DisableDelayedExpansion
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
setlocal DisableDelayedExpansion
if defined REAL (
  call "%REAL%" %* %SETTINGS_ARGS% %MCPCFG_ARGS%
) else (
  call %TOOL% %* %SETTINGS_ARGS% %MCPCFG_ARGS%
)
endlocal & exit /b %ERRORLEVEL%
