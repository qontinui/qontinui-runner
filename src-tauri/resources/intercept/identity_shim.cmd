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
rem   * FAIL-OPEN on delivery: a missing pin, hook settings file or mcp config
rem     -> run the REAL provider without it.
rem   * FAIL-CLOSED on the argument check: arguments that cannot be captured
rem     and read back as written are refused (exit 255, nothing run).
rem   * TRANSPARENT: stdio inherited; the user sees the real exit code.
rem   * RECURSION-GUARD: QONTINUI_INSTALL_INTERCEPT_GUARD=1 -> passthrough, checked
rem     AFTER the argument capture and operator check, so a nested call whose
rem     arguments fail that check is refused (exit 255) like any other.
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

set "PINNED=%QONTINUI_PINNED_SESSION_ID%"

rem ---- Claude SessionStart hook delivery (plan SECTION 4, Phase 2) ----------
rem For TOOL=claude ONLY, append --settings <runner-app-data hook file> so the
rem confirmation hook is delivered ADDITIVELY (Claude merges it on top of any
rem ~/.claude config WITHOUT writing to it). Empty/unset or non-claude => none.
rem The value is set WITHOUT the outer quotes of `set "NAME=value"`, so the
rem path's own quotes are real quotes on this line and on the dispatch: in
rem `set "SETTINGS_ARGS=--settings "<path>""` the path sat OUTSIDE quotes, so a
rem dir named `R&D x` ran `D x` and `John (Work)` closed this block (review 23
rem A5). No trailing blank may follow the closing quote.
set "SETTINGS_ARGS="
if /I "%TOOL%"=="claude" if defined QONTINUI_CLAUDE_HOOK_SETTINGS (
  if exist "%QONTINUI_CLAUDE_HOOK_SETTINGS%" set SETTINGS_ARGS=--settings "%QONTINUI_CLAUDE_HOOK_SETTINGS%"
)

rem ---- Universal coord-mcp delivery (--mcp-config) --------------------------
rem For TOOL=claude ONLY, append --mcp-config <runner-app-data file> so a
rem hand-typed claude in ANY cwd (or a fresh install with no .mcp.json) still
rem gets coord-mcp. Empty/unset or non-claude => none (fail-open). --mcp-config
rem is VARIADIC, so it MUST precede --session-id in the pin path below.
rem Quoted as SETTINGS_ARGS is, above.
set "MCPCFG_ARGS="
if /I "%TOOL%"=="claude" if defined QONTINUI_MCP_CONFIG (
  if exist "%QONTINUI_MCP_CONFIG%" set MCPCFG_ARGS=--mcp-config "%QONTINUI_MCP_CONFIG%"
)

