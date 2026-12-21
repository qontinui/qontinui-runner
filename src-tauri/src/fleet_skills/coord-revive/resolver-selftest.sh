#!/usr/bin/env bash
# Self-test for the fleet-script resolver -- the block coord-revive.sh and
# pr-status.sh both carry to find their sibling helpers under the config repo's
# `scripts/` directory.
#
# WHY THIS SUITE EXISTS. The resolution rule had FIVE copies (lib/envelope.sh,
# coord-acting-bearer.sh, coord-provision-nonce.sh and lib/guard-decision-log.sh
# here; coord-acting-bearer.sh in pr-status.sh), and when the rule was fixed it
# was fixed in ONE of them. The other four went on refusing from inside an
# ordinary repo checkout -- reporting HELPER_NOT_FOUND, a LOCAL path fault
# rendered as a named CREDENTIAL verdict, in exactly the population that reaches
# for those rungs. Consolidating them onto one resolver is only half the repair;
# this suite is the half that keeps it repaired, because the failure is INVISIBLE
# from inside the config repo, which is the one layout where the original rungs
# always worked.
#
# It runs the REAL block, extracted from the sibling script by its own function
# names rather than retyped, so a suite that passes against a copy nobody ships
# is not a possible outcome. Extraction is itself asserted (case 0): an empty or
# partial lift would make every later case vacuous.
#
# EVERY POSITIVE CASE IS PAIRED WITH A NEGATIVE CONTROL, per this bundle's other
# two suites. A resolver that answered "found" for everything would pass a
# find-it corpus perfectly, and a `set -e` probe that cannot kill anything proves
# nothing about a guard that stops it. So:
#   - the layout corpus carries a case with NO config repo in reach, which must
#     resolve to nothing rather than to a plausible-looking path;
#   - the `set -e` case has a control that STRIPS the guard and asserts the
#     probe then does die -- the first harness written for this defect used an
#     inline `( set -e; ... )` subshell, which does NOT reproduce it in bash 5.2,
#     so it passed against the broken code too;
#   - each message-honesty property is asserted in BOTH of its arms, because a
#     message that always says "searched X" is as wrong as one that never does.
#
# RUNTIME, so a slow run is not mistaken for a hang. The suite is FORK-BOUND:
# each case isolates `$HERE`, `$QONTINUI_ROOT` and the CWD in a subshell, and
# case 7 re-runs the whole suite once per mutation plus a staging control.
# Counted 2026-12-10 on Linux with `strace -f -e trace=clone,clone3,fork,vfork`,
# as the calls that returned a child, one full run creates about 4,600
# processes, about 630 of them in a single pass without case 7 (MC_MUTANT=1).
# Case 6b's temp-dir, mkdir and missing-locale arms, added since, bring that
# to about 4,740 and 660: counted 2026-12-13 under WSL as the PIDs a private
# PID namespace allocated for the run (median of 3), which counts the tree
# before them at about 4,550 and 635.
# Its wall time is that count times the host's cost per process, which differs
# by orders of magnitude between hosts and with their load, so no one duration
# is typical: on 2026-12-13 one 32-core box ran the full suite in about 8 s
# under WSL and in about 590 s under Git for Windows, where every fork is
# emulated. On 2026-09-07 the operator box measured a fork cost of 1098 ms
# with 25+ agent sessions live, when this suite, then far smaller, took 319 s
# wall, and at that cost 4,600 processes is over an hour. If this suite
# appears to hang, time a bare `x="$(:)"` loop before suspecting it: the same
# arithmetic explains both.
#
# HERMETIC. Every case builds its own tree under one fixture root. No network,
# no coord, no runner, and no dependence on the workspace this happens to run
# in. Two of the resolver's rungs could reach that workspace, and both are kept
# out:
#   - the git rung reads `git rev-parse` from the CWD, and an inherited
#     GIT_DIR overrides the CWD, so the block only ever runs from a directory
#     this suite made, with every inherited GIT_* cleared (drop_git_env): in
#     in_resolver, which resolve(), case 5 and the fixture-root probe share, and
#     around case 4's script. git hands a hook an absolute GIT_DIR in a linked
#     worktree, where it puts every CWD inside the caller's; a main checkout's
#     hooks get none, but a caller may export one, and a relative one hides the
#     checkout the CWD is in;
#   - the WALK climbs every ancestor of $HERE, and every fixture's ancestors
#     include the fixture root's, so a helper under a `scripts/` -- bare, or in a
#     config checkout -- anywhere ABOVE the root answers for every case that
#     expects nothing. A CI runner whose $TMPDIR sat under /home/<runner-user>/,
#     beside that user's own config checkout, failed the negative control that
#     way. So the root is not simply `mktemp -d`: pick_fixture_root takes the
#     first of ${TMPDIR:-/tmp}, /tmp, /var/tmp and /dev/shm from which the
#     lifted block ITSELF, run the way every case runs it, resolves no rostered
#     helper and its git rung derives no root. When no base is clean the suite
#     FAILS, naming what disqualified each one -- it never SKIPs, because a
#     negative control that never ran leaves every PASS below meaning nothing.
set -u
# No child bash this suite starts runs a startup file of the caller's: an
# exported BASH_ENV that prints, or that sets errexit, would reach every
# non-interactive bash child whose output an arm compares exactly. ENV goes
# with it, though no shell on the hosts this suite runs on reads ENV unless
# it is interactive.
unset BASH_ENV ENV

HERE_SELF="$(cd "$(dirname "$0")" && pwd)"
# $MC_SUBJECT names the MUTATED copy mutation-control.sh stages for the case-7
# re-run; reading it HERE is the load-bearing wiring. A suite that ignored it
# would exercise the real file, every mutation would read green, and the
# discharge trailer would report a discharge this corpus never earned.
SUBJECT="${MC_SUBJECT:-${1:-$HERE_SELF/coord-revive.sh}}"
PASS=0
FAIL=0
SKIP=0

ok()   { PASS=$((PASS + 1)); printf '  PASS  %s\n' "$1"; }
bad()  { FAIL=$((FAIL + 1)); printf '  FAIL  %s\n' "$1"; }
skip() { SKIP=$((SKIP + 1)); printf '  SKIP  %s  (NOT a pass)\n' "$1"; }

# The candidate temp bases, named once. INC_DIR, below, is made under the first
# of them that takes a directory; the fixture root is chosen among all of them
# (adopt_fixture_root's real call); and case 6b's signal arm calls
# adopt_fixture_root with as many.
FR_BASES=("${TMPDIR:-/tmp}" /tmp /var/tmp /dev/shm)
# Every directory the EXIT trap removes is named before it exists, so the trap
# is armed first, on empty names, and `set -u` never meets an unset one. The
# trap hands rm only the names that are set, so it never depends on how an rm
# treats an empty one: NetBSD's fts_open refuses a zero-length name, and its
# rm -rf then exits 1 having removed none of the others. (GNU's and MSYS's rm
# -rf skip an empty name, and the fts_open of current FreeBSD, OpenBSD and
# Apple Libc takes one.) FR_PROBE names the fixture-root probe's directory
# while that probe is in flight (pick_fixture_root, below, which also states
# the one gap a name assigned from mktemp leaves: a signal inside mktemp
# itself), and the directory of each trial case 6b's INC_DIR arm makes.
INC_DIR=""
TMPROOT=""
FR_PROBE=""
trap 'rm -rf ${INC_DIR:+"$INC_DIR"} ${TMPROOT:+"$TMPROOT"} ${FR_PROBE:+"$FR_PROBE"}' EXIT
# make_temp_dir <var> <base>... -- set the variable named <var> to a fresh
# `mktemp -d -p <base>` directory under the FIRST <base> where mktemp makes
# one, and return 0; return 1, with <var> empty, when mktemp fails under every
# <base>. A <base> named twice, with or without a trailing slash, is tried
# once, as pick_fixture_root tries it: with $TMPDIR unset, FR_BASES names
# /tmp twice. For each <base> it passes over it prints
# `temp dir: passed over <base> -- ...` on the line after mktemp's own error,
# which it sends to stdout, where the rest of this log goes. mktemp runs
# through `env LC_ALL=C`, so that error is ASCII on any locale and bash's own
# locale never moves (pick_fixture_root says why that matters). <var> is
# assigned by the statement that runs mktemp and holds nothing else, so a
# variable the EXIT trap removes names only a directory mktemp made, and names
# it from mktemp's answer on: mktemp's own window, stated at
# pick_fixture_root, is the one gap.
# Its locals start with `_mt_`, so none of them shadows a <var> a caller names.
# Case 6b pins both halves of a fallback, and the de-duplication: a missing
# <base>, named twice, passed over once by name after mktemp's error, and the
# directory made under the <base> after it.
make_temp_dir() {
  local _mt_var="$1" _mt_base _mt_key _mt_seen="" _mt_nl='
'
  shift
  for _mt_base in "$@"; do
    _mt_key="${_mt_base%/}"
    [ -n "$_mt_key" ] || _mt_key=/
    case "$_mt_nl$_mt_seen" in *"$_mt_nl$_mt_key$_mt_nl"*) continue ;; esac
    _mt_seen="$_mt_seen$_mt_key$_mt_nl"
    { printf -v "$_mt_var" '%s' "$(env LC_ALL=C mktemp -d -p "$_mt_base")"; } 2>&1
    [ -z "${!_mt_var}" ] || return 0
    echo "temp dir: passed over $_mt_base -- mktemp -d -p failed there (its error, if it printed one, is the line above)"
  done
  return 1
}
# The lifted block is the fixture-root probe's CODE, so it has to exist before
# that root is chosen. It gets a directory of its own, which may sit under any
# base that takes one, since nothing is ever resolved FROM it. So a $TMPDIR
# under which mktemp cannot make a directory -- one that is missing, one this
# user may not write, a path that is not a directory -- falls back to the next
# base here, as it does for the fixture root, and only a host where every base
# refuses stops the suite. A base that takes a directory but no data is taken
# all the same: a tmpfs with no space left still lets a directory be made, and
# the run then FAILs at case 0's lift, its first write there, rather than
# falling back. This call hands make_temp_dir every base. Case 6b pins its
# fallback past the first: it runs this file's top, through this line, in a
# child whose $TMPDIR names a directory that does not exist, and wants
# INC_DIR made under the first of this host's /tmp, /var/tmp and /dev/shm
# that takes one. No case pins that the bases after that one are handed on
# too, since that would need this host's own base to refuse a directory.
make_temp_dir INC_DIR "${FR_BASES[@]}" || { echo "FATAL: no candidate base (${FR_BASES[*]}) takes a directory -- nowhere to lift the resolver block into" >&2; exit 2; }

# ---------------------------------------------------------------- case 0
# Lift the block, and prove the lift worked. Anchored on the first global and on
# the first line after the last function, both of which are load-bearing names
# rather than incidental text.
echo "case 0 -- extraction of the real block from $(basename "$SUBJECT")"
INC="$INC_DIR/resolver.inc"
S_LINE="$(grep -n '^__FLEET_SCRIPT_INIT=' "$SUBJECT" | head -1 | cut -d: -f1)"
E_LINE="$(grep -n '^ENVELOPE_READER=\|^# Dependency floor' "$SUBJECT" | head -1 | cut -d: -f1)"
if [ -n "$S_LINE" ] && [ -n "$E_LINE" ] && [ "$E_LINE" -gt "$S_LINE" ]; then
  # sed's own status, not just the lines located: a write that fails -- a full
  # disk under INC_DIR -- leaves a partial block behind, and every later case
  # would read that, not the subject.
  if sed -n "${S_LINE},$((E_LINE - 1))p" "$SUBJECT" > "$INC"; then
    ok "lifted lines $S_LINE..$((E_LINE - 1))"
  else
    bad "could not write lines $S_LINE..$((E_LINE - 1)) of $SUBJECT to $INC (sed exit $?) -- every later case would read a partial block"
    echo; echo "pass=$PASS fail=$FAIL skip=$SKIP"; exit 1
  fi
else
  bad "could not locate the block in $SUBJECT (start=$S_LINE end=$E_LINE) -- every later case would be vacuous"
  echo; echo "pass=$PASS fail=$FAIL skip=$SKIP"; exit 1
fi
# The block's functions, named ONCE: this loop checks the lift defines each of
# them, and fixture_root_verdict (below) refuses to probe with a block lacking
# any of them.
RESOLVER_FNS="__fleet_script_init __rfs_try __resolve_fleet_script __fleet_script_searched"
for fn in $RESOLVER_FNS; do
  if grep -q "^$fn() {" "$INC"; then ok "block defines $fn"; else bad "block does not define $fn"; fi
done

