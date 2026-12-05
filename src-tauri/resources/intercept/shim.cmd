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
rem     passthrough, after the same capture and operator check as any run.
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
set /a RESOLVE_TRIES-=-1
%SystemRoot%\System32\PING.EXE -n 2 127.0.0.1 >nul 2>nul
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
rem A nested call (the guard already set) is still captured and checked
rem below, and then passed through without the install path (review 24 A1:
rem its old plain `"%%REAL%%" %%*` line handed a .cmd tool text that line had
rem already unescaped once).
set "QSHIM_NESTED=0"
if "%QONTINUI_INSTALL_INTERCEPT_GUARD%"=="1" set "QSHIM_NESTED=1"

rem ---- classify: first non-flag token is the verb --------------------------
rem The walk reads the arguments as the dispatch below hands them over: by
rem the SAME CALL (`call :classify_capture %%%%*`, doubled so CALL inserts
rem them once), with delayed expansion OFF on both. The CALL'd subroutine
rem echoes them as one REM line into a file, which is read back and walked
rem character by character. Nothing here puts the argument text on a line
rem that runs: no FOR set, no IF, no `%%*` but in the two CALLs.
rem   * the split follows the C runtime the tool's argv comes from: a blank
rem     outside quotes splits, and a quote toggles the quoting unless an odd
rem     run of backslashes precedes it (`\"` is a literal quote to the
rem     runtime, so `npm --x=\" install left-pad` reaches npm as a flag and
rem     the verb `install`; review 25 A5). The first token that does not
rem     start with `-` is the verb. A second quote state, cmd's own (every
rem     `"` toggles it), decides which operators are bare, since a .cmd tool
rem     parses its `%%*` with cmd's rules.
rem   * a `!` is text to the walk and the tool. On the round-22 shim the walk
rem     read the arguments under delayed expansion while the dispatch did
rem     not, so `npm --message=! install --message=! left-pad` was
rem     classified by `left-pad` while an .exe npm, pnpm or pip got the
rem     install, ungated (review 23 A1).
rem   * a token is split only where the tool splits it. main's for set
rem     (`for %%%%A in (%%*)`) also split on = , and ;, so `npm --message=x
rem     install left-pad` read `x` as the verb and ran the install ungated;
rem     and its FOR set ran argument text: `npm run build)` aborted the
rem     batch (exit 255), and `npm run x) do md X` ran md (review 25 A1, on
rem     the round-24 fallback that still used it). It is gone.
rem   * a line feed in the arguments (a calling batch's delayed expansion)
rem     ends the CALL's line outside any block, so the capture loses its
rem     closing `#` and the run is refused (exit 255, nothing run).
rem   * an unquoted ^& or ^| makes CALL run nothing at all, and so does a ^<
rem     or ^> with no word after it: the capture is EMPTY, and the run is
rem     refused (exit 255) rather than handed to a dispatch that would run
rem     nothing either. An unquoted ^< or ^> with a word after it is dropped
rem     by CALL with that word, for both, and redirects nothing (measured).
rem   * an unquoted caret, ^& ^| ^< or ^> left in the captured text is
rem     REFUSED (exit 255, nothing run; review 24 A1/A2). Such text was
rem     escaped by the caller for ONE parse: CALL inserts it as text, but a
rem     .cmd or .bat tool (npm.cmd, pnpm.cmd, any cmd-shim) parses its own
rem     %%* again, so `npm run build^^^^^^^>package.json` truncated
rem     package.json, `npm a^^^^^^^&md X` ran md, and `npm i^^^^^^^^nstall x`
rem     read `i^^nstall` here and installed ungated through npm.cmd. Refused
rem     for every target, as identity_shim.cmd refuses them. A caret CALL
rem     consumes (`npm a^^b`, `ab` to the tool, as on main) never reaches
rem     the text.
rem   * past 7800 characters, the arguments and the tool's path together,
rem     the run is refused: the dispatch line then nears cmd's
rem     8191-character limit, where the CALL failed with exit 1 after this
rem     shim had already said "running normally" (review 24 A7).
rem The capture is written and read in code page 65001, as the identity
rem shim's is: in the console's own code page a typographic or fullwidth
rem quote best-fits to `"` and would move the split. The code page belongs
rem to the console, and shims running side by side in one console (npm-run-
rem all, a build tool's parallel steps) switch it under each other: a peer
rem restoring its own code page between this run's write and its read-back
rem refused 1 to 10 of 12 parallel `npm run` on the round-24 shim (review 25
rem A2). So the code page is asked again after the read-back, and on a
rem change the whole capture is taken again, up to 10 times. If it still
rem changed, a read-back in a known single-byte code page (437, 708, 720,
rem 737, 775, 850-866, 869, 874, 1250-1258, 28591-28606, 20127, 20866,
rem 21866) is checked strictly
rem (every ^^ ^& ^| ^< ^> refuses, quoted or not: a best-fitted quote must
rem not hide one; the split may then read such a quote, a residual); one in
rem any other code page is refused ("Run it again"), since in a multi-byte
rem one (932, 936, 949, 950, 54936, 1361, 20932, ...) the UTF-8 bytes before
rem an operator can decode as one character that swallows it (review 26 A2:
rem the old double-byte deny-list let 54936, 1361 and 20932 through). A
rem switch that did not hold at all is retaken twice (3 tries, counted on
rem their own, CLS_SWFAIL, so read-side retakes do not use them up; review
rem 27 A1), all within the 10 rounds. A read-back that still differs is
rem checked strictly only when BOTH code pages are known: on the
rem single-byte list or 65001, whose UTF-8 read keeps every ASCII byte as
rem itself (review 28 A1). A write in 932 read in 65001 was admitted, and
rem 932's trail bytes 0x40-0x7E came back as ASCII (`--x="<U+30BD>"` is 83
rem 5C, a backslash; review 29 A2). A capture written in
rem 65000 (UTF-7, where cmd writes ^& as +ACY-) is not checked and
rem is refused with that reason (CLS_OPS=9; review 28). Arithmetic here is
rem `set /a X-=-1`, never a plus: a console in 65000 decodes this batch as
rem UTF-7 too, where a plus opens a shift sequence, `set /a X+=1` stopped
rem counting, and with no capture dir the shim never ended.
rem With no console at all (a detached process, DETACHED_PROCESS), every chcp
rem would start a console of its own, visible, and report that console's
rem code page: 10 rounds of them took seconds and opened dozens of windows
rem (review 26 A1). So the console is probed once, by a redirect to CON,
rem which spawns nothing and fails only without one; with none, no chcp
rem runs, the capture is written and read by this cmd in the one code page
rem it has, and checked strictly.
rem The capture dir goes in the first of TEMP, TMP and this shim's own dir
rem that takes the md, as in identity_shim.cmd (review 25 A3). A run whose
rem arguments cannot be captured, or whose capture does not read back in
rem its written shape, is refused, every target alike (exit 255, nothing
rem run): with no walk there is no verb, and a native tool passed through
rem unclassified would install ungated.
rem A nested call (the recursion guard set) is captured and checked the
rem same way and then dispatched through the same CALL as a passthrough.
rem Its old plain `"%%REAL%%" %%*` line was a parse of its own: a .cmd tool
rem parsed the text again (A1 above), and an argument ending in a caret
rem escaped that line's end, so the next line of this file became arguments
rem of the tool. Through an undoubled `call "%%REAL%%" %%*` CALL expanded `%%`
rem again, so `npm %%"%%^"%%"%%&md X` ran md there and `npm "100%%"` reached
rem npm as `"100"` (review 22 A4); and an unquoted `)` closed the old block
rem early and re-entered this shim by name until cmd's nesting limit.
rem Tokens and the verb are compared through delayed expansion only, which
rem never parses a value as command text: a percent-expanded VERB inside the
rem old for body ran the text of an argument such as x"=="x" echo y ... as
rem commands.
rem Known: an option that takes a value before the verb (`npm --prefix dir
rem install x`, `pnpm -C dir add x`, `yarn --cwd dir add x`) makes the value
rem the verb, so the install is not classified, as in shim.bash and on main.
set "IS_INSTALL=0"
set "WALKED="
set "CLS_OPS=0"
setlocal DisableDelayedExpansion
set "BSL=\"
set "CLS_DIR="
set "CLS_CP=none"
set "CLS_SW=0"
set "CLS_ROUND=0"
set "CLS_SWFAIL=0"
set "CLS_WCP=none"
set "CLS_RCP=none"
set "CLS_RAW="
set "CLS_LINES=0"
set "CLS_FILE=0"
set "CLS_BASE_IX=0"
set "CLS_NOCON=0"
(break >con) 2>nul || set "CLS_NOCON=1"
:classify_base
set /a CLS_BASE_IX-=-1
if %CLS_BASE_IX% GTR 3 goto :classify_restore
set "CLS_BASE="
if %CLS_BASE_IX%==1 if defined TEMP if exist "%TEMP%\" set "CLS_BASE=%TEMP%"
if %CLS_BASE_IX%==2 if defined TMP if exist "%TMP%\" if /I not "%TMP%"=="%TEMP%" set "CLS_BASE=%TMP%"
if %CLS_BASE_IX%==3 if defined SHIM_DIR if exist "%SHIM_DIR%\" if /I not "%SHIM_DIR%"=="%TEMP%" if /I not "%SHIM_DIR%"=="%TMP%" set "CLS_BASE=%SHIM_DIR%"
if not defined CLS_BASE goto :classify_base
set "CLS_TRIES=0"
:classify_dir
set /a CLS_TRIES-=-1
if %CLS_TRIES% GTR 20 goto :classify_base
set "CLS_TRY=%CLS_BASE%\qontinui-shim-cls-%RANDOM%-%RANDOM%-%RANDOM%"
md "%CLS_TRY%" 2>nul || goto :classify_dir
set "CLS_DIR=%CLS_TRY%"
:classify_switch
set /a CLS_ROUND-=-1
set "CLS_NOW=none"
if "%CLS_NOCON%"=="1" goto :classify_take
for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "CLS_NOW=%%d"
set "CLS_NUM="
set /a "CLS_NUM=CLS_NOW" >nul 2>nul
if not "%CLS_NUM%"=="%CLS_NOW%" set "CLS_NOW=none"
rem The code page to restore is the first one this run switched away from.
if not "%CLS_NOW%"=="none" if not "%CLS_NOW%"=="65001" if "%CLS_SW%"=="0" set "CLS_CP=%CLS_NOW%"
if not "%CLS_NOW%"=="none" if not "%CLS_NOW%"=="65001" set "CLS_SW=1"
if not "%CLS_NOW%"=="none" if not "%CLS_NOW%"=="65001" %SystemRoot%\System32\chcp.com 65001 >nul 2>nul
set "CLS_WCP=none"
for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "CLS_WCP=%%d"
:classify_take
set "prompt=#"
call :classify_capture %%* >"%CLS_DIR%\args.txt"
@echo off
set "CLS_RAW="
set "CLS_LINES=0"
set "CLS_FILE=0"
if exist "%CLS_DIR%\args.txt" set "CLS_FILE=1"
for /f "usebackq delims=" %%L in ("%CLS_DIR%\args.txt") do set "CLS_RAW=%%L"
for /f "usebackq delims=" %%L in ("%CLS_DIR%\args.txt") do set /a CLS_LINES-=-1
set "CLS_RCP=none"
if "%CLS_NOCON%"=="0" for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "CLS_RCP=%%d"
if not "%CLS_RCP%"=="%CLS_WCP%" if %CLS_ROUND% LSS 10 goto :classify_switch
rem Taken again, too, when the switch itself did not hold (a peer restored
rem its code page between this run's chcp and the read of it): 3 tries,
rem counted apart from the read-side retakes (review 27 A1), within the 10
rem rounds; a console that never takes 65001 is checked strictly after that.
if not "%CLS_NOW%"=="none" if not "%CLS_WCP%"=="65001" if %CLS_SWFAIL% LSS 2 if %CLS_ROUND% LSS 10 set /a CLS_SWFAIL-=-1 & goto :classify_switch
rd /s /q "%CLS_DIR%" 2>nul
:classify_restore
if "%CLS_SW%"=="1" %SystemRoot%\System32\chcp.com %CLS_CP% >nul 2>nul
rem The verdict: 2 no capture dir, 9 a capture written in 65000, 3 a
rem read-back of a capture written in another code page, where either is
rem off the single-byte list (and not 65001), 4 a capture of another shape, 8 an
rem EMPTY one (CALL ran nothing); else the walk below decides.
set "CLS_STRICT=1"
if "%CLS_WCP%%CLS_RCP%"=="6500165001" set "CLS_STRICT=0"
set "CLS_SB=0"
set "CLS_RN="
set /a "CLS_RN=CLS_RCP" >nul 2>nul
if not "%CLS_RN%"=="%CLS_RCP%" set "CLS_RN=0"
for %%P in (437 708 720 737 775 869 874 20127 20866 21866) do if "%CLS_RN%"=="%%P" set "CLS_SB=1"
if %CLS_RN% GEQ 850 if %CLS_RN% LEQ 866 set "CLS_SB=1"
if %CLS_RN% GEQ 1250 if %CLS_RN% LEQ 1258 set "CLS_SB=1"
if %CLS_RN% GEQ 28591 if %CLS_RN% LEQ 28606 set "CLS_SB=1"
if "%CLS_RN%"=="65001" set "CLS_SB=1"
set "CLS_WSB=0"
set "CLS_WN="
set /a "CLS_WN=CLS_WCP" >nul 2>nul
if not "%CLS_WN%"=="%CLS_WCP%" set "CLS_WN=0"
for %%P in (437 708 720 737 775 869 874 20127 20866 21866) do if "%CLS_WN%"=="%%P" set "CLS_WSB=1"
if %CLS_WN% GEQ 850 if %CLS_WN% LEQ 866 set "CLS_WSB=1"
if %CLS_WN% GEQ 1250 if %CLS_WN% LEQ 1258 set "CLS_WSB=1"
if %CLS_WN% GEQ 28591 if %CLS_WN% LEQ 28606 set "CLS_WSB=1"
if "%CLS_WN%"=="65001" set "CLS_WSB=1"
if not defined CLS_DIR (
  set "CLS_OPS=2"
  goto :classify_done
)
if "%CLS_WCP%"=="65000" (
  set "CLS_OPS=9"
  goto :classify_done
)
if not "%CLS_SB%%CLS_WSB%"=="11" if not "%CLS_RCP%"=="%CLS_WCP%" (
  set "CLS_OPS=3"
  goto :classify_done
)
if "%CLS_FILE%%CLS_LINES%"=="10" (
  set "CLS_OPS=8"
  goto :classify_done
)
set "CLS_OPS=4"
if not "%CLS_LINES%"=="1" goto :classify_done
setlocal EnableDelayedExpansion
rem The head and tail are matched by substitution, not IF == (review 29 A1).
set "CX=!CLS_RAW:~0,7!"
set "CX=!CX:#rem # =!"
if defined CX goto :classify_shape_nested
set "CX=!CLS_RAW:~-2!"
set "CX=!CX:# =!"
if defined CX goto :classify_shape_nested
set "R=!CLS_RAW:~7,-2!"
set "TOK="
set "HT=0"
set "IQ=0"
set "CQ=0"
set "BSODD=0"
set "DONE=0"
set "INS=0"
set "OPS=0"
set "WD="
set "LEN=0"
set "LEN_REST=!R!"
if defined R for %%P in (4096 2048 1024 512 256 128 64 32 16 8 4 2 1) do (
  set "LEN_CH=!LEN_REST:~%%P,1!"
  if defined LEN_CH (
    set "LEN_REST=!LEN_REST:~%%P!"
    set /a "LEN-=-%%P"
  )
)
if defined R set /a "LEN-=-1"
rem Which classes the text holds at all (review 30 A4): removing a class's
rem characters shortens the text, so the class is present iff nothing is
rem left at the last index (review 31 A4: no CALL, no length). The walk
rem then tests a character only for the classes present. Exact, as the
rem walk is.
rem An empty text has no class: the census is skipped there (its test
rem would read every class as present; review 33 A4).
set /a "LASTI=LEN-1"
set "HAS_Q=0"
set "QL_S=!R!"
if defined QL_S set "QL_S=!QL_S:"=!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !LEN! GTR 0 set "HAS_Q=1"
set "HAS_T=0"
set "QL_S=!R!"
if defined QL_S set "QL_S=!QL_S:	=!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !LEN! GTR 0 set "HAS_T=1"
set "HAS_B=0"
set "QL_S=!R!"
if defined QL_S set "QL_S=!QL_S:\=!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !LEN! GTR 0 set "HAS_B=1"
set "HAS_P=0"
set "QL_S=!R!"
if defined QL_S set "QL_S=!QL_S:^=!"
if defined QL_S set "QL_S=!QL_S:&=!"
if defined QL_S set "QL_S=!QL_S:|=!"
if defined QL_S set "QL_S=!QL_S:<=!"
if defined QL_S set "QL_S=!QL_S:>=!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !LEN! GTR 0 set "HAS_P=1"
rem Clear the argument-sized temporaries first: every SET costs time
rem linear in the environment's size, about ten SETs per character
rem below.
set "QL_S="
set "CLS_RAW="
rem One pass more than R's length: the last C is empty and ends the token.
rem Each character is classed by substitution, CK: E none (past the end), Q
rem a quote, W a space or tab, B a backslash, P an operator, O any other.
rem Not by IF ==, which compares linguistically: there U+204D equals a
rem quote, U+205F a space, U+02C6 a caret, and U+FEFF, U+FE0F, U+00AD and
rem some 2500 others equal nothing (review 29 A1); `!C:x=!` matches x alone.
rem The verb is compared with IF /I ==, linguistically: a token that only
rem LOOKS like a verb takes the install path too, which over-gates (a token
rem equal to the verb byte for byte always compares equal), never under.
rem In the strict check (a capture not read in UTF-8) a quote or backslash
rem may be a best-fitted one (U+FF3C is `\` in 437), so the split above may
rem not be the tool's: there EVERY blank-separated word, quotes dropped, that
rem equals an install verb takes the install path (review 29 A3).
rem The whole text is walked (every bare operator is looked for); the verb is
rem the first token that ends a non-flag word. IQ is cmd's quote state, CQ
rem the C runtime's, BSODD whether an odd run of backslashes precedes C.
for /L %%I in (0,1,!LEN!) do (
  set "C=!R:~%%I,1!"
  set "SPLIT=0"
  set "CK=O"
  if not defined C set "CK=E"
  if defined C (
    if "!HAS_Q!"=="1" (
      set "CX=!C:"=!"
      if not defined CX set "CK=Q"
    )
    set "CX=!C: =!"
    if not defined CX set "CK=W"
    if "!HAS_T!"=="1" (
      set "CX=!C:	=!"
      if not defined CX set "CK=W"
    )
    if "!HAS_B!"=="1" (
      set "CX=!C:\=!"
      if not defined CX set "CK=B"
    )
    if "!HAS_P!"=="1" (
      set "CX=!C:^=!"
      if not defined CX set "CK=P"
      set "CX=!C:&=!"
      if not defined CX set "CK=P"
      set "CX=!C:|=!"
      if not defined CX set "CK=P"
      set "CX=!C:<=!"
      if not defined CX set "CK=P"
      set "CX=!C:>=!"
      if not defined CX set "CK=P"
    )
  )
  if "!CLS_STRICT!"=="1" (
    set "WB=0"
    if "!CK!"=="E" set "WB=1"
    if "!CK!"=="W" set "WB=1"
    if "!WB!"=="1" (
      if defined WD for %%V in (%INSTALL_VERBS%) do if /I "!WD!"=="%%V" set "INS=1"
      set "WD="
    ) else if not "!CK!"=="Q" (
      set "WD=!WD!!C!"
    )
  )
  if "!CK!"=="E" (
    set "SPLIT=1"
  ) else if "!CK!"=="Q" (
    set /a "IQ=1-IQ"
    if "!BSODD!"=="1" (
      set "TOK=!TOK!!C!"
    ) else (
      set /a "CQ=1-CQ"
    )
    set "BSODD=0"
    set "HT=1"
  ) else if "!CQ!!CK!"=="0W" (
    set "SPLIT=1"
  ) else (
    set "CHK=1"
    if "!IQ!!CLS_STRICT!"=="10" set "CHK=0"
    if "!CHK!!CK!"=="1P" set "OPS=1"
    if "!CK!"=="B" (
      set /a "BSODD=1-BSODD"
    ) else (
      set "BSODD=0"
    )
    set "TOK=!TOK!!C!"
    set "HT=1"
  )
  if "!SPLIT!"=="1" set "BSODD=0"
  if "!SPLIT!!HT!"=="11" (
    set "TX="
    if defined TOK set "TX=!TOK:~0,1!"
    if defined TX set "TX=!TX:-=!"
    if "!DONE!"=="0" if defined TX (
      set "DONE=1"
      for %%V in (%INSTALL_VERBS%) do if /I "!TOK!"=="%%V" set "INS=1"
    )
    set "TOK="
    set "HT=0"
  )
)
if "!OPS!!CLS_STRICT!"=="11" set "OPS=5"
rem The dispatch line holds the tool's path as well as the arguments.
set "LEN_REST=!REAL!"
if defined LEN_REST for %%P in (4096 2048 1024 512 256 128 64 32 16 8 4 2 1) do (
  set "LEN_CH=!LEN_REST:~%%P,1!"
  if defined LEN_CH (
    set "LEN_REST=!LEN_REST:~%%P!"
    set /a "LEN-=-%%P"
  )
)
if !LEN! GTR 7800 set "OPS=7"
endlocal & set "IS_INSTALL=%INS%" & set "WALKED=1" & set "CLS_OPS=%OPS%"
goto :classify_done
:classify_shape_nested
endlocal
:classify_done
endlocal & set "IS_INSTALL=%IS_INSTALL%" & set "WALKED=%WALKED%" & set "CLS_OPS=%CLS_OPS%"
if "%CLS_OPS%"=="8" (
  >&2 echo qontinui shim: refusing to run %TOOL%: cmd ran nothing for its arguments, which an unquoted ^& or ^| in one does ^(quote it^), and so do an unquoted ^< or ^> with no word after it and a line past cmd's 8191-character limit.
  endlocal & exit /b 255
)
if "%CLS_OPS%"=="1" (
  >&2 echo qontinui shim: refusing to run %TOOL%: an argument holds an unquoted ^^ ^& ^| ^< or ^>, which a .cmd tool would parse again as an operator. Quote it.
  endlocal & exit /b 255
)
if "%CLS_OPS%"=="5" (
  >&2 echo qontinui shim: refusing to run %TOOL%: an argument holds ^^ ^& ^| ^< or ^>, and the console code page could not be held at UTF-8 to check the quotes around it ^(no console of its own, or another program in it kept switching it; quoting does not help here^). Run it again, or without those characters.
  endlocal & exit /b 255
)
if "%CLS_OPS%"=="7" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments and its path are longer than 7800 characters, near cmd's line limit.
  endlocal & exit /b 255
)
if "%CLS_OPS%"=="2" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments could not be captured to check them: no capture dir could be made in TEMP ^(!TEMP!^), TMP ^(!TMP!^) or the shim dir ^(!SHIM_DIR!^).
  endlocal & exit /b 255
)
if "%CLS_OPS%"=="3" (
  >&2 echo qontinui shim: refusing to run %TOOL%: the console code page changed while its arguments were being checked ^(another program in this console switched it^). Run it again.
  endlocal & exit /b 255
)
if "%CLS_OPS%"=="9" (
  >&2 echo qontinui shim: refusing to run %TOOL%: the console code page is 65000 ^(UTF-7^), in which its arguments are not checked, and it could not be switched to UTF-8. Switch the console to another code page ^(65001, UTF-8^) and run it again.
  endlocal & exit /b 255
)
if "%CLS_OPS%"=="4" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments could not be read back as written to check them ^(a line feed in one, or an unquoted ^< or ^> with no word after it, for instance^).
  endlocal & exit /b 255
)
if not "%CLS_OPS%"=="0" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments could not be checked.
  endlocal & exit /b 255
)
rem The verdict variables must not reach the real tool's environment.
set "CLS_OPS="
set "WALKED="
if "%QSHIM_NESTED%"=="1" set "QSHIM_NESTED=" & set "IS_INSTALL=" & goto :passthrough
set "QSHIM_NESTED="
if "%IS_INSTALL%"=="0" set "IS_INSTALL=" & goto :passthrough
set "IS_INSTALL="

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
rem The cwd is read with `!`, after the line is parsed: percent-expanded,
rem a `!` in it was expanded again by delayed expansion, so `a!b` went
rem out as `ab` and `x!TEMP!y` spliced TEMP in (review 38 A3).
set "PWDJSON=!CD:\=\\!"
rem The body goes on curl's argv (below), where the CRT reads a run of
rem backslashes before a quote as half as many: the drive root's
rem `C:\\` is doubled again, or its closing quote is read as a
rem literal one (review 37 A1). No other cwd ends in a backslash. A `?`,
rem which no path holds, marks the end for the substitution, so no
rem comparison reads the cwd.
set "PWDJSON=!PWDJSON!?"
set "PWDJSON=!PWDJSON:\?=\\\?!"
set "PWDJSON=!PWDJSON:~0,-1!"
rem FAIL-OPEN one-time notice (plan §4 Phase 4): emitted at most once, ONLY on the
rem pre-call failure path (absent PORT / no curl / empty response) — never on the
rem post-call. A single shim process makes <=1 pre-call.
if not defined QONTINUI_INSTALL_INTERCEPT_PORT (
  >&2 echo qontinui: install interception unavailable -- running normally
) else (
  rem curl, findstr and ping are System32's, by their full paths (review 22
  rem A6): by bare name cmd looks in the current directory first.
  if not exist "%SystemRoot%\System32\curl.exe" (
    >&2 echo qontinui: install interception unavailable -- running normally
  ) else (
    rem Pre-call: SHORT connect timeout (3s); bounded total (20s). curl
    rem runs here, not in a FOR /F command, and the reply goes through a
    rem file in a fresh dir, read with `<`, never through command text a
    rem child cmd parses again: in a FOR /F command, or on either side of
    rem a pipe, the expanded cwd or reply was read as cmd text there, and
    rem a cwd `x&echo INJECTED&rem y` ran a second command (review 36 A2).
    rem Every value below is expanded with `!`, after cmd has split the
    rem line. The body stays on curl's argv, which curl converts from
    rem UTF-16 to UTF-8: written to a file by echo it was in the console
    rem code page, and a cwd with an e-acute in it went out as one byte
    rem the producer's JSON parser refuses (review 37 A1). The dir is
    rem removed once the reply is read.
    set "PRERESP="
    set "PRE_DIR="
    call :pre_call_dir
    if defined PRE_DIR (
      "%SystemRoot%\System32\curl.exe" -fsS --connect-timeout 3 --max-time 20 -X POST "http://127.0.0.1:!QONTINUI_INSTALL_INTERCEPT_PORT!/install-effects/run" -H "Content-Type: application/json" -d "{\"mode\":\"intercept\",\"repo_path\":\"!PWDJSON!\",\"package_manager\":\"!PM_WIRE_NAME!\",\"packages\":[],\"dev\":false,\"override_escalation\":!OVERRIDE_JSON!}" -o "!PRE_DIR!\reply.txt" 2>nul
      if exist "!PRE_DIR!\reply.txt" for /f "usebackq delims=" %%R in ("!PRE_DIR!\reply.txt") do set "PRERESP=%%R"
    )
    if defined PRERESP (
      "%SystemRoot%\System32\findstr.exe" /C:"correlation_id" <"!PRE_DIR!\reply.txt" >"!PRE_DIR!\corr.txt" 2>nul
      for /f "usebackq tokens=2 delims=:," %%C in ("!PRE_DIR!\corr.txt") do (
        set "CORR=%%~C"
        set "CORR=!CORR:"=!"
        set "CORR=!CORR: =!"
      )
      rem Robust gate-field check: the producer controls the response shape and
      rem serializes "gate":"escalate" — a substring find is sufficient.
      "%SystemRoot%\System32\findstr.exe" /C:"\"gate\":\"escalate\"" <"!PRE_DIR!\reply.txt" >nul 2>nul
      if not errorlevel 1 set "GATE=escalate"
    ) else (
      rem connect-refused / timeout / non-2xx / empty / no dir -> fail open once.
      >&2 echo qontinui: install interception unavailable -- running normally
    )
    if defined PRE_DIR rd /s /q "!PRE_DIR!" 2>nul
    set "PRE_DIR="
    set "PRE_TRIES="
    set "PRE_TRY="
    set "PRE_BASE="
    set "PRE_BASE_IX="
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
rem ran the blocked install. The hint names no arguments: %%* inside this
rem block would parse them as commands (an operator the CALL'd walk never
rem saw, or a line feed and `)` closing the block).
if /I "%MODE%"=="gate" if "%GATE%"=="escalate" if not "%OVERRIDE%"=="1" if not "%NEVER_GATE%"=="1" (
  >&2 echo Warning: qontinui: this install is predicted RISKY and was blocked.
  >&2 echo   risks: see runner log ^(predicted escalation^)
  >&2 echo   To override ^(record an audited install, marked overridden^), re-run it with:
  >&2 echo       set QONTINUI_INSTALL_OVERRIDE=1 ^&^& %TOOL% ^<the same arguments^>
  endlocal & exit /b 1
)

rem Every CALL below names its values DOUBLED (`%%%%*`, `%%%%REAL%%%%`): the
rem line's own pass only undoubles them, and CALL's second pass inserts each
rem value once, never scanning what it inserted. `call "%%REAL%%" %%*` handed
rem the argument text itself to that second pass, which expanded a `%%` in it
rem again: `npm %%"%%^"%%"%%&md X%%"%%` passed the walk and ran md through
rem a27a1c3dd's CALL (review 22, the unguarded twin of A4), and `npm "100%%"`
rem reached npm as `"100"`. Now a `%%` reaches npm as typed, and so does an
rem argument of /? (it used to print CALL's own help). Delayed expansion is
rem OFF, as the walk read the arguments, and no dispatch sits in a block.
set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
setlocal DisableDelayedExpansion
rem A caller's variable named ERRORLEVEL would shadow the real one that
rem %%ERRORLEVEL%% reads after the tool (review 24 A8).
set "ERRORLEVEL="
if not defined REAL goto :install_by_name
call "%%REAL%%" %%*
endlocal & set "RC=%ERRORLEVEL%" & goto :install_ran
:install_by_name
call %%TOOL%% %%*
endlocal & set "RC=%ERRORLEVEL%" & goto :install_ran
:install_ran

if defined CORR if defined QONTINUI_INSTALL_INTERCEPT_PORT (
  if exist "%SystemRoot%\System32\curl.exe" (
    %SystemRoot%\System32\curl.exe -fsS --max-time 30 --connect-timeout 3 -X POST "http://127.0.0.1:%QONTINUI_INSTALL_INTERCEPT_PORT%/install-effects/observe-verify" -H "Content-Type: application/json" -d "{\"correlation_id\":\"!CORR!\",\"install_exit_code\":!RC!}" >nul 2>nul
  )
)

endlocal & exit /b %RC%

:passthrough
rem The same doubled CALL as the install dispatch above, for a nested call
rem too (the guard is set already there).
set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
setlocal DisableDelayedExpansion
set "ERRORLEVEL="
if not defined REAL goto :passthrough_by_name
call "%%REAL%%" %%*
exit /b %ERRORLEVEL%
:passthrough_by_name
call %%TOOL%% %%*
exit /b %ERRORLEVEL%

rem ---- pre_call_dir: PRE_DIR = a fresh dir for the install pre-call -----
rem As the capture dir is made (:classify_base): 20 tries in TEMP, then 20
rem in TMP, then 20 in this shim's own dir, each base skipped when it is
rem absent or one already tried, so a TEMP that exists but takes no md
rem falls through to the next (review 37 A2). PRE_DIR stays unset only
rem when no base takes the md, and the pre-call then fails open.
:pre_call_dir
set "PRE_BASE_IX=0"
:pre_call_base
set /a PRE_BASE_IX-=-1
if !PRE_BASE_IX! GTR 3 exit /b 0
set "PRE_BASE="
if !PRE_BASE_IX!==1 if defined TEMP if exist "!TEMP!\" set "PRE_BASE=!TEMP!"
if !PRE_BASE_IX!==2 if defined TMP if exist "!TMP!\" if /I not "!TMP!"=="!TEMP!" set "PRE_BASE=!TMP!"
if !PRE_BASE_IX!==3 if defined SHIM_DIR if exist "!SHIM_DIR!\" if /I not "!SHIM_DIR!"=="!TEMP!" if /I not "!SHIM_DIR!"=="!TMP!" set "PRE_BASE=!SHIM_DIR!"
if not defined PRE_BASE goto :pre_call_base
set "PRE_TRIES=0"
:pre_call_try
set /a PRE_TRIES-=-1
if !PRE_TRIES! GTR 20 goto :pre_call_base
set "PRE_TRY=!PRE_BASE!\qontinui-shim-pre-!RANDOM!-!RANDOM!-!RANDOM!"
md "!PRE_TRY!" 2>nul || goto :pre_call_try
set "PRE_DIR=!PRE_TRY!"
exit /b 0

rem ---- classify_capture: echo the CALL'd arguments as one REM line --------
rem Called, with its output in the capture file, as `call :classify_capture
rem %%%%*` (see the classify section). Only the REM line is echoed.
:classify_capture
@echo on
rem # %*#
@echo off
@exit /b 0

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
