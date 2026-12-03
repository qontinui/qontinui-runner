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
rem   * DON'T DOUBLE-PIN: user already chose a session (--session-id, --resume,
rem     --continue, --from-pr, ...) -> passthrough.
rem
rem Placeholders:
rem   @@TOOL@@      the wrapped provider program name (claude/gemini)
rem   @@SHIM_DIR@@  absolute path of this shim's own bin dir

set "TOOL=@@TOOL@@"
set "SHIM_DIR=@@SHIM_DIR@@"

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
set "REPLACEMENT_PROMPT=0"
set "CAPTURE_FAILED=0"
set "SUBCOMMAND=0"
rem The scan reads the RAW command line, not the numbered arguments: cmd splits
rem those on = , ; as well as spaces, so an unquoted `--name a=-c` used to
rem leave a session-looking `-c` behind. The line is captured WITHOUT parsing
rem it as commands: echo is turned on and a REM line carrying the arguments is
rem echoed into a file in a fresh temp dir (REM never runs & | < > and the
rem echo never re-expands), then read back with delayed expansion OFF (so !
rem survives) and walked in a NESTED setlocal that only hands the 0/1 flags
rem back. A plain `set RAW=...` of the arguments would RUN an unquoted & | < >
rem that reaches them (`claude --name a^&calc` typed in cmd), and the exec
rem lines below (`call ... REAL ...`) still carry that same exposure, which
rem predates this scan. If the capture fails (no usable temp dir, or an output
rem the shape check refuses) the shim fails open: it treats the session as
rem chosen, adds no pin, and reports capture_failed=true in its beacon. The walk splits on space and tab outside double quotes
rem and drops the quotes, the subset of the CommandLineToArgvW rule claude's
rem runtime applies to the same string. Residual: backslash-quote escapes are
rem not modelled, so a value holding a literal quote can split differently
rem here than in claude; CMD_SPLIT_RESIDUAL_CASES in src/claude_env.rs pins
rem the known rows. The harmful direction is a quoted value hiding a real
rem choice (`--name "q\"x y" -c` reads no -c here): the pin then lands
rem beside -c and claude refuses to start.
rem The VALUE of a single-value Claude Code option is not a session choice
rem (--name --resume, --model -c), so it is skipped, even when it is --.
rem Optional-value and variadic options are not modelled: commander gives
rem them only tokens that are NOT options, and every session choice is an
rem option, so they cannot hide one. Nothing after a bare -- is a choice.
rem VALUE_FLAGS and CHOICE_FLAGS are the Rust CLAUDE_VALUE_FLAGS and
rem CLAUDE_SESSION_CHOICE_FLAGS in src/claude_env.rs, and a test there pins
rem them together: keep each on its one `set` line, space-separated, with a
rem space after = and before the quote. The inline --flag=value choices are
rem one `!TOK:~0,N!` line each (CLAUDE_SESSION_CHOICE_INLINE_PREFIXES); the
rem same test checks that N is the prefix's length.
setlocal DisableDelayedExpansion
rem The capture dir lives in an EXISTING TEMP (else TMP) dir, never at a drive
rem root and never by md creating a parent chain. Its name mixes the time to
rem the centisecond with two RANDOM values (seeded per second, so concurrent shims
rem share that sequence), and md is atomic: only a dir THIS run created is
rem written to and removed. 20 failed md's leave ARGV_DIR unset: fail open.
set "ARGV_DIR="
set "ARGV_BASE="
if defined TEMP if exist "%TEMP%\" set "ARGV_BASE=%TEMP%"
if not defined ARGV_BASE if defined TMP if exist "%TMP%\" set "ARGV_BASE=%TMP%"
if not defined ARGV_BASE goto :scan_argv_read
set "ARGV_STAMP=%TIME: =0%"
set "ARGV_STAMP=%ARGV_STAMP::=%"
set "ARGV_STAMP=%ARGV_STAMP:,=%"
set "ARGV_STAMP=%ARGV_STAMP:.=%"
set "ARGV_TRIES=0"
:scan_argv_dir
set /a ARGV_TRIES+=1
if %ARGV_TRIES% GTR 20 goto :scan_argv_read
set "ARGV_TRY=%ARGV_BASE%\qontinui-shim-argv-%ARGV_STAMP%-%RANDOM%-%RANDOM%"
md "%ARGV_TRY%" 2>nul || goto :scan_argv_dir
set "ARGV_DIR=%ARGV_TRY%"
rem The leading `# ` keeps a first argument of /? from being REM's own /?.
set "prompt=#"
(
  @echo on
  @for %%a in (1) do (
    rem # %*#
  )
) >"%ARGV_DIR%\argv.txt"
@echo off
:scan_argv_read
set "RAWLINE="
if defined ARGV_DIR for /f "usebackq delims=" %%L in ("%ARGV_DIR%\argv.txt") do set "RAWLINE=%%L"
if defined ARGV_DIR rd /s /q "%ARGV_DIR%" 2>nul
setlocal EnableDelayedExpansion
rem The echoed line is `#(rem # <arguments># ) `; anything else is a failure.
set "CAPTURED=0"
set "RAW="
if defined RAWLINE if "!RAWLINE:~0,8!"=="#(rem # " if "!RAWLINE:~-4!"=="# ) " set "CAPTURED=1"
if "!CAPTURED!"=="1" set "RAW=!RAWLINE:~8,-4!"
set "VALUE_FLAGS= --name -n --model --fallback-model --permission-mode --permission-prompt-tool --append-system-prompt --append-system-prompt-file --system-prompt --system-prompt-file --output-format --input-format --settings --setting-sources --agent --agents --effort --max-turns --max-budget-usd --json-schema --plugin-dir --autocompact --debug-file --environment --permission-prompts --plugin-url --remote-control-session-name-prefix --system-prompt-snapshot "
set "CHOICE_FLAGS= --session-id --resume -r --continue -c --from-pr --teleport --cloud "
rem SUBCOMMANDS is the Rust CLAUDE_SUBCOMMANDS (same one-line layout, pinned by
rem the same test). Only the FIRST token is compared: a claude subcommand
rem (`claude mcp list`) rejects --settings, --mcp-config and --session-id, so
rem none may be appended (the .bash shim and the native shim do the same).
set "SUBCOMMANDS= agents attach auth auto-mode doctor gateway import install logs mcp plugin plugins purge respawn rm setup-token stop kill ultrareview update upgrade "
set "FIRST_TOK=0"
set Q=^"
set "TB=	"
set "TOK="
set "HAS_TOK=0"
set "IN_QUOTES=0"
set "SKIP_VALUE=0"
set "OPTS_ENDED=0"
set "PREV_APF=0"
rem Length of RAW minus one (binary search), so the walk below is one
rem parenthesized FOR /L block: a goto per character costs ~2 ms each.
set "RAW_LEN=0"
set "LEN_REST=!RAW!"
if defined RAW for %%P in (4096 2048 1024 512 256 128 64 32 16 8 4 2 1) do (
  if not "!LEN_REST:~%%P,1!"=="" (
    set "LEN_REST=!LEN_REST:~%%P!"
    set /a "RAW_LEN+=%%P"
  )
)
if defined RAW set /a "RAW_LEN+=1"
rem One pass more than RAW's length: the last C is empty and ends the token.
for /L %%I in (0,1,!RAW_LEN!) do (
  set "C=!RAW:~%%I,1!"
  set "SPLIT=0"
  if not defined C (
    set "SPLIT=1"
  ) else if !C!==!Q! (
    set /a "IN_QUOTES=1-IN_QUOTES"
    set "HAS_TOK=1"
  ) else if "!IN_QUOTES!!C!"=="0 " (
    set "SPLIT=1"
  ) else if "!IN_QUOTES!!C!"=="0!TB!" (
    set "SPLIT=1"
  ) else (
    set "TOK=!TOK!!C!"
    set "HAS_TOK=1"
  )
  if "!SPLIT!!HAS_TOK!"=="11" (
    if "!FIRST_TOK!"=="0" (
      set "FIRST_TOK=1"
      for %%F in (!SUBCOMMANDS!) do if "!TOK!"=="%%F" set "SUBCOMMAND=1"
    )
    set "IS_VALUE=0"
    if "!SKIP_VALUE!"=="1" (
      set "SKIP_VALUE=0"
      set "IS_VALUE=1"
    )
    if "!IS_VALUE!"=="0" if "!OPTS_ENDED!"=="0" (
      if "!TOK!"=="--" set "OPTS_ENDED=1"
      for %%F in (!CHOICE_FLAGS!) do if /I "!TOK!"=="%%F" set "USER_CHOSE=1"
      if /I "!TOK:~0,13!"=="--session-id=" set "USER_CHOSE=1"
      if /I "!TOK:~0,9!"=="--resume=" set "USER_CHOSE=1"
      if /I "!TOK:~0,10!"=="--from-pr=" set "USER_CHOSE=1"
      if /I "!TOK:~0,11!"=="--teleport=" set "USER_CHOSE=1"
      if /I "!TOK:~0,8!"=="--cloud=" set "USER_CHOSE=1"
      for %%F in (!VALUE_FLAGS!) do if "!TOK!"=="%%F" set "SKIP_VALUE=1"
    )
    rem Policy-delivery and replacement-prompt flags, both spellings.
    if "!PREV_APF!"=="1" if defined QONTINUI_POLICY_DELIVERED_FILE if /I "!TOK!"=="!QONTINUI_POLICY_DELIVERED_FILE!" set "KEEP_POLICY_SHA=1"
    set "PREV_APF=0"
    if /I "!TOK!"=="--append-system-prompt-file" set "PREV_APF=1"
    if /I "!TOK:~0,28!"=="--append-system-prompt-file=" if defined QONTINUI_POLICY_DELIVERED_FILE if /I "!TOK:~28!"=="!QONTINUI_POLICY_DELIVERED_FILE!" set "KEEP_POLICY_SHA=1"
    if /I "!TOK!"=="--system-prompt" set "REPLACEMENT_PROMPT=1"
    if /I "!TOK!"=="--system-prompt-file" set "REPLACEMENT_PROMPT=1"
    if /I "!TOK:~0,16!"=="--system-prompt=" set "REPLACEMENT_PROMPT=1"
    if /I "!TOK:~0,21!"=="--system-prompt-file=" set "REPLACEMENT_PROMPT=1"
    set "TOK="
    set "HAS_TOK=0"
  )
)
if "!CAPTURED!"=="0" (
  set "USER_CHOSE=1"
  set "KEEP_POLICY_SHA=0"
  set "CAPTURE_FAILED=1"
)
rem :scan_args_done below is the slice anchor of the scan tests in
rem src/claude_env.rs (they extract from set "USER_CHOSE=0" to it): keep it.
endlocal & endlocal & set "USER_CHOSE=%USER_CHOSE%" & set "KEEP_POLICY_SHA=%KEEP_POLICY_SHA%" & set "REPLACEMENT_PROMPT=%REPLACEMENT_PROMPT%" & set "CAPTURE_FAILED=%CAPTURE_FAILED%" & set "SUBCOMMAND=%SUBCOMMAND%"
:scan_args_done
rem Only claude's subcommands are listed; any other tool never takes that path.
if /I not "%TOOL%"=="claude" set "SUBCOMMAND=0"