# The roster `coord-revive.sh` actually resolves, read from this skill's own
# `_scripts/` render rather than written out here. Check #64
# holds that render equal to its roster
# with no extras, so the directory IS the roster. The hand-written list this
# replaced said SIX and fell two behind it (lib/mcp-env-ref.sh, then
# lib/capability-evidence.sh), and a roster short of the real one lets case 2
# report every helper reachable while one is not. An unreadable or empty render
# is a refusal, never an empty roster that passes vacuously. It is read BEFORE
# the fixture root is chosen, because the probe that chooses it asks for every
# rostered helper: an ancestor holding any one of them answers for that one.
HELPERS="$(cd "$HERE_SELF/_scripts" 2>/dev/null && find . -type f | sed 's|^\./||' | LC_ALL=C sort | tr '\n' ' ')"
case "$HELPERS" in
  *lib/envelope.sh*) : ;;
  *) echo "FATAL: cannot read the roster from $HERE_SELF/_scripts (got: '${HELPERS}')" >&2; exit 2 ;;
esac

# WHY THE LINES BELOW CARRY `skill-self-path-ok`. Check #26 forbids a shipped
# skill from reaching its OWN files by a rooted path, because the provisioned
# copy will not have one. These lines do the opposite: they BUILD throwaway
# checkout layouts under `mktemp -d` and hand them to the resolver as inputs.
# Every one of them is rooted at $TMPROOT (WS, CFG, SIB, LN, DIRTRAP, PARTIAL,
# ORPHAN, BUNDLE and BUNDLE_SIB all derive from it) and is deleted by the EXIT
# trap -- or, for the fixture-root probe, at a fresh
# `mktemp -d -p <candidate base>` that the trap knows as $FR_PROBE until the
# picker removes it or it becomes $TMPROOT. None names a file this script
# opens, and none survives the run, save the one EMPTY directory
# pick_fixture_root says a signal can strand inside mktemp itself. The
# layouts are the SUBJECT of the test -- the defect it pins is that helper
# lookups refused from a sibling checkout, and from a device with no checkout
# at all -- so they cannot be spelled skill-relative without deleting the
# property under test. Audited residual, not an exemption of convenience.

# drop_git_env -- unset every GIT_* variable in the CALLING shell, which is only
# ever a subshell here. GIT_DIR, GIT_WORK_TREE and GIT_COMMON_DIR override the
# CWD. git hands a hook an absolute GIT_DIR in a linked worktree, where it puts
# every CWD inside the caller's; a main checkout's hooks get none, but a caller
# may export one, and a relative one hides the checkout the CWD is in (measured
# with git 2.47.3 on 2026-12-10). Clearing all of GIT_*, not just those, also
# drops the ones that bound discovery, such as GIT_CEILING_DIRECTORIES.
# `${!GIT_@}` lists the names without the fork `compgen -e` costs, on a path
# every case takes.
drop_git_env() { local v; for v in ${!GIT_@}; do unset "$v"; done; }

# in_resolver <cwd> <HERE> <QONTINUI_ROOT|-> <function> [<arg>...] -- run
# <function> in a subshell that has sourced the lifted block the way every case
# runs it: from <cwd>, which is all the git rung reads, with $HERE set and
# $QONTINUI_ROOT set or unset. resolve(), case 5's searched() and the
# fixture-root probe all go through this one body, so the root is proven clean
# by the very code path the cases then take -- a probe with a body of its own
# could disagree with them. Every inherited GIT_* is dropped before the block is
# sourced, so its git rung reads <cwd> and nothing else, whoever calls this.
in_resolver() {
  (
    set -u
    drop_git_env
    cd "$1" || exit 1
    # shellcheck disable=SC2034  # read by the sourced block, which shellcheck does not follow
    HERE="$2"
    if [ "$3" = "-" ]; then unset QONTINUI_ROOT; else QONTINUI_ROOT="$3"; export QONTINUI_ROOT; fi
    shift 3
    # shellcheck source=/dev/null
    . "$INC"
    "$@"
  )
}

# resolved_path <rel> -- the path <rel> resolves to, or nothing.
resolved_path() { __resolve_fleet_script "$1"; printf '%s' "$__RFS_PATH"; }

# fixture_root_verdict -- whether in_resolver's CWD and $HERE can host the
# fixtures, written to fd 3 as the probe's LAST act: exactly $FR_CLEAN when no
# rostered helper resolves and the git rung derives no root, else what
# disqualifies them -- the first rostered helper the block resolves, else the
# root its git rung derived. Those are the negative control's two
# preconditions (case 1), and case 5's outside-a-checkout arm rests on the
# second alone: a base inside a git checkout resolves nothing, so a probe that
# only asked whether anything resolves would pass it and leave case 5 red. The
# rung strips two components from `--git-common-dir`. On a POSIX path, a
# checkout at / or one level below it (a /tmp/.git) therefore derives an EMPTY
# root: such a base reads clean, and is clean for every case, because an empty
# root emits no git-rung candidate. Under MSYS the spelling decides. The
# drive-spelled form (`C:/x/.git`) is what the rung's `--path-format=absolute`
# reports there, and it always keeps at least its drive, so a base in a
# checkout at a drive root, or one level below it, is rejected as inside a
# checkout, naming that root (`C:`). That option needs git 2.31 or later. An
# older git's fallback re-spells the common dir through `pwd`, which under MSYS
# gives `/c/x/.git`, so the POSIX sentence governs there: a checkout at a drive
# root (`/c/.git`) derives an EMPTY root and reads clean, which is safe for the
# same reason it is on POSIX. Both follow from reading the strip in
# __fleet_script_init, and both are unmeasured on Windows; the `/c/...`
# spelling is MSYS's convention, not a measurement.
#
# The verdict travels on fd 3, never on stdout, so nothing else the probe
# prints -- a lifted block that writes to stdout while it loads -- can be
# taken for it, or be logged as the base's disqualifier.
#
# The clean verdict is POSITIVE because silence proves nothing. A block that
# exits 0 while it is being sourced, or a probe cut short before its last line,
# writes no verdict, and pick_fixture_root refuses a base on no verdict. The
# function also REFUSES -- non-zero, one line on stderr naming what is missing --
# a block lacking any of $RESOLVER_FNS: a partial lift that still sources would
# otherwise answer "command not found" on stderr, resolve nothing, and report a
# base clean without having probed it.
FR_CLEAN="clean"
fixture_root_verdict() {
  local rel fn missing=""
  for fn in $RESOLVER_FNS; do declare -F "$fn" >/dev/null || missing="$missing $fn"; done
  [ -z "$missing" ] || { printf 'the lifted block lacks%s\n' "$missing" >&2; return 2; }
  __fleet_script_init
  for rel in $HELPERS; do
    __resolve_fleet_script "$rel"
    if [ -n "$__RFS_PATH" ]; then printf '%s' "$__RFS_PATH" >&3; return 0; fi
  done
  [ -z "$__FLEET_GIT_ROOT" ] || { printf 'inside a git checkout (git rung root %s)' "$__FLEET_GIT_ROOT" >&3; return 0; }
  printf '%s' "$FR_CLEAN" >&3
}

# probe_err_line <file> [<skip>] -- set PE_LINE to the first NON-BLANK line of
# <file> that does not match the glob <skip>, when one is given, with one
# trailing CR stripped, cut at 200 bytes, and every byte outside printable
# ASCII replaced by `?`. So the detail is at most 200 bytes of
# printable ASCII on any locale and for any input, and one rejected base stays
# one line of the log. It runs under LC_ALL=C, where every byte is one
# character: the CR strip's `?` is one byte, the cut counts bytes, and each
# replacement swaps one byte for one `?`, so cutting first leaves the same
# bytes as replacing first would. The CR strip removes a byte only once `case`
# has seen the line end in CR, rather than running `${l%$'\r'}` on every line:
# on a 1 MB first line with no CR at its end, `${l%$'\r'}` in the strip's place
# made this function between about 55 and 270 times slower on every host
# measured -- Linux 2026-12-10, and one box 2026-12-13 under WSL and under Git
# for Windows (3 runs each, interleaved), where the ratio moved between runs as
# well as between hosts. Under a UTF-8 locale the same cut would
# count characters, up to about 800 bytes. A NUL, which no shell variable can
# hold, is dropped. It sets a variable rather than printing, so the failure
# path costs no fork. Its `local LC_ALL=C` makes bash print a setlocale warning
# on the way back out to an ambient LC_ALL naming a locale this host lacks, so
# each caller sends its stderr to /dev/null.
#
# The CR it matches is $PE_CR, never `$'\r'` written in the pattern. Bash
# stores a `$'\r'` pattern as a single-quoted raw CR, and `declare -f` prints
# that byte. MSYS bash drops a raw CR from any shell text it parses -- a
# script, `source`, `eval`, `bash -c` -- so case 6b's child, which re-defines
# this suite's functions from that text, got `*''` (a pattern every line
# matches) and a table one byte short: 4255 bytes against 4256, measured
# 2026-12-13 on bash 5.2.37 x86_64-pc-msys. `declare -f` prints `*"$PE_CR"`
# as written, and `declare -p` prints PE_CR as `$'\r'`, so both reach the child
# intact. Matched this way, the 1 MB line above costs what it did with the CR
# written in the pattern, within run-to-run noise (3 runs each, interleaved,
# under Git for Windows, 2026-12-13).
PE_CR=$'\r'
probe_err_line() {
  local LC_ALL=C l=""
  PE_LINE=""
  [ -r "$1" ] || return 0
  while IFS= read -r l || [ -n "$l" ]; do
    case "$l" in *"$PE_CR") l="${l%?}" ;; esac
    case "$l" in *[![:space:]]*) ;; *) l=""; continue ;; esac
    # shellcheck disable=SC2254  # <skip> is a glob by contract, so it stays unquoted
    if [ -n "${2-}" ]; then case "$l" in $2) l=""; continue ;; esac; fi
    break
  done < "$1"
  l="${l:0:200}"
  PE_LINE="${l//[^[:print:]]/?}"
}

# pick_fixture_root <base>... -- set FR_ROOT to a fresh `mktemp -d -p <base>`
# directory for the FIRST <base> the resolver itself proves clean: run from that
# directory through in_resolver, with $QONTINUI_ROOT unset and $HERE an empty
# <dir>/probe/.claude/skills/coord-revive, the probe exits 0, fixture_root_verdict
# writes exactly $FR_CLEAN to fd 3, and nothing is written to stdout. Nothing
# else accepts a base. The verdict, stdout and stderr each go to a file of their
# own under $INC_DIR, truncated by the redirection before the probe runs, so no
# earlier base's verdict can stand in for this one's; the verdict file is read
# with `read`, which costs no fork. For every base it passes over it prints one
# `<base>: <reason>` line on stderr, having removed that base's probe directory
# itself. The reason is the first of these that applies: a probe that FAILED,
# with its exit code and probe_err_line's bounded line of its stderr; a verdict
# other than $FR_CLEAN, which names the base's contaminant; output on stdout,
# with probe_err_line's line of it -- the base is unproven, never blamed for it;
# and an exit 0 with no verdict at all. Non-zero, with FR_ROOT empty, when no
# base is clean. A base named twice is probed once, and a base where
# `mktemp -d -p` or the probe's `mkdir -p` fails is passed over with that
# reason and the failing command's first error line, so a missing base and a
# refused write each say which they are -- which is how /var/tmp and /dev/shm
# drop out on a platform that has neither -- and so does a full disk wherever
# making a directory fails there. Both commands run through `env LC_ALL=C`, so
# that line is ASCII on any locale, and never with a prefix assignment
# (`LC_ALL=C mktemp ...`): that makes bash switch its OWN locale for the
# command and back, and when the ambient LC_ALL names a locale this host
# lacks, the switch back prints a setlocale warning on bash's stderr -- this
# function's, which is its list of reasons, not the command's `2>`. It prints
# one for each prefixed command bash comes back from, whether the command
# succeeds or not: every one but a command alone in a `$( )` with no
# redirection, which bash execs there and never switches back from (measured
# 2026-12-13 on bash 5.2.37 x86_64-pc-msys and 5.2.21 x86_64-pc-linux-gnu).
# mktemp's error reaches the error file through a brace group, so its `$( )`
# holds that one command and no redirection, and bash runs it there without a
# fork of its own. Case 6b pins each half of the pass-over -- mktemp's with a
# base that does not exist, mkdir's with a mkdir first on PATH that fails --
# and a whole pick under such a locale. A base that takes a directory but no
# data is not passed over, since the probe writes nothing there: a tmpfs with
# no space left still lets a directory be made. As $TMPDIR such a base also
# holds INC_DIR, so case 0's lift FAILs before the picker runs; as a later
# base, nothing here keeps it from being chosen.
#
# On the real call it runs in the CALLING shell, never inside `$( )`, so the
# EXIT trap can always see the directory being probed: FR_PROBE names it from
# the moment mktemp's answer is assigned until the picker removes it (removal
# first, then the name) or adopt_fixture_root adopts it (TMPROOT first, then
# FR_PROBE cleared). Inside `$( )` that name lived where no trap reached, so a
# TERM mid-probe left the probe's tree in the base -- and GNU timeout
# (run-guard-tests.sh's probe lane) and mc_run_bounded both signal the whole
# process group. One caller does run it inside `$( )`: case 6b's
# inherited-GIT_DIR arm, through pick, to scope the GIT_DIR it exports to
# that one call. That arm's probe lies under $TMPROOT, which the suite's EXIT
# trap removes. Case 6b's signal arm pins both halves: "$FR_PROBE" in the trap
# in force on the way into the probe, and the picker in the calling shell,
# which it tells from a picker inside `$( )` by the lifted block's own record
# of whether the probe was still there once the child had gone, not by whether
# a base is empty when it looks (see there). Its child replays the trap and
# the function table adopt_fixture_root's first two lines captured, and calls
# adopt_fixture_root with as many bases as the real call, so a re-arm on the
# way into the FIRST base's probe is replayed in the child when it depends
# only on those functions and on the number of bases. It pins neither the
# order of adopt_fixture_root's two assignments nor a re-arm the child does
# not replay (adopt_fixture_root names both kinds). One window remains,
# mktemp's own: a signal after mktemp has created the directory and before
# its answer is assigned to FR_PROBE leaves the directory behind. It is
# EMPTY, and there is at most one.
pick_fixture_root() {
  local base key seen="" here why rc nl='
'
  local verdict_file="$INC_DIR/fixture-probe.verdict" out_file="$INC_DIR/fixture-probe.out" err_file="$INC_DIR/fixture-probe.err"
  FR_ROOT=""
  for base in "$@"; do
    key="${base%/}"
    [ -n "$key" ] || key=/
    case "$nl$seen" in *"$nl$key$nl"*) continue ;; esac
    seen="$seen$key$nl"
    { FR_PROBE="$(env LC_ALL=C mktemp -d -p "$base")"; } 2>"$err_file" || FR_PROBE=""
    here="$FR_PROBE/probe/.claude/skills/coord-revive"  # skill-self-path-ok: the probe's throwaway HERE under a fresh mktemp -d, not this skill's own files
    if [ -z "$FR_PROBE" ] || ! env LC_ALL=C mkdir -p "$here" 2>"$err_file"; then
      [ -z "$FR_PROBE" ] || rm -rf "$FR_PROBE"
      FR_PROBE=""
      probe_err_line "$err_file" 2>/dev/null
      printf '%s: cannot create a probe directory there%s\n' "$base" "${PE_LINE:+ ($PE_LINE)}" >&2
      continue
    fi
    rc=0
    in_resolver "$FR_PROBE" "$here" - fixture_root_verdict 3>"$verdict_file" >"$out_file" 2>"$err_file" || rc=$?
    why=""
    IFS= read -r -d '' why < "$verdict_file" || :
    if [ "$rc" = 0 ] && [ "$why" = "$FR_CLEAN" ] && [ ! -s "$out_file" ]; then
      FR_ROOT="$FR_PROBE"
      return 0
    fi
    if [ "$rc" != 0 ]; then
      probe_err_line "$err_file" 2>/dev/null
      why="the probe itself failed (exit $rc${PE_LINE:+: $PE_LINE}), so this base is unproven"
    elif [ -n "$why" ] && [ "$why" != "$FR_CLEAN" ]; then
      :   # the verdict itself, which names the base's contaminant
    elif [ -s "$out_file" ]; then
      probe_err_line "$out_file" 2>/dev/null
      why="the lifted block wrote to stdout while it was probed${PE_LINE:+ ($PE_LINE)}, so this base is unproven"
    else
      why="the probe returned no verdict (it exited 0 and printed nothing), so this base is unproven"
    fi
    rm -rf "$FR_PROBE"
    FR_PROBE=""
    printf '%s: %s\n' "$base" "$why" >&2
  done
  return 1
}

