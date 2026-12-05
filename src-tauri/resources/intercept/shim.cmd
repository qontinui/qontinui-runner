@echo off
setlocal EnableDelayedExpansion
rem qontinui install-interception shim (Windows cmd / PowerShell).
rem
rem TEMPLATE materialized per-terminal by the runner. The runner substitutes
rem the @@...@@ placeholders at write time; do NOT run it raw.
rem
rem Hard invariants (plan SECTION 6):
rem   * FAIL-OPEN: any runner-contact failure -> run the REAL tool unchanged.
rem   * TRANSPARENT: stdio is inherited; the agent sees the real exit code.
rem   * ZERO-OVERHEAD non-install: non-install verbs run the real tool with no
rem     runner round-trip.
rem   * RECURSION-GUARD: QONTINUI_INSTALL_INTERCEPT_GUARD=1 already set -> pure
rem     passthrough.
rem
rem Placeholders:
rem   @@TOOL@@           the shadowed program name (npm/npx/pnpm/yarn/cargo/pip/pip3)
rem   @@PM_WIRE_NAME@@   the wire package_manager (npx->npm, pip3->pip)
rem   @@SHIM_DIR@@       absolute path of this shim's own bin dir (skipped in
rem                      the real-tool PATH scan)
rem   @@INSTALL_VERBS@@  space-separated install-shaped verbs
rem
rem KNOWN GAP: cargo/pip/pip3 ship as <name>.exe, which a .cmd cannot shadow
rem (.EXE precedes .CMD in PATHEXT). Under PowerShell/cmd those three are NOT
rem intercepted by this .cmd; the extensionless Git-Bash shim covers them. npx
rem and npx-family classify is coarse here too (see note below).

set "TOOL=@@TOOL@@"
set "PM_WIRE_NAME=@@PM_WIRE_NAME@@"
set "SHIM_DIR=@@SHIM_DIR@@"
set "INSTALL_VERBS=@@INSTALL_VERBS@@"
set "NEVER_GATE=@@NEVER_GATE@@"
set "MODE=%QONTINUI_INSTALL_INTERCEPT_MODE%"
if not defined MODE set "MODE=observe"
set "OVERRIDE=%QONTINUI_INSTALL_OVERRIDE%"

