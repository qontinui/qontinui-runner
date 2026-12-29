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
rem   * RECURSION-GUARD: QONTINUI_INSTALL_INTERCEPT_GUARD=1, or a Claude Code
rem     session marker defined (CLAUDECODE, CLAUDE_CODE_CHILD_SESSION) ->
rem     passthrough, checked AFTER the argument capture and operator check, so a
rem     nested call whose arguments fail that check is refused (exit 255) like any other.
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
rem The scan reads the RAW command line, not the numbered arguments: cmd splits
rem those on = , ; as well as spaces, so an unquoted `--name a=-c` used to
rem leave a session-looking `-c` behind. The line is captured WITHOUT parsing
rem it as commands: echo is turned on and a REM line carrying the arguments is
rem echoed into a file in a fresh temp dir (REM never runs & | < > and the
rem echo never re-expands), then read back with delayed expansion ON (so `!`
rem is stripped as the dispatch strips it) and walked in a NESTED setlocal
rem that only hands the 0/1 flags back. A plain `set RAW=...` of the
rem arguments would RUN an unquoted & | < > that reaches them (`claude --name
rem a^&calc` typed in cmd); the dispatch lines below (`"%%REAL%%" %%* ...`)
rem would too, which is why the operator check below refuses first. If the
rem capture
rem fails (no writable temp dir, a console code page that changed while it
rem was taken, or an output the shape check refuses) the run is refused there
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
rem they cannot hide one. Variadic options and short-option clusters are not
rem modelled either, though commander gives a variadic option its FIRST value
rem whatever it looks like (`--add-dir -c` names a directory) and reads `-pc`
rem as `-p -c`: CMD_GRAMMAR_RESIDUAL_CASES in src/claude_env.rs pins the rows
rem where this scan differs. Nothing after a bare -- is a choice.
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
set "QSHIM_CP=none"
set "CP_OK=0"
set "CP_SWITCHED=0"
set "CP_CHANGED=0"
set "WRITE_CP=none"
set "ARGV_STAMP=%TIME: =0%"
set "ARGV_STAMP=%ARGV_STAMP::=%"
set "ARGV_STAMP=%ARGV_STAMP:,=%"
set "ARGV_STAMP=%ARGV_STAMP:.=%"
set "ARGV_BASE_IX=0"
:scan_argv_base
set /a ARGV_BASE_IX+=1
if %ARGV_BASE_IX% GTR 3 goto :scan_argv_read
set "ARGV_BASE="
if %ARGV_BASE_IX%==1 if defined TEMP if exist "%TEMP%\" set "ARGV_BASE=%TEMP%"
if %ARGV_BASE_IX%==2 if defined TMP if exist "%TMP%\" if /I not "%TMP%"=="%TEMP%" set "ARGV_BASE=%TMP%"
if %ARGV_BASE_IX%==3 if defined SHIM_DIR if exist "%SHIM_DIR%\" if /I not "%SHIM_DIR%"=="%TEMP%" if /I not "%SHIM_DIR%"=="%TMP%" set "ARGV_BASE=%SHIM_DIR%"
if not defined ARGV_BASE goto :scan_argv_base
set "ARGV_TRIES=0"
:scan_argv_dir
set /a ARGV_TRIES+=1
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
rem checked by asking chcp again: with no console of this run's own, chcp
rem reports a console of its own, and the capture is then taken in the old
rem code page and checked strictly (CP_OK=0). WRITE_CP is the code page the
rem capture is written in, which the read must still see (below). The old
rem code page is restored right after the read, before anything runs. chcp
rem is run by its full path: by bare name cmd looks in the current directory
rem first, so a chcp.bat there ran inside the shim (review 20 A2).
for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "QSHIM_CP=%%d"
set "CP_NUM="
set /a "CP_NUM=QSHIM_CP" >nul 2>nul
if not "%CP_NUM%"=="%QSHIM_CP%" set "QSHIM_CP=none"
set "WRITE_CP=%QSHIM_CP%"
if not "%QSHIM_CP%"=="none" if not "%QSHIM_CP%"=="65001" (
  %SystemRoot%\System32\chcp.com 65001 >nul 2>nul
  set "CP_SWITCHED=1"
  set "WRITE_CP=none"
  for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "WRITE_CP=%%d"
)
if "%WRITE_CP%"=="65001" set "CP_OK=1"
rem The leading `# ` keeps a first argument of /? from being REM's own /?.
rem The arguments are captured twice, under two FOR variables: the echoed
rem line is FOR-substituted, so an argument holding `%%~$NAME:a` had text cut
rem out of the capture that the dispatch still parses (review 19 A1). A cut
rem changes only the capture of its own letter, and the check refuses a run
rem whose two captures differ.
set "prompt=#"
(
  @echo on
  @for %%a in (1) do (
    rem # %*#
  )
) >"%ARGV_DIR%\argv.txt"
@echo off
(
  @echo on
  @for %%b in (1) do (
    rem # %*#
  )
) >"%ARGV_DIR%\argv2.txt"
@echo off
:scan_argv_read
rem The operator check below reads the capture as the DISPATCH line's parser
rem will see it: with delayed expansion OFF, so a `!` pair is still there and
rem cannot hide an operator inside it (`!a&calc!`). Its characters are named
rem here, with delayed expansion off, so the walk compares values, never
rem literal operators.
set "RAWOPS="
set "RAWOPS2="
if defined ARGV_DIR for /f "usebackq delims=" %%L in ("%ARGV_DIR%\argv.txt") do set "RAWOPS=%%L"
if defined ARGV_DIR for /f "usebackq delims=" %%L in ("%ARGV_DIR%\argv2.txt") do set "RAWOPS2=%%L"
set "OP_CARET=^"
set "OP_AMP=&"
set "OP_PIPE=|"
set "OP_LT=<"
set "OP_GT=>"
set "OP_RPAR=)"
setlocal EnableDelayedExpansion
rem Read back with delayed expansion ON, so cmd strips `!...!` pairs and a lone
rem `!` from the arguments as it will on the dispatch line below, which also
rem runs with it on. Read with it off, `claude ! --resume abc !` scanned as a
rem --resume (no pin) while the dispatch dropped the pair and started a NEW
rem session, unpinned. Residual: the dispatch line appends SETTINGS_ARGS and
rem MCPCFG_ARGS after the arguments, which this read does not see, so a lone
rem `!` can swallow text from the arguments into that tail there
rem (`claude "Nice!" -c` with hook
rem settings configured loses `-c` and --settings), where the scan read a
rem choice; that run starts unpinned, as on main. The dir is referenced as
rem !ARGV_DIR!: a `%%`-expansion here would have a `!` in TEMP stripped.
set "RAWLINE="
if defined ARGV_DIR for /f "usebackq delims=" %%L in ("!ARGV_DIR!\argv.txt") do set "RAWLINE=%%L"
if defined ARGV_DIR rd /s /q "!ARGV_DIR!" 2>nul
rem The code page belongs to the console, which other programs in it share:
rem a second shim running in the same console restores ITS old code page
rem when it ends, which can land while this one is capturing (measured with
rem parallel tests: a capture written in cp437 after this run had switched,
rem and a quote it best-fitted hid the operator). So it is asked again after
rem the reads, and a read in any code page but the one the capture was
rem written in (WRITE_CP) REFUSES the run (QSHIM_OPS=3). Checking such a read
rem strictly is not enough: on a double-byte code page (932, 936, 950) the
rem UTF-8 bytes of a character before an operator decode as ONE character
rem that swallows it (`claude A-acute^|md X`: C3 81 7C read in 932 is two
rem characters, neither a pipe), so the strict walk sees no operator while
rem the dispatch runs the pipe (review 20 A1, measured by switching to 932
rem between the capture and the read).
rem Residual: a third run switching back to WRITE_CP between the capture and
rem this read is not seen.
if not "!WRITE_CP!"=="none" (
  set "CP_NOW=none"
  for /f "tokens=2 delims=:" %%c in ('%SystemRoot%\System32\chcp.com 2^>nul') do for /f "delims=. " %%d in ("%%c") do set "CP_NOW=%%d"
  if not "!CP_NOW!"=="!WRITE_CP!" set "CP_CHANGED=1"
)
if "!CP_SWITCHED!"=="1" %SystemRoot%\System32\chcp.com !QSHIM_CP! >nul 2>nul
rem The echoed line is `#(rem # <arguments># ) `; anything else is a failure.
set "CAPTURED=0"
set "RAW="
if defined RAWLINE if "!RAWLINE:~0,8!"=="#(rem # " if "!RAWLINE:~-4!"=="# ) " set "CAPTURED=1"
if "!CP_CHANGED!"=="1" set "CAPTURED=0"
if "!CAPTURED!"=="1" set "RAW=!RAWLINE:~8,-4!"
set "VALUE_FLAGS= --name -n --model --fallback-model --permission-mode --permission-prompt-tool --append-system-prompt --append-system-prompt-file --system-prompt --system-prompt-file --output-format --input-format --settings --setting-sources --agent --agents --effort --max-turns --max-budget-usd --json-schema --plugin-dir --autocompact --debug-file --environment --permission-prompts --plugin-url --remote-control-session-name-prefix --system-prompt-snapshot --prefill --prefill-b64 --deep-link-cwd-b64 --thinking --thinking-display --max-thinking-tokens --task-budget --advisor --agent-name --agent-id --agent-color --agent-type --team-name --teammate-mode --parent-session-id --lead-verify-key --append-subagent-system-prompt --append-subagent-system-prompt-file --plan-mode-instructions --inherit-permission-mode --launch-model-request --watch-artifact --watch-artifact-no-autoreact --deep-link-repo --deep-link-last-fetch --resume-session-at --resume-drops-turn --rewind-files --fast-mode --workload --client-data-url --managed-settings --project-config-root --plugin-dir-no-mcp --proactivity --messaging-socket-path --sdk-url --runner-declares --session-began-as-copy --initialize-fields --instruction-dirs --forward-home-settings --attach-serve --pool --correlation-id --metadata --ref --on-branch "
set "CHOICE_FLAGS= --session-id --resume -r --continue -c --from-pr --teleport --cloud --remote "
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
      if /I "!TOK:~0,9!"=="--remote=" set "USER_CHOSE=1"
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
)
rem ---- operator check: refuse a bare ^ & | < > ) before any dispatch --------
rem Every dispatch below (`"%%REAL%%" %%* ...`) parses the arguments, so an
rem unquoted operator that reaches this shim (`claude hi a^&echo X` typed at a
rem prompt gives %%* `hi a&echo X`) would RUN there. This walk reads the
rem echo-captured line, with no argument on a line that runs: the earlier
rem guard tested `[%%1]` in an IF, and an argument can complete that IF
rem itself (`^^"x] NEQ [y] md X ^"` ran md; review 18 A1). The capture line
rem is parsed, but only as a REM, and the two FOR substitutions it gets are
rem caught by comparing its two captures (A1 above). Outside quotes a caret,
rem & | < > or ) refuses the run (exit 255, nothing dispatched). A caret is
rem refused because it changes how the dispatch reads what follows (`^"` is
rem not a quote there), so the walk never has to model one; a `)` because
rem both dispatches sit inside an IF block, which it would close. An operator
rem inside quotes is text and runs as text. When the capture could not be
rem taken in UTF-8 (CP_OK=0) a quote is not trusted and an operator anywhere
rem refuses the run, since a best-fit quote must not hide one. A run whose
rem arguments could not be captured is refused too (fail closed), with the
rem reason: no writable capture dir (QSHIM_OPS=2), a code page that changed
rem between the capture and its read (3), or a capture the shape check
rem refuses (4), or two captures that differ (5).
rem No dispatch is a CALL (review 21 A1). CALL parses its line a SECOND time,
rem expanding `%%` once more, so a quote the check above saw could be gone by
rem then and an operator behind it live: `claude %%"%%^"%%"%%&md X` passed the
rem check and ran md, the shim's own appended --session-id and pin being
rem its operands. The dispatch line is parsed ONCE, exactly as the capture
rem was, so what the
rem check walked is what runs: a `%%` in an argument reaches the tool as typed
rem (`"50%% done"`, `100%%`, `%%"%%`), and `/?` reaches the tool rather than
rem CALL's own help. A .cmd or .bat target is entered without CALL, so this
rem script does not resume after it: the target's exit code is the run's, it
rem sees this script's environment (the guard, the policy marker), and the
rem caller's environment is restored when it ends, as with CALL. An .exe
rem target returns here and exits with its code.
set "QSHIM_OPS=0"
set "OPS_TEXT="
if "!CAPTURED!"=="1" (
  set "OPS_TEXT=!RAWOPS:~8,-4!"
  if not "!RAWOPS!"=="!RAWOPS2!" set "QSHIM_OPS=5"
) else if not defined ARGV_DIR (
  set "QSHIM_OPS=2"
) else if "!CP_CHANGED!"=="1" (
  set "QSHIM_OPS=3"
) else (
  set "QSHIM_OPS=4"
)
set "OPS_LEN=0"
set "LEN_REST=!OPS_TEXT!"
if defined OPS_TEXT for %%P in (4096 2048 1024 512 256 128 64 32 16 8 4 2 1) do (
  if not "!LEN_REST:~%%P,1!"=="" (
    set "LEN_REST=!LEN_REST:~%%P!"
    set /a "OPS_LEN+=%%P"
  )
)
set "OQ=0"
if defined OPS_TEXT for /L %%I in (0,1,!OPS_LEN!) do (
  set "C=!OPS_TEXT:~%%I,1!"
  if !C!==!Q! (
    if "!CP_OK!"=="1" set /a "OQ=1-OQ"
  ) else if "!OQ!"=="0" (
    for %%O in (CARET AMP PIPE LT GT RPAR) do if "!C!"=="!OP_%%O!" if "!QSHIM_OPS!"=="0" set "QSHIM_OPS=1"
  )
)
rem :scan_args_done below is the slice anchor of the scan tests in
rem src/claude_env.rs (they extract from set "USER_CHOSE=0" to it): keep it.
endlocal & endlocal & set "USER_CHOSE=%USER_CHOSE%" & set "KEEP_POLICY_SHA=%KEEP_POLICY_SHA%" & set "REPLACEMENT_PROMPT=%REPLACEMENT_PROMPT%" & set "QSHIM_OPS=%QSHIM_OPS%"
:scan_args_done
if "%QSHIM_OPS%"=="1" (
  >&2 echo qontinui shim: refusing to run %TOOL%: an argument holds an unquoted ^^ ^& ^| ^< ^> or ^), which cmd would run as a command. Quote it.
  exit /b 255
)
if "%QSHIM_OPS%"=="2" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments could not be captured to check them ^(no writable TEMP, TMP or shim dir^).
  exit /b 255
)
if "%QSHIM_OPS%"=="3" (
  >&2 echo qontinui shim: refusing to run %TOOL%: the console code page changed while its arguments were being checked ^(another program in this console switched it^). Run it again.
  exit /b 255
)
if "%QSHIM_OPS%"=="5" (
  >&2 echo qontinui shim: refusing to run %TOOL%: an argument reads differently in its two captures ^(a %%a or %%b in it is a FOR variable there^), so it could not be checked.
  exit /b 255
)
if not "%QSHIM_OPS%"=="0" (
  >&2 echo qontinui shim: refusing to run %TOOL%: its arguments could not be read back as written to check them.
  exit /b 255
)
rem The verdict must not reach the real tool's environment. (USER_CHOSE and
rem the other scan flags still do, as on main.)
set "QSHIM_OPS="