# adopt_fixture_root <base>... -- choose the fixture root with pick_fixture_root,
# in THIS shell, and adopt it as TMPROOT: under the trap's own name FIRST, and
# only then is the in-flight name dropped, so no instant leaves the root
# unnamed. Non-zero, with every base's reason in $FR_LOG, when none is clean.
# A function rather than inline lines so that case 6b's signal arm runs these
# very lines, in a child it signals mid-probe. That TERM lands inside the
# probe, before either assignment below runs, so the arm does not cover their
# order: the order is right by inspection, and no test pins it.
#
# Its FIRST line writes the EXIT trap in force to $INC_DIR/fixture-root.trap,
# and its SECOND the function table in force to $INC_DIR/fixture-root.fns,
# both for case 6b's signal arm, whose child replays them. `trap -p` and
# `declare -f` are builtins, and with a redirect neither forks, so these are
# this shell's own trap and table, at no fork; inside `$( )` what `trap`
# prints varies across bash versions. Both are captured here rather than
# before the call.
#
# What the child replays, and so what the arm can catch: the trap in force
# when this function began, which its first line captured; the function
# table in force when this function began, which its second line captured,
# so the child defines the functions the real call had and no others; and a
# call of this function with as many bases as the real call passes
# (FR_BASES). So a re-arm before the call is captured, and a re-arm on the
# path into the first base's probe -- in this function, the picker, or any
# function either calls -- is replayed when it depends only on those
# functions and on the number of bases. Two other kinds are not always
# replayed, and the two differ:
#   - a re-arm reached only after a base is passed over -- its probe returned,
#     or no probe directory could be made there -- is never replayed, since
#     the TERM lands in the child's first probe, and its other bases are
#     never reached;
#   - a re-arm conditioned on what the child does not share with the real
#     call is replayed only when its condition reads the same in the child
#     as in the real call. The child does not share the bases' own paths (the
#     child's are fresh directories under case 6b's sandbox); INC_DIR, INC
#     and FR_LOG, which it is given with values of its own; a suite variable
#     it is not given at all; or what differs between the two processes, such
#     as $$ and $0. Of the suite variables set before the real call, the
#     child is given HELPERS, RESOLVER_FNS, FR_CLEAN and PE_CR as they stand,
#     TMPROOT and FR_PROBE empty as they are at the call, and INC_DIR, INC and
#     FR_LOG its own; it is not given HERE_SELF, SUBJECT, PASS, FAIL, SKIP,
#     S_LINE, E_LINE, fn or FR_BASES.
# Under the child's `set -u`, a bare `$NAME` read, in the child's own shell, of
# a suite variable the child is not given aborts the child before its probe, so
# the arm FAILs (reached=no) whatever the real call does. The same read inside
# `$( )` or `( )` aborts only that subshell, and `"${ARR[@]}"` of an array the
# child is not given reads empty (measured with bash 5.2.37), so a re-arm
# conditioned on either, like one read as `${NAME:-}`, is the second kind.
# The child's own captures write to the child's INC_DIR, never to this
# suite's. Its FR_LOG lies outside that INC_DIR, so what its picker wrote to
# stderr outlasts the child's EXIT trap. Two callers, and only two: the real
# call below, and that child.
adopt_fixture_root() {
  trap -p EXIT > "$INC_DIR/fixture-root.trap"
  declare -f > "$INC_DIR/fixture-root.fns"
  pick_fixture_root "$@" 2>"$FR_LOG" || return 1
  TMPROOT="$FR_ROOT"
  FR_PROBE=""
}

# ---------------------------------------------------------------- fixture root
# Chosen before any fixture exists, by the resolver itself (HERMETIC, above).
# Every base passed over is printed with what disqualified it, so a host whose
# temp directory sits below a stray checkout says so in this log.
FR_LOG="$INC_DIR/fixture-root.log"
# The candidate bases are FR_BASES, named once at the top of this file.
if adopt_fixture_root "${FR_BASES[@]}"; then
  while IFS= read -r fr_line; do echo "fixture root: rejected $fr_line"; done < "$FR_LOG"
  echo "fixture root: $TMPROOT -- no rostered helper resolves above it, and the git rung derives no root from it"
else
  # A FAIL naming each base's contaminant, never a SKIP: a contaminated host
  # would otherwise pass with the negative control never run.
  fr_n=0
  while IFS= read -r fr_line; do
    fr_n=$((fr_n + 1))
    bad "fixture root: no candidate base is clean -- $fr_line"
  done < "$FR_LOG"
  [ "$fr_n" -gt 0 ] || bad "fixture root: no candidate base is clean -- and the picker named none of them"
  echo; echo "pass=$PASS fail=$FAIL skip=$SKIP"; exit 1
fi

# ---------------------------------------------------------------- fixtures
# The config repo, at a depth NO fixed rung would guess, plus a sibling checkout
# carrying its own REAL .claude/ copy -- the layout the original rungs refuse.
WS="$TMPROOT/ws"
CFG="$WS/qontinui-claude-config"
mkdir -p "$CFG/scripts/lib" "$CFG/.claude/skills/coord-revive"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
for f in $HELPERS; do
  mkdir -p "$(dirname "$CFG/scripts/$f")"; : > "$CFG/scripts/$f"
done
SIB="$WS/qontinui-runner"
mkdir -p "$SIB/.claude/skills/coord-revive"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
mkdir -p "$WS/.claude/skills/coord-revive"          # workspace-root .claude, real dir  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
ORPHAN="$TMPROOT/orphan/.claude/skills/coord-revive"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
mkdir -p "$ORPHAN"

# THE LAYOUT THE WHOLE `_scripts/` RENDER EXISTS FOR: a provisioned skill
# directory with its bundled render and NO qontinui-claude-config checkout
# anywhere above it. Every rung but the last is a way of finding a checkout, so
# before the render rung this layout resolved NOTHING and `coord-revive.sh`
# exited 127 at its `lib/envelope.sh` lookup, before probing a single door.
# $BUNDLE_SIB is the sibling skill (`pr-status`) that ships no render of its
# own and reaches this one -- which is why the bundle carries each helper once and not
# twelve.
BUNDLE="$TMPROOT/bundle/.claude/skills/coord-revive"      # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
BUNDLE_SIB="$TMPROOT/bundle/.claude/skills/pr-status"     # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
mkdir -p "$BUNDLE_SIB"
for f in $HELPERS; do
  mkdir -p "$(dirname "$BUNDLE/_scripts/$f")"; : > "$BUNDLE/_scripts/$f"
done

# THE PRECEDENCE LAYOUT: a render AND a checkout in reach. The render is LAST
# by design -- a checkout is the source of truth and may carry a fix the bundle
# lags -- so this must resolve through `scripts/`, never through `_scripts/`.
# It is built inside $CFG so both are genuinely reachable from one $HERE.
for f in $HELPERS; do
  mkdir -p "$(dirname "$CFG/.claude/skills/coord-revive/_scripts/$f")"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
  : > "$CFG/.claude/skills/coord-revive/_scripts/$f"                    # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
done

# resolve <HERE> <QONTINUI_ROOT|-> <rel> -- echoes $__RFS_PATH, from the fixture
# root, from which pick_fixture_root proved the git rung derives no root, so
# that rung cannot reach the ambient workspace.
resolve() { in_resolver "$TMPROOT" "$1" "$2" resolved_path "$3"; }

# Rung 1 answers with the LITERAL `$HERE/../../../scripts/...` string -- it has
# always done so -- so compare the FILES these paths name, not the spellings.
same_file() { [ -n "$1" ] && [ -n "$2" ] && [ -e "$1" ] && [ -e "$2" ] && [ "$1" -ef "$2" ]; }

layout() { # layout <name> <HERE> <ROOT|-> <expected-path-or-empty>
  local got; got="$(resolve "$2" "$3" lib/envelope.sh)"
  if { [ -z "$4" ] && [ -z "$got" ]; } || same_file "$got" "$4"; then
    ok "$1"
  else
    bad "$1 -- got [$got] want [${4:-<nothing>}]"
  fi
}

# ---------------------------------------------------------------- case 1
# Every layout the resolver claims to serve. The fixed rungs are kept FIRST, so
# the two layouts that resolved before the walk existed must still resolve --
# a regression there is the one this consolidation could plausibly cause.
echo "case 1 -- layouts (resolving scripts/lib/envelope.sh)"
layout "config repo's own .claude, ROOT unset (rung 1)" \
       "$CFG/.claude/skills/coord-revive" - "$CFG/scripts/lib/envelope.sh"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
layout "sibling checkout, own real .claude, ROOT unset (the walk)" \
       "$SIB/.claude/skills/coord-revive" - "$CFG/scripts/lib/envelope.sh"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
layout "sibling checkout, \$QONTINUI_ROOT set (rung 3)" \
       "$SIB/.claude/skills/coord-revive" "$WS" "$CFG/scripts/lib/envelope.sh"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
layout "workspace-root .claude as a real dir, ROOT unset" \
       "$WS/.claude/skills/coord-revive" - "$CFG/scripts/lib/envelope.sh"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
# THE NEGATIVE CONTROL for the whole corpus: no config repo above $HERE, and no
# root the git rung derives from $PWD. Must resolve to NOTHING -- a resolver
# that answered here would be guessing, and every PASS above would mean nothing.
layout "no config repo in reach -- must resolve to nothing" \
       "$ORPHAN" - ""
# THE NEW LAST RUNG, in both of its arms and against its own precedence.
layout "bundled render, NO config repo anywhere (the checkout-less device)" \
       "$BUNDLE" - "$BUNDLE/_scripts/lib/envelope.sh"
layout "a SIBLING skill's render (pr-status reaching coord-revive's copy)" \
       "$BUNDLE_SIB" - "$BUNDLE/_scripts/lib/envelope.sh"