rem ---- did the user already choose a session? then don't double-pin --------
set "USER_CHOSE=0"
set "KEEP_POLICY_SHA=0"
set "REPLACEMENT_PROMPT=0"
rem The scan reads the RAW command line, not the numbered arguments: cmd splits
rem those on = , ; as well as spaces, so an unquoted `--name a=-c` used to
rem leave a session-looking `-c` behind. The line is captured WITHOUT running
rem it as commands: the arguments are handed by CALL to a subroutine whose
rem one REM line is echoed into a file in a fresh temp dir, then read back
rem with delayed expansion OFF, as the dispatch runs (so a `!` is text in
rem both), and walked in a NESTED setlocal that only hands the 0/1 flags back.
rem The capture goes through the same CALL as every dispatch below, so what
rem the walk reads is what the tool is handed (see the capture, below). A
rem plain `set RAW=...` of the arguments would RUN an unquoted & | < > that
rem reaches them (`claude --name a^&calc` typed in cmd). If the capture fails
rem (no writable temp dir, a console code page that changed while it was
rem taken, or an output the shape check refuses) the run is refused there
rem (exit 255, nothing run). The walk splits on space and tab outside double quotes
rem and drops the quotes, the subset of the CommandLineToArgvW rule claude's
rem runtime applies to the same string. Residual: backslash-quote escapes are
rem not modelled, so a value holding a literal quote can split differently
rem here than in claude; CMD_SPLIT_RESIDUAL_CASES in src/claude_env.rs pins
rem the known rows. The harmful direction is a quoted value hiding a real
rem choice (`--name "q\"x y" -c` reads no -c here): the pin then lands
rem beside -c and claude refuses to start.
rem The VALUE of a single-value Claude Code option is not a session choice
rem (--name --resume, --model -c), so it is skipped, even when it is --.
rem Optional-value options are not modelled: commander gives them only a
rem token that is NOT an option, and every session choice is an option, so
rem they cannot hide one. A short-option cluster is read for its letters
rem (`-pc` is `-p -c`, `-rabc` chooses, `-p-resume` and `-c-resume` are
rem `--resume`), and one ending in a dash may end the options. A variadic
rem option takes its FIRST value whatever it looks like (`--add-dir -c`
rem names a directory), as do a cluster's re-read `-n` and a re-read value
rem flag (`-pn -- -c`: the `--` is a name); any other cluster is modelled
rem only as possibly taking the next word. CMD_GRAMMAR_RESIDUAL_CASES in
rem src/claude_env.rs pins the rows where this scan differs. Nothing after a
rem bare -- is a choice.
rem VALUE_FLAGS and CHOICE_FLAGS are the Rust CLAUDE_VALUE_FLAGS and
rem CLAUDE_SESSION_CHOICE_FLAGS in src/claude_env.rs, and a test there pins
rem them together: keep each on its one `set` line, space-separated, with a
rem space after = and before the quote. The inline --flag=value choices are
rem one `!TOK:~0,N!` line each (CLAUDE_SESSION_CHOICE_INLINE_PREFIXES); the
rem same test checks that N is the prefix's length.
setlocal DisableDelayedExpansion
rem The capture dir lives in the first of TEMP, TMP and this shim's own bin
rem dir that is an existing dir AND takes the md: an existing TEMP that
rem refuses it (an ACL, a full volume) falls through to TMP, then to the shim
rem dir (review 20 A4). Never at a drive root and never by md creating a
rem parent chain; a base equal to one already tried is skipped. Its name mixes
rem the time to the centisecond with two RANDOM values (seeded per second, so
rem concurrent shims share that sequence), and md is atomic: only a dir THIS
rem run created is written to and removed. 20 failed md's move on to the next
rem base; with none left ARGV_DIR stays unset, and the run is refused below.
set "ARGV_DIR="
set "ARGV_BASE="
set "QSHIM_SENT="
set "QSHIM_CP=none"
set "CP_OK=0"
set "CP_SWITCHED=0"
rem Set here, not only at the loop: a run with no capture dir skips the loop,
rem and an empty %%CP_ROUND%% on its retry line is a syntax error.
set "CP_ROUND=0"
set "CP_SWFAIL=0"
set "CP_HERE=none"
set "CP_AFTER=none"
set "CP_CHANGED=0"
set "CP_U7=0"
set "WRITE_CP=none"
rem With no console at all (a detached process, DETACHED_PROCESS), every chcp
rem would start a console of its own, visible, and report that console's
rem code page: the retries below took seconds and opened dozens of windows
rem (review 26 A1). So the console is probed once, by a redirect to CON,
rem which spawns nothing and fails only without one; with none, no chcp
rem runs, the capture is written and read by this cmd in the one code page
rem it has, and checked strictly (CP_OK=0).
set "CP_NOCON=0"
(break >con) 2>nul || set "CP_NOCON=1"
set "ARGV_STAMP=%TIME: =0%"
set "ARGV_STAMP=%ARGV_STAMP::=%"
set "ARGV_STAMP=%ARGV_STAMP:,=%"
set "ARGV_STAMP=%ARGV_STAMP:.=%"
set "ARGV_BASE_IX=0"
:scan_argv_base
set /a ARGV_BASE_IX-=-1
if %ARGV_BASE_IX% GTR 3 goto :scan_argv_read
set "ARGV_BASE="
if %ARGV_BASE_IX%==1 if defined TEMP if exist "%TEMP%\" set "ARGV_BASE=%TEMP%"
if %ARGV_BASE_IX%==2 if defined TMP if exist "%TMP%\" if /I not "%TMP%"=="%TEMP%" set "ARGV_BASE=%TMP%"
if %ARGV_BASE_IX%==3 if defined SHIM_DIR if exist "%SHIM_DIR%\" if /I not "%SHIM_DIR%"=="%TEMP%" if /I not "%SHIM_DIR%"=="%TMP%" set "ARGV_BASE=%SHIM_DIR%"
if not defined ARGV_BASE goto :scan_argv_base
set "ARGV_TRIES=0"
:scan_argv_dir
set /a ARGV_TRIES-=-1
if %ARGV_TRIES% GTR 20 goto :scan_argv_base
set "ARGV_TRY=%ARGV_BASE%\qontinui-shim-argv-%ARGV_STAMP%-%RANDOM%-%RANDOM%"
md "%ARGV_TRY%" 2>nul || goto :scan_argv_dir
set "ARGV_DIR=%ARGV_TRY%"
rem The capture is written, and read back, in code page 65001 (UTF-8), which
rem holds every character the dispatch parses. In the console's own code page
rem the echo maps characters it cannot encode to a best-fit lookalike, so a
rem typographic or fullwidth quote (U+201C, U+FF02) or a combining diaeresis
rem became a `"` the check below toggled on while the dispatch did not
rem (review 19 A2), and a fullwidth hyphen (U+FF0D) before c read as `-c` (A3). The switch is
rem checked by asking chcp again; a switch that did not hold leaves the
rem capture in the old code page, checked strictly (CP_OK=0). With no
rem console (CP_NOCON, above) no chcp runs at all: the capture is written
rem and read in the one code page this cmd has, and checked strictly.
rem WRITE_CP is the code page the capture is written in, which the read
rem must still see (below). The old code page is restored right after the
rem read, before anything runs. chcp
rem is run by its full path: by bare name cmd looks in the current directory
rem first, so a chcp.bat there ran inside the shim (review 20 A2).
rem Shims running side by side in one console switch its code page under
rem each other, so the switch, the capture and a check of the code page
rem after it are one loop, bounded twice: a change by the time the capture
rem is read takes it again, up to 10 rounds in all (review 25 A2), and a
rem switch that did not hold is retaken twice more (CP_SWFAIL, counted on
rem its own so read-side retakes do not use it up; review 27 A1), within
rem those 10. QSHIM_CP, the code page restored after the read, is the first
rem one this run switched away from.
set "CP_ROUND=0"
:scan_argv_switch
set /a CP_ROUND-=-1
set "CP_HERE=none"
set "WRITE_CP=none"
set "CP_OK=0"
if "%CP_NOCON%"=="1" goto :scan_argv_take
for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "CP_HERE=%%d"
set "CP_NUM="
set /a "CP_NUM=CP_HERE" >nul 2>nul
if not "%CP_NUM%"=="%CP_HERE%" set "CP_HERE=none"
if not "%CP_HERE%"=="none" if not "%CP_HERE%"=="65001" if "%CP_SWITCHED%"=="0" set "QSHIM_CP=%CP_HERE%"
if not "%CP_HERE%"=="none" if not "%CP_HERE%"=="65001" set "CP_SWITCHED=1"
if not "%CP_HERE%"=="none" if not "%CP_HERE%"=="65001" %SystemRoot%\System32\chcp.com 65001 >nul 2>nul
for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "WRITE_CP=%%d"
if "%WRITE_CP%"=="65001" set "CP_OK=1"
:scan_argv_take
rem The capture is `call :scan_argv_capture %%%%*`: the line's own pass only
rem undoubles `%%%%*`, CALL's pass inserts the arguments ONCE (never scanning
rem what it inserted), and the subroutine's REM line, echoed with the prompt
rem `#`, is the file. The leading `# ` keeps a first argument of /? from
rem being REM's own /?. Every dispatch below is the same CALL, so the capture
rem holds what the tool gets, and it sits in no parenthesised block and no
rem FOR body:
rem   * a line feed that reaches the arguments (a calling batch's delayed
rem     expansion puts one there: `(claude hi!LF!)) ^| md X ^& (rem)`) ends a
rem     line outside a block, and cmd drops the rest of it. Inside the old
rem     FOR-block capture it was a command separator, so `))` closed the
rem     block and a pipe or redirect after it ran before any check (review
rem     23 A2; review 22 A3 for the plain form). The capture and the dispatch
rem     now drop the same text after it, and run none of it.
rem   * a calling batch's FOR variable (`%%c` from `for ... %%%%c in ...`) is
rem     substituted only inside a FOR body. The old captures were FOR bodies,
rem     so `claude -p %%c ^&md X` read the `&` as quoted there and the plain
rem     dispatch line ran it (review 23 A3). Out of any FOR body, the
rem     capture and the dispatch read the same text; that is also why one
rem     capture is enough (two under %%%%a and %%%%b caught `%%~$NAME:a`, review
rem     19 A1).
rem   * CALL runs nothing at all when an unquoted ^& or ^| reaches its line,
rem     so that capture is EMPTY (refused below as an operator), and it drops
rem     an unquoted < or > with the word after it and redirects nothing
rem     (measured: no file created or truncated); the dispatch drops the same.
rem   * the line feed also drops what follows %%%%* on the line, and on a
rem     dispatch that is the shim's own tail (`--session-id <pin>`), so the
rem     tool ran with the text before the line feed and UNPINNED. The capture
rem     CALL therefore ends with a sentinel this run draws (QSHIM_SENT, 13
rem     characters): a capture without it was cut short, and is refused below
rem     (QSHIM_OPS=4) with nothing run.
if not defined QSHIM_SENT set /a "QSHIM_S1=100000-(0-%RANDOM%)"
if not defined QSHIM_SENT set /a "QSHIM_S2=100000-(0-%RANDOM%)"
if not defined QSHIM_SENT set "QSHIM_SENT=#%QSHIM_S1%%QSHIM_S2%"
set "prompt=#"
call :scan_argv_capture %%* %%QSHIM_SENT%% >"%ARGV_DIR%\argv.txt"
@echo off
:scan_argv_read
rem The scan and the operator check below read the capture as the DISPATCH
rem line's parser will see it: with delayed expansion OFF, which is how every
rem dispatch runs (review 22 A1), so a `!` is text to both and a `!` pair
rem cannot hide an operator (`!a&calc!`). It is read once, here, and only
rem compared from here on, never re-expanded, except where the cluster walk
rem below takes a FOR /F token into TC or TQ: there delayed expansion reads
rem a `!` again (`-p-res!ume` reads as `--resume`). Only the session-choice
rem letter (TC) and the dash re-read (TLONG) are read from those copies, so
rem the re-read can change a verdict only for a token Claude Code refuses
rem (a `!` among a cluster's letters is an unknown option, and one in a long
rem option's name leaves it unknown); inside an inline value it keeps the
rem prefix the walk reads. The two cluster rules, a last dash and a last
rem `n`, read the token itself (TMB, review 40 A1). A re-read value flag
rem reads TLONG, as the choice flags do, so a `!` changes it only in a name
rem Claude Code refuses. No operator is read in any of these places.
set "RAWOPS="
set "CAP_LINES=0"
set "CAP_FILE=0"
if defined ARGV_DIR if exist "%ARGV_DIR%\argv.txt" set "CAP_FILE=1"
if defined ARGV_DIR for /f "usebackq delims=" %%L in ("%ARGV_DIR%\argv.txt") do set "RAWOPS=%%L"
if defined ARGV_DIR for /f "usebackq delims=" %%L in ("%ARGV_DIR%\argv.txt") do set /a CAP_LINES-=-1
rem The code page is asked again once the capture is READ (the read decodes
rem it in the console's code page, which a peer can switch until then): a
rem change takes the capture again, up to 10 rounds in all (review 25 A2).
set "CP_AFTER=none"
if "%CP_NOCON%"=="0" for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "CP_AFTER=%%d"
if defined ARGV_DIR if not "%CP_AFTER%"=="%WRITE_CP%" if %CP_ROUND% LSS 10 goto :scan_argv_switch
rem Taken again, too, when the switch itself did not hold (a peer restored
rem its code page between this run's chcp and the read of it): 3 tries,
rem counted apart from the read-side retakes (review 27 A1), within the 10
rem rounds; a console that never takes 65001 is checked strictly after that.
if defined ARGV_DIR if not "%CP_HERE%"=="none" if not "%WRITE_CP%"=="65001" if %CP_SWFAIL% LSS 2 if %CP_ROUND% LSS 10 set /a CP_SWFAIL-=-1 & goto :scan_argv_switch
rem A read in another code page than the write is checked strictly (CP_OK=0)
rem when that code page is on the single-byte list (437, 708, 720, 737,
rem 775, 850-866, 869, 874, 1250-1258, 28591-28606, 20127, 20866, 21866),
rem and refused (CP_CHANGED,
rem below) in any other: in a multi-byte one the UTF-8 bytes before an
rem operator can decode as one character that swallows it. A deny-list of
rem 932, 936, 949 and 950 let 54936, 1361 and 20932 through (review 26 A2).
rem A read in 65001 is checked strictly too: cmd's UTF-8 read keeps every
rem ASCII byte as itself (review 28 A1), but a write in another code page
rem may have best-fitted a quote, so it is not a matching read. Either way
rem the WRITE code page must be known as well (CP_WSB: the same list, or
rem 65001): a 932 write read in 65001 brought its trail bytes 0x40-0x7E
rem back as ASCII (review 29 A2). A capture
rem written in 65000 (UTF-7, where cmd writes ^& as +ACY-) is not checked
rem and is refused with that reason (CP_U7, QSHIM_OPS=9; review 28).
rem Arithmetic in this file is `set /a X-=-1`, never a plus: a console in
rem 65000 decodes the batch as UTF-7 too, where a plus opens a shift
rem sequence, `set /a X+=1` stopped counting, and with no capture dir the
rem shim never ended.
set "CP_SB=0"
set "CP_AN="
set /a "CP_AN=CP_AFTER" >nul 2>nul
if not "%CP_AN%"=="%CP_AFTER%" set "CP_AN=0"
for %%P in (437 708 720 737 775 869 874 20127 20866 21866) do if "%CP_AN%"=="%%P" set "CP_SB=1"
if %CP_AN% GEQ 850 if %CP_AN% LEQ 866 set "CP_SB=1"
if %CP_AN% GEQ 1250 if %CP_AN% LEQ 1258 set "CP_SB=1"
if %CP_AN% GEQ 28591 if %CP_AN% LEQ 28606 set "CP_SB=1"
if "%CP_AN%"=="65001" set "CP_SB=1"
set "CP_WSB=0"
set "CP_WN="
set /a "CP_WN=WRITE_CP" >nul 2>nul
if not "%CP_WN%"=="%WRITE_CP%" set "CP_WN=0"
for %%P in (437 708 720 737 775 869 874 20127 20866 21866) do if "%CP_WN%"=="%%P" set "CP_WSB=1"
if %CP_WN% GEQ 850 if %CP_WN% LEQ 866 set "CP_WSB=1"
if %CP_WN% GEQ 1250 if %CP_WN% LEQ 1258 set "CP_WSB=1"
if %CP_WN% GEQ 28591 if %CP_WN% LEQ 28606 set "CP_WSB=1"
if "%CP_WN%"=="65001" set "CP_WSB=1"
if defined ARGV_DIR if "%WRITE_CP%"=="65000" set "CP_U7=1"
if not "%CP_AFTER%"=="%WRITE_CP%" set "CP_OK=0"
if not "%CP_AFTER%"=="%WRITE_CP%" if not "%CP_SB%%CP_WSB%"=="11" set "CP_CHANGED=1"
setlocal EnableDelayedExpansion
rem Until review 22 the scan read a copy taken with delayed expansion
rem ON, because the dispatch ran with it on and deleted `!...!` pairs; a pair
rem holding an odd number of quotes then unquoted, at the dispatch, an
rem operator the check had seen quoted (`claude !"! &md X`). Read and
rem dispatched with it off, a `!` reaches the tool as typed and the scan reads
rem the same text: `claude ! --resume abc !` is a --resume to both (no pin).
rem The dir is referenced as !ARGV_DIR!: a `%%`-expansion here would have a
rem `!` in TEMP stripped.
if defined ARGV_DIR rd /s /q "!ARGV_DIR!" 2>nul
rem The code page belongs to the console, which other programs in it share:
rem a second shim running in the same console restores ITS old code page
rem when it ends, which can land while this one is capturing (measured with
rem parallel tests: a capture written in cp437 after this run had switched,
rem and a quote it best-fitted hid the operator). So it was asked again once
rem the capture was read, above, and a change took the capture again, up to
rem 10 rounds (review 25 A2). A read still in another code page than
rem WRITE_CP is checked strictly (CP_OK=0: every operator refuses, quoted or
rem not) when it is a known single-byte code page, which shows every ASCII
rem byte of the file as itself; a read in any other (a multi-byte one such
rem as 932, 936, 949, 950, 54936, 1361 or 20932) REFUSES the run
rem (QSHIM_OPS=3), since there the UTF-8 bytes of a character before an
rem operator decode as ONE character that swallows it (`claude
rem A-acute^|md X`: C3 81 7C read in 932 is two characters, neither a pipe;
rem review 20 A1, measured by switching to 932 between the capture and the
rem read). Refusing every changed read instead refused parallel runs in one
rem console (review 25 A2).
rem Residual: a third run switching back to WRITE_CP between the capture and
rem that read is not seen.
if "!CP_SWITCHED!"=="1" %SystemRoot%\System32\chcp.com !QSHIM_CP! >nul 2>nul
rem The echoed line is `#rem # <arguments> <sentinel># ` (7 characters
rem before the arguments, the separating space, the 13-character sentinel and
rem 2 more after), alone in the file but for blank lines; anything else (a
rem line feed cut the sentinel off, above) is a failure. A file with no line at all is CALL having run nothing,
rem which an unquoted ^& or ^| does (CAP_EMPTY, refused below, QSHIM_OPS=8).
set "CAPTURED=0"
set "CAP_EMPTY=0"
set "RAW="
set "CAP_HEAD=#rem # "
if "!CAP_FILE!!CAP_LINES!"=="10" set "CAP_EMPTY=1"
set "CAP_TAIL=!QSHIM_SENT!# "
rem The head and tail are matched by substitution, not IF == (review 29 A1;
rem the tail is digits, `#` and a space).
set "CX=!RAWOPS:~0,7!"
if defined CX set "CX=!CX:#rem # =!"
set "CY=!RAWOPS:~-15!"
if defined CY for %%T in ("!CAP_TAIL!") do set "CY=!CY:%%~T=!"
if "!CAP_LINES!"=="1" if defined RAWOPS if not defined CX if not defined CY set "CAPTURED=1"
if "!CP_CHANGED!"=="1" set "CAPTURED=0"
if "!CP_CHANGED!"=="1" set "CAP_EMPTY=0"
if "!CP_U7!"=="1" set "CAPTURED=0"
if "!CP_U7!"=="1" set "CAP_EMPTY=0"
if "!CAPTURED!"=="1" set "RAW=!RAWOPS:~7,-15!"
set "CX="
if defined RAW set "CX=!RAW:~-1!"
if defined CX set "CX=!CX: =!"
if defined RAW if not defined CX set "RAW=!RAW:~0,-1!"
set "VALUE_FLAGS= --name -n --model --fallback-model --permission-mode --permission-prompt-tool --append-system-prompt --append-system-prompt-file --system-prompt --system-prompt-file --output-format --input-format --settings --setting-sources --agent --agents --effort --max-turns --max-budget-usd --json-schema --plugin-dir --autocompact --debug-file --environment --permission-prompts --plugin-url --remote-control-session-name-prefix --system-prompt-snapshot --prefill --prefill-b64 --deep-link-cwd-b64 --thinking --thinking-display --max-thinking-tokens --task-budget --advisor --agent-name --agent-id --agent-color --agent-type --team-name --teammate-mode --parent-session-id --lead-verify-key --append-subagent-system-prompt --append-subagent-system-prompt-file --plan-mode-instructions --inherit-permission-mode --launch-model-request --watch-artifact --watch-artifact-no-autoreact --deep-link-repo --deep-link-last-fetch --resume-session-at --resume-drops-turn --rewind-files --fast-mode --workload --client-data-url --managed-settings --project-config-root --plugin-dir-no-mcp --proactivity --messaging-socket-path --sdk-url --runner-declares --session-began-as-copy --initialize-fields --instruction-dirs --forward-home-settings --attach-serve --pool --correlation-id --metadata --ref --on-branch "
set "CHOICE_FLAGS= --session-id --resume -r --continue -c --from-pr --teleport --cloud --remote "
set "VARIADIC_FLAGS= --add-dir --allowedTools --allowed-tools --disallowedTools --disallowed-tools --mcp-config --tools --betas --file --channels --dangerously-load-development-channels "
set "TOK="
set "HAS_TOK=0"
set "IN_QUOTES=0"
set "SKIP_VALUE=0"
set "OPTS_ENDED=0"
set "PREV_APF=0"
set "PREV_TAKER=0"
set "DASH_CLUSTER=0"
set "QSHIM_BARE=0"
set "QSHIM_DD=0"
set "WD="
rem Length of RAW minus one (binary search), so the walk below is one
rem parenthesized FOR /L block: a goto per character costs ~2 ms each.
set "RAW_LEN=0"
set "LEN_REST=!RAW!"
if defined RAW for %%P in (4096 2048 1024 512 256 128 64 32 16 8 4 2 1) do (
  set "LEN_CH=!LEN_REST:~%%P,1!"
  if defined LEN_CH (
    set "LEN_REST=!LEN_REST:~%%P!"
    set /a "RAW_LEN-=-%%P"
  )
)
if defined RAW set /a "RAW_LEN-=-1"
rem Whether RAW holds a quote or a tab at all (review 30 A4, inline since
rem review 31 A4): removing them shortens it, so one is present iff
rem nothing is left at the last index. The walk skips those tests then.
rem An empty text has no class: the census is skipped there (its test
rem would read every class as present; review 33 A4).
set /a "LASTI=RAW_LEN-1"
set "HAS_Q=0"
set "QL_S=!RAW!"
if defined QL_S set "QL_S=!QL_S:"=!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !RAW_LEN! GTR 0 set "HAS_Q=1"
set "HAS_T=0"
set "QL_S=!RAW!"
if defined QL_S set "QL_S=!QL_S:	=!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !RAW_LEN! GTR 0 set "HAS_T=1"
rem Clear the argument-sized temporaries first: every SET costs time
rem linear in the environment's size, about ten SETs per character
rem below.
set "QL_S="
set "RAWOPS="
rem One pass more than RAW's length: the last C is empty and ends the token.
rem Each character is classed by substitution, CK: E none (past the end), Q
rem a quote, W a space or tab, O any other.
rem Not by IF ==, which compares linguistically: there U+204D equals a
rem quote, U+205F a space, U+02C6 a caret, and U+FEFF, U+FE0F, U+00AD and
rem some 2500 others equal nothing (review 29 A1); `!C:x=!` matches x alone.
rem Exact too: a bare `--` (two characters, all `-`), a value flag and
rem --append-system-prompt-file in both spellings (a case-sensitive IF ==
rem AND an ordinal substitution that leaves nothing: the substitution
rem matches the flag's bytes alone, ASCII case aside, and the IF rules out
rem the case; review 30 A1: `<U+FEFF>--name -c` read the prompt word as
rem --name and skipped the real -c; review 31 A1: `<U+FEFF>--append-system-
rem prompt-file <delivered>` kept the policy sha), the `=` after the
rem latter (FOR /F "delims==" splits `a<it>b` at `=` alone, an ordinal
rem test), and the delivered policy file (IF
rem /I == AND the substitution: a path, so case aside). All of that
rem holds for a capture read in UTF-8 only: with CP_OK=0 a best-fitted
rem dash or `=` (U+FF0D, U+FF1D) may read as the flag's, so there the
rem policy sha is dropped after the walk (review 32 A1).
rem Still IF /I ==, linguistic: the choice flags and their prefixes and
rem the replacement-prompt flags. A word that only LOOKS like one of those
rem means no pin, or no policy sha, as when the user passes it; a
rem byte-exact one always matches. In the strict check (CP_OK=0, a capture not read in
rem UTF-8, or no console) a best-fitted dash or quote may make a word
rem look like a value flag or hide one: there every blank-separated word,
rem quotes dropped, that is a choice flag or starts with a choice prefix
rem means the user chose, whatever the walk skipped (review 30 A2).
for /L %%I in (0,1,!RAW_LEN!) do (
  set "C=!RAW:~%%I,1!"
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
  )
  if "!CK!"=="E" (
    set "SPLIT=1"
  ) else if "!CK!"=="Q" (
    set /a "IN_QUOTES=1-IN_QUOTES"
    set "HAS_TOK=1"
  ) else if "!IN_QUOTES!!CK!"=="0W" (
    set "SPLIT=1"
  ) else (
    set "TOK=!TOK!!C!"
    set "HAS_TOK=1"
  )
  if "!CP_OK!"=="0" (
    set "WB=0"
    if "!CK!"=="E" set "WB=1"
    if "!CK!"=="W" set "WB=1"
    if "!WB!"=="1" (
      if defined WD (
        for %%F in (!CHOICE_FLAGS!) do if /I "!WD!"=="%%F" set "USER_CHOSE=1"
        if /I "!WD:~0,13!"=="--session-id=" set "USER_CHOSE=1"
        if /I "!WD:~0,9!"=="--resume=" set "USER_CHOSE=1"
        if /I "!WD:~0,10!"=="--from-pr=" set "USER_CHOSE=1"
        if /I "!WD:~0,11!"=="--teleport=" set "USER_CHOSE=1"
        if /I "!WD:~0,8!"=="--cloud=" set "USER_CHOSE=1"
        if /I "!WD:~0,9!"=="--remote=" set "USER_CHOSE=1"
      )
      set "WD="
    ) else if not "!CK!"=="Q" (
      set "WD=!WD!!C!"
    )
  )
  if "!SPLIT!!HAS_TOK!"=="11" (
    set "IS_VALUE=0"
    if "!SKIP_VALUE!"=="1" (
      set "SKIP_VALUE=0"
      set "IS_VALUE=1"
    )
    rem A literal `--` anywhere, an option's value or a word past another
    rem `--` included: a tool other than claude splits at the first one, as
    rem the exe and bash shims split it (review 36 A6).
    set "TD=!TOK!"
    if defined TD set "TD=!TD:-=!"
    set "TE="
    if defined TOK set "TE=!TOK:~1,1!"
    set "TG="
    if defined TOK set "TG=!TOK:~2,1!"
    if defined TOK if not defined TD if defined TE if not defined TG set "QSHIM_DD=1"
    set "TP="
    if "!PREV_APF!"=="1" set "TP=!TOK!"
    set "APF_NEXT=0"
    set "THIS_TAKER=0"
    set "TLONG="
    if "!IS_VALUE!"=="0" if "!OPTS_ENDED!"=="0" (
      set "TX=!TOK!"
      if defined TX set "TX=!TX:-=!"
      set "T1="
      set "T2="
      if defined TOK set "T1=!TOK:~1,1!"
      if defined TOK set "T2=!TOK:~2,1!"
      if defined TOK if not defined TX if defined T1 if not defined T2 set "OPTS_ENDED=1"
      if defined TOK if not defined TX if defined T1 if not defined T2 set "QSHIM_BARE=1"
      for %%F in (!CHOICE_FLAGS!) do if /I "!TOK!"=="%%F" set "USER_CHOSE=1"
      if /I "!TOK:~0,13!"=="--session-id=" set "USER_CHOSE=1"
      if /I "!TOK:~0,9!"=="--resume=" set "USER_CHOSE=1"
      if /I "!TOK:~0,10!"=="--from-pr=" set "USER_CHOSE=1"
      if /I "!TOK:~0,11!"=="--teleport=" set "USER_CHOSE=1"
      if /I "!TOK:~0,8!"=="--cloud=" set "USER_CHOSE=1"
      if /I "!TOK:~0,9!"=="--remote=" set "USER_CHOSE=1"
      for %%F in (!VALUE_FLAGS!) do if "!TOK!"=="%%F" (
        set "TZ=!TOK:%%F=!"
        if not defined TZ set "SKIP_VALUE=1"
      )
      rem A token that takes the NEXT one as its value whatever it looks
      rem like (review 39 A2): a variadic option (its first value is taken
      rem unconditionally: `--add-dir -c` names a directory, `--add-dir --
      rem -c` a directory `--`), a cluster whose letters end in a re-read
      rem `-n` (`-pn`, `-cpn`), and a cluster's dash re-read naming a value
      rem flag or a variadic option (`-p-name`, `-p-add-dir`): SKIP_VALUE,
      rem as for a whole value flag, so that word is never a choice or a
      rem terminator. Any short-option cluster may take the next word
      rem (THIS_TAKER), so a policy flag right after one is not counted as
      rem an option (review 35 A8). After `-pd` Claude Code does read the
      rem flag (`-d` takes an optional value, never an option-looking one):
      rem there the sha is dropped, the safe direction. A cluster whose last
      rem character is a dash drops the sha too. Made of boolean letters
      rem alone (`-p-`, `-cp-`: each re-reads the rest, and the last re-reads
      rem `--`, the terminator), it ends the options without a literal `--`
      rem (OPTS_ENDED, review 39), and the dispatch puts the hook, the MCP
      rem config and the pin BEFORE the arguments as for a bare `--`
      rem (QSHIM_BARE; review 35 A1). With a value letter in it (`-n-`, `-r-`)
      rem the letter takes the rest as its value and nothing ends, so the
      rem flags are appended, after a --settings of the user's own (review
      rem 36). In any cluster, the first character after the boolean `p`s
      rem and `v`s decides the choice (review 36 A7, review 37 A4), as
      rem commander reads it: a boolean letter re-reads the rest, a value
      rem letter takes it, and an unknown one is refused. A `c` or an `r`
      rem chooses a session (`-pc`, `-vr x`, `-rabc`, `-c-`, `-pr-`); anything
      rem else ends the letters without one (`-dc`, `-nc`, `-n-`, `-xc`). The
      rem first character after the whole boolean run (`c`, `p` and `v`) then
      rem decides the rest (review 38 A1, review 39 A1): a dash makes the rest
      rem a long option (`-p-resume`, `-c-system-prompt`, `-pc-append-system-
      rem prompt-file=x`), TLONG, read below as a whole token is: a session
      rem choice (`-p-continue`, `-v-session-id=abc`), a replacement prompt,
      rem or a value flag that takes the next word, and the policy sha is
      rem dropped for it, the safe direction for a re-read
      rem --append-system-prompt-file (`-p-c` is `--c`, and chooses nothing).
      rem FOR /F skips the leading letters and keeps the rest whole
      rem (tokens=*; eol is a delimiter, so it never ends a line), and more
      rem FORs tell a lone c or r and a lone dash, case-sensitively, with no
      rem comparison on a character. Those copies of the token pass through
      rem delayed expansion again, so a `!` in them is read twice; see
      rem :scan_argv_read. The two cluster rules, a last dash and a last `n`,
      rem read the token itself instead (review 40 A1); the re-read value
      rem flag below reads TLONG, so a `!` changes it only in a name Claude
      rem Code refuses. TMB is set when any
      rem character between the leading dash and the last one is not a
      rem boolean letter (a FOR /F with c, p and v as delimiters, case-
      rem sensitive, runs its body only then, and the body assigns a
      rem constant, never argument text, so a `!` keeps TMB set). With TMB
      rem unset, a last dash re-reads `--`, the terminator (`-p-`, `-cp-`;
      rem not `-C-`, `-p--` or `-p-c-`, which Claude Code refuses), and a
      rem last `n` takes the next word (`-pn`, `-cpn`; not `-n!`, `-pn!`).
      for %%F in (!VARIADIC_FLAGS!) do if "!TOK!"=="%%F" (
        set "TZ=!TOK:%%F=!"
        if not defined TZ set "THIS_TAKER=1"
        if not defined TZ set "SKIP_VALUE=1"
      )
      set "TF=!TOK:~0,1!"
      if defined TF set "TF=!TF:-=!"
      set "TS="
      if defined T1 set "TS=!T1:-=!"
      if not defined TF if defined TS if defined T2 (
        set "THIS_TAKER=1"
        set "TL=!TOK:~-1!"
        set "TL=!TL:-=!"
        if not defined TL set "DASH_CLUSTER=1"
        set "TMB="
        for /f "eol=c delims=cpv" %%A in ("!TOK:~1,-1!") do set "TMB=1"
        if not defined TL if not defined TMB set "QSHIM_BARE=1"
        if not defined TL if not defined TMB set "OPTS_ENDED=1"
        if not defined TMB for /f "tokens=2 delims=n" %%A in ("x!TOK:~-1!y") do set "SKIP_VALUE=1"
        set "TC="
        for /f "tokens=* eol=p delims=pv" %%A in ("!TOK:~1!") do set "TC=%%A"
        set "TR="
        if defined TC for /f "tokens=2 delims=cr" %%A in ("x!TC:~0,1!y") do set "TR=%%A"
        if defined TR set "USER_CHOSE=1"
        set "TQ="
        for /f "tokens=* eol=c delims=cpv" %%A in ("!TOK:~1!") do set "TQ=%%A"
        set "TR="
        if defined TQ for /f "tokens=2 delims=-" %%A in ("x!TQ:~0,1!y") do set "TR=%%A"
        if defined TR set "TLONG=-!TQ!"
      )
      if defined TLONG (
        set "KEEP_POLICY_SHA=0"
        for %%F in (!VALUE_FLAGS!) do if "!TLONG!"=="%%F" (
          set "TZ=!TLONG:%%F=!"
          if not defined TZ set "SKIP_VALUE=1"
        )
        for %%F in (!VARIADIC_FLAGS!) do if "!TLONG!"=="%%F" (
          set "TZ=!TLONG:%%F=!"
          if not defined TZ set "SKIP_VALUE=1"
        )
        for %%F in (!CHOICE_FLAGS!) do if /I "!TLONG!"=="%%F" set "USER_CHOSE=1"
        if /I "!TLONG:~0,13!"=="--session-id=" set "USER_CHOSE=1"
        if /I "!TLONG:~0,9!"=="--resume=" set "USER_CHOSE=1"
        if /I "!TLONG:~0,10!"=="--from-pr=" set "USER_CHOSE=1"
        if /I "!TLONG:~0,11!"=="--teleport=" set "USER_CHOSE=1"
        if /I "!TLONG:~0,8!"=="--cloud=" set "USER_CHOSE=1"
        if /I "!TLONG:~0,9!"=="--remote=" set "USER_CHOSE=1"
      )
      rem --append-system-prompt-file, both spellings, exactly as a value
      rem flag is (review 31 A1), never as an option's value, and only
      rem before a `--` that is not itself a value (past it the word is a
      rem prompt), as the exe and bash shims read it (review 34). The
      rem option is not variadic, so each occurrence replaces the last:
      rem the sha is cleared here and kept again only if THIS value is the
      rem delivered file (review 35 A7).
      if "!PREV_TAKER!"=="0" (
        if "!TOK!"=="--append-system-prompt-file" (
          set "TZ=!TOK:--append-system-prompt-file=!"
          if not defined TZ set "KEEP_POLICY_SHA=0"
          if not defined TZ set "APF_NEXT=1"
        )
        set "TY=!TOK:~0,27!"
        set "TV="
        if "!TY!"=="--append-system-prompt-file" (
          set "TZ=!TY:--append-system-prompt-file=!"
          if not defined TZ for /f "delims==" %%A in ("a!TOK:~27,1!b") do set "TV=%%A"
          set "TW=0"
          if defined TV set "TW=1"
          if defined TV set "TV=!TV:a=!"
          if "!TW!"=="1" if not defined TV set "KEEP_POLICY_SHA=0"
          if "!TW!"=="1" if not defined TV set "TP=!TOK:~28!"
        )
      )
    )
    rem Policy-delivery and replacement-prompt flags. The delivered file is
    rem matched exactly in a UTF-8 capture, ignoring case only (IF /I == AND
    rem a substitution that leaves nothing): a lookalike path would keep a policy sha for
    rem a file never delivered. A delivered path holding `=` never matches
    rem (the substitution ends its search text at the first `=`), which
    rem drops the sha: the safe direction, a residual (review 31 A2).
    if defined TP if defined QONTINUI_POLICY_DELIVERED_FILE if /I "!TP!"=="!QONTINUI_POLICY_DELIVERED_FILE!" (
      for %%T in ("!QONTINUI_POLICY_DELIVERED_FILE!") do set "TZ=!TP:%%~T=!"
      if not defined TZ set "KEEP_POLICY_SHA=1"
    )
    set "PREV_APF=!APF_NEXT!"
    set "PREV_TAKER=!THIS_TAKER!"
    rem Replacement prompts are read ahead of the terminator, values
    rem included, and in a cluster's dash re-read (TLONG, review 38 A2):
    rem every option spelling the exe and bash shims read (they read the
    rem options Claude Code reads), and whole words in value slots too,
    rem which they do not, the conservative direction. Past a `--` that
    rem ends the options such a word is prompt text there too (review 35
    rem A8).
    if "!OPTS_ENDED!"=="0" (
      if /I "!TOK!"=="--system-prompt" set "REPLACEMENT_PROMPT=1"
      if /I "!TOK!"=="--system-prompt-file" set "REPLACEMENT_PROMPT=1"
      if /I "!TOK:~0,16!"=="--system-prompt=" set "REPLACEMENT_PROMPT=1"
      if /I "!TOK:~0,21!"=="--system-prompt-file=" set "REPLACEMENT_PROMPT=1"
      if defined TLONG (
        if /I "!TLONG!"=="--system-prompt" set "REPLACEMENT_PROMPT=1"
        if /I "!TLONG!"=="--system-prompt-file" set "REPLACEMENT_PROMPT=1"
        if /I "!TLONG:~0,16!"=="--system-prompt=" set "REPLACEMENT_PROMPT=1"
        if /I "!TLONG:~0,21!"=="--system-prompt-file=" set "REPLACEMENT_PROMPT=1"
      )
    )
    set "TOK="
    set "HAS_TOK=0"
  )
)
rem A capture that failed reads as a choice (no pin, no policy sha) until
rem the check below refuses the run. An EMPTY one (CALL ran nothing, an
rem unquoted ^& or ^|) is refused there too, and scans as no arguments.
if "!CAPTURED!!CAP_EMPTY!"=="00" (
  set "USER_CHOSE=1"
  set "KEEP_POLICY_SHA=0"
)
rem A capture not read in UTF-8 (CP_OK=0) keeps no policy sha: a
rem best-fitted lookalike (U+FF0D U+FF0D, U+FF1D for `=`) may have read
rem as --append-system-prompt-file there (review 32 A1).
if "!CP_OK!"=="0" set "KEEP_POLICY_SHA=0"
rem A short cluster ending in a dash may have ended the options (`-p-`):
rem the walk read on past it, so the sha is dropped (review 35 A1).
if "!DASH_CLUSTER!"=="1" set "KEEP_POLICY_SHA=0"
rem A backslash before a quote: the CRT reads `\"` as a literal quote (and
rem `\\"` as a backslash and a real one), where the walk reads a quote, so
rem the arguments Claude Code gets may not be the words read here: `"a\"
rem --append-system-prompt-file <delivered> \"b"` is ONE prompt argument
rem there and no file is read (review 36 A1). The sha is dropped, the safe
rem direction. Present iff removing every `\"` shortens the text.
set "QL_S=!RAW!"
if defined QL_S set "QL_S=!QL_S:\"=!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !RAW_LEN! GTR 0 set "KEEP_POLICY_SHA=0"
set "QL_S="
rem ---- operator check: refuse a bare ^ & | < > ) before any dispatch --------
rem This walk reads the echo-captured line, with no argument on a line that
rem runs: the earlier guard tested `[%%1]` in an IF, and an argument can
rem complete that IF itself (`^^"x] NEQ [y] md X ^"` ran md; review 18 A1).
rem Outside quotes a caret, & | < > or ) refuses the run (exit 255, nothing
rem dispatched); an EMPTY capture is CALL having run nothing for an unquoted
rem ^& or ^|, and is refused too (8, below). A caret is refused because it
rem changes how the dispatch reads what follows (`^"` is not a quote there),
rem so the walk never has to model one. A `)` stays refused, as it was while
rem the dispatches sat inside IF blocks. An operator inside quotes reaches the
rem tool as text, and so the quotes must CLOSE: a run whose quotes are
rem left open (`claude !"! hi`, or a line feed that cut a quoted prompt
rem short, `call claude -p "!A!"`) is refused (QSHIM_OPS=6), since what this
rem shim appends after it would land inside the user's last argument (review
rem 23 A4). When the capture could not be taken in UTF-8 (CP_OK=0) a quote is
rem not trusted and an operator anywhere refuses the run, since a best-fit
rem quote must not hide one. A run whose arguments could not be captured is
rem refused too (fail closed), with the reason: no writable capture dir
rem (QSHIM_OPS=2), a code page that changed between the capture and its read
rem (3), or a capture the shape check refuses (4). The strict CP_OK=0
rem refusal has its own reason (5; quoting does not help there), and so does
rem a run past 7800 characters (7), and so does an EMPTY capture (8): CALL
rem ran nothing, for an unquoted ^& or ^| or for a line past 8191 characters
rem (measured: 8160 characters of arguments).
rem Every dispatch runs with delayed expansion OFF (review 22 A1), so a `!`
rem reaches the tool as typed, as the scan read it, and in no block.
rem Every dispatch is a CALL, as the capture is, .exe targets included, so
rem the walk reads what the tool gets. A .cmd or .bat target (npm installs
rem claude as a claude.cmd) entered with CALL runs in this script's
rem environment, the guard set and the policy marker cleared; entered without
rem CALL, npm's cmd-shim (`endLocal & goto #_undefined_# ...`) ended THIS
rem script's setlocal, and the tool ran with the guard unset and the caller's
rem policy marker back (review 22 A2). CALL expands `%%` a second time, and
rem `call "%%REAL%%" %%*` handed it the argument text for that second pass,
rem so a quote the check saw could be gone and an operator behind it live
rem (review 21 A1: `claude %%"%%^"%%"%%&md X` ran md). Every CALL line
rem therefore names its values DOUBLED (`%%%%*`, `%%%%REAL%%%%`, ...): the first
rem pass only undoubles them, and CALL's own pass inserts each value once,
rem never scanning what it inserted. Measured: `%%"%%^"%%"%%&md X`,
rem `"50%% done"`, `%%%%x`, `%%0 %%1 %%~dp0`, `%%a` and `a%%*b` all reach the
rem target as typed, a caret inside quotes is not doubled, and an argument
rem of /? reaches the target rather than printing CALL's own help.
set "QSHIM_OPS=0"
set "OPS_TEXT="
if "!CAPTURED!"=="1" (
  set "OPS_TEXT=!RAW!"
) else if "!CAP_EMPTY!"=="1" (
  set "QSHIM_OPS=8"
) else if not defined ARGV_DIR (
  set "QSHIM_OPS=2"
) else if "!CP_U7!"=="1" (
  set "QSHIM_OPS=9"
) else if "!CP_CHANGED!"=="1" (
  set "QSHIM_OPS=3"
) else (
  set "QSHIM_OPS=4"
)
set "RAW="
set "OPS_LEN=0"
set "LEN_REST=!OPS_TEXT!"
if defined OPS_TEXT for %%P in (4096 2048 1024 512 256 128 64 32 16 8 4 2 1) do (
  set "LEN_CH=!LEN_REST:~%%P,1!"
  if defined LEN_CH (
    set "LEN_REST=!LEN_REST:~%%P!"
    set /a "OPS_LEN-=-%%P"
  )
)
set "OQ=0"
set "QPAR=0"
rem Which classes the text holds at all (review 30 A4): removing a class's
rem characters shortens the text, so the class is present iff nothing is
rem left at the last index (review 31 A4: no CALL for the census). With no
rem operator the walk is skipped and the quote count (one CALL of :qlen,
rem only when the text holds a quote) decides QPAR, which is the gain on a
rem long argument (review 31 C2); else the walk runs as before. Exact.
set "LASTI=!OPS_LEN!"
set "OPS_FULL=0"
if defined OPS_TEXT set /a "OPS_FULL=OPS_LEN-(-1)"
set "HAS_Q=0"
set "QL_S=!OPS_TEXT!"
if defined QL_S set "QL_S=!QL_S:"=!"
set "QS_Q=!QL_S!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !OPS_FULL! GTR 0 set "HAS_Q=1"
set "HAS_P=0"
set "QL_S=!OPS_TEXT!"
if defined QL_S set "QL_S=!QL_S:^=!"
if defined QL_S set "QL_S=!QL_S:&=!"
if defined QL_S set "QL_S=!QL_S:|=!"
if defined QL_S set "QL_S=!QL_S:<=!"
if defined QL_S set "QL_S=!QL_S:>=!"
if defined QL_S set "QL_S=!QL_S:)=!"
set "CX="
if defined QL_S for %%L in (!LASTI!) do set "CX=!QL_S:~%%L,1!"
if not defined CX if !OPS_FULL! GTR 0 set "HAS_P=1"
if "!HAS_P!!HAS_Q!"=="01" (
  set "QL_S=!QS_Q!"
  call :qlen
  set /a "QPAR=(OPS_FULL-QL_N)&1"
)
set "QS_Q="
set "QL_S="
if "!HAS_P!"=="1" for /L %%I in (0,1,!OPS_LEN!) do (
  set "C=!OPS_TEXT:~%%I,1!"
  set "CK=O"
  if not defined C set "CK=E"
  if defined C (
    if "!HAS_Q!"=="1" (
      set "CX=!C:"=!"
      if not defined CX set "CK=Q"
    )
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
    set "CX=!C:)=!"
    if not defined CX set "CK=P"
  )
  if "!CK!"=="Q" (
    set /a "QPAR=1-QPAR"
    if "!CP_OK!"=="1" set /a "OQ=1-OQ"
  ) else if "!OQ!!CK!"=="0P" (
    if "!QSHIM_OPS!"=="0" set "QSHIM_OPS=1"
  )
)
if "!QSHIM_OPS!!CP_OK!"=="10" set "QSHIM_OPS=5"
if "!QPAR!"=="1" if "!QSHIM_OPS!"=="0" set "QSHIM_OPS=6"
rem The dispatch line adds the hook and MCP paths and the pin to these
rem arguments; near cmd's 8191-character line limit its CALL failed with exit
rem 1 and no word of why (review 24 A7). Refused with the reason instead.
rem The tool's path, the two config paths and the pin count too (review 25
rem A7): 50 for `--session-id ` and the pin, with room to spare.
set "DISP_LEN=50"
for %%V in (REAL SETTINGS_ARGS MCPCFG_ARGS) do (
  set "LEN_REST=!%%V!"
  if defined LEN_REST (
    set /a "DISP_LEN-=-1"
    for %%P in (4096 2048 1024 512 256 128 64 32 16 8 4 2 1) do (
      set "LEN_CH=!LEN_REST:~%%P,1!"
      if defined LEN_CH (
        set "LEN_REST=!LEN_REST:~%%P!"
        set /a "DISP_LEN-=-%%P"
      )
    )
  )
)
set /a "DISP_LEN-=-OPS_LEN"
if !DISP_LEN! GTR 7800 if "!QSHIM_OPS!"=="0" set "QSHIM_OPS=7"
rem :scan_args_done below is the slice anchor of the scan tests in
rem src/claude_env.rs (they extract from set "USER_CHOSE=0" to it): keep it.
endlocal & endlocal & set "USER_CHOSE=%USER_CHOSE%" & set "KEEP_POLICY_SHA=%KEEP_POLICY_SHA%" & set "REPLACEMENT_PROMPT=%REPLACEMENT_PROMPT%" & set "QSHIM_OPS=%QSHIM_OPS%" & set "QSHIM_BARE=%QSHIM_BARE%" & set "QSHIM_DD=%QSHIM_DD%"
:scan_args_done
if "%QSHIM_OPS%"=="1" (
  >&2 echo qontinui shim: refusing to run %TOOL%: an argument holds an unquoted ^^ ^& ^| ^< ^> or ^), which cmd would run as a command. Quote it.
  exit /b 255
)
if "%QSHIM_OPS%"=="2" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments could not be captured to check them: no capture dir could be made in TEMP ^(!TEMP!^), TMP ^(!TMP!^) or the shim dir ^(!SHIM_DIR!^).
  exit /b 255
)
if "%QSHIM_OPS%"=="8" (
  >&2 echo qontinui shim: refusing to run %TOOL%: cmd ran nothing for its arguments, which an unquoted ^& or ^| in one does ^(quote it^), and so do an unquoted ^< or ^> with no word after it and a line past cmd's 8191-character limit.
  exit /b 255
)
if "%QSHIM_OPS%"=="5" (
  >&2 echo qontinui shim: refusing to run %TOOL%: an argument holds ^^ ^& ^| ^< ^> or ^), and the console code page could not be held at UTF-8 to check the quotes around it ^(no console of its own, or another program in it kept switching it; quoting does not help here^). Run it again, or without those characters.
  exit /b 255
)
if "%QSHIM_OPS%"=="7" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments, with the paths and the pin this shim adds, are longer than 7800 characters, so the line that runs it would near cmd's 8191-character limit.
  exit /b 255
)
if "%QSHIM_OPS%"=="3" (
  >&2 echo qontinui shim: refusing to run %TOOL%: the console code page changed while its arguments were being checked ^(another program in this console switched it^). Run it again.
  exit /b 255
)
if "%QSHIM_OPS%"=="9" (
  >&2 echo qontinui shim: refusing to run %TOOL%: the console code page is 65000 ^(UTF-7^), in which its arguments are not checked, and it could not be switched to UTF-8. Switch the console to another code page ^(65001, UTF-8^) and run it again.
  exit /b 255
)
if "%QSHIM_OPS%"=="6" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments leave a double quote open, so what this shim appends would join the last of them. Close the quote.
  exit /b 255
)
if not "%QSHIM_OPS%"=="0" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments could not be read back as written to check them ^(a line feed in one, or an unquoted ^< or ^> with no word after it, for instance^).
  exit /b 255
)
rem The verdict must not reach the real tool's environment. (USER_CHOSE and
rem the other scan flags still do, as on main.)
set "QSHIM_OPS="
rem A bare `--` ends the options: everything after it is a prompt word, and
rem the dispatches below append after ALL the arguments, so --settings,
rem --mcp-config and the pin would reach Claude Code as prompt text (review
rem 24 A5). The exe stub and the bash twin insert theirs before the `--`
rem that ends the options (for claude the first one that is no option's
rem value, or a boolean cluster ending in a dash, `-p-`; for any other tool
rem the first literal `--`); a batch line cannot split %%* there, so for
rem claude such a run puts
rem them BEFORE the arguments, in their one-word `=` forms
rem (:dispatch_prefixed): commander gives a `--flag=value` option that value
rem alone, so even the variadic --mcp-config takes no word of the user's
rem (measured with commander 13.1.0 standing in for the bundled copy, whose
rem version was not checked; review 25 A8). A --settings of the user's own
rem later on the line wins over this one. Any other tool gets none of them
rem and is passed through bare, unpinned, when a literal `--` is anywhere in
rem its arguments (QSHIM_DD; claude's option grammar is not its own, review
rem 36 A6). QSHIM_PRE is that prefix, built here; QSHIM_BARE and QSHIM_DD
rem are cleared, so neither the scan's flags nor anything but the prefix
rem reaches the tool (review 26 A3).
if /I not "%TOOL%"=="claude" set "QSHIM_BARE=%QSHIM_DD%"
set "QSHIM_DD="
if "%QSHIM_BARE%"=="1" if /I not "%TOOL%"=="claude" (
  set "SETTINGS_ARGS="
  set "MCPCFG_ARGS="
  set "USER_CHOSE=1"
  set "QSHIM_BARE="
)
set "QSHIM_PRE="
if "%QSHIM_BARE%"=="1" if defined SETTINGS_ARGS set QSHIM_PRE=--settings="%QONTINUI_CLAUDE_HOOK_SETTINGS%"
if "%QSHIM_BARE%"=="1" if defined MCPCFG_ARGS set QSHIM_PRE=%QSHIM_PRE% --mcp-config="%QONTINUI_MCP_CONFIG%"
if "%QSHIM_BARE%"=="1" if not "%USER_CHOSE%"=="1" if defined PINNED set QSHIM_PRE=%QSHIM_PRE% --session-id=%PINNED%
set "QSHIM_BARE="