rem ---- spawn-time policy delivery marker -------------------------------------
rem QONTINUI_POLICY_DELIVERED_SHA says THIS claude received the policy body in
rem its system prompt, and QONTINUI_POLICY_DELIVERED_FILE names the composed
rem file it rode in. Only a claude whose argv passes THAT file to
rem --append-system-prompt-file did; an inherited marker on a nested claude
rem (bare, or with its own --append-system-prompt-file) would make the policy
rem hook skip a body that session never got. The scan above checks both
rem spellings: `--append-system-prompt-file x` and `--append-system-prompt-file=x`.
rem A REPLACEMENT prompt (--system-prompt[-file], either spelling) withholds it
rem as well: whether Claude Code still applies the append file beside one is
rem not behaviourally verified. (This batch scan does not stop at `--`, so a
rem prompt token spelled like the flag also withholds it — the conservative
rem direction.)
if /I "%TOOL%"=="claude" if "%REPLACEMENT_PROMPT%"=="1" set "KEEP_POLICY_SHA=0"
if /I "%TOOL%"=="claude" if not "%KEEP_POLICY_SHA%"=="1" (
  set "QONTINUI_POLICY_DELIVERED_SHA="
  set "QONTINUI_POLICY_DELIVERED_FILE="
)

rem ---- best-effort confirmation/liveness POST (never load-bearing) ----------
if not "%SUBCOMMAND%"=="1" if not "%USER_CHOSE%"=="1" if defined PINNED if defined QONTINUI_INSTALL_INTERCEPT_PORT (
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
    set "BCAP=false"
    if "%CAPTURE_FAILED%"=="1" set "BCAP=true"
    set "BSUB=false"
    if "%SUBCOMMAND%"=="1" set "BSUB=true"
    curl -fsS --connect-timeout 3 --max-time 10 -X POST "http://127.0.0.1:%QONTINUI_INSTALL_INTERCEPT_PORT%/control/shim-beacon" -H "Content-Type: application/json" -d "{\"terminal_id\":\"%QONTINUI_TERMINAL_ID%\",\"tool\":\"%TOOL%\",\"event\":\"invoked\",\"detail\":\"user_session_id=!BUSR! settings=!BSET! mcp_config=!BMCP! pinned=!BPIN! capture_failed=!BCAP! subcommand=!BSUB!\"}" >nul 2>nul
  )
)