# PRECEDENCE. Both are in reach; the CHECKOUT must win, or a stale bundled
# render would start shadowing the repo the fleet edits.
layout "render AND config repo in reach -- the checkout wins" \
       "$CFG/.claude/skills/coord-revive" - "$CFG/scripts/lib/envelope.sh"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files

# The symlink layout: <workspace-root>/.claude symlinked into the config repo.
# Windows refuses `ln -s` without a privilege or MSYS=winsymlinks:nativestrict,
# and a SKIP is reported as not-a-pass rather than quietly counted as one.
LN="$TMPROOT/ln"
mkdir -p "$LN"
if ln -s "$CFG/.claude" "$LN/.claude" 2>/dev/null && [ -L "$LN/.claude" ]; then
  layout "workspace-root .claude SYMLINKED into the config repo" \
         "$LN/.claude/skills/coord-revive" - "$CFG/scripts/lib/envelope.sh"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
else
  skip "workspace-root .claude SYMLINKED into the config repo -- this platform refused ln -s"
fi

# ---------------------------------------------------------------- case 2
# All the rostered helpers resolve from the layout that used to refuse. This is the
# defect itself: fixing envelope.sh alone left the other three refusing.
echo "case 2 -- every rostered helper from a sibling checkout, ROOT unset"
for rel in $HELPERS; do
  got="$(resolve "$SIB/.claude/skills/coord-revive" - "$rel")"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
  if same_file "$got" "$CFG/scripts/$rel"; then ok "$rel"; else bad "$rel -- got [${got:-<nothing>}]"; fi
done

# ---------------------------------------------------------------- case 2b
# The same roster, from the layout with no checkout at all. This is the arm
# that fails when a helper grows a sibling the render's roster does not carry
# -- the residual plan
# 2026-09-12-fleet-skills-bundle-ships-coord-revive-without-the-helpers-it-cannot-run-without
# names, and the reason the end-to-end fixture is run as well as this one.
echo "case 2b -- every rostered helper from the bundled render, no checkout anywhere"
for rel in $HELPERS; do
  got="$(resolve "$BUNDLE" - "$rel")"
  if same_file "$got" "$BUNDLE/_scripts/$rel"; then ok "$rel"; else bad "$rel -- got [${got:-<nothing>}]"; fi
done

# ---------------------------------------------------------------- case 3
# `-f` AND `-r`: a DIRECTORY named like the helper must never be accepted, or
# the caller would `bash` a directory. The positive arm is case 2 above.
echo "case 3 -- a directory named like the helper is not a hit"
DIRTRAP="$TMPROOT/dirtrap"
mkdir -p "$DIRTRAP/.claude/skills/coord-revive" "$DIRTRAP/scripts/coord-acting-bearer.sh"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
got="$(resolve "$DIRTRAP/.claude/skills/coord-revive" - coord-acting-bearer.sh)"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
if [ -z "$got" ]; then ok "directory rejected, resolved to nothing"; else bad "accepted a directory: [$got]"; fi

# ---------------------------------------------------------------- case 3b
# A CHECKOUT IN REACH IS A HIT ONLY FOR THE HELPERS IT CARRIES. The walk's
# `<ancestor>/qontinui-claude-config/scripts/<rel>` candidate tests the FILE, so
# a checkout whose scripts/ lacks one helper must resolve nothing for that one
# -- never a path to a file that is not there -- and still answer for the
# helpers it does carry. The fixture's checkout holds every rostered helper but
# one, and $HERE is another repo's own .claude/ copy beside it, as in case 2.
# The one left out is drain-closeout-spool.sh while the roster carries it: the
# drain test's own control pinned exactly this, for that rel, until this case
# took it over. Otherwise it is the last rostered entry that is not
# lib/envelope.sh, which the same checkout must still resolve. No fixture puts
# a `scripts/` or a `qontinui-claude-config/` directly under $TMPROOT, and the
# fixture-root probe proved that nothing above $TMPROOT resolves a rostered
# helper, so no other ancestor can answer for the missing one.
echo "case 3b -- a config checkout in reach that lacks the helper is not a hit for it"
PARTIAL="$TMPROOT/partial"
PARTIAL_CFG="$PARTIAL/qontinui-claude-config"
PARTIAL_HERE="$PARTIAL/other/.claude/skills/coord-revive"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
PARTIAL_REL=""
for rel in $HELPERS; do
  case "$rel" in lib/envelope.sh) ;; *) PARTIAL_REL="$rel" ;; esac
done
case " $HELPERS " in *" drain-closeout-spool.sh "*) PARTIAL_REL=drain-closeout-spool.sh ;; esac
# Never a SKIP when the roster offers no helper to leave out: the property
# would then go unpinned.
if [ -z "$PARTIAL_REL" ]; then
  bad "a checkout in reach lacking one helper: the roster [$HELPERS] has no entry but lib/envelope.sh, so none can be left out while that one is asserted present"
else
  mkdir -p "$PARTIAL_HERE"
  for f in $HELPERS; do
    [ "$f" != "$PARTIAL_REL" ] || continue
    mkdir -p "$(dirname "$PARTIAL_CFG/scripts/$f")"; : > "$PARTIAL_CFG/scripts/$f"
  done
  got="$(resolve "$PARTIAL_HERE" - "$PARTIAL_REL")"
  if [ -z "$got" ]; then
    ok "$PARTIAL_REL, missing from a config checkout in reach: resolves to nothing"
  else
    bad "$PARTIAL_REL, missing from a config checkout in reach: resolved to [$got]"
  fi
  got="$(resolve "$PARTIAL_HERE" - lib/envelope.sh)"
  if same_file "$got" "$PARTIAL_CFG/scripts/lib/envelope.sh"; then
    ok "lib/envelope.sh, present in that checkout: resolves to its copy there"
  else
    bad "lib/envelope.sh, present in that checkout: got [${got:-<nothing>}] want [$PARTIAL_CFG/scripts/lib/envelope.sh]"
  fi
fi

# ---------------------------------------------------------------- case 4
# The `set -e` guard, and the control that proves the probe can kill.
# The probe MUST be a real script file run as `bash <file>`: an inline
# `( set -e; ... )` subshell does not reproduce this in bash 5.2, and the first
# harness written for this defect passed against the unguarded code because of it.
echo "case 4 -- errexit survival when \$HERE is unenterable"
seterr_probe() { # seterr_probe <inc> -> prints SURVIVED, or nothing
  local d gone drv
  d="$(mktemp -d -p "$TMPROOT")"   # under the EXIT trap, so a killed run leaks nothing
  gone="$d/vanished/skills/coord-revive"
  mkdir -p "$gone"
  drv="$d/run.sh"
  {
    echo '#!/usr/bin/env bash'
    echo 'set -euo pipefail'
    printf 'HERE=%s\n' "$gone"
    printf '. %s\n' "$1"
    echo '__fleet_script_init'
    echo 'printf SURVIVED'
  } > "$drv"
  rm -rf "$d/vanished"
  # Run as in_resolver runs the block (HERMETIC, above): from $d, under the
  # fixture root, with every inherited GIT_* dropped and $QONTINUI_ROOT unset,
  # so __fleet_script_init's git rung reads $d and nothing the caller exported.
  ( drop_git_env; unset QONTINUI_ROOT; cd "$d" && bash "$drv" 2>/dev/null )
  rm -rf "$d"
}
if [ "$(seterr_probe "$INC")" = "SURVIVED" ]; then
  ok "init survives an unenterable \$HERE under set -euo pipefail"
else
  bad "errexit killed the script inside __fleet_script_init"
fi
GUARD=' || __FLEET_HERE_PHYS=""'
if [ "$(grep -c -F -- "$GUARD" "$INC")" = "1" ]; then
  # Strip the guard; the probe must now DIE, or it cannot discriminate at all.
  awk -v g="$GUARD" 'BEGIN{n=index("","")} {i=index($0,g); if(i>0 && !done){ $0=substr($0,1,i-1) substr($0,i+length(g)); done=1 } print}' \
      "$INC" > "$INC.control"
  if [ "$(seterr_probe "$INC.control")" = "SURVIVED" ]; then
    bad "CONTROL: with the guard stripped the probe still survived -- it does not discriminate, so the PASS above is meaningless"
  else
    ok "CONTROL: with the guard stripped, errexit DOES kill it"
  fi
else
  bad "CONTROL: could not find exactly one '$GUARD' to strip"
fi

# ---------------------------------------------------------------- case 5
# The refusal message names only rungs that actually emitted a candidate. Both
# arms of both conditional rungs, because a message that always claims a rung is
# exactly as dishonest as one that never does -- and this is the message a reader
# uses to tell "not found" from "did not look".
echo "case 5 -- the refusal message names what it actually searched"
searched() { # searched <cwd> <ROOT|->
  in_resolver "$1" "$SIB/.claude/skills/coord-revive" "$2" __fleet_script_searched "lib/envelope.sh"  # skill-self-path-ok: fixture tree under mktemp -d, not this skill's own files
}
M="$(searched "$TMPROOT" "$WS")"
case "$M" in
  *"(set"*)   bad "\$QONTINUI_ROOT SET: concatenates the word 'set' with the value" ;;
  *"$WS/qontinui-claude-config/scripts/lib/envelope.sh"*) ok "\$QONTINUI_ROOT SET: names the concrete rung path" ;;
  *)          bad "\$QONTINUI_ROOT SET: unexpected -- $M" ;;
esac
M="$(searched "$TMPROOT" -)"
case "$M" in
  *"rung emitted no candidate: it is UNSET"*) ok "\$QONTINUI_ROOT UNSET: says the rung emitted nothing" ;;
  *) bad "\$QONTINUI_ROOT UNSET: unexpected -- $M" ;;
esac
# The git rung, in a real checkout and outside one. It derives no root from
# `$TMPROOT`, as the fixture-root probe proved; make a repo to get the
# positive arm, so both are exercised on any platform. Its
# `git init` drops every inherited GIT_* first: an exported GIT_DIR would make
# it initialise THAT repository rather than $REPO.
REPO="$TMPROOT/repo"
mkdir -p "$REPO"
if ( drop_git_env; git -C "$REPO" init -q ) 2>/dev/null; then
  M="$(searched "$REPO" -)"
  case "$M" in
    *", the --git-common-dir workspace root"*) ok "in a git checkout: names the concrete root it searched" ;;
    *) bad "in a git checkout: did not name the git rung -- $M" ;;
  esac
else
  skip "git rung positive arm -- 'git init' unavailable"
fi
M="$(searched "$TMPROOT" -)"
case "$M" in
  *"NOT the --git-common-dir workspace root, which emitted no candidate"*) ok "outside a checkout: says the git rung emitted nothing" ;;
  *", the --git-common-dir workspace root"*) bad "outside a checkout: still claims the git rung was searched" ;;
  *) bad "outside a checkout: unexpected -- $M" ;;
esac

# ---------------------------------------------------------------- case 6
# The walk terminates on every path shape it can be handed. An infinite loop
# here would hang a diagnostic whose whole purpose is answering quickly when
# coord is already down, so this is asserted rather than reasoned about.
echo "case 6 -- the ancestor walk terminates"
for p in /a/b/c /a / C:/foo/bar C: //server/share/x relative/path noSlash /a/b/; do
  if [ -n "$(resolve "$p" - lib/envelope.sh; echo done)" ]; then
    ok "terminates for HERE=$p"
  else
    bad "did not terminate for HERE=$p"
  fi
done

# ---------------------------------------------------------------- case 6b
# THE FIXTURE ROOT IS PROVEN CLEAN, and the proof can fail. Every case above
# rests on pick_fixture_root's verdict, so here it is handed bases that are NOT
# clean -- the shape measured on a CI host, the walk's other arm, and a base
# inside a git checkout -- and must reject each one BY NAME, move on, and choose
# the clean base after it. A picker that accepted everything would otherwise
# pass unseen, and the negative control would be back to inheriting whatever
# lies above $TMPDIR. Then the ways the verdict could be wrong without any base
# being dirty -- an inherited GIT_DIR, a probe that fails or never reaches its
# verdict, and one that writes to stdout -- and a TERM mid-probe, which must
# leave nothing in the base.
echo "case 6b -- the fixture root is proven clean"
C6B="$TMPROOT/case6b"
CLEAN="$C6B/clean"
# The measured shape: a config checkout carrying the rostered helpers BESIDE the
# base, as when $TMPDIR is under /home/<runner-user>/ next to that user's own
# checkout. The probe names it by the roster's FIRST entry.
CONTAM="$C6B/contam"
CONTAM_CFG="$CONTAM/qontinui-claude-config"
# The walk's bare `<ancestor>/scripts/<rel>` arm, holding ONE helper: the LAST
# rostered entry that is neither the roster's first nor lib/envelope.sh, the
# negative control's rel. A probe that asked only for the first helper, or only
# for the negative control's rel, or stopped short of this entry, would accept
# this base. It is read from $HELPERS, so it follows the roster.
CONTAM2="$C6B/contam2"
CONTAM2_REL=""
for rel in $HELPERS; do
  case "$rel" in "${HELPERS%% *}"|lib/envelope.sh) ;; *) CONTAM2_REL="$rel" ;; esac