rem ---- recursion guard: a nested invocation never re-pins -------------------
rem It sits after the capture so the operator check above covers its
rem passthrough too, which dispatches the same way. The passthrough appends
rem SETTINGS_ARGS and MCPCFG_ARGS, set above for a run of our own: clear them,
rem so a nested claude is handed the arguments alone, as the exe and bash
rem guards hand them.
if "%QONTINUI_INSTALL_INTERCEPT_GUARD%"=="1" (
  set "SETTINGS_ARGS="
  set "MCPCFG_ARGS="
  set "QSHIM_PRE="
  goto :passthrough
)

rem ---- non-session invocations are NOT classified here ----------------------
rem The exe shim and the bash shim pass `claude --version` / `claude --help` and
rem the management subcommands (`claude mcp list`) through unpinned, through
rem `non_session_invocation` in src/bin/qontinui_shim.rs, the SOURCE OF TRUTH.
rem This cmd.exe FALLBACK deliberately mirrors NEITHER half, and a test there
rem pins that it carries no such classifier. A wrong "not a session" verdict
rem unpins a real session, and the scan above models only the session
rem choices, not the rest of commander's option grammar: a cluster is read
rem for its session choice only (`-pc` chooses, `-ph` is not read as help),
rem and a variadic option's first value is skipped, not read (`--betas
rem -h` is a session), where the exe and the bash shim model both. An
rem earlier classifier built on the numbered arguments was refused in review:
rem cmd splits those on , ; = too, so it unpinned sessions Claude Code reads
rem as prompts (`claude fix,-h`, `claude x=--version`).
rem The fallback fails toward PINNED: an info call or a management command
rem started through it gets --session-id like any run, as the previous release
rem did. The exe classifies from the CRT argv.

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
rem not behaviourally verified. (Both are read ahead of the `--` that ends
rem the options only; the replacement-prompt flags as option values too, the
rem conservative direction. --append-system-prompt-file counts only where
rem Claude Code reads it as an option and its LAST occurrence decides; a
rem cluster or a variadic option may take the next word, so a flag right
rem after one is not counted, and a cluster ending in a dash, or re-read as
rem a long option (`-p-append-system-prompt-file x`), drops the sha.
rem A capture not read in UTF-8 withholds it as well.)
if /I "%TOOL%"=="claude" if "%REPLACEMENT_PROMPT%"=="1" set "KEEP_POLICY_SHA=0"
if /I "%TOOL%"=="claude" if not "%KEEP_POLICY_SHA%"=="1" (
  set "QONTINUI_POLICY_DELIVERED_SHA="
  set "QONTINUI_POLICY_DELIVERED_FILE="
)

rem ---- best-effort confirmation/liveness POST (never load-bearing) ----------
rem curl is System32's, by its full path (review 22 A6): by bare name cmd
rem looks in the current directory first, as it did for chcp.
if not "%USER_CHOSE%"=="1" if defined PINNED if defined QONTINUI_INSTALL_INTERCEPT_PORT (
  if exist "%SystemRoot%\System32\curl.exe" (
    rem The cwd is read with `!` (review 38 A4): percent-expanded, a `!` in
    rem it was expanded again. The drive root's trailing backslash is
    rem doubled again, as in shim.cmd's pre-call, so the CRT keeps its
    rem closing quote a quote.
    set "CWDJSON=!CD:\=\\!"
    set "CWDJSON=!CWDJSON!?"
    set "CWDJSON=!CWDJSON:\?=\\\?!"
    set "CWDJSON=!CWDJSON:~0,-1!"
    %SystemRoot%\System32\curl.exe -fsS --connect-timeout 3 --max-time 10 -X POST "http://127.0.0.1:%QONTINUI_INSTALL_INTERCEPT_PORT%/control/session-open" -H "Content-Type: application/json" -d "{\"terminal_id\":\"%QONTINUI_TERMINAL_ID%\",\"session_id\":\"%PINNED%\",\"source\":\"startup\",\"provider\":\"%TOOL%\",\"cwd\":\"!CWDJSON!\"}" >nul 2>nul
  )
)

rem ---- diagnostic beacon: fires on EVERY real invocation (log-only runner) ---
rem Makes "did the shim run for this terminal, will it deliver --session-id /
rem --settings?" observable in the runner logs — including the passthrough path
rem that sends no session-open. Never blocks.
if defined QONTINUI_INSTALL_INTERCEPT_PORT (
  if exist "%SystemRoot%\System32\curl.exe" (
    set "BSET=false"
    if defined SETTINGS_ARGS set "BSET=true"
    set "BMCP=false"
    if defined MCPCFG_ARGS set "BMCP=true"
    set "BPIN=false"
    if defined PINNED set "BPIN=true"
    set "BUSR=false"
    if "%USER_CHOSE%"=="1" set "BUSR=true"
    %SystemRoot%\System32\curl.exe -fsS --connect-timeout 3 --max-time 10 -X POST "http://127.0.0.1:%QONTINUI_INSTALL_INTERCEPT_PORT%/control/shim-beacon" -H "Content-Type: application/json" -d "{\"terminal_id\":\"%QONTINUI_TERMINAL_ID%\",\"tool\":\"%TOOL%\",\"event\":\"invoked\",\"detail\":\"user_session_id=!BUSR! settings=!BSET! mcp_config=!BMCP! pinned=!BPIN!\"}" >nul 2>nul
  )
)

set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
if defined QSHIM_PRE goto :dispatch_prefixed
if "%USER_CHOSE%"=="1" goto :passthrough
if not defined PINNED goto :passthrough

rem ---- append the runner-pinned session id (+ claude --settings hook) -------
rem Delayed expansion OFF, and no dispatch inside a block (see the operator
rem check): every target through CALL, as the capture was, with every value
rem doubled so CALL expands it once.
setlocal DisableDelayedExpansion
rem A caller's variable named ERRORLEVEL would shadow the real one that
rem %%ERRORLEVEL%% reads after the tool (review 24 A8).
set "ERRORLEVEL="
if not defined REAL goto :pinned_by_name
call "%%REAL%%" %%* %%SETTINGS_ARGS%% %%MCPCFG_ARGS%% --session-id %%PINNED%%
exit /b %ERRORLEVEL%
:pinned_by_name
call %%TOOL%% %%* %%SETTINGS_ARGS%% %%MCPCFG_ARGS%% --session-id %%PINNED%%
exit /b %ERRORLEVEL%

:passthrough
rem User chose their own session (or no pin) — still deliver the claude
rem --settings hook so a --resume/--continue confirms via SessionStart.
set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
setlocal DisableDelayedExpansion
set "ERRORLEVEL="
if not defined REAL goto :passthrough_by_name
call "%%REAL%%" %%* %%SETTINGS_ARGS%% %%MCPCFG_ARGS%%
exit /b %ERRORLEVEL%
:passthrough_by_name
call %%TOOL%% %%* %%SETTINGS_ARGS%% %%MCPCFG_ARGS%%
exit /b %ERRORLEVEL%

:dispatch_prefixed
rem A `--` that ends the options, or a boolean cluster that does (`-p-`; see
rem the operator check): the hook, the MCP config and the pin go BEFORE the
rem arguments, each as one `--flag=value` word (QSHIM_PRE,
rem built after the operator check). The paths are quoted inside the word,
rem as SETTINGS_ARGS quotes them. QSHIM_PRE stays set in the tool's
rem environment, as PINNED, SETTINGS_ARGS and MCPCFG_ARGS do on every
rem dispatch: CALL expands it on its own pass, after any `set` on the line.
setlocal DisableDelayedExpansion
set "ERRORLEVEL="
if not defined REAL goto :dispatch_prefixed_by_name
call "%%REAL%%" %%QSHIM_PRE%% %%*
exit /b %ERRORLEVEL%
:dispatch_prefixed_by_name
call %%TOOL%% %%QSHIM_PRE%% %%*
exit /b %ERRORLEVEL%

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

rem ---- scan_argv_capture: echo the CALL'd arguments as one REM line ---------
rem Called (with its output in the capture file) as `call :scan_argv_capture
rem %%%%*`: see the capture above. Only the REM line is echoed.
:scan_argv_capture
@echo on
rem # %*#
@echo off
@exit /b 0

rem Length of QL_S into QL_N (0 when undefined), the binary search the
rem walks use; for the quote count that decides QPAR when the operator
rem walk is skipped.
:qlen
set "QL_N=0"
if not defined QL_S goto :eof
set "LEN_REST=!QL_S!"
for %%P in (4096 2048 1024 512 256 128 64 32 16 8 4 2 1) do (
  set "LEN_CH=!LEN_REST:~%%P,1!"
  if defined LEN_CH (
    set "LEN_REST=!LEN_REST:~%%P!"
    set /a "QL_N-=-%%P"
  )
)
set /a "QL_N-=-1"
goto :eof