set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
rem A claude SUBCOMMAND (`claude mcp list`) is no session and rejects every
rem flag below: forward argv untouched, append nothing.
if "%SUBCOMMAND%"=="1" goto :forward_bare
if "%USER_CHOSE%"=="1" goto :passthrough
if not defined PINNED goto :passthrough

rem ---- append the runner-pinned session id (+ claude --settings hook) -------
rem The forwards below run the target DIRECTLY, with delayed expansion OFF and
rem no CALL, and each is its own line (no parenthesized block, which an
rem unquoted `)` in the arguments would end early). CALL re-scans its arguments:
rem it ate `!` (delayed expansion was on), doubled `^` inside quotes and
rem answered `/?` with CALL's own help instead of reaching claude. A target that
rem is a .cmd/.bat never returns here without CALL, which is fine: nothing runs
rem after it, and its exit code becomes this script's. A .exe returns, and the
rem `exit /b` carries its code.
setlocal DisableDelayedExpansion
if not defined REAL goto :forward_pin_by_name
"%REAL%" %* %SETTINGS_ARGS% %MCPCFG_ARGS% --session-id %PINNED%
endlocal & endlocal & exit /b %ERRORLEVEL%
:forward_pin_by_name
%TOOL% %* %SETTINGS_ARGS% %MCPCFG_ARGS% --session-id %PINNED%
endlocal & endlocal & exit /b %ERRORLEVEL%

:passthrough
rem User chose their own session (or no pin) — still deliver the claude
rem --settings hook so a --resume/--continue confirms via SessionStart.
set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
setlocal DisableDelayedExpansion
if not defined REAL goto :passthrough_by_name
"%REAL%" %* %SETTINGS_ARGS% %MCPCFG_ARGS%
endlocal & endlocal & exit /b %ERRORLEVEL%
:passthrough_by_name
%TOOL% %* %SETTINGS_ARGS% %MCPCFG_ARGS%
endlocal & endlocal & exit /b %ERRORLEVEL%

:forward_bare
set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
setlocal DisableDelayedExpansion
if not defined REAL goto :forward_bare_by_name
"%REAL%" %*
endlocal & endlocal & exit /b %ERRORLEVEL%
:forward_bare_by_name
%TOOL% %*
endlocal & endlocal & exit /b %ERRORLEVEL%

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