rem ---- resolve the REAL tool: first PATH match not inside SHIM_DIR ----------
set "REAL="
for %%E in (%TOOL%.cmd %TOOL%.exe %TOOL%.bat) do (
  for %%P in ("%%~$PATH:E") do rem noop
)
rem Robust scan: walk PATH entries, skip SHIM_DIR, take first existing
rem TOOL.cmd/TOOL.exe/TOOL.bat.
rem Bounded wait on a MISS (same rule as the bash shim and qontinui-shim.exe):
rem a package manager reinstalling the tool (npm's reify renames the bin aside)
rem leaves it on NO PATH entry for a second or two, and one scan inside that
rem window used to fall straight through to a `not found`. Re-scan about once a
rem second for up to QONTINUI_SHIM_RESOLVE_WAIT_SECS (default 3; 0 disables).
rem A hit never waits; the only output added is on STDERR, on the miss path.
rem 3 s here, not the identity shim's 10: probing an install tool that is not
rem installed is common, and every such probe pays the whole wait.
set "RESOLVE_WAIT=%QONTINUI_SHIM_RESOLVE_WAIT_SECS%"
if not defined RESOLVE_WAIT set "RESOLVE_WAIT=3"
rem Non-numeric (or signed/octal-looking) -> the default. No pipe: a piped
rem command runs in a child cmd without delayed expansion.
set "RW_NUM="
set /a "RW_NUM=RESOLVE_WAIT" >nul 2>nul
if not "%RW_NUM%"=="%RESOLVE_WAIT%" set "RESOLVE_WAIT=3"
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

rem ---- recursion guard -----------------------------------------------------
if "%QONTINUI_INSTALL_INTERCEPT_GUARD%"=="1" goto :passthrough

rem ---- classify: first non-flag token is the verb --------------------------
rem KNOWN LIMITATIONS of this walk and of the dispatch below (kept as in the
rem previous release on purpose; each one fails closed or matches it):
rem   * %%* sits inside the for set's parentheses, so an unquoted `)` in an
rem     argument (`npm run build)`) closes the set early and cmd aborts the
rem     whole batch with `) was unexpected`: nothing runs, the exit code is 255.
rem     A caret-escaped command separator that reached %%* bare aborts it
rem     the same way.
rem   * a for set treats a token holding * or ? as a file pattern and drops it
rem     when no file matches; that changes only which token is read as the
rem     verb, never what is dispatched.
rem   * delayed expansion strips `!` from TOK and, because the dispatch below
rem     runs under the same delayed expansion, from the dispatched arguments
rem     too (`npm run "build!"` reaches npm as `"build"`). The walk and the
rem     dispatch must read the same text: a dispatch with delayed expansion
rem     OFF was measured (review round 12) to classify
rem     `npm --message=! install --message=! left-pad` by the verb `left-pad`
rem     and then hand npm an install the gate never saw.
rem   * the recursion guard skips this walk, so on a nested call an unquoted
rem     `)` reaches the :passthrough block, closes it early, and its `else`
rem     arm's `call %%TOOL%% %%*` then runs as a line of its own: npm runs
rem     with the arguments before the `)` and the shim re-enters itself by
rem     name until cmd's nesting limit (about 333 runs, exit 255).
rem Every rewrite of this walk tried so far failed a differential test
rem against this one: a look-ahead on a quoted %%~1 ran argument text as
rem commands, and a SHIFT walk over a bare %%1 let an install run UNGATED
rem (measured: no argument text ran, but the gate never saw the install). So
rem do not rewrite it without a differential test against this one. VERB is compared through delayed expansion only (!VERB!), which never
rem parses a value as command text: a percent-expanded VERB inside the for
rem body below ran the text of an argument such as x"=="x" echo y ... as
rem commands.
set "VERB="
for %%A in (%*) do (
  if not defined VERB (
    set "TOK=%%~A"
    set "FC=!TOK:~0,1!"
    if not "!FC!"=="-" set "VERB=!TOK!"
  )
)

rem The verb is compared without its quotes, as the real tool's argv reads it
rem (`"in"stall` and `""install` reach npm as install). The percent-expanded
rem compare this replaced aborted the batch on such a verb, so a delayed one
rem that kept the quotes would have let those run ungated.
if defined VERB set "VERB=!VERB:"=!"
set "IS_INSTALL=0"
for %%V in (%INSTALL_VERBS%) do (
  if /I "!VERB!"=="%%V" set "IS_INSTALL=1"
)

if "%IS_INSTALL%"=="0" goto :passthrough

rem ---- install-shaped: best-effort pre-call, run real tool, post-call ------
rem The .cmd variant does NOT parse package specifics (that lives in the bash
rem payload, which agent terminals predominantly use). It still declares an
rem observe pre/post pass with empty packages so an install typed under
rem cmd/PowerShell is at least signature-visible, and ALWAYS runs the real
rem tool (observe mode, fail-open). Known gaps under cmd: no per-package parse,
rem no dev flag, and the npx detection is coarse (npx's verb is the package
rem name, not in INSTALL_VERBS, so npx classifies as passthrough here). The
rem wire package_manager is PM_WIRE_NAME (npx->npm, pip3->pip).
rem Override path: QONTINUI_INSTALL_OVERRIDE=1 -> override_escalation:true on
rem the pre-call (producer records +overridden), still run the real tool.
set "OVERRIDE_JSON=false"
if "%OVERRIDE%"=="1" set "OVERRIDE_JSON=true"

set "CORR="
set "GATE="
set "PWDJSON=%CD:\=\\%"
rem FAIL-OPEN one-time notice (plan §4 Phase 4): emitted at most once, ONLY on the
rem pre-call failure path (absent PORT / no curl / empty response) — never on the
rem post-call. A single shim process makes <=1 pre-call.
if not defined QONTINUI_INSTALL_INTERCEPT_PORT (
  >&2 echo qontinui: install interception unavailable -- running normally
) else (
  where curl >nul 2>nul
  if errorlevel 1 (
    >&2 echo qontinui: install interception unavailable -- running normally
  ) else (
    rem Pre-call: SHORT connect timeout (3s); bounded total (20s).
    for /f "usebackq delims=" %%R in (`curl -fsS --connect-timeout 3 --max-time 20 -X POST "http://127.0.0.1:%QONTINUI_INSTALL_INTERCEPT_PORT%/install-effects/run" -H "Content-Type: application/json" -d "{\"mode\":\"intercept\",\"repo_path\":\"!PWDJSON!\",\"package_manager\":\"%PM_WIRE_NAME%\",\"packages\":[],\"dev\":false,\"override_escalation\":%OVERRIDE_JSON%}" 2^>nul`) do (
      set "PRERESP=%%R"
    )
    if defined PRERESP (
      for /f "tokens=2 delims=:," %%C in ('echo !PRERESP! ^| findstr /C:"correlation_id"') do (
        set "CORR=%%~C"
        set "CORR=!CORR:"=!"
        set "CORR=!CORR: =!"
      )
      rem Robust gate-field check: the producer controls the response shape and
      rem serializes "gate":"escalate" — a substring find is sufficient.
      echo !PRERESP! | findstr /C:"\"gate\":\"escalate\"" >nul 2>nul
      if not errorlevel 1 set "GATE=escalate"
    ) else (
      rem connect-refused / timeout / non-2xx / empty -> fail open once.
      >&2 echo qontinui: install interception unavailable -- running normally
    )
  )
)

rem ---- GATE DECISION (Phase 3) -------------------------------------------
rem BLOCK iff MODE==gate AND GATE==escalate AND OVERRIDE!=1 AND NOT a never-gate
rem tool. (The .cmd variant declares empty packages, so lockfile-only is implied
rem for the coarse path; the bash shim owns the precise per-package gate.) A
rem block prints a simplified blocked message to STDERR + exit 1, no real tool.
rem The exit line is `endlocal & exit /b 1` with a BARE `&`: written
rem `endlocal ^& exit /b 1`, the caret made `& exit /b 1` mere arguments to
rem endlocal, which ignores them, so the shim fell through to the dispatch and
rem ran the blocked install. The classification walk above has already
rem aborted the batch on any argument list whose operators would act here.
if /I "%MODE%"=="gate" if "%GATE%"=="escalate" if not "%OVERRIDE%"=="1" if not "%NEVER_GATE%"=="1" (
  >&2 echo Warning: qontinui: this install is predicted RISKY and was blocked.
  >&2 echo   risks: see runner log ^(predicted escalation^)
  >&2 echo   To override ^(record an audited +overridden install^), re-run with:
  >&2 echo       set QONTINUI_INSTALL_OVERRIDE=1 ^&^& %TOOL% %*
  endlocal & exit /b 1
)

set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
if defined REAL (
  call "%REAL%" %*
) else (
  call %TOOL% %*
)
set "RC=%ERRORLEVEL%"

if defined CORR if defined QONTINUI_INSTALL_INTERCEPT_PORT (
  where curl >nul 2>nul
  if not errorlevel 1 (
    curl -fsS --max-time 30 --connect-timeout 3 -X POST "http://127.0.0.1:%QONTINUI_INSTALL_INTERCEPT_PORT%/install-effects/observe-verify" -H "Content-Type: application/json" -d "{\"correlation_id\":\"!CORR!\",\"install_exit_code\":!RC!}" >nul 2>nul
  )
)

endlocal & exit /b %RC%

:passthrough
set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
if defined REAL (
  call "%REAL%" %*
) else (
  call %TOOL% %*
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