done
# The negative control's second precondition on its own: nothing resolves, but
# a git checkout holds the base, so the git rung derives a root from it, and
# case 5 reads the git rung.
GITBASE="$C6B/gitbase"
mkdir -p "$CLEAN" "$CONTAM/tmp" "$CONTAM2/tmp" "$GITBASE/tmp"
for f in $HELPERS; do
  mkdir -p "$(dirname "$CONTAM_CFG/scripts/$f")"; : > "$CONTAM_CFG/scripts/$f"
done
if [ -n "$CONTAM2_REL" ]; then
  CONTAM2_HELPER="$CONTAM2/scripts/$CONTAM2_REL"
  mkdir -p "${CONTAM2_HELPER%/*}"; : > "$CONTAM2_HELPER"
fi
pick() { # pick <base>... -> PK_RC, PK_ROOT (the picker's FR_ROOT), PK_WHY (its stderr)
  PK_RC=0
  pick_fixture_root "$@" 2>"$C6B/why" || PK_RC=$?
  PK_ROOT="$FR_ROOT"
  # Called the way the fixture root is chosen, in this shell. Any root it keeps
  # lies under $CLEAN, inside $TMPROOT, which the trap already removes, so the
  # in-flight name can be dropped at once.
  FR_PROBE=""
  PK_WHY="$(cat "$C6B/why")"
}
# The picker exited 0 with a fresh directory directly under $CLEAN.
chose_clean() { [ "$PK_RC" = 0 ] && [ "${PK_ROOT%/*}" = "$CLEAN" ] && [ -d "$PK_ROOT" ]; }
picked() { printf 'exit %s, root [%s], why [%s]' "$PK_RC" "$PK_ROOT" "$PK_WHY"; }

# The probe names the FIRST rostered helper that resolves.
WANT="$CONTAM/tmp: $CONTAM_CFG/scripts/${HELPERS%% *}"
pick "$CONTAM/tmp" "$CLEAN"
if [ "$PK_WHY" = "$WANT" ]; then
  ok "a config checkout above the base: rejected, naming the helper it resolved"
else
  bad "a config checkout above the base: want why [$WANT], got $(picked)"
fi
if chose_clean; then
  ok "a config checkout above the base: the clean base after it is chosen"
else
  bad "a config checkout above the base: the clean base after it was not chosen -- $(picked)"
fi
pick "$CONTAM/tmp"
if [ "$PK_RC" != 0 ] && [ -z "$PK_ROOT" ] && [ "$PK_WHY" = "$WANT" ]; then
  ok "that base alone: non-zero, nothing chosen, the helper still named"
else
  bad "that base alone: want a non-zero exit, no root and why [$WANT], got $(picked)"
fi
# Both runs above probed that base. Neither may leave its probe behind, or a
# contaminated host collects one directory per run in its temp dir.
LEFT="$(find "$CONTAM/tmp" -mindepth 1 -maxdepth 1)"
if [ -z "$LEFT" ]; then
  ok "a rejected base keeps no probe directory"
else
  bad "a rejected base kept its probe directory: $(printf '%s' "$LEFT" | tr '\n' ' ')"
fi
# Never a SKIP when the roster cannot fill CONTAM2: the property it pins --
# the probe asks for every rostered helper -- would then go unpinned.
if [ -z "$CONTAM2_REL" ]; then
  bad "a bare scripts/ above the base: the roster [$HELPERS] has no entry but its first and lib/envelope.sh, so it cannot tell a partial probe from a complete one"
else
  WANT="$CONTAM2/tmp: $CONTAM2_HELPER"
  pick "$CONTAM2/tmp" "$CLEAN"
  if [ "$PK_WHY" = "$WANT" ] && chose_clean; then
    ok "a bare scripts/ above the base, holding only $CONTAM2_REL (the last rostered helper that is neither the first nor lib/envelope.sh): rejected by name"
  else
    bad "a bare scripts/ above the base, holding only $CONTAM2_REL: want why [$WANT] and a root under $CLEAN, got $(picked)"
  fi
fi
# drop_git_env here as well: in_resolver's covers the probe, not this
# `git init`, which an exported GIT_DIR would point at THAT repository.
if ( drop_git_env; git init -q "$GITBASE" ) >/dev/null 2>&1; then
  pick "$GITBASE/tmp" "$CLEAN"
  case "$PK_WHY" in
    "$GITBASE/tmp: inside a git checkout (git rung root "*")")
      if chose_clean; then
        ok "a base inside a git checkout: rejected as one, and the clean base chosen"
      else
        bad "a base inside a git checkout: rejected, but the clean base was not chosen -- $(picked)"
      fi ;;
    *) bad "a base inside a git checkout: want why [$GITBASE/tmp: inside a git checkout (git rung root ...)], got $(picked)" ;;
  esac
  # An INHERITED, absolute GIT_DIR -- what git hands a hook in a linked
  # worktree -- naming that repository. git takes it over the CWD, so unless
  # in_resolver drops it the probe would put the clean base inside $GITBASE and
  # reject it. The export lives and dies in the `$( )` subshell.
  GD_SEEN="$(GIT_DIR="$GITBASE/.git"; export GIT_DIR; pick "$CLEAN"; if chose_clean; then printf ok; else picked; fi)"
  if [ "$GD_SEEN" = ok ]; then
    ok "an inherited absolute GIT_DIR: the clean base is still chosen, the git rung reading only its CWD"
  else
    bad "an inherited absolute GIT_DIR naming $GITBASE/.git: the clean base was not chosen -- $GD_SEEN"
  fi
else
  skip "a base inside a git checkout, and an inherited GIT_DIR -- 'git init' unavailable"
fi
# A BASE WHERE NO PROBE DIRECTORY CAN BE MADE -- here one that does not exist --
# is passed over with mktemp's own error line in its one-line reason, and the
# clean base after it is chosen. A picker that sent that error nowhere would
# still name the base, and leave whoever reads the log to guess why.
NOBASE="$C6B/no-such-base"
pick "$NOBASE" "$CLEAN"
case "$PK_WHY" in
  *$'\n'*) bad "a base that does not exist: want one reason line, got $(picked)" ;;
  "$NOBASE: cannot create a probe directory there (mktemp: "*")")
    if chose_clean; then
      ok "a base that does not exist: passed over with mktemp's own error in its reason, and the clean base after it chosen"
    else
      bad "a base that does not exist: passed over, but the clean base after it was not chosen -- $(picked)"
    fi ;;
  *) bad "a base that does not exist: want why [$NOBASE: cannot create a probe directory there (mktemp: ...)], got $(picked)" ;;
esac
# MKDIR'S HALF OF THE SAME REASON. No base makes the probe's mkdir fail, in a
# directory mktemp has just made, on every host -- umask 0700 does, but not
# for root -- so here a mkdir first on PATH fails in its place. The base must
# be passed over with that mkdir's own error line in its reason, and keep no
# probe directory. FAKEBIN goes on PATH as `pwd` spells it: under Git for
# Windows a $TMPDIR spelled C:/... gives TMPROOT that spelling, and PATH
# splits an entry at the drive's colon. The arm runs only once env, run as
# the picker runs it, is seen to run that fake. As the picker runs it means
# under LC_ALL=C: where /bin/sh is bash, as under Git for Windows, the fake's
# own shell prints a setlocale warning first under an LC_ALL naming a missing
# locale. Where env is not seen to run the fake, the arm SKIPs only for a
# cause of the host's that it checks and names:
#   - the fake cannot run even by its full path, and either /bin/sh, its
#     interpreter, does not run (exit 126 where it cannot be executed, 127
#     where it or the interpreter it names is missing), or the fake carries
#     its execute bit and still answers 126, and so does a #!/bin/sh script
#     written beside it, as on a base mounted noexec. With glibc, execvp
#     then passes the fake over for the real mkdir; MSYS's env stops at it;
#   - FAKEBIN's path holds a colon, which splits a PATH entry, and every
#     colon in it lies in the fixture root's own spelling through pwd: the
#     host's temp base as pwd spells it, plus mktemp's default tmp. leaf,
#     whose random characters hold no colon;
#   - env runs another mkdir even with PATH naming FAKEBIN alone, as a
#     BusyBox env built with FEATURE_PREFER_APPLETS would.
# Anything else is this arm's own fault, and it FAILs: a fake that runs but
# answers other than its refusal, one that never got its execute bit (or
# whose #!/bin/sh probe never got one), one whose #! line names nothing that
# runs as an interpreter, a FAKEBIN holding a colon outside the fixture
# root's spelling through pwd (in a name this suite picks below it, or a
# drive's, under Git for Windows, when FAKEBIN was not respelled through
# pwd), or a call that puts FAKEBIN after the real
# mkdir on PATH must not read as a host the arm cannot run on.
MKFAIL="$C6B/mkdir-fails"
FAKEBIN="$C6B/fakebin"
mkdir -p "$MKFAIL" "$FAKEBIN"
FAKEBIN="$(cd "$FAKEBIN" && pwd)"
printf '#!/bin/sh\necho "mkdir: refused by case 6b" >&2\nexit 1\n' > "$FAKEBIN/mkdir"
chmod +x "$FAKEBIN/mkdir"
MK_SEEN_RC=0
MK_SEEN="$(PATH="$FAKEBIN:$PATH" env LC_ALL=C mkdir "$C6B/mkdir-seen" 2>&1)" || MK_SEEN_RC=$?
if [ "$MK_SEEN_RC" != 1 ] || [ "$MK_SEEN" != "mkdir: refused by case 6b" ] || [ -e "$C6B/mkdir-seen" ]; then
  rm -rf "$C6B/mkdir-seen"
  MK_DIRECT_RC=0
  MK_DIRECT="$(env LC_ALL=C "$FAKEBIN/mkdir" 2>&1)" || MK_DIRECT_RC=$?
  MK_WHY=""
  MK_FAIL=""
  if [ "$MK_DIRECT_RC" = 126 ] || [ "$MK_DIRECT_RC" = 127 ]; then
    MK_SH_RC=0
    /bin/sh -c : > /dev/null 2>&1 || MK_SH_RC=$?
    if [ "$MK_SH_RC" != 0 ]; then
      MK_WHY="the fake mkdir cannot run here: /bin/sh, its interpreter, does not run (exit $MK_SH_RC), and run by its full path the fake answered exit $MK_DIRECT_RC, [$MK_DIRECT]"
    elif [ "$MK_DIRECT_RC" = 126 ] && [ -n "$(find "$FAKEBIN/mkdir" -perm -100 2>/dev/null)" ]; then
      printf '#!/bin/sh\nexit 0\n' > "$FAKEBIN/exec-probe"
      chmod +x "$FAKEBIN/exec-probe"
      MK_EXEC_RC=0
      env LC_ALL=C "$FAKEBIN/exec-probe" > /dev/null 2>&1 || MK_EXEC_RC=$?
      if [ -z "$(find "$FAKEBIN/exec-probe" -perm -100 2>/dev/null)" ]; then
        MK_FAIL="the #!/bin/sh script written beside the fake never got its execute bit, so its exit $MK_EXEC_RC cannot tell a noexec base from a broken fake"
      elif [ "$MK_EXEC_RC" = 126 ]; then
        MK_WHY="the fake mkdir cannot run here: it carries its execute bit and /bin/sh runs, but run by its full path it answered exit 126, [$MK_DIRECT], and so did a #!/bin/sh script beside it, as on a base mounted noexec"
      else
        MK_FAIL="the fake mkdir answers exit 126 by its full path, [$MK_DIRECT], though it carries its execute bit, /bin/sh runs, and a #!/bin/sh script beside it answered exit $MK_EXEC_RC, so the fake itself is at fault"
      fi
    else
      MK_FAIL="the fake mkdir does not run by its full path (exit $MK_DIRECT_RC, [$MK_DIRECT]), though /bin/sh runs, and no cause of the host's that this arm checks explains it"
    fi
  elif [ "$MK_DIRECT_RC" != 1 ] || [ "$MK_DIRECT" != "mkdir: refused by case 6b" ]; then
    MK_FAIL="the fake mkdir runs by its full path but answered exit $MK_DIRECT_RC, [$MK_DIRECT], not its refusal"
  else
    case "$FAKEBIN" in
      *:*)
        # The fixture root's spelling through pwd is the host's temp base, as
        # pwd spells it, plus mktemp's default tmp. leaf, whose random
        # characters hold no colon, so its colons are the host's. FAKEBIN is
        # that spelling plus names this suite picks, so a colon in what is
        # left once it is stripped FAILs, whether or not the root holds one
        # too. A FAKEBIN not spelled from it, or an empty spelling, keeps its
        # whole path here.
        MK_BASE="$(cd "$TMPROOT" && pwd)"
        case "${FAKEBIN#"$MK_BASE"}" in
          *:*) MK_FAIL="the fake mkdir's directory, $FAKEBIN, holds a colon outside the fixture root's spelling through pwd, [$MK_BASE], so this suite put it on PATH" ;;
          *) MK_WHY="the fake mkdir's directory, $FAKEBIN, holds a colon, which splits a PATH entry, and the colon is in the fixture root's own spelling through pwd, $MK_BASE, below the host's temp base" ;;
        esac ;;
      *)
        # env as this shell finds it, since PATH below names FAKEBIN alone.
        MK_ENV="$(command -v env)" || MK_ENV="env"
        MK_ALONE_RC=0
        MK_ALONE="$(PATH="$FAKEBIN" "$MK_ENV" LC_ALL=C mkdir "$C6B/mkdir-seen" 2>&1)" || MK_ALONE_RC=$?
        if [ "$MK_ALONE_RC" = 1 ] && [ "$MK_ALONE" = "mkdir: refused by case 6b" ] && [ ! -e "$C6B/mkdir-seen" ]; then
          MK_FAIL="the fake mkdir refuses as it should by its full path, its directory holds no colon, and env runs it with PATH naming that directory alone, so no cause of the host's is left"
        else
          MK_WHY="env runs another mkdir even with PATH naming the fake's directory alone (exit $MK_ALONE_RC, [$MK_ALONE])"
        fi
        rm -rf "$C6B/mkdir-seen" ;;
    esac
  fi
  if [ -n "$MK_FAIL" ]; then
    bad "a base where the probe's mkdir fails: $MK_FAIL; env, run as the picker runs it, answered exit $MK_SEEN_RC, [$MK_SEEN]"
  else
    skip "a base where the probe's mkdir fails -- $MK_WHY; env, run as the picker runs it, answered exit $MK_SEEN_RC, [$MK_SEEN], not the fake's refusal alone"
  fi