rem ---- recursion guard: a nested invocation never re-pins -------------------
rem It sits after the capture so the operator check above covers its
rem passthrough too, which dispatches the same way. The passthrough appends
rem SETTINGS_ARGS and MCPCFG_ARGS, set above for a run of our own: clear them,
rem so a nested claude is handed the arguments alone, as the exe and bash
rem guards hand them.
rem The two markers are Claude Code's own: it sets them in its tools' environment
rem and the runner strips them from every session it starts, so one defined here
rem means a claude is this process's ancestor. cmd cannot hold an empty variable,
rem so an empty marker reads as absent here only. The names are
rem INHERITED_SESSION_MARKERS in src/claude_env.rs, which a test there holds
rem this file to. The parent's launch argv and policy marker are dropped too.
set "QSHIM_NESTED="
if defined CLAUDECODE set "QSHIM_NESTED=1"
if defined CLAUDE_CODE_CHILD_SESSION set "QSHIM_NESTED=1"
if "%QONTINUI_INSTALL_INTERCEPT_GUARD%"=="1" set "QSHIM_NESTED=1"
if defined QSHIM_NESTED (
  set "QSHIM_NESTED="
  set "SETTINGS_ARGS="
  set "MCPCFG_ARGS="
  set "QONTINUI_LAUNCH_ARGV="
  set "QONTINUI_POLICY_DELIVERED_SHA="
  set "QONTINUI_POLICY_DELIVERED_FILE="
  goto :passthrough
)