else
  PATH="$FAKEBIN:$PATH" pick "$MKFAIL"
  WANT="$MKFAIL: cannot create a probe directory there (mkdir: refused by case 6b)"
  LEFT="$(find "$MKFAIL" -mindepth 1 -maxdepth 1)"
  if [ "$PK_RC" != 0 ] && [ -z "$PK_ROOT" ] && [ "$PK_WHY" = "$WANT" ] && [ -z "$LEFT" ]; then
    ok "a base where the probe's mkdir fails: passed over with that mkdir's own error in its reason, and no probe directory left there"
  else
    bad "a base where the probe's mkdir fails: want a non-zero exit, no root, why [$WANT] and nothing left, got $(picked), left [$(printf '%s' "$LEFT" | tr '\n' ' ')]"
  fi
fi
# The same fallback for the suite's own temp dir, through make_temp_dir, which
# made this run's INC_DIR: handed the missing base twice -- the second time
# with a trailing slash -- and then the clean one, it names the missing base
# once, on the line after mktemp's error, and nothing else, and makes its
# directory under the clean base.
MT_DIR=""
MT_RC=0
make_temp_dir MT_DIR "$NOBASE" "$NOBASE/" "$CLEAN" > "$C6B/make-temp-dir.log" || MT_RC=$?
MT_L1=""; MT_L2=""; MT_L3=""
{ IFS= read -r MT_L1; IFS= read -r MT_L2; IFS= read -r MT_L3; } < "$C6B/make-temp-dir.log" || :
MT_WANT="temp dir: passed over $NOBASE -- mktemp -d -p failed there (its error, if it printed one, is the line above)"
case "$MT_L1" in "mktemp: "*) MT_ERR=yes ;; *) MT_ERR=no ;; esac
if [ "$MT_RC" = 0 ] && [ "${MT_DIR%/*}" = "$CLEAN" ] && [ -d "$MT_DIR" ] && [ "$MT_ERR" = yes ] && [ "$MT_L2" = "$MT_WANT" ] && [ -z "$MT_L3" ]; then
  ok "the suite's own temp dir: a base that does not exist, named twice, is passed over once by name, after mktemp's own error, and the directory is made under the base after it"
else
  bad "the suite's own temp dir: want exit 0, a directory under $CLEAN, mktemp's error then [$MT_WANT] and nothing after; got exit $MT_RC, dir [$MT_DIR], log [$MT_L1 | $MT_L2 | $MT_L3]"
fi
# And the call that made this run's INC_DIR falls back past its first base.
# This run's own first base took a directory, or the run would not be here, so
# nothing above would notice that call going back to one base. So this file's
# top, through that call, runs in a child whose $TMPDIR names the missing base.
# The bases after it are this host's own /tmp, /var/tmp and /dev/shm, so the
# child writes there, as a run with $TMPDIR unset would. It must pass the
# missing base over by name, after mktemp's error, then likewise each of those
# three that refuses a directory, in order, make INC_DIR under the first that
# takes one, and remove it on exit. Which of them refuses is read from the
# child's log, not foreseen here: a base can refuse for a cause no -d, -w or -x
# test of it shows, a full disk or a quota, and the order still pins every base
# the child tried. Where the child passed all three over and ended at its FATAL
# line, the log alone cannot tell a host with no base from a call that never
# made a directory where it was told to -- a mktemp that lets $TMPDIR override
# its base, as GNU's does under -t, writes the same log -- so the arm then
# tries each of the three from here with mktemp itself. It SKIPs only when
# none takes a directory, and FAILs when one does.
TOP="$C6B/top.sh"
sed -n '1,/^make_temp_dir INC_DIR /p' "$HERE_SELF/$(basename "$0")" > "$TOP"
case "$(tail -n 1 "$TOP")" in
  "make_temp_dir INC_DIR "*) TOP_MARK=yes ;;
  *) TOP_MARK=no ;;
esac
if [ "$TOP_MARK" = no ]; then
  bad "this run's own INC_DIR call: no line of $(basename "$0") starts 'make_temp_dir INC_DIR ', so its top could not be run alone"
else
  echo 'echo "INC_DIR=$INC_DIR"' >> "$TOP"
  TOP_RC=0
  env LC_ALL=C TMPDIR="$NOBASE" bash "$TOP" > "$C6B/top.log" 2>&1 || TOP_RC=$?
  TOP_LINES=()
  while IFS= read -r TOP_LINE || [ -n "$TOP_LINE" ]; do TOP_LINES+=("$TOP_LINE"); done < "$C6B/top.log"
  # Each base passed over gives two lines, mktemp's error and then
  # make_temp_dir's; the first base not passed over is TOP_NEXT.
  TOP_SEQ=yes
  TOP_N=0
  TOP_NEXT=""
  for TOP_BASE in "$NOBASE" /tmp /var/tmp /dev/shm; do
    TOP_LINE="${TOP_LINES[$TOP_N]-}"
    if [ "$TOP_BASE" != "$NOBASE" ] && [ "${TOP_LINE#INC_DIR=}" != "$TOP_LINE" ]; then TOP_NEXT="$TOP_BASE"; break; fi
    case "$TOP_LINE" in "mktemp: "*) ;; *) TOP_SEQ=no; break ;; esac
    [ "${TOP_LINES[$((TOP_N + 1))]-}" = "temp dir: passed over $TOP_BASE -- mktemp -d -p failed there (its error, if it printed one, is the line above)" ] || { TOP_SEQ=no; break; }
    TOP_N=$((TOP_N + 2))
  done
  TOP_LAST="${TOP_LINES[$TOP_N]-}"
  TOP_DIR="${TOP_LAST#INC_DIR=}"
  printf -v TOP_LOG '%s | ' ${TOP_LINES[@]+"${TOP_LINES[@]}"}
  if [ "$TOP_RC" = 0 ] && [ "$TOP_SEQ" = yes ] && [ -n "$TOP_NEXT" ] && [ "${TOP_DIR%/*}" = "$TOP_NEXT" ] \
     && [ ! -e "$TOP_DIR" ] && [ "${#TOP_LINES[@]}" = $((TOP_N + 1)) ]; then
    ok "this run's own INC_DIR call, under a \$TMPDIR that does not exist: passed over by name after mktemp's error, as was each later base that refused one, and the directory made under the first that took one and removed on exit"
  elif [ "$TOP_RC" = 2 ] && [ "$TOP_SEQ" = yes ] && [ "$TOP_N" = 8 ] && [ "${#TOP_LINES[@]}" = 9 ] \
     && [ "${TOP_LAST#FATAL: }" != "$TOP_LAST" ]; then
    # FR_PROBE holds each trial's name, as it holds the picker's probe, so
    # the EXIT trap removes the directory if a signal lands once mktemp's
    # answer is assigned and before the rmdir; mktemp's own window remains,
    # as pick_fixture_root states.
    TOP_TOOK=""
    for TOP_BASE in /tmp /var/tmp /dev/shm; do
      FR_PROBE="$(env LC_ALL=C mktemp -d -p "$TOP_BASE" 2>/dev/null)" || FR_PROBE=""
      if [ -n "$FR_PROBE" ]; then rmdir "$FR_PROBE"; FR_PROBE=""; TOP_TOOK="$TOP_BASE"; break; fi
    done
    if [ -z "$TOP_TOOK" ]; then
      skip "this run's own INC_DIR call, under a \$TMPDIR that does not exist -- the child passed /tmp, /var/tmp and /dev/shm over too, each after mktemp's error, and none of them takes a directory from here either, so this host has no base for it to fall back to"
    else
      bad "this run's own INC_DIR call, under a \$TMPDIR that does not exist: the child passed every base over and stopped at its FATAL line, but $TOP_TOOK takes a directory from here; log [${TOP_LOG% | }]"
    fi
  else
    bad "this run's own INC_DIR call, under a \$TMPDIR that does not exist: want exit 0, then for the missing base and each later one the child passes over, in order, mktemp's error and [temp dir: passed over <it> -- ...], then INC_DIR=<a directory under the next of /tmp, /var/tmp and /dev/shm, gone on exit>, and nothing after; got exit $TOP_RC, log [${TOP_LOG% | }]"
  fi
fi
# A PROBE THAT FAILS, NEVER REACHES ITS VERDICT, OR PRINTS WHAT IT WAS NOT ASKED
# FOR, PROVES NOTHING. Each arm swaps the lifted block for a broken one, picks
# from the clean base alone, and puts the real block back: the base must be
# passed over, with a reason saying why.
INC_REAL="$INC"
# The real block with __rfs_try removed once it has loaded: the entry points
# are defined and the function they call is not. It sources cleanly, so only
# fixture_root_verdict's refusal stops the probe answering "command not found"
# on stderr, resolving nothing, and reporting clean a base it never probed. The
# reason names the one function missing from $RESOLVER_FNS.
printf '. %q\nunset -f __rfs_try\n' "$INC_REAL" > "$C6B/notry.inc"
INC="$C6B/notry.inc"; pick "$CLEAN"; INC="$INC_REAL"
WANT="$CLEAN: the probe itself failed (exit 2: the lifted block lacks __rfs_try), so this base is unproven"
if [ "$PK_RC" != 0 ] && [ -z "$PK_ROOT" ] && [ "$PK_WHY" = "$WANT" ]; then
  ok "a lifted block defining the entry points but not __rfs_try: the base is passed over, naming it"
else
  bad "a lifted block defining the entry points but not __rfs_try: want a non-zero exit, no root and why [$WANT], got $(picked)"
fi
# The real block followed by `exit 0`: sourcing it ends the probe, which writes
# no verdict, prints nothing and exits 0. A picker that read silence as
# "nothing resolves" would accept the base; the verdict is positive, so no
# verdict is a refusal.
printf '. %q\nexit 0\n' "$INC_REAL" > "$C6B/exit0.inc"
INC="$C6B/exit0.inc"; pick "$CLEAN"; INC="$INC_REAL"
WANT="$CLEAN: the probe returned no verdict (it exited 0 and printed nothing), so this base is unproven"
if [ "$PK_RC" != 0 ] && [ -z "$PK_ROOT" ] && [ "$PK_WHY" = "$WANT" ]; then
  ok "a lifted block that exits 0 while it is sourced: the base is passed over, the probe having returned no verdict"
else
  bad "a lifted block that exits 0 while it is sourced: want a non-zero exit, no root and why [$WANT], got $(picked)"
fi
# The real block preceded by an `echo`: the probe runs to its clean verdict, on
# fd 3, having also written a line to stdout. The base is passed over as
# unproven, never blamed for that line, and the reason names the line -- in ONE
# line of the log, with no separate `clean` line after it, which is what the
# verdict read from stdout used to leave.
printf 'echo %q\n. %q\n' "STDOUT-FROM-THE-BLOCK while it loads" "$INC_REAL" > "$C6B/stdout.inc"
INC="$C6B/stdout.inc"; pick "$CLEAN"; INC="$INC_REAL"
WANT="$CLEAN: the lifted block wrote to stdout while it was probed (STDOUT-FROM-THE-BLOCK while it loads), so this base is unproven"
case "$PK_WHY" in *$'\n'*) PK_LINES=many ;; *) PK_LINES=one ;; esac
if [ "$PK_RC" != 0 ] && [ -z "$PK_ROOT" ] && [ "$PK_LINES" = one ] && [ "$PK_WHY" = "$WANT" ]; then
  ok "a lifted block that writes to stdout while it loads: the base is passed over in one line naming what it wrote, with no separate clean line"
else
  bad "a lifted block that writes to stdout while it loads: want a non-zero exit, no root and the one line why [$WANT], got $PK_LINES line(s): $(picked)"