rem ---- non-session invocations are NOT classified here ----------------------
rem The exe shim and the bash shim pass `claude --version` / `claude --help` and
rem the management subcommands (`claude mcp list`) through unpinned, through
rem `non_session_invocation` in src/bin/qontinui_shim.rs, the SOURCE OF TRUTH.
rem This cmd.exe FALLBACK deliberately mirrors NEITHER half, and a test there
rem pins that it carries no such classifier. A wrong "not a session" verdict
rem unpins a real session, and the scan above models only the session
rem choices, not the rest of commander's option grammar: no short-option
rem clusters (`-ph` is help, `-pc` a continue) and no variadic first value
rem (`--betas -h` is a session), which the exe and the bash shim do model. An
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
rem --append-system-prompt-file did; an inherited marker on any other claude
rem (bare, or with its own --append-system-prompt-file) would make the policy
rem hook skip a body that session never got. A nested run left above without it.
rem The scan above checks both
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
  "%REAL%" %* %SETTINGS_ARGS% %MCPCFG_ARGS% --session-id %PINNED%
) else (
  %TOOL% %* %SETTINGS_ARGS% %MCPCFG_ARGS% --session-id %PINNED%
)
endlocal & exit /b %ERRORLEVEL%

:passthrough
rem User chose their own session (or no pin) — still deliver the claude
rem --settings hook so a --resume/--continue confirms via SessionStart.
set "QONTINUI_INSTALL_INTERCEPT_GUARD=1"
if defined REAL (
  "%REAL%" %* %SETTINGS_ARGS% %MCPCFG_ARGS%
) else (
  %TOOL% %* %SETTINGS_ARGS% %MCPCFG_ARGS%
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