fi
# A block whose sourcing exits 3 after writing a blank line, a line of
# whitespace ending in CRLF, a short first non-blank line carrying a non-ASCII
# character and a CRLF, and a second line. The reason carries the exit code and
# that first non-blank line -- CR stripped, each of the character's two UTF-8
# bytes as `?` -- and never the second line, so one rejected base stays one
# line of the log.
#
# The two `?`s are probe_err_line's own LC_ALL=C at work only where the locale
# around it would otherwise keep that character: under C every byte outside
# printable ASCII is a `?` anyway. So this arm picks under an explicit UTF-8
# locale, where the character is ONE printable character: C.UTF-8, else
# en_US.UTF-8, each taken only once utf8_takes has proven it takes. Both
# helpers are functions, so choosing costs no fork, and each call's own `2>`
# catches the warning bash prints where setlocale refuses -- on the way in, and
# on the way back out to an ambient locale this host lacks. Where neither
# takes, the arm runs under the ambient locale, and a SKIP says the pin is
# unproven here.
utf8_takes() { # utf8_takes <locale> -- 0 iff LC_ALL=<locale> takes: a two-byte UTF-8 character is then one character
  local LC_ALL=C c=$'\303\251'
  LC_ALL="$1"
  [ "${#c}" = 1 ]
}
in_locale() { # in_locale <locale> <command> [<arg>...] -- <command>, with LC_ALL=<locale> for its duration
  local LC_ALL="$1"
  shift
  "$@"
}
E3_LOCALE=""
for loc in C.UTF-8 en_US.UTF-8; do
  if utf8_takes "$loc" 2>/dev/null; then E3_LOCALE="$loc"; break; fi
done
printf '%s\n' "printf '\\n \\t\\r\\nthe block refused to load: caf\\303\\251\\r\\nSECOND LINE, which the reason must not carry\\n' >&2" 'exit 3' > "$C6B/exit3.inc"
INC="$C6B/exit3.inc"
if [ -n "$E3_LOCALE" ]; then in_locale "$E3_LOCALE" pick "$CLEAN" 2>/dev/null; else pick "$CLEAN"; fi
INC="$INC_REAL"
WANT="$CLEAN: the probe itself failed (exit 3: the block refused to load: caf??), so this base is unproven"
if [ "$PK_RC" != 0 ] && [ -z "$PK_ROOT" ] && [ "$PK_WHY" = "$WANT" ]; then
  ok "a lifted block whose sourcing exits 3, picked under ${E3_LOCALE:-the ambient locale}: the base is passed over, with the exit code and the first non-blank line of the probe's stderr, sanitised, and not its second"
else
  bad "a lifted block whose sourcing exits 3, picked under ${E3_LOCALE:-the ambient locale}: want a non-zero exit, no root and why [$WANT], got $(picked)"
fi
[ -n "$E3_LOCALE" ] || skip "probe_err_line's LC_ALL=C is unpinned on this host: neither C.UTF-8 nor en_US.UTF-8 takes, so the exit-3 arm ran under the ambient locale, where a probe_err_line without it can read the same"
# The bound on its own: a first stderr line of 200 bytes then a marker, so the
# marker starts at byte 201. The reason must end exactly at byte 200.
printf -v LONG200 'the block refused to load: %0173d' 0
printf 'echo "%sPAST-THE-BOUND" >&2\nexit 3\n' "$LONG200" > "$C6B/long.inc"
INC="$C6B/long.inc"; pick "$CLEAN"; INC="$INC_REAL"
WANT="$CLEAN: the probe itself failed (exit 3: $LONG200), so this base is unproven"
if [ "${#LONG200}" = 200 ] && [ "$PK_RC" != 0 ] && [ -z "$PK_ROOT" ] && [ "$PK_WHY" = "$WANT" ]; then
  ok "a first stderr line longer than 200 bytes: the reason ends exactly at byte 200, and the marker past it is absent"
else
  bad "a first stderr line longer than 200 bytes: want a ${#LONG200}-byte detail ending at the bound and why [$WANT], got $(picked)"
fi
# AN LC_ALL NAMING A LOCALE THIS HOST LACKS ADDS NOTHING TO THE REASONS. The
# picker's reasons are its stderr, so a line bash itself prints there reads as
# one more rejected base, and every arm above that compares the reasons
# exactly goes red. pick_fixture_root says how a prefix assignment produces
# such lines: one for each prefixed command bash comes back from, which is
# the mkdir, and mktemp once its `$( )` carries a redirection. With either
# of them back to such a prefix, or both, an ambient LC_ALL naming a locale
# this host lacks turned 10 of the arms above red, and this one, and in a
# full run the staging control with them (2026-12-13, WSL). So this arm
# repeats the missing-base pick under qq_QQ.UTF-8, a name no host is expected
# to carry; where it takes, there is no missing locale at hand, and the arm
# SKIPs. in_locale's own switch to it, and back, prints warnings of its own,
# which the call's 2>/dev/null takes.
NOLOC=qq_QQ.UTF-8
if utf8_takes "$NOLOC" 2>/dev/null; then
  skip "a pick under an LC_ALL naming a locale this host lacks -- $NOLOC takes here, so no such locale is at hand"
else
  in_locale "$NOLOC" pick "$NOBASE" "$CLEAN" 2>/dev/null
  case "$PK_WHY" in
    *$'\n'*) bad "a pick under LC_ALL=$NOLOC, a locale this host lacks: want one reason line, got $(picked)" ;;
    "$NOBASE: cannot create a probe directory there (mktemp: "*")")
      if chose_clean; then
        ok "a pick under LC_ALL=$NOLOC, a locale this host lacks: the missing base's one reason line and nothing else, and the clean base after it chosen"
      else
        bad "a pick under LC_ALL=$NOLOC, a locale this host lacks: passed over, but the clean base after it was not chosen -- $(picked)"
      fi ;;
    *) bad "a pick under LC_ALL=$NOLOC, a locale this host lacks: want why [$NOBASE: cannot create a probe directory there (mktemp: ...)], got $(picked)" ;;
  esac
fi

# A TERM WHILE THE PROBE RUNS LEAVES NOTHING IN THE BASE. FR_PROBE names the
# in-flight probe in the calling shell and the EXIT trap removes it; with
# "$FR_PROBE" gone from the trap in force, or the picker back inside `$( )`, a
# TERM mid-probe strands the probe's tree in the candidate base. So a child
# replays the real call, as far as adopt_fixture_root's comment says and no
# further. It runs the EXIT trap that was in force when this suite's own
# adopt_fixture_root began: that function's first line writes `trap -p EXIT`
# to $INC_DIR/fixture-root.trap, and the arm FAILs, each with its own reason,
# when no capture file is there when the arm looks (never written, or removed
# since the real call) and when the one there is empty. It
# defines the function table that was in force when that same
# adopt_fixture_root began, which its second line writes (`declare -f`, a
# builtin that with a redirect forks nothing) to $INC_DIR/fixture-root.fns; the
# arm FAILs, each with its own reason, when no table is there when the arm
# looks (never written, or removed since the real call) and when the one
# there is empty. Just before its call the child writes its own table
# the same way, to $TRAPKID/child.fns, and the arm compares the two byte for
# byte, so the child has the real call's functions and no others: it FAILs,
# each with its own reason, when the child wrote no table of its own and when
# the child's differs from the captured one, naming both sizes in bytes.
# Before either, it FAILs when the captured table or the captured trap holds a
# raw CR byte: MSYS bash drops one from any shell text it parses, the child's
# replay of both included, so such a capture differs only on Windows, and
# this check makes a Linux run refuse it too (probe_err_line's comment has
# the measurement). It
# calls adopt_fixture_root with one fresh base per FR_BASES entry:
# $TRAPBASE first, where the TERM lands, then siblings, made inside the
# child's INC_DIR, that the child never reaches and that serve only to give
# `$#` and the picker's loop the real call's count. Its lifted block marks
# that it ran, saves the probe's path from $PWD (in_resolver's `cd` put it
# there), TERMs the child from inside the probe (`$$` in that subshell is the
# child) and waits until the child is gone. Then, before it writes the clean
# verdict to fd 3 and exits 0, it records what it saw in $TRAPKID/probe.state:
# `alive` when the child still answers `kill -0`, else `kept` when the probe
# still exists, else `removed`. The child must die non-zero, never return from
# the picker and leave every one of its bases empty, and the record must read
# `removed`. No sleep: the verdict is written only once `kill -0` says the
# child is gone, so the child cannot read it unless its TERM lands more than
# 30 s after the kill, and then the record reads `alive` and the arm FAILs. A
# block that wrote it straight after the kill would lose that race wherever
# delivery lags the kill -- MSYS sends a signal through the target's signal
# thread -- and a TERM delayed 0.3 s on Linux reads that way every time
# (returned=yes). The 30 s bound is for a child that cannot die of TERM (one
# started with TERM ignored): the verdict is then read, and the arm FAILs with
# state=alive and returned=yes rather than hanging.
#
# Were the picker inside `$( )`, its subshell -- not the one signalled --
# would outlive the child, and the probe it made is in no trap the child ran.
# That subshell reads no verdict, since the child's trap removed INC_DIR, so
# it removes the probe itself and goes on to the siblings; they went with
# INC_DIR, so it makes no probe. Whether a base is empty when this suite
# looks therefore depends on whether it looks before that subshell removes
# its probe, and an empty base alone cannot tell the two pickers apart. The
# record can, and it does not race: the orphaned subshell is blocked in
# in_resolver, waiting for the very block that writes the record, so its
# probe is still there when the block looks (`kept`); with the picker in the
# calling shell, the child's EXIT trap runs in the child, so it has finished
# before `kill -0` fails (`removed`). The path comes from $PWD, not
# $FR_PROBE, so the record does not depend on the variable whose handling the
# arm tests, and the file is in $TRAPKID, outside the child's INC_DIR, so the
# child's trap cannot remove it. This suite waits for it on a positive
# signal, the file turning non-empty, bounded by 30 s like the block's own
# wait, and skips the wait when no term.sent says the block ran; no record
# reads state=none. The scan of the bases still runs, and names any probe
# left in any of them. On Linux, with the picker put back inside `$( )`, the
# arm FAILed with state=kept on every run measured, a 0.5 s pause added
# before its scan included. All of this was measured on Linux. On MSYS it was
# measured on one Windows box, outside CI (bash 5.2.37, 2026-12-13): the arm
# PASSed with state=removed once no function in the table carried a raw CR
# (probe_err_line's comment). No run of the roster's Windows leg is recorded.
# `cd /` precedes the kill so no process still running has its CWD inside the
# probe while the trap removes it.
#
# Each capture, and the child's own table, is read only when its file exists,
# so an absent one prints no error of its own and is told apart from an empty
# one.
TRAP_LINE=""
TRAP_CAPTURED=no
if [ -e "$INC_DIR/fixture-root.trap" ]; then
  TRAP_CAPTURED=yes
  IFS= read -r -d '' TRAP_LINE < "$INC_DIR/fixture-root.trap" || :
fi
TRAP_LINE="${TRAP_LINE%$'\n'}"
TRAP_FNS=""
TRAP_FNS_CAPTURED=no
if [ -e "$INC_DIR/fixture-root.fns" ]; then
  TRAP_FNS_CAPTURED=yes
  IFS= read -r -d '' TRAP_FNS < "$INC_DIR/fixture-root.fns" || :
fi
TRAP_RAW_CR=no
case "$TRAP_FNS$TRAP_LINE" in *"$PE_CR"*) TRAP_RAW_CR=yes ;; esac
TRAPBASE="$C6B/trapbase"
TRAPKID="$C6B/trapkid"
TRAP_CHILD="$TRAPKID/child.sh"
TRAP_BASES=("$TRAPBASE")
while [ "${#TRAP_BASES[@]}" -lt "${#FR_BASES[@]}" ]; do
  TRAP_BASES+=("$TRAPKID/inc/base${#TRAP_BASES[@]}")
done
mkdir -p "${TRAP_BASES[@]}" "$TRAPKID/inc"
{
  printf ': > %q\n' "$TRAPKID/term.sent"
  printf '%s\n' "probe_dir=\$PWD" "cd / && kill -TERM \"\$\$\"" "SECONDS=0" \
    "while kill -0 \"\$\$\" 2>/dev/null && [ \"\$SECONDS\" -lt 30 ]; do :; done" \
    "if kill -0 \"\$\$\" 2>/dev/null; then state=alive; elif [ -e \"\$probe_dir\" ]; then state=kept; else state=removed; fi"
  printf "printf %%s \"\$state\" > %q\n" "$TRAPKID/probe.state"
  printf '%s\n' "printf %s \"\$FR_CLEAN\" >&3" "exit 0"
} > "$TRAPKID/term.inc"
{
  echo 'set -u'
  declare -p HELPERS RESOLVER_FNS FR_CLEAN PE_CR
  printf '%s\n' "$TRAP_FNS"
  printf 'INC_DIR=%q\nTMPROOT=""\nFR_PROBE=""\n' "$TRAPKID/inc"
  printf '%s\n' "$TRAP_LINE"
  printf 'INC=%q\nFR_LOG=%q\n' "$TRAPKID/term.inc" "$TRAPKID/fixture-root.log"
  printf 'declare -f > %q\n' "$TRAPKID/child.fns"
  printf 'adopt_fixture_root'; printf ' %q' "${TRAP_BASES[@]}"; echo
  echo 'echo "the picker returned"'
} > "$TRAP_CHILD"
TRAP_RC=0
# In a group so the shell's "Terminated" notice lands in the child's log.
{ bash "$TRAP_CHILD"; } > "$TRAPKID/child.log" 2>&1 || TRAP_RC=$?
TRAP_STATE=none
if [ -e "$TRAPKID/term.sent" ]; then
  TRAP_T0=$SECONDS
  while [ ! -s "$TRAPKID/probe.state" ] && [ "$((SECONDS - TRAP_T0))" -lt 30 ]; do :; done
  [ ! -s "$TRAPKID/probe.state" ] || IFS= read -r TRAP_STATE < "$TRAPKID/probe.state" || :
fi
TRAP_LEFT=""
for b in "${TRAP_BASES[@]}"; do
  for e in "$b"/* "$b"/.[!.]* "$b"/..?*; do [ -e "$e" ] && TRAP_LEFT="$TRAP_LEFT ${e#"$C6B"/}"; done
done
TRAP_PAST=no
while IFS= read -r l; do [ "$l" != "the picker returned" ] || TRAP_PAST=yes; done < "$TRAPKID/child.log"
TRAP_KID_FNS=""
TRAP_KID_FNS_WRITTEN=no
if [ -e "$TRAPKID/child.fns" ]; then
  TRAP_KID_FNS_WRITTEN=yes
  IFS= read -r -d '' TRAP_KID_FNS < "$TRAPKID/child.fns" || :
fi
# byte_len <string> -- set BYTE_LEN to <string>'s length in bytes: `${#...}`
# under LC_ALL=C, where every byte is one character, so it forks nothing. Under
# a UTF-8 locale `${#...}` counts a multibyte character once, and a table can
# hold one: `declare -f` prints utf8_takes's `$'\303\251'` as those two bytes.
# Its `local LC_ALL=C` makes bash print a setlocale warning on the way back out
# to an ambient LC_ALL naming a locale this host lacks, so each caller sends
# its stderr to /dev/null.
byte_len() { local LC_ALL=C; BYTE_LEN=${#1}; }
if [ "$TRAP_CAPTURED" = no ]; then
  bad "a TERM mid-probe: no capture file at \$INC_DIR/fixture-root.trap when this arm looked -- never written, or removed since the real call -- so the child had no trap to replay"
elif [ -z "$TRAP_LINE" ]; then
  bad "a TERM mid-probe: no EXIT trap was in force when adopt_fixture_root began (trap -p EXIT printed nothing), so the child had none to run"
elif [ "$TRAP_FNS_CAPTURED" = no ]; then
  bad "a TERM mid-probe: no function table at \$INC_DIR/fixture-root.fns when this arm looked -- never written, or removed since the real call -- so the child had no functions to replay"
elif [ -z "$TRAP_FNS" ]; then
  bad "a TERM mid-probe: the function table adopt_fixture_root captured is empty"
elif [ "$TRAP_RAW_CR" = yes ]; then
  bad "a TERM mid-probe: the function table or the EXIT trap adopt_fixture_root captured holds a raw CR byte, which MSYS bash drops when the child re-parses it, so on Windows the child's copy differs there; match a CR as \$PE_CR in a function body or a trap, never as \$'\\r'"
elif [ "$TRAP_KID_FNS_WRITTEN" = no ]; then
  bad "a TERM mid-probe: the child wrote no function table of its own before its call"
elif [ "$TRAP_KID_FNS" != "$TRAP_FNS" ]; then
  byte_len "$TRAP_KID_FNS" 2>/dev/null; TRAP_KID_BYTES=$BYTE_LEN
  byte_len "$TRAP_FNS" 2>/dev/null
  bad "a TERM mid-probe: the child defined a function table other than the one adopt_fixture_root captured ($TRAP_KID_BYTES bytes against $BYTE_LEN)"
elif [ -e "$TRAPKID/term.sent" ] && [ "$TRAP_RC" != 0 ] && [ "$TRAP_PAST" = no ] && [ "$TRAP_STATE" = removed ] && [ -z "$TRAP_LEFT" ]; then
  ok "a TERM mid-probe: the child, given ${#TRAP_BASES[@]} bases as the real call is, dies by it (exit $TRAP_RC) inside the picker, its EXIT trap removed the probe before the lifted block looked (state=removed), and every base is empty"
else
  TRAP_NOTE=""
  [ "$TRAP_STATE" != none ] || TRAP_NOTE=" -- the lifted block never recorded what it saw"
  # Under an ambient LC_ALL naming a locale this host lacks, child.log begins
  # with the setlocale warning the child, a fresh bash, prints at startup, so
  # its line is the next one: the child's own, or this shell's "Terminated"
  # notice when the child dies of the signal. fixture-root.log, the picker's
  # stderr, passes over the same warning only as a guard.
  probe_err_line "$TRAPKID/child.log" '*warning: setlocale:*' 2>/dev/null
  TRAP_LOG_LINE="$PE_LINE"
  probe_err_line "$TRAPKID/fixture-root.log" '*warning: setlocale:*' 2>/dev/null
  bad "a TERM mid-probe: want the probe reached, a non-zero exit, no return from the picker, state=removed and every base empty, got reached=$([ -e "$TRAPKID/term.sent" ] && echo yes || echo no) exit=$TRAP_RC returned=$TRAP_PAST state=$TRAP_STATE left=[${TRAP_LEFT# }]$TRAP_NOTE child.log=[$TRAP_LOG_LINE] fixture-root.log=[$PE_LINE]"
fi

# ---------------------------------------------------------------- case 8
# THE TWIN. The consolidation took this rule from FIVE copies down to TWO --
# coord-revive.sh's and pr-status.sh's -- and every case above exercises ONE of
# them. "The rule had N copies and the fix repaired one" is the defect this
# whole suite exists for; at n=2 it is the same defect, just smaller. So the
# twin is pinned here rather than assumed: identical, byte for byte, or red.
#
# Only against the DEFAULT subject. A case-7 re-run hands this file a staged
# MUTANT, and comparing a deliberately-broken block against an untouched twin
# would report a difference the harness itself created.
TWIN="$HERE_SELF/../pr-status/pr-status.sh"
if [ "$SUBJECT" != "$HERE_SELF/coord-revive.sh" ]; then
  :   # a staged subject -- the twin comparison is not a claim about it
elif [ ! -r "$TWIN" ]; then
  skip "case 8 -- twin: no readable pr-status.sh beside this skill"
else
  echo "case 8 -- the pr-status twin carries the same block, byte for byte"
  T_S="$(grep -n '^__FLEET_SCRIPT_INIT=' "$TWIN" | head -1 | cut -d: -f1)"
  T_E="$(grep -n '^ENVELOPE_READER=\|^# Dependency floor' "$TWIN" | head -1 | cut -d: -f1)"
  if [ -n "$T_S" ] && [ -n "$T_E" ] && [ "$T_E" -gt "$T_S" ]; then
    sed -n "${T_S},$((T_E - 1))p" "$TWIN" > "$TMPROOT/twin.inc"
    if cmp -s "$INC" "$TMPROOT/twin.inc"; then
      ok "the twin block is identical to the one every case above exercised"
    else
      bad "the twin block has DRIFTED by $(diff "$INC" "$TMPROOT/twin.inc" | grep -c '^[<>]') line(s) -- every assertion above covers coord-revive.sh only"
    fi
  else
    bad "could not locate the block in $TWIN (start=$T_S end=$T_E) -- the twin is unpinned and this case proves nothing"
  fi
fi

# ---------------------------------------------------------------- case 7
# THE DISCHARGE. Cases 0-6 assert the resolver BEHAVES; this one asserts those
# assertions can FAIL. Each mutation edits a staged COPY of $SUBJECT -- never the
# real file -- and the re-run of this suite against that copy must exit non-zero.
# mutation-control.sh applies the sed, PROVES the copy actually changed (a sed
# that matched nothing leaves a byte-identical file whose green re-run reads as a
# caught mutation), and drives the re-run with $MC_SUBJECT set.
#
# The subjects are the properties no other case can reach around: the walk's
# `<ancestor>/qontinui-claude-config/scripts/` rung, which is the one the whole
# consolidation exists to add; `__rfs_try`'s `-f` test, which is what makes
# case 3's directory trap a trap; the bundled-render rung and its sibling-skill
# candidate (below); and that same walk rung's test of the FILE rather than the
# directory, which is what keeps case 3b's partial checkout from answering for
# the helper it lacks.
#
# SKIPPED LOUDLY, never silently, when the producer is unreachable: this file is
# also bundled into qontinui-runner and provisioned into sessions that carry no
# qontinui-claude-config checkout, where `scripts/lib/` does not exist. The
# roster only ever runs it from the config repo, where it does.
if [ "${MC_MUTANT:-0}" = "1" ]; then
  :   # a re-run must not drive its own mutations, or it would recurse
else
  MC_LIB="$HERE_SELF/../../../scripts/lib/mutation-control.sh"
  if [ -r "$MC_LIB" ]; then
    echo "case 7 -- discharge: the assertions above are shown to be able to fail"
    # shellcheck source=/dev/null
    . "$MC_LIB"
    # Route the producer's reporters into this suite's counters, so a mutation
    # case lands in pass=/fail= like every other assertion.
    mc_ok()  { ok "$*"; }
    mc_bad() { bad "$*"; }
    mc_init ".claude/skills/coord-revive/resolver-selftest.sh" "$TMPROOT"
    # THE STAGING CONTROL, which mutation-control.sh's header requires and
    # without which "the mutant reddens" proves only that the re-run ran
    # somewhere unfamiliar. An UNMUTATED copy in the SAME staged layout must be
    # GREEN; only then does a red on the mutated one attribute to the mutation.
    __mc_ctl="$TMPROOT/staging-control.sh"
    cp "$SUBJECT" "$__mc_ctl"
    if MC_MUTANT=1 MC_SUBJECT="$__mc_ctl" bash "$0" >/dev/null 2>&1; then
      ok "staging control: an UNMUTATED copy in the mutant's layout runs GREEN"
    else
      bad "staging control: an UNMUTATED staged copy is already RED -- every mutation below would be attributing the staging, not the mutation"
    fi
    mc_expect_red "drop the walk's config-repo-under-an-ancestor rung" \
      "$SUBJECT" '\|__rfs_try "\$__rfs_d/qontinui-claude-config/scripts/\$__rfs_rel"|d' \
      -- bash "$0"
    mc_expect_red "drop __rfs_try's -f test, so a directory is accepted" \
      "$SUBJECT" 's|\[ -f "\$1" \] && ||' \
      -- bash "$0"
    # THE NEW RUNG, both candidates at once. Deleting only the `$HERE/_scripts`
    # line would leave the SIBLING candidate, and for a $HERE that is itself
    # `coord-revive` that candidate names the same directory -- so the mutant
    # would stay green and the discharge would be reporting a mutation the
    # suite never caught. The rung is one rung; it is deleted as one.
    mc_expect_red "drop the bundled-render rung, so a checkout-less device resolves nothing" \
      "$SUBJECT" '\|_scripts/\$__rfs_rel"|d' \
      -- bash "$0"
    # The sibling candidate ALONE. `pr-status` ships no render of its own, so
    # only this candidate serves it -- deleting it is how the bundle would
    # silently grow a second copy of the same rostered files.
    mc_expect_red "drop the sibling-skill render candidate, so pr-status resolves nothing" \
      "$SUBJECT" '\|__rfs_try "\$HERE/../coord-revive/_scripts/\$__rfs_rel"|d' \
      -- bash "$0"
    # The walk's config-repo candidate answering whenever the directory
    # exists, the file test skipped: an older or partial checkout in reach
    # would then name a helper it does not carry. The appended list ends in an
    # assignment, so its status is always 0 and no `set -e` caller can die of
    # the edit itself. Case 3b alone catches it.
    # shellcheck disable=SC2016  # a sed script, single-quoted so the shell expands none of it
    mc_expect_red "a config checkout in reach answers for a helper it lacks" \
      "$SUBJECT" 's#__rfs_try "\$__rfs_d/qontinui-claude-config/scripts/\$__rfs_rel"$#&; [ -n "$__RFS_PATH" ] || [ ! -d "$__rfs_d/qontinui-claude-config/scripts" ] || __RFS_PATH="$__rfs_d/qontinui-claude-config/scripts/$__rfs_rel"#' \
      -- bash "$0"
    # The suite's OWN assertion count, not the mutation count -- the trailer is
    # a measurement, and the mutation count would be a wrong one.
    mc_trailer "$((PASS + FAIL))"
  else
    skip "case 7 -- discharge: no readable $MC_LIB (a provisioned copy with no config repo beside it)"
  fi
fi

echo
echo "pass=$PASS fail=$FAIL skip=$SKIP"
[ "$FAIL" -eq 0 ]
