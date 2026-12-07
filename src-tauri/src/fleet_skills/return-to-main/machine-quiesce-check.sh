#!/usr/bin/env bash
# machine-quiesce-check.sh - is THIS machine quiet enough for an unattended job
# to move checkouts? QUIET / BUSY / UNKNOWN, with every signal it read.
#
# Plan 2026-09-13-nightly-return-to-main-sweep, Phase 2b; per-resource verdicts
# (--for) by plan 2026-09-29-quiet-is-measured-by-session-existence-and-machine-
# wide-so-a-24x7-box-never-gets-one, Phase 3. The consumer is the
# `/return-to-main` skill: it asks `--for checkout-ff` and `--for
# checkout-return` and acts on each repo whose own verdict reads QUIET, even
# while the machine-wide verdict reads BUSY. Without --for the output is
# exactly what it was before --for existed (pinned byte for byte by
# machine-quiesce-check-test.sh section G).
#
# WHAT IT READS (each one becomes an entry in `probes[]`):
#   census               scripts/session-census.sh --json -- agent, runner and
#                        cargo/rustc processes, self excluded by ANCESTRY. A
#                        census claude row carrying `wrapper_of` (a Windows
#                        identity-shim wrapper whose one child claude is the
#                        real session; the child carries `via_wrapper`) is
#                        SKIPPED per-resource: the child is judged by its own
#                        activity and ledger, so the pair is one session and
#                        the wrapper adds no ALL-repos target.
#   runner_instances     supervisor GET 127.0.0.1:9875/runners; a REFUSED
#                        connect means no supervisor on this box ->
#                        not_applicable, and 127.0.0.1:9876 alone is probed
#   restart_readiness:N  GET 127.0.0.1:N/restart-readiness per instance; only
#                        `safe_to_restart: true`, or a false whose every
#                        itemised blocking process is THIS job's own, is quiet.
#                        A false the check cannot attribute (nothing itemised
#                        is left AND nothing was discounted as self), or one
#                        whose reason begins "UNKNOWN" (the runner's own
#                        fail-closed arm, restart_readiness.rs build_verdict,
#                        which can answer false with every count at 0), is
#                        UNKNOWN -- never discounted into quiet
#   runner_coverage      census runner processes vs instances that answered
#   supervisor_builds    GET 127.0.0.1:9875/builds; refused -> not_applicable
#   cargo_guard_lock     <root>/*/.build-state/locks/cargo.lockdir mtime
#                        (fresh = touched within $CARGO_GUARD_LOCK_STALE_AFTER,
#                        default 120 s); none present -> not_applicable; a
#                        STALE_AFTER cargo-guard.sh refuses (lock-config-
#                        invalid: not digits, a leading zero, over 9
#                        digits, or not above the heartbeat) -> unknown
#   coord_sessions       coord GET /coord/sessions/fleet?device_id=<this device>
#                        -- `active` rows other than this job's own
#   custody              <repo>/.git/qontinui-custody.d/*.json `last_seen`
#   transcripts          newest *.jsonl under every account's projects/
#
# THE CLASSES (plan D3). A signal that could not be read is UNKNOWN, and
# UNKNOWN never acts
# [policy: verification-and-evidence silent-empty-is-unknown].
#   blocking     (BUSY, never overridable) runner-hosted / AI sessions other
#                than self; running builds (cargo/rustc process, fresh
#                cargo-guard lock, supervisor slot `building`) -- EXCEPT a
#                cargo/rustc the census marks `ide_check` (rust-analyzer's own
#                flycheck: its nearest non-build ancestor is rust-analyzer).
#                That one is IGNORED and REPORTED (`ide_checks_ignored`, named
#                in the census probe detail), neither blocking nor overridable:
#                the override's idle signals are Claude Code's own and mean
#                nothing for an IDE, and the sweep runs no cargo. A person's
#                build in an IDE terminal (cargo <- bash <- code) still
#                blocks. Residual: an overrideCommand wrapping cargo in a shell
#                reads as a build (BUSY, the safe side). Plan
#                2026-09-13-heartbeat-stop-python3-stub-ide-cargo-quiesce D2;
#                `active` coord
#                rows for this device other than self; EXTERNAL agents of any
#                family other than Claude Code (codex, pi, a node-hosted
#                non-Claude agent) -- class external_agent_no_idle_signal.
#   overridable  (BUSY, overridable) external CLAUDE CODE processes other than
#                self, and nothing else. The override judges idleness by
#                custody records (written by Claude Code's Stop hook) and
#                transcripts (under Claude's projects/); no other agent family
#                writes either, so a working Codex would always read idle.
# An unreadable signal is UNKNOWN: a `node` whose command line the census could
# not read (census `unreadable_nodes`) makes the census probe unknown. The one
# exception is a node the census can PROVE is a Windows service, by an
# ALLOWLIST of ancestry shapes (session-census.sh's header has the full rule):
# in session 0, either `services.exe <- node [<- node]*` with the top node the
# process of exactly one registered service, or
# `services.exe <- W <- node [<- node]*` with W directly under services.exe,
# likewise the process of exactly one registered service (Win32_Service, read
# in the same PowerShell pass), and not a multi-purpose / remote-execution host
# (svchost, dllhost, WmiPrvSE, wsmprovhost, PSEXESVC) or a logon, task, shell
# or terminal host. Everything else -- svchost anywhere (so a scheduled task),
# WinRM, remote WMI, PsExec, a second non-node intermediate, a runner or agent
# ancestor, an unwalkable chain, a missing SessionId, a null CreationDate, a
# failed Win32_Service read -- is NOT proof and reads UNKNOWN; the probe detail
# quotes the census's refusal reason. A proven service is reported as
# `service_nodes_ignored`, named in the probe detail, and moves no verdict --
# otherwise a box running any node service as SYSTEM would be UNKNOWN every
# night. Residual, stated rather than hidden, and wider than "remote
# execution": ANY registered single-purpose service directly under services.exe
# and off the refusal list whose process IS node.exe or STARTS node.exe reads
# as a service, with every node descended from it through node-only hops --
# including agent-hosting services and remote-dev servers (e.g. code-server, a
# node app registered as a service itself, or an Agent SDK app installed with
# nssm as LocalSystem running Claude Code as `node cli.js` under its own node),
# which then read QUIET. It cannot be told apart without reading the command
# line (needs elevation), and every such setup needs an administrator to
# register the service. Deliberate trade: a node service wrapped by a `.bat` /
# `cmd` reads UNKNOWN every night.
# Verdict: any blocking -> BUSY; else any UNKNOWN probe -> UNKNOWN; else any
# overridable -> BUSY (override_eligible: true); else QUIET.
#
# PER-RESOURCE VERDICTS (--for). A machine-wide verdict answers "may anything
# move?", and on a box with ~250 open sessions it is BUSY every hour of every
# day. The question a checkout move needs is narrower: "may THIS move happen to
# THIS repo?" -- and it depends on what the move does (the plan's section 2):
#   checkout-ff      (fast-forward R's default branch; restore proven residue
#                    in R) is blocked by: a session WORKING -- census activity
#                    `working`, or `unknown`, which is never quiet -- whose
#                    touch-ledger touches within --touch-window (6h) name R
#                    (primary or a linked worktree of R, which shares R's
#                    .git), or include a SPECIFIC unattributed one (it names
#                    somewhere the ledger cannot: an unresolvable cd / -C /
#                    --manifest-path / --prefix / --directory / --cwd target,
#                    an Edit/Write path it cannot resolve, an unreadable
#                    envelope, an unresolved root -- every repo), or whose
#                    attribution is UNKNOWN
#                    (no session id, no ledger for it, no ledger directory --
#                    every repo). A working session whose unattributed touches
#                    in the window are all GENERIC (the no-path marker, a
#                    "generic":true `$` argument) blocks, beyond its touched
#                    and cwd repos, only each R whose own ref records moved
#                    inside the window -- a GENERIC line can hide a ref move
#                    (GIT_DIR=, --git-dir=, -c core.worktree=, xargs {}, a
#                    script). Those records are R's logs/HEAD, the log of the
#                    branch HEAD names and logs/refs/stash, each by its newest
#                    entry's time or the file's mtime, whichever is later (an
#                    exported GIT_COMMITTER_DATE backdates an entry; a
#                    commit's own date is never read), and the mtimes of HEAD,
#                    of the loose refs/stash (`git update-ref refs/stash`
#                    logs nothing when refs/stash has no log yet, unless
#                    --create-reflog or core.logAllRefUpdates=always) and
#                    of that branch's loose ref -- or, when it has none, of
#                    packed-refs and of the directory a loose ref was
#                    unlinked from. It also blocks each R whose working tree
#                    has a change written inside the window: a TRACKED
#                    change, or an UNTRACKED file (an ignored file never
#                    counts). git status --untracked-files=all
#                    (--no-optional-locks, so it never takes index.lock in a
#                    shared checkout or rewrites the index;
#                    core.fsmonitor=false, so no file-system monitor answers
#                    for it or is started by it) lists them, dated by the
#                    index's, each dirty path's own (an untracked file's
#                    exactly as a tracked one's) and, for a deleted path, its
#                    nearest existing parent's mtime OR ctime, whichever is
#                    later (cp -p, rsync -a, tar x, touch -d, mv of an older
#                    file and chmod keep or backdate an mtime, not a ctime);
#                    an old dirty tree stays QUIET, untracked files included.
#                    That dating is POSIX's: on Windows st_ctime is the
#                    CREATION time, which none of those writes moves, so
#                    there ANY change, an untracked file included, blocks R
#                    however old (the safe direction: no stale residue is
#                    restored or removed there while such a session works).
#                    RESIDUAL, stated: the .git internals above are read by
#                    mtime and entries only (a fixture cannot age a ctime), so
#                    one rewritten with a preserved or backdated mtime and no
#                    log entry is not seen (and so is an emptied log -- `git
#                    reflog expire --expire=now --all` -- whose mtime was set
#                    backwards: a PRESENT log with no entry is decided by its
#                    mtime, so an expiry inside the window reads R moved and
#                    one before it reads still); a stash deleted outright (git
#                    stash clear, or a drop of its last entry, removes the ref
#                    and its log alike) leaves nothing to read, and the sweep
#                    never touches a stash; and git's untracked cache (the
#                    core.untrackedCache this status reads) may serve a
#                    directory listing a file-system quirk left stale. NOT
#                    adopted: `-c core.untrackedCache=false` would cost every
#                    5-minute poll a full untracked scan of every primary to
#                    remove a staleness the sweep's own census shares (its
#                    classify-branch-state.sh status, `--porcelain=v2 --branch
#                    -z -uall`, sets no such override), so the probe would be
#                    more exact than the move it gates without making that
#                    move safer. Revisit when that census gets the same flag
#                    first (read-freshness.sh already sets it for its reads,
#                    which is the precedent). R
#                    also blocks when any of that cannot be read (HEAD naming
#                    neither a branch nor an object id; a missing, unreadable,
#                    torn or unparseable HEAD or branch log; an
#                    unreadable stash log or refs/stash; a git dir rev-parse
#                    cannot resolve; a failing git status; any exception
#                    reading R, which is R's UNKNOWN and is named on stderr,
#                    never the whole probe's crash: UNKNOWN, never "no move").
#                    RISKS, stated: checkout-ff QUIET also gates
#                    --restore-residue, which reverts tracked files to a
#                    classed upstream state AND unlinks each untracked file
#                    byte-identical to the upstream tip, even in a tree with
#                    no tracked change -- which is why the tree's recency
#                    counts, untracked files included, not ref moves alone
#                    (`cp $W/x $R/x` of the tip's x, or `git
#                    --git-dir=$R/.git show origin/main:x > $R/x`, writes one
#                    a restore would unlink). Every untracked file counts,
#                    not only one at a path the last-fetched tip has: the
#                    sweep fetches before it restores, so a stale
#                    origin/<default> cannot bound which ones it unlinks --
#                    and so an untracked file something keeps writing (a log
#                    nothing ignores) keeps R BUSY while such a session
#                    works: the safe direction. A long-running READER of R
#                    that the ledger saw only through a `$` path
#                    (`grep -r x $R`, a script reading `$R/...`, its cwd
#                    elsewhere) no longer makes R BUSY: a read writes no ref
#                    record and no tracked change, so a fast-forward can
#                    change files under a read in progress (a build the census
#                    sees still blocks R, by the build rule below). The
#                    sweep's own fast-forward, and any pull, writes R's
#                    logs/HEAD, so R stays BUSY for a window after it while a
#                    GENERIC-only session works: the safe direction. Each
#                    primary costs one read of HEAD and one git rev-parse,
#                    plus a git status only when those leave it undecided (not
#                    moved, not unreadable) -- each retried once, so one to
#                    four git calls, each bounded at min(30 s, the stage time
#                    the run has left); a failure or a timeout is that primary's
#                    UNKNOWN, so it blocks. The git work of the per-primary reads is
#                    bounded too, below the scheduler's 120 s probe ceiling
#                    (schedule-return-to-main.sh PROBE_TIMEOUT_SECONDS): a
#                    deadline of QMQC_RUN_DEADLINE_S seconds (default 100; a
#                    value that is not a plain decimal of at least 1 ms -- nan,
#                    inf, 1e999, 0 -- is the default, with one stderr line) is
#                    fixed at script entry on the REAL clock (never QMQC_NOW)
#                    and covers the WHOLE run; QMQC_EMIT_RESERVE_S of it
#                    (default min(8, deadline / 4)) is kept for the final
#                    interpreter start and the emission, so the STAGE TIME is
#                    the deadline less that reserve. No git call starts with
#                    under a second of the stage time left, and the
#                    primaries not yet read when it passes are UNKNOWN (they
#                    block), with one stderr line and a probes[] entry
#                    `generic_read: deadline reached after N of M primaries`
#                    (the GENERIC-confinement read) or `lifetime_read: ... HEAD
#                    logs` (checkout-return's lifetime rule) -- so a slow box
#                    prints BUSY with a stated cause instead of being killed
#                    silent (a killed probe reads NOT met, the runner's
#                    scheduler_probe.rs). The same bound covers repo_work()'s
#                    git calls under --exit-quiet-if-any-repo. The deadline only
#                    ever adds UNKNOWN.
#                    THE WHOLE RUN IS BOUNDED (plan 2026-11-21-quiesce-check-
#                    whole-run-bound). The deadline covers the run from script
#                    entry; no stage runs past deadline - reserve, and the
#                    emission must finish by the deadline. Each shell stage --
#                    the interpreter resolution (hook-json.sh's GUARD_DEADLINE,
#                    min(20 s, the stage time)), the census (min(45 s, half of
#                    the stage time left), and the census bounds itself too:
#                    --deadline-s 3 s inside that, after which it emits the
#                    rows it read with `complete: false` and a named `cut`),
#                    the supervisor curls (10 s each, 20 s together), the
#                    readiness curls (READINESS_TIMEOUT and half of what is
#                    left, for ALL ports together, each port getting what the
#                    stage has left), the coord pages and
#                    credential (20 s a page, the stage min(30 s, half)), the
#                    touch-ledger read (min(20 s, half)) and every qpy helper
#                    (10 s) -- runs under run_bounded (lib/run-bounded.sh): GNU
#                    `timeout -k 2`, else a python start_new_session + killpg,
#                    so the stage's process GROUP dies with it. The final
#                    python runs to the deadline itself; inside it the custody
#                    and cargo-lock globs, the transcript walk (not run at all
#                    under --for: the touch ledger replaced it) and the path
#                    attribution of _repo_of() / _linked_worktree_primary()
#                    check the stage time between items. A CUT stage reads as
#                    that stage's own UNKNOWN arm, naming the cut: census
#                    UNKNOWN (also for a census document whose `complete` is
#                    not true, an absent field included -- the rows it did
#                    read still block); a readiness port `timeout`; the ledger arm (every
#                    session unattributed); a cargo_guard_lock, custody,
#                    transcripts or repo_attribution probe whose detail starts
#                    `cut by the run deadline`, which -- under --for -- makes
#                    every repo it has not blocked UNKNOWN. A cut adds UNKNOWN
#                    (or keeps a stated BUSY); it never opens a path to QUIET.
#                    THE BACKSTOP EMITS: at deadline - min(2 s, reserve / 2)
#                    the final python's alarm (a timer thread on Windows)
#                    prints the minimal UNKNOWN document -- stages[] so far and
#                    a run_backstop probe naming the running stage -- instead
#                    of whatever it was doing; a final that is cut or killed
#                    makes this shell print it; and a shell watchdog at
#                    deadline + 2 s kills the running stage's group and prints
#                    it when nothing else has. Every printer takes
#                    $WORK/emit.lock first, so exactly ONE document reaches
#                    stdout. Kills reach only process groups this run started,
#                    never a Windows /T tree kill. THE ONE THING NOT BOUNDED: a
#                    syscall in uninterruptible sleep (a stat on a hung mount)
#                    ignores every signal; the watchdog, a separate process,
#                    still prints the document, but the stuck child is left to
#                    the runner's own 120 s tree kill (scheduler_probe.rs).
#                    THE STAGE LEDGER (plan 2026-11-21-quiesce-check-whole-
#                    run-bound, Phase 1) says where a run's time went. Every
#                    output -- JSON with or without --for, the no-python
#                    fallback included -- carries stages[], in run order, each
#                    {name, status: completed|cut|skipped|failed, elapsed_ms,
#                    budget_s (the seconds the stage was given, carved when it
#                    began; null where a stage has no budget of its own),
#                    detail}, and run{deadline_s, emit_reserve_s, elapsed_ms,
#                    cut[]}; text mode prints one `stages:` line;
#                    and every run that got past its arguments ends with ONE
#                    stderr line `machine-quiesce-check: stages: <name>=
#                    <status>/<elapsed_ms> ...` of at most 1024 bytes -- the
#                    runner scheduler keeps no stdout and only the last 1024
#                    bytes of stderr, so this line is all of the timing it
#                    sees. A stage cut by the run deadline also writes
#                    `machine-quiesce-check: stage <name> cut at <n> s by the
#                    run deadline`. The stages, and which verdicts read each
#                    one's output (machine-wide = the top-level verdict;
#                    per-repo = per_repo[R].verdict under --for checkout-*;
#                    CHECKOUT_PROBES = census, runner_instances,
#                    restart_readiness, runner_coverage, supervisor_builds;
#                    PER_REPO_ONLY_PROBES = touch_ledger, generic_read,
#                    lifetime_read):
#                      python_resolve  both: without it the whole document is
#                                      UNKNOWN (the no-python fallback)
#                      census          both: census probe (a CHECKOUT_PROBE)
#                                      and its rows -- blocking/overridable
#                                      machine-wide, attributed per repo; its
#                                      self pids discount readiness
#                      supervisor      both: runner_instances and
#                                      supervisor_builds (CHECKOUT_PROBES),
#                                      build_slot blockers (per repo: the
#                                      runner and its path deps), and the
#                                      port list readiness probes
#                      readiness       both: restart_readiness:<port> and
#                                      runner_coverage (CHECKOUT_PROBES), and
#                                      its itemised sessions per repo
#                      coord_fleet     machine-wide (coord_sessions is not a
#                                      CHECKOUT_PROBE); per repo only for
#                                      checkout-return's lifetime rule, via
#                                      the finished flag (unread = "not
#                                      finished", the blocking side); skipped
#                                      under checkout-ff
#                      ledger          per repo only (touch_ledger is
#                                      PER_REPO_ONLY; unread = every working
#                                      session attributed to every repo)
#                      cargo_locks     both: cargo_guard_lock is machine-wide
#                                      only (not a CHECKOUT_PROBE), its
#                                      build_lock blockers are attributed
#                                      per repo
#                      custody         machine-wide only (the touch ledger
#                                      replaced it per repo)
#                      transcripts     machine-wide only (likewise; not run
#                                      at all under --for: skipped)
#                      repo_attribution per repo only (_repo_of() /
#                                      _linked_worktree_primary(): census cwds,
#                                      AI-session cwds, lockdirs, build paths)
#                      generic_read    per repo only, checkout-ff's window
#                                      rule (PER_REPO_ONLY)
#                      lifetime_read   per repo only, checkout-return's
#                                      lifetime rule (PER_REPO_ONLY)
#                      final           both: it computes every verdict
#                    The `final` entry in stages[] is timed by the final python
#                    up to its emission; the stderr line carries the shell's
#                    whole-stage time for it.
#                    THE PROBE NEVER RUNS A CLEAN FILTER. A git status compares a
#                    stat-dirty tracked file's content by running the clean (or
#                    process) filter its path is attributed -- git-lfs's among
#                    them -- a process this read would start and one that may
#                    write its own store (.git/lfs/objects). So before any
#                    status (this one and repo_work()'s) the primary's
#                    `filter.<name>.clean|process` keys are read (git config
#                    --show-origin --get-regexp, system, global and local, the
#                    same git flags and the run deadline below); none
#                    configured, the status runs as before; some configured,
#                    the status is REFUSED -- the primary reads UNKNOWN (it
#                    blocks, a probes[] `generic_read` entry and a stderr line
#                    say "a clean filter is configured; the probe will not run
#                    it") -- only when a configured name is referenced as
#                    `filter=<name>` by an attributes source the status reads:
#                    the .gitattributes of every directory holding a tracked file
#                    (and the root), read from disk whether or not git IGNORES
#                    it (an ignored one is still read by git), .git/
#                    info/attributes, core.attributesFile (git var
#                    GIT_ATTR_GLOBAL) and the system file (GIT_ATTR_SYSTEM).
#                    A status also runs a CHILD status in each initialized
#                    SUBMODULE under its own config and attributes, so each
#                    submodule (a tracked gitlink whose directory holds a .git)
#                    is checked the same way, to 3 levels (QMQC_SUBMODULE_DEPTH;
#                    deeper is refused). Measured 2026-11-11 on the operator box:
#                    0 of 49 primaries carry a gitlink (command: for each root/*/.git directory,
#                    `git ls-files --stage | grep -c ^160000`; the box was the operator's
#                    Linux workstation; a separate reviewer count of 124 .git dirs also
#                    found 0), so the cost there is the
#                    one ls-files --stage that now precedes every status. A
#                    configured filter that no attributes line names never
#                    runs, so a Git for Windows box whose git-lfs install
#                    defines filter.lfs.* system-wide is not read UNKNOWN
#                    wholesale; an attributes source that cannot be read, listed
#                    or located counts as referencing it, and so does a config
#                    read that fails. A repo_work() status refused this way is
#                    reported as work (unknown), as any failed read is. Residual,
#                    stated: only the clean/process keys are read (a
#                    status never runs smudge); a `git status` reads attributes from a TREE too, when attr.tree
#                    is set or GIT_ATTR_SOURCE is exported (measured on git
#                    2.47.3 with a stat-dirty file and the attributes only in
#                    a tree: the filter ran), so either one set while a filter
#                    is configured refuses the primary (the tree is not parsed;
#                    --attr-source is a command-line flag the probe never
#                    passes). The branch name in a `checkout: moving
#                    from X to Y` entry is compared byte for byte, so on a
#                    case-insensitive file system a switch spelled `Feat` while
#                    HEAD names `feat` is not seen as entering that branch
#                    (stated, not fixed; the HEAD log's mtime fallback still
#                    applies when no entry enters it); and the attributes files are
#                    read as they sit on disk while git reads the index's blob
#                    of a tracked one that is gone (that case is unreadable, so
#                    refused); a status.ignoreSubmodules setting is not read, so
#                    a submodule git would skip is still checked (refused more,
#                    never less).
#                    A ledger reader that serves no specific_* keeps the old
#                    rule: any unattributed touch in the window blocks every
#                    repo. Also: a session whose cwd is in R; a build that
#                    READS R's working tree (its source is R, or a path
#                    dependency lands in R; a build sourced in a linked
#                    worktree reads no primary; a build whose source cannot be
#                    read falls back to its target dir's owner, and with no
#                    target either blocks every repo); a fresh cargo-guard lock
#                    in R whose holder's build is not in the census; a
#                    supervisor build slot (the runner and its path deps); a
#                    runner AI session whose cwd or worktree names R (else
#                    every repo); a runner-listed session the census does not
#                    see; codex/pi (no activity or attribution reader: every
#                    repo); a git index.lock / HEAD.lock in R. NOT by idle,
#                    waiting or stale sessions anywhere, nor by builds of other
#                    repos, nor by coord rows (not read under checkout-ff: a
#                    fast-forward kills no session).
#   checkout-return  (switch R off a parked branch) is blocked by all of the
#                    above -- except that the GENERIC confinement by R's ref
#                    records is checkout-ff's alone: here ANY unattributed
#                    touch by a working session within the window still blocks
#                    every repo, unchanged (a return switches branches, and
#                    the window rule has no record of a switch to lean on) --
#                    PLUS every session not `finished` (coord's
#                    sessionStatus; an unreadable coord reads "not finished")
#                    that EVER touched R's primary checkout -- its next commit
#                    would land on the wrong branch. Whole-life attribution is
#                    UNKNOWN (so: every repo) for a session with no ledger, a
#                    truncated one, a SPECIFIC unattributed touch (an
#                    unresolvable cd / git -C target), and a ledger reader that
#                    serves no specific_count, no count or no first_epoch for
#                    it (absent is UNKNOWN, never 0: GENERIC and SPECIFIC
#                    cannot be told apart, nor the session's GENERIC calls
#                    dated). A worktree-only touch never blocks the primary's
#                    return. A GENERIC unattributed touch (a command naming no
#                    path -- count minus specific_count lines in the session's
#                    life) can hide a branch switch (GIT_DIR=, --git-dir=, -c
#                    core.worktree=, xargs {}, a script), so it blocks, beyond
#                    the primaries the session touched, each primary R the
#                    sweep would RETURN (HEAD on a branch other than the
#                    default, or DETACHED: return-to-main-sweep.sh reads
#                    `BRANCH != DEFAULT || DETACHED` as parked -- the vetted
#                    plan's sentence that a detached HEAD has nothing a return
#                    would move was false in code) whose HEAD git's own record
#                    says was moved at or after the session's first ledger line
#                    (`first_epoch`, its first mutating call; the hook files
#                    that line BEFORE the call runs, so a move the session made
#                    cannot predate it, hence >=): a `checkout: moving from <x>
#                    to <branch>` entry in R's logs/HEAD that enters R's
#                    CURRENT branch (for a detached HEAD, any checkout), or an
#                    entry of a kind that may have re-pointed HEAD -- an empty
#                    message (`git symbolic-ref HEAD refs/heads/p`), a rebase
#                    start on a detached HEAD, a kind not known to leave HEAD
#                    alone (commit, reset, merge, pull, cherry-pick, revert and
#                    a rebase that returns to its branch are the known ones) --
#                    each read as the ENTRY's time and never a commit's (a
#                    `commit:` entry after an older switch is not a switch). The
#                    default is resolved as the sweep's classifier resolves its
#                    upstream: origin/HEAD's target only when it is a commit
#                    (a dangling one is skipped), else origin/main, else
#                    origin/master; a git call that gave NO ANSWER (a timeout)
#                    is UNKNOWN, never "no origin/HEAD". R on its default
#                    branch has nothing a return would move and
#                    is not blocked by this arm; the cost is one HEAD read per
#                    primary and, for one parked off its default branch, a
#                    few git calls and one log read. UNKNOWN, never "not
#                    parked": a default branch that cannot be resolved, and a
#                    HEAD log that is missing, unreadable, torn or holds a
#                    line git's own reader would refuse, block R. A HEAD log
#                    with no entry that enters the current branch (expired, or
#                    emptied by `git reflog expire`) is decided by the file's
#                    mtime against first_epoch: at or after blocks R. The
#                    predicate is not owner-specific -- any not-finished
#                    session with a GENERIC line whose first_epoch is at or
#                    before the switch blocks R, whoever made it (it can
#                    block a return that is in fact free; the safe direction).
#                    RESIDUAL, stated: an entry is stamped with the committer
#                    date, so a switch made under an exported
#                    GIT_COMMITTER_DATE older than the session's first_epoch
#                    reads as parked before the session began, and the HEAD
#                    log's mtime cannot stand in for it, because every later
#                    commit moves that.
# WHAT A PATH IS: _repo_of() names the primary a path lands in -- under the
# root as spelled or resolved, or agent-worktrees/<id>/<repo> (by SPELLING alone:
# its .git is never read) -- and, since the
# runner allocates its worktrees at qontinui-worktrees/<id>/<name> (a sibling of
# the root by default, or inside it), also any path inside a VERIFIED linked
# worktree wherever it sits: the nearest ancestor (8 levels at most) whose
# `.git` is a regular file (never a symlink) reading `gitdir: <admin>`, with
# <admin> = <primary>/.git/worktrees/<name>, <admin>/gitdir (absolute, or
# relative to <admin> as git can write it with worktree.useRelativePaths) pointing back at that very `.git` file, and <primary> a direct child of the root that is in
# the primaries. A build there blocks no primary; an AI session whose cwd is
# there blocks that primary only; a working session whose cwd is there adds it.
# Anything that fails a step keeps the OLD answer (a build under the root: every
# repo; an AI session: every repo; a build outside the root: every repo when a .git
# FILE sits above it, else none) -- never a guess. A build whose source is
# unreadable and whose target dir is in such a worktree blocks every repo; a
# cargo.lockdir under one directly under the root blocks every repo (its holder
# is not in the census), one under qontinui-worktrees/<id>/ blocks the primaries
# its path dependencies land in, one in a primary's shared target dir blocks that
# primary.
#   process-restart  today's machine-wide rule, unchanged: every repo takes
#                    the machine verdict and its blocking list.
# per_repo[R].verdict is BUSY when anything blocks R, else UNKNOWN when a
# machine-level probe the move stands on read unknown (census, runner
# instances, readiness, runner coverage, supervisor builds), else QUIET.
# UNKNOWN activity and UNKNOWN attribution are the blocking case, never quiet
# [policy: verification-and-evidence silent-empty-is-unknown].
#
# THE TOUCH LEDGER is read once, with touch-ledger-read.sh --by-session
# --sessions <every census session id>: $QMQC_TOUCH_LEDGER_READ, else beside
# this script, else the config repo's scripts/ under the workspace root, else
# the config repo this skill directory sits in. Not found, a missing ledger directory, or
# an unparseable answer is the `touch_ledger` probe reading unknown -- which
# makes every WORKING session block every repo rather than any repo UNKNOWN,
# because it is attribution that is missing, not the machine's state.
#
# NOT APPLICABLE IS NOT UNKNOWN. The supervisor and cargo-guard are dev-box
# tooling; a user's box has neither. A refused connect on :9875 and an absent
# lockdir are `not_applicable`. Only a TIMEOUT, a non-2xx or an unparseable
# body is UNKNOWN -- a blackholed port is a timeout, never a refusal.
#
# COORD CREDENTIAL (never on argv, never printed). Cascade:
#   1. the session's coord-mcp proxy (<root>/.mcp.json mcpServers.coord-mcp
#      url + headers). Measured 2026-09-13 on nomad: it answers
#      `404 No route for GET /coord-mcp/coord/sessions/fleet` -- it is a
#      JSON-RPC door and forwards no REST path -- so this rung falls through
#      today and is kept for the build that forwards it.
#   2. coord's anonymous bootstrap `POST /agents/credential {"device_id"}` ->
#      a device-subject agent JWT (measured 200 on nomad 2026-09-13).
# Headers are staged in a mode-600 file inside a mode-700 temp dir and passed
# as `curl -H @file`; the dir is removed on exit.
#
# Usage: machine-quiesce-check.sh [--root DIR] [--json] [--self-session-id ID]
#                                 [--readiness-timeout S] [--http-timeout S]
#                                 [--for checkout-ff|checkout-return|process-restart
#                                  [--touch-window DUR] [--exit-quiet-if-any-repo]]
#   --root DIR          workspace root (default: resolved as the sweep does;
#                       $QONTINUI_ROOT wins)
#   --json              one JSON object on stdout:
#                       {verdict, override_eligible, blocking[], overridable[],
#                        ide_checks_ignored[],
#                        per_repo{<repo>:{last_custody_seen, last_custody_age_s,
#                        custody_status, newest_transcript_write,
#                        newest_transcript_age_s}}, newest_transcript_write,
#                        self{pids, agent_pids, resolved, session_id},
#                        probes[{name, status, detail}], as_of, root}
#   --self-session-id   this job's Claude session id (default
#                       $CLAUDE_CODE_SESSION_ID): discounts its coord row, its
#                       custody records and its own transcript
#   --for CLASS         add per-resource verdicts (above). The JSON gains
#                       `for`, `per_repo_summary{counts, act_eligible,
#                       touch_window_s}` and, per repo, `verdict`
#                       (QUIET|BUSY|UNKNOWN), `blocking[]` (at most 20 entries,
#                       each with `class`, `why` and its identifying fields),
#                       `blocking_count`, `blocking_truncated` when capped, and
#                       `unknown_because` on an UNKNOWN; `per_repo[R]` drops the
#                       newest_transcript_* guess it replaces, and a
#                       `touch_ledger` probe is added. The top-level verdict is
#                       computed as without --for over what was read (under
#                       checkout-ff that excludes coord rows, which are not read).
#   --touch-window DUR  how recent a working session's touch must be to count
#                       (<n>s|m|h|d, default 6h)
#   --exit-quiet-if-any-repo
#                       (needs --for checkout-ff or checkout-return) the EXIT
#                       CODE answers "is there work the sweep may do now?" --
#                       the runner scheduler's probe condition. For each QUIET
#                       repo, cheaply and with no fetch, "something to do" is:
#                       checkout-ff -- on its origin default branch and behind
#                       origin/<default> as last fetched (`git rev-list --count
#                       HEAD..origin/<default>`), or modified TRACKED files
#                       (`git --no-optional-locks status --porcelain
#                       --untracked-files=no`). An untracked file alone is
#                       not, although a residue restore does unlink one that
#                       equals the upstream tip's file at its path: level with
#                       origin/<default> that path is tracked, and behind it
#                       the behind-count is work already; a parked or ahead
#                       checkout whose only dirt is such a file waits for a
#                       run another repo fires (repo_work() says why);
#                       checkout-return -- HEAD not on the default branch. A
#                       git read that fails counts as work.
#                       The first QUIET repo with work stops the scan, and each
#                       repo read carries per_repo[R].work{has_work, reason}.
#
# Fixture inputs (tests; no live system needed):
#   QMQC_FIXTURE_DIR    canned HTTP: $DIR/http/<name>.status holds `200` (or any
#                       code), `refused` or `timeout`; <name>.body the body.
#                       Names: sup_runners, sup_builds, readiness_<port>,
#                       coord_proxy_fleet_<page>, coord_credential,
#                       coord_fleet_<page>
#   QMQC_CENSUS_BIN     the census to run (default: beside this script)
#   QMQC_TOUCH_LEDGER_READ  the touch-ledger reader (default: resolved as above)
#   QONTINUI_TOUCH_LEDGER_DIR  passed through to the reader
#   QMQC_LIB_DIR        where hook-json.sh is (default: lib/ beside this script)
#   QMQC_NOW            epoch seconds used as "now"
#   QMQC_RUN_DEADLINE_S seconds the whole run may take on the real clock, from
#                       script entry (default 100; a plain decimal, 1-9 digits
#                       and an optional fraction, of at least 1 ms -- anything
#                       else is the default, with one stderr line; reported as
#                       run.deadline_s)
#   QMQC_EMIT_RESERVE_S seconds of that deadline kept back for the final
#                       interpreter start and the JSON emission: no stage runs
#                       past deadline - reserve (default min(8, deadline / 4);
#                       the same grammar, and a value not below the deadline is
#                       refused the same way; reported as run.emit_reserve_s)
#   QMQC_RUNNER_PORTS   a space-separated list of runner ports that REPLACES the
#                       discovered set, 9876 included (tests: never dial the
#                       live runner)
#   QMQC_SUPERVISOR_BASE  the supervisor base URL (default
#                       http://127.0.0.1:9875)
#   QMQC_COORD_URL      coord base (default $COORD_HTTP_URL, then
#                       https://coord.qontinui.io)
#   SESSION_CENSUS_*    passed through to the census (see its header)
#
# Exit: 0 QUIET, 1 BUSY, 3 UNKNOWN, 4 usage -- the MACHINE-WIDE verdict, with
# or without --for. Under --exit-quiet-if-any-repo instead:
#   0 some QUIET repo has something to do (act now)
#   5 at least one repo is QUIET, and none of them has anything to do
#   1 no repo is QUIET and at least one is BUSY
#   3 no repo is QUIET and none is BUSY (every repo UNKNOWN)
#   4 usage
set -u
# The run's start on the REAL clock (never QMQC_NOW, which tests pin): the python
# reads it with QMQC_RUN_DEADLINE_S to bound the whole run.
QMQC_RUN_START="$(date +%s)"; export QMQC_RUN_START

# ---- the stage ledger (plan 2026-11-21-quiesce-check-whole-run-bound, Phase 1) --
# _qmqc_ms sets _MS to the real clock in milliseconds: bash 5's EPOCHREALTIME
# (no fork), else GNU date's %N, else whole seconds (stock macOS bash 3.2 with
# BSD date) -- coarser, never wrong in sign.
_qmqc_ms() {
  local t="${EPOCHREALTIME:-}"
  if [ -n "$t" ]; then t="${t/[.,]/}"; _MS=$(( 10#$t / 1000 )); return 0; fi
  t="$(date +%s%N 2>/dev/null)"
  case "$t" in ''|*[!0-9]*) _MS=$(( $(date +%s) * 1000 )) ;; *) _MS=$(( t / 1000000 )) ;; esac
}
_qmqc_ms; QMQC_RUN_START_MS="$_MS"; export QMQC_RUN_START_MS
# ---- the whole-run budget (plan 2026-11-21-quiesce-check-whole-run-bound, Phase 2) --
# One deadline, from script entry, carved per stage (D1). _qmqc_dec_ms reads the
# grammar the final python's _dec_ms reads -- a plain decimal of 1-9 digits and
# an optional fraction, at least 1 ms -- into _DMS, so both halves bound the run
# alike; the python says a refused value on stderr, once.
_qmqc_dec_ms() {
  _DMS=""
  [[ ${1:-} =~ ^([0-9]{1,9})(\.([0-9]+))?$ ]] || return 1
  local f="${BASH_REMATCH[3]}000"
  _DMS=$(( 10#${BASH_REMATCH[1]} * 1000 + 10#${f:0:3} ))
  [ "$_DMS" -ge 1 ]
}
QMQC_DEADLINE_MS=100000
_qmqc_dec_ms "${QMQC_RUN_DEADLINE_S:-}" && QMQC_DEADLINE_MS="$_DMS"
QMQC_RESERVE_MS=$(( QMQC_DEADLINE_MS / 4 )); [ "$QMQC_RESERVE_MS" -le 8000 ] || QMQC_RESERVE_MS=8000
if _qmqc_dec_ms "${QMQC_EMIT_RESERVE_S:-}" && [ "$_DMS" -lt "$QMQC_DEADLINE_MS" ]; then QMQC_RESERVE_MS="$_DMS"; fi
# _qmqc_s <ms> sets _S: the milliseconds as decimal seconds, trailing zeros
# dropped (45000 -> 45, 1250 -> 1.25) -- a JSON number, and what timeout, curl
# and the python fallback all read. No fork.
_qmqc_s() {
  local ms="$1" f
  [ "$ms" -ge 0 ] || ms=0
  f=$(( 1000 + ms % 1000 )); f="${f:1}"
  while [ -n "$f" ] && [ "${f%0}" != "$f" ]; do f="${f%0}"; done
  _S=$(( ms / 1000 ))${f:+.$f}
}
# _qmqc_budget <cap_s> [<divisor>] sets _BMS and _B (its seconds): what a stage
# may run -- min(cap, what the run has left before its emit reserve / divisor).
# A divisor of 2 keeps half of what is left for the stages after it (D7: one
# slow stage cannot take everything, and a later stage can still turn UNKNOWN
# into a stated BUSY). Under 100 ms the stage is cut without running.
_qmqc_budget() {
  _qmqc_ms
  local b=$(( (QMQC_DEADLINE_MS - QMQC_RESERVE_MS - (_MS - QMQC_RUN_START_MS)) / ${2:-1} ))
  [ "$b" -ge 0 ] || b=0; [ "$b" -le $(( $1 * 1000 )) ] || b=$(( $1 * 1000 ))
  _BMS="$b"; _qmqc_s "$b"; _B="$_S"
}
# stage_record <name> <completed|cut|skipped|failed> <start_ms> <budget_s|-> <detail>
# appends `name status elapsed_ms budget_s detail` (tab-separated) to
# $STAGE_FILE ($WORK/stages.tsv); a row recorded before $WORK exists (the
# interpreter resolution) is held in STAGES_PENDING and written once it does.
# The final python reads the file into stages[] and appends its own rows; the
# EXIT trap turns it into the one stderr summary line (stage_summary).
STAGE_FILE=""; STAGES_PENDING=""
stage_record() {
  local d="${5:-}" row el
  d="${d//$'\t'/ }"; d="${d//$'\r'/ }"; d="${d//$'\n'/ }"
  _qmqc_ms; el=$(( _MS - $3 )); [ "$el" -ge 0 ] || el=0
  row="$(printf '%s\t%s\t%s\t%s\t%s' "$1" "$2" "$el" "${4:--}" "$d")"
  if [ -n "$STAGE_FILE" ]; then printf '%s\n' "$row" >>"$STAGE_FILE"; else STAGES_PENDING="$STAGES_PENDING$row"$'\n'; fi
}
# The scheduler keeps no stdout and only the last 1024 bytes of stderr
# (qontinui-runner scheduler_probe.rs STDERR_TAIL_BYTES), so EVERY run that got
# past its arguments ends with this one line, capped at 1023 bytes plus its
# newline: `machine-quiesce-check: stages: <name>=<status>/<elapsed_ms> ...`.
# (A stage cut by the run deadline also says `machine-quiesce-check: stage
# <name> cut at <n> s by the run deadline` when it is cut.)
stage_summary() {
  local rows line="machine-quiesce-check: stages:" n st ms _rest
  if [ -n "$STAGE_FILE" ] && [ -f "$STAGE_FILE" ]; then rows="$(cat "$STAGE_FILE")"; else rows="$STAGES_PENDING"; fi
  while IFS=$'\t' read -r n st ms _rest; do
    [ -n "$n" ] && line="$line $n=$st/$ms"
  done <<EOF_STAGES
$rows
EOF_STAGES
  [ "${#line}" -le 1023 ] || line="${line:0:1019} ..."
  printf '%s\n' "$line" >&2
}

ROOT_ARG=""; JSON=0
SELF_SID="${CLAUDE_CODE_SESSION_ID:-}"
READINESS_TIMEOUT=60; HTTP_TIMEOUT=20
FOR=""; EXIT_QUIET=0; TOUCH_WINDOW=6h
usage() { sed -n '2,/^set -u$/{/^set -u$/d;p;}' "$0"; }
while [ $# -gt 0 ]; do
  case "$1" in
    --root) shift; [ $# -gt 0 ] || { echo "machine-quiesce-check: --root needs a directory" >&2; exit 4; }; ROOT_ARG="$1" ;;
    --json) JSON=1 ;;
    --self-session-id) shift; [ $# -gt 0 ] || { echo "machine-quiesce-check: --self-session-id needs a value" >&2; exit 4; }; SELF_SID="$1" ;;
    --readiness-timeout) shift; case "${1:-}" in ''|*[!0-9]*) echo "machine-quiesce-check: --readiness-timeout needs seconds" >&2; exit 4 ;; esac; READINESS_TIMEOUT="$1" ;;
    --http-timeout) shift; case "${1:-}" in ''|*[!0-9]*) echo "machine-quiesce-check: --http-timeout needs seconds" >&2; exit 4 ;; esac; HTTP_TIMEOUT="$1" ;;
    --for) shift; case "${1:-}" in checkout-ff|checkout-return|process-restart) FOR="$1" ;; *) echo "machine-quiesce-check: --for takes checkout-ff, checkout-return or process-restart" >&2; exit 4 ;; esac ;;
    --exit-quiet-if-any-repo) EXIT_QUIET=1 ;;
    --touch-window) shift; case "${1:-}" in *[0-9][smhd]) TOUCH_WINDOW="$1" ;; *) echo "machine-quiesce-check: --touch-window takes <n>s|<n>m|<n>h|<n>d" >&2; exit 4 ;; esac ;;
    -h|--help) usage; exit 0 ;;
    *) echo "machine-quiesce-check: unknown argument: $1" >&2; exit 4 ;;
  esac
  shift
done
case "$SELF_SID" in
  *[!0-9A-Za-z-]*) echo "machine-quiesce-check: --self-session-id must be a session UUID" >&2; exit 4 ;;
esac
if [ "$EXIT_QUIET" = 1 ]; then
  case "$FOR" in
    checkout-ff|checkout-return) ;;
    *) echo "machine-quiesce-check: --exit-quiet-if-any-repo needs --for checkout-ff or --for checkout-return (a process restart has no per-repo work)" >&2; exit 4 ;;
  esac
fi
case "$TOUCH_WINDOW" in
  *s) TOUCH_WINDOW_S="${TOUCH_WINDOW%s}" ;;
  *m) TOUCH_WINDOW_S=$(( ${TOUCH_WINDOW%m} * 60 )) ;;
  *h) TOUCH_WINDOW_S=$(( ${TOUCH_WINDOW%h} * 3600 )) ;;
  *d) TOUCH_WINDOW_S=$(( ${TOUCH_WINDOW%d} * 86400 )) ;;
esac 2>/dev/null
case "${TOUCH_WINDOW_S:-}" in ''|*[!0-9]*) echo "machine-quiesce-check: --touch-window takes <n>s|<n>m|<n>h|<n>d" >&2; exit 4 ;; esac
for _p in ${QMQC_RUNNER_PORTS:-}; do
  case "$_p" in ''|*[!0-9]*|0*) echo "machine-quiesce-check: QMQC_RUNNER_PORTS takes space-separated port numbers" >&2; exit 4 ;; esac
  [ "$_p" -le 65535 ] || { echo "machine-quiesce-check: QMQC_RUNNER_PORTS takes space-separated port numbers" >&2; exit 4; }
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CENSUS="${QMQC_CENSUS_BIN:-$SCRIPT_DIR/session-census.sh}"
COORD="${QMQC_COORD_URL:-${COORD_HTTP_URL:-https://coord.qontinui.io}}"; COORD="${COORD%/}"

LIB_DIR="${QMQC_LIB_DIR:-$SCRIPT_DIR/lib}"

# Sets PY (an argv prefix: the interpreter, plus `-3` for the py launcher)
# through the shared shim, lib/hook-json.sh. The shim never executes a
# WindowsApps App Execution Alias except under `timeout`; the loop this replaced
# ran `python3 -c` unbounded, and the Python Install Manager's alias HANGS, so
# this nightly gate hung before reading a single signal (plan
# 2026-09-13-heartbeat-stop-python3-stub-ide-cargo-quiesce, D1 re-vet).
# $PYTHON, when set, is the ONLY candidate.
resolve_python() {
  { [ -r "$LIB_DIR/hook-json.sh" ] && . "$LIB_DIR/hook-json.sh" && hook_shim_python3 --require 'assert sys.version_info >= (3, 6); import json'; } || return 1
  PY=("$HOOK_PY3_EXE"); [ -n "${HOOK_PY3_ARG:-}" ] && PY+=("$HOOK_PY3_ARG")
  return 0
}
native() {
  if command -v cygpath >/dev/null 2>&1; then cygpath -m "$1"; else printf '%s' "$1"; fi
}
# curl.exe opens the -o target and the -H @file header path itself, so both must
# be native-spelled: under an inherited MSYS_NO_PATHCONV=1 a POSIX path reaches
# curl.exe unconverted and the open fails on a file that exists (lint check #9).
curl_path() {
  if command -v cygpath >/dev/null 2>&1; then cygpath -w "$1"; else printf '%s' "$1"; fi
}

# From here every exit stops the watchdog, prints the stage summary (above) and
# removes $WORK.
WORK=""; RB_WATCHDOG=""; QMQC_EMIT_ON_EXIT=""
# The run's own stdout and stderr, kept on fds 7 and 6: a TERM can land while a
# stage call's redirections are in force (`run_bounded census ... >census.json
# 2>census.err`), and the EXIT trap then inherits them -- the fallback document
# and the stage summary must still reach the caller. Every stage child closes
# both (run_bounded's `6>&- 7>&-`), so an orphan cannot hold the caller's pipe.
exec 6>&2 7>&1
_qmqc_exit() {
  trap '' TERM
  # The saved fds, or the live ones where a trap fired inside a call that
  # closed them (resolve_python runs with 6 and 7 closed).
  local o=7 e=6
  { true >&7; } 2>/dev/null || o=1
  { true >&6; } 2>/dev/null || e=2
  if [ -n "$RB_WATCHDOG" ]; then
    # A watchdog that won emit.lock is printing THE document: let it finish.
    if [ -n "$WORK" ] && [ -e "$WORK/emit.lock/watchdog" ]; then wait "$RB_WATCHDOG" 2>/dev/null
    else kill "$RB_WATCHDOG" 2>/dev/null; fi
  fi
  # A stage still running here (an external TERM landed while run_bounded
  # waited) is in a process group of its own, so this shell's exit does not
  # reach it: end that group, which this run spawned and run_bounded clears the
  # moment the stage returns, rather than leave it to its own budget.
  local pg=""
  [ -n "$WORK" ] && pg="$(cat "$WORK/stage.pgid" 2>/dev/null)"
  case "$pg" in
    ''|*[!0-9]*) ;;
    *)
      # Only a group that still exists (the watchdog path leaves a dead one's id).
      if kill -0 -- "-$pg" 2>/dev/null; then
        kill -TERM -- "-$pg" 2>/dev/null
        sleep 1 >/dev/null 2>&1
        # A final python holding emit.lock (no watchdog marker) is writing THE
        # document with TERM ignored: let it finish rather than truncate it.
        if ! { [ -d "$WORK/emit.lock" ] && [ ! -e "$WORK/emit.lock/watchdog" ]; }; then
          kill -0 -- "-$pg" 2>/dev/null && kill -KILL -- "-$pg" 2>/dev/null
        fi
      fi ;;
  esac
  # An exit that left stdout without the one document (an external TERM that
  # ended the stage before anything printed) prints the minimal UNKNOWN one now.
  if [ -n "${QMQC_EMIT_ON_EXIT:-}" ]; then
    if [ -n "$WORK" ] && declare -F rb_minimal_doc >/dev/null; then
      if mkdir "$WORK/emit.lock" 2>/dev/null; then
        rb_minimal_doc "$QMQC_EMIT_ON_EXIT" >&"$o"
      fi
    else
      # Before $WORK and the lib exist no other printer can run, so no lock.
      printf '{"verdict":"UNKNOWN","override_eligible":false,"blocking":[],"overridable":[],"per_repo":{},"self":{"pids":[]},"probes":[{"name":"run_backstop","status":"unknown","detail":"%s"}],"stages":[],"run":{"deadline_s":null,"emit_reserve_s":null,"elapsed_ms":0,"cut":[]}}\n' "$QMQC_EMIT_ON_EXIT" >&"$o"
    fi
  fi
  stage_summary 2>&"$e"; [ -n "$WORK" ] && rm -rf "$WORK"
}
trap _qmqc_exit EXIT
# An external TERM at ANY point from here still ends in the one document.
trap 'QMQC_EMIT_ON_EXIT="the run was terminated by an external signal before a verdict was printed"; exit 3' TERM

# The interpreter resolution runs before $WORK and the python exist, so it is
# bounded by hook-json.sh's own aggregate deadline (GUARD_DEADLINE, read under
# HOOK_GUARD_MODE=module): no probe starts once min(20 s, the run's stage time)
# has passed, and each probe's bound is cut to what is left of it.
_qmqc_s "$QMQC_DEADLINE_MS"; RB_DEADLINE_JSON="$_S"; _qmqc_s "$QMQC_RESERVE_MS"; RB_RESERVE_JSON="$_S"
_qmqc_budget 20; _SB="$_B"
_qmqc_ms; _ST="$_MS"
HOOK_GUARD_MODE=module GUARD_DEADLINE=$(( SECONDS + _BMS / 1000 )) resolve_python 6>&- 7>&- || {
  stage_record python_resolve failed "$_ST" "$_SB" "no working python3/python interpreter"
  # Nothing below can be read without an interpreter; say so in the contract's
  # own shape rather than as prose a consumer would have to parse.
  _qmqc_ms
  printf '{"verdict":"UNKNOWN","override_eligible":false,"blocking":[],"overridable":[],"per_repo":{},"self":{"pids":[]},"probes":[{"name":"python","status":"unknown","detail":"no working python3/python interpreter"}],"stages":[{"name":"python_resolve","status":"failed","elapsed_ms":%s,"budget_s":%s,"detail":"no working python3/python interpreter"}],"run":{"deadline_s":%s,"emit_reserve_s":%s,"elapsed_ms":%s,"cut":[]}}\n' \
    "$(( _MS - _ST ))" "$_SB" "$RB_DEADLINE_JSON" "$RB_RESERVE_JSON" "$(( _MS - QMQC_RUN_START_MS ))"
  exit 3
}
stage_record python_resolve completed "$_ST" "$_SB" "$([ -n "${PYTHON:-}" ] && echo 'the interpreter $PYTHON names' || echo 'found by the shim search')"
# run_bounded, the group kill and the emitting watchdog (D2, D5): lib/run-bounded.sh.
if ! { [ -r "$LIB_DIR/run-bounded.sh" ] && . "$LIB_DIR/run-bounded.sh"; }; then
  echo "machine-quiesce-check: lib/run-bounded.sh not found under $LIB_DIR" >&2
  printf '{"verdict":"UNKNOWN","override_eligible":false,"blocking":[],"overridable":[],"per_repo":{},"self":{"pids":[]},"probes":[{"name":"run_bounded","status":"unknown","detail":"lib/run-bounded.sh not found: no stage can be bounded"}],"stages":[],"run":{"deadline_s":null,"emit_reserve_s":null,"elapsed_ms":0,"cut":[]}}\n'
  exit 3
fi
# shellcheck disable=SC2034  # RB_* are lib/run-bounded.sh's inputs
RB_PY=("${PY[@]}")
# shellcheck disable=SC2034
RB_START_MS="$QMQC_RUN_START_MS"
rb_init

# ---- workspace root: the same marker probe as return-to-main-sweep.sh ------
_q_is_root() {
  case "$1" in ""|/|//) return 1 ;; esac
  [ -e "$1/qontinui-claude-config/.git" ] && [ -f "$1/.claude/settings.json" ]
}
_q_resolve_root() {
  local d
  if [ -n "$ROOT_ARG" ]; then [ -d "$ROOT_ARG" ] || return 1; (cd "$ROOT_ARG" && pwd); return 0; fi
  if [ -n "${QONTINUI_ROOT:-}" ] && _q_is_root "$QONTINUI_ROOT"; then (cd "$QONTINUI_ROOT" && pwd); return 0; fi
  for d in "$PWD" "${CLAUDE_PROJECT_DIR:-}" "$SCRIPT_DIR"; do
    while [ -n "$d" ]; do
      _q_is_root "$d" && { (cd "$d" && pwd); return 0; }
      case "$d" in ""|/|//) break ;; esac
      d="${d%/*}"; [ -z "$d" ] && d=/
    done
  done
  return 1
}
ROOT="$(_q_resolve_root)" || { echo "machine-quiesce-check: cannot resolve the workspace root (pass --root, or set \$QONTINUI_ROOT)" >&2; exit 4; }

WORK="$(mktemp -d 2>/dev/null)" || { WORK=""; echo "machine-quiesce-check: mktemp failed" >&2; QMQC_EMIT_ON_EXIT="mktemp failed: no private work directory, so no stage could run"; exit 3; }
chmod 700 "$WORK" 2>/dev/null
mkdir -p "$WORK/http"
umask 077
STAGE_FILE="$WORK/stages.tsv"; printf '%s' "$STAGES_PENDING" >"$STAGE_FILE"; STAGES_PENDING=""
# shellcheck disable=SC2034  # read by lib/run-bounded.sh
RB_WORK="$WORK"
# The whole-run backstop (D5): at deadline + 2 s the watchdog kills the running
# stage's group and, if nothing has printed a verdict yet, prints the minimal
# UNKNOWN document; its SIGTERM ends this shell with exit 3.
rb_watchdog_start $(( QMQC_RUN_START_MS + QMQC_DEADLINE_MS + 2000 )) $$

# stage_begin <name>: the current stage -- its start (_ST), name (_SN), budget
# (_SB, from the _qmqc_budget just run) and end (_SEND_MS) -- and stage.current
# for the backstops.
stage_begin() {
  _qmqc_ms; _ST="$_MS"; _SN="$1"; _SB="$_B"; _SEND_MS=$(( _MS + _BMS ))
  printf '%s\t%s\n' "$1" "$_MS" >"$WORK/stage.current"
}
# stage_left <cap_s> sets _BMS and _B: min(cap, what is left of the current stage).
stage_left() {
  _qmqc_ms; local b=$(( _SEND_MS - _MS ))
  [ "$b" -ge 0 ] || b=0; [ "$b" -le $(( $1 * 1000 )) ] || b=$(( $1 * 1000 ))
  _BMS="$b"; _qmqc_s "$b"; _B="$_S"
}
# stage_end <status> <detail>: the current stage's one row -- `cut` when
# run_bounded cut any part of it (and nothing, when a backstop recorded it).
stage_end() {
  local st="$1"
  rb_was_cut "$_SN" && st="cut"
  grep -q "^$_SN	" "$STAGE_FILE" 2>/dev/null && return 0
  stage_record "$_SN" "$st" "$_ST" "$_SB" "$2"
}

# http_fetch NAME METHOD URL [HEADER_FILE] [JSON_BODY] [TIMEOUT]
# Leaves $WORK/http/NAME.body and NAME.status = `http <code>` | `refused` |
# `timeout` | `error <why>`. Nothing about the request reaches argv except the
# URL and a non-secret body.
http_fetch() {
  local name="$1" method="$2" url="$3" hdr="${4:-}" data="${5:-}" tmo="${6:-$HTTP_TIMEOUT}"
  local out="$WORK/http/$name.body" st="$WORK/http/$name.status" code rc
  : >"$out"
  # Under 100 ms of the current stage left: cut, unsent -- read as a timeout.
  _qmqc_dec_ms "$tmo" || _DMS=0
  if [ "$_DMS" -lt 100 ]; then
    echo timeout >"$st"; : >"$WORK/http/$name.cut"; rb_mark_cut "$_SN"; return 0
  fi
  if [ -n "${QMQC_FIXTURE_DIR:-}" ]; then
    local f="$QMQC_FIXTURE_DIR/http/$name"
    printf '%s %s\n' "$method" "$url" >>"$QMQC_FIXTURE_DIR/requests.log"
    # The header set this request WOULD have sent, kept beside the log so a
    # suite can assert what a credential resolved to (fixture mode only; the
    # values there are synthetic).
    if [ -n "$hdr" ] && [ -f "$hdr" ]; then mkdir -p "$QMQC_FIXTURE_DIR/hdr" && cp "$hdr" "$QMQC_FIXTURE_DIR/hdr/$name"; fi
    if [ ! -f "$f.status" ]; then echo "error fixture-missing:$name" >"$st"; return 0; fi
    code="$(tr -d ' \r\n' <"$f.status")"
    case "$code" in
      refused|timeout) echo "$code" >"$st" ;;
      [0-9][0-9][0-9]) [ -f "$f.body" ] && cp "$f.body" "$out"; echo "http $code" >"$st" ;;
      *) echo "error bad-fixture:$code" >"$st" ;;
    esac
    return 0
  fi
  local out_p hdr_p
  out_p="$(curl_path "$out")"
  local args=(-s -S -o "$out_p" -w '%{http_code}' --connect-timeout 5 -m "$tmo" -X "$method")
  if [ -n "$hdr" ]; then hdr_p="$(curl_path "$hdr")"; args+=(-H "@$hdr_p"); fi
  [ -n "$data" ] && args+=(-H 'Content-Type: application/json' --data "$data")
  # curl's own -m usually ends it first; run_bounded is the backstop.
  _qmqc_s $(( _DMS + 2000 ))
  code="$(run_bounded "$_SN" "$_S" curl "${args[@]}" "$url" 2>"$WORK/http/$name.err")"; rc=$?
  case $rc in
    0) echo "http $code" >"$st" ;;
    7) echo "refused" >"$st" ;;
    28) echo "timeout" >"$st" ;;
    124) echo "timeout" >"$st"; : >"$WORK/http/$name.cut" ;;
    *) echo "error curl_rc=$rc $(head -c 160 "$WORK/http/$name.err" | tr '\n' ' ')" >"$st" ;;
  esac
}
http_code() { sed -n 's/^http \([0-9]*\)$/\1/p' "$WORK/http/$1.status" 2>/dev/null; }

cat >"$WORK/qmqc.py" <<'PYEOF'
import contextlib, glob, io, json, os, re, signal, subprocess, sys, threading, time
from datetime import datetime, timezone
from urllib.parse import quote

NOW = float(os.environ.get("QMQC_NOW") or time.time())
PY_T0 = time.monotonic()  # this interpreter's start, for the `final` stage's own entry


BAD_DEADLINE, BAD_RESERVE = [], []
RUN_LIMIT = []  # [deadline_ms, emit_reserve_ms] in force (run.deadline_s, run.emit_reserve_s)


def _dec_ms(raw):
    """Milliseconds of a plain decimal -- 1-9 digits, an optional fraction -- of
    at least 1 ms, else None. The grammar the shell's _qmqc_dec_ms reads, so the
    shell's stage budgets and this python's bound the same run: nan, inf,
    1e999, 0, -5 and abc are all refused."""
    m = re.fullmatch(r"([0-9]{1,9})(?:\.([0-9]+))?", raw or "")
    if not m:
        return None
    ms = int(m.group(1)) * 1000 + int(((m.group(2) or "") + "000")[:3])
    return ms if ms >= 1 else None


def _run_deadline():
    """The monotonic instant the run must be done by: QMQC_RUN_DEADLINE_S (default
    100, below the scheduler's 120 s probe ceiling so the JSON is printed before
    the runner kills the probe) after the bash entry (QMQC_RUN_START_MS, else
    QMQC_RUN_START). The elapsed time is read from the REAL clock -- never NOW,
    which QMQC_NOW pins -- and the deadline is held on the monotonic one, so a
    clock step cannot move it. An unusable value falls back to the default with
    one stderr line, never to "no deadline" (an infinite limit would make
    `remaining < 1` never true). The emit reserve, QMQC_EMIT_RESERVE_S (default
    min(8, deadline / 4)), is the part of it no stage may use: what the final
    interpreter start and the emission need. A value that is unusable or not
    below the deadline is refused the same way."""
    limit_ms = 100000
    raw = os.environ.get("QMQC_RUN_DEADLINE_S")
    if raw:
        v = _dec_ms(raw)
        if v is None:
            BAD_DEADLINE.append(raw)  # said once, by cmd_final (this module runs once per python call)
        else:
            limit_ms = v
    reserve_ms = min(8000, limit_ms // 4)
    raw = os.environ.get("QMQC_EMIT_RESERVE_S")
    if raw:
        v = _dec_ms(raw)
        if v is None or v >= limit_ms:
            BAD_RESERVE.append(raw)  # said once, by cmd_final
        else:
            reserve_ms = v
    RUN_LIMIT[:] = [limit_ms, reserve_ms]
    try:
        start = int(os.environ.get("QMQC_RUN_START_MS") or "") / 1000.0
    except ValueError:
        try:
            start = float(os.environ.get("QMQC_RUN_START") or time.time())
        except ValueError:
            start = time.time()
    return time.monotonic() + limit_ms / 1000.0 - max(0.0, time.time() - start)


DEADLINE = _run_deadline()
RESERVE = RUN_LIMIT[1] / 1000.0


def _secs(ms):
    """Milliseconds as JSON seconds: an int when whole."""
    return ms // 1000 if ms % 1000 == 0 else ms / 1000.0


def _remaining():
    """Seconds a stage may still use: the run's deadline less its emit reserve
    (negative once that has passed). Every bounded read here stops at it, so the
    emission keeps its reserve."""
    return DEADLINE - RESERVE - time.monotonic()


def _cut_at(work, stage):
    """The whole second of the run at which the shell's run_bounded cut <stage>
    (its cut.<stage> file), or '?'."""
    try:
        with open(os.path.join(work, "cut." + stage)) as fh:
            v = fh.read().strip()
        return v if v.isdigit() else "?"
    except OSError:
        return "?"


EMITTED = []  # set once this python holds emit.lock: the one document is being printed
CUT_PREFIX = "cut by the run deadline"  # every in-python stage cut's probe detail starts so
CURRENT = ["final"]  # the stage this python is in now: what the run backstop names
STAGES_PY = []  # this python's own stage rows so far, in run order (cmd_final appends)
FOR_CLASS = [""]


def _emit(work, text):
    """Print `text` as THE document of this run, if this python wins
    $WORK/emit.lock (the shell's fallback and its watchdog take the same lock,
    so exactly one document reaches stdout). False when another printer won.
    The run backstop is disarmed first: a document being printed is never
    interrupted into a second one."""
    _disarm_backstop()
    # Ignore TERM BEFORE contending: a TERM landing between winning the lock and
    # ignoring it would kill this python holding the lock with nothing printed,
    # and every other printer would then find the lock taken.
    old = None
    try:
        old = signal.signal(signal.SIGTERM, signal.SIG_IGN)
    except (ValueError, OSError, AttributeError):
        pass
    try:
        os.mkdir(os.path.join(work, "emit.lock"))
    except OSError:
        if old is not None:
            try:
                signal.signal(signal.SIGTERM, old)
            except (ValueError, OSError, AttributeError):
                pass
        return False
    EMITTED.append(1)
    sys.stdout.write(text)
    sys.stdout.flush()
    return True


class _Backstop(BaseException):
    """Raised into cmd_final by the run backstop's alarm (BaseException, so no
    `except Exception` arm on the way swallows it)."""


_BACKSTOP_TIMERS = []


def _backstop_doc(work):
    """The minimal UNKNOWN document -- the no-python fallback's shape -- with
    stages[] as far as the run got, the running stage cut, and a run_backstop
    probe naming it."""
    running = CURRENT[0]
    rows = STAGES_PY + ([] if running == "final" or any(x["name"] == running for x in STAGES_PY) else
                        [{"name": running, "status": "cut", "elapsed_ms": 0, "budget_s": None,
                          "detail": "running when the run backstop fired"}])
    probes = [{"name": "run_backstop", "status": "unknown",
               "detail": "the run deadline was %s s away and the final python had printed no verdict (stage %s was running)"
                         % (_secs(int(min(2.0, RESERVE / 2.0) * 1000)), running)}]
    stages = run_stages(work, rows, FOR_CLASS[0], probes)
    stages[-1].update({"status": "cut", "detail": "the run backstop fired before emission"})
    doc = {"verdict": "UNKNOWN", "override_eligible": False, "blocking": [], "overridable": [], "per_repo": {},
           "self": {"pids": []}, "probes": probes, "stages": stages}
    doc["run"] = run_summary(stages)
    return json.dumps(doc) + "\n"


def _crash_doc(work, exc):
    """The minimal UNKNOWN document for a final python that raised: the run
    backstop's shape with a final_crash probe naming the exception in place of
    the run_backstop one."""
    doc = json.loads(_backstop_doc(work))
    doc["probes"] = [{"name": "final_crash", "status": "unknown",
                      "detail": "the final python raised %s: %s (stage %s was running)"
                                % (type(exc).__name__, str(exc)[:300], CURRENT[0])}]
    doc["stages"][-1].update({"status": "failed", "detail": "the final python raised %s" % type(exc).__name__})
    doc["run"] = run_summary(doc["stages"])
    return json.dumps(doc) + "\n"


def _arm_backstop(work):
    """D5's python half: at deadline - min(2 s, reserve / 2), whatever cmd_final
    is doing, emit the minimal UNKNOWN document instead. POSIX: SIGALRM raises
    _Backstop into it. Windows python has no SIGALRM: a timer thread prints the
    document itself and ends the process with exit 3. False -- armed nothing --
    when that instant has already passed: the caller emits at once."""
    fire = DEADLINE - min(2.0, RESERVE / 2.0) - time.monotonic()
    if fire <= 0:
        return False
    if hasattr(signal, "setitimer"):
        def on_alarm(_signum, _frame):
            if not EMITTED:
                raise _Backstop()
        signal.signal(signal.SIGALRM, on_alarm)
        signal.setitimer(signal.ITIMER_REAL, fire)
    else:
        def on_timer():
            # End the process only when THIS thread printed the document: if
            # the main thread won emit.lock first it is mid-write, and an
            # _exit here would cut that one document short.
            if not EMITTED and _emit(work, _backstop_doc(work)):
                sys.stdout.flush()
                os._exit(3)
        t = threading.Timer(fire, on_timer)
        t.daemon = True
        t.start()
        _BACKSTOP_TIMERS.append(t)
    return True


def _disarm_backstop():
    if hasattr(signal, "setitimer"):
        signal.setitimer(signal.ITIMER_REAL, 0)
    for t in _BACKSTOP_TIMERS:
        if t is not threading.current_thread():
            t.cancel()


# The final python's internal stages that are not one block of cmd_final but a
# function called from several places (repo_attribution) or lazily, at most once
# (generic_read, lifetime_read): {name: [seconds, calls, budget_s at the first
# call]}, read into stages[] by cmd_final. A nested call is not counted twice.
STAGE_T = {}
_STAGE_ACTIVE = set()


def _timed(name, fn, budget=None):
    def run(*a, **k):
        if name in _STAGE_ACTIVE:
            return fn(*a, **k)
        rec = STAGE_T.setdefault(name, [0.0, 0, None])
        if rec[1] == 0 and budget is not None:
            rec[2] = budget()
        _STAGE_ACTIVE.add(name)
        was, CURRENT[0] = CURRENT[0], name
        t0 = time.monotonic()
        try:
            return fn(*a, **k)
        finally:
            rec[0] += time.monotonic() - t0
            rec[1] += 1
            _STAGE_ACTIVE.discard(name)
            CURRENT[0] = was
    return run


def _deadline_budget():
    """A deadline-bounded stage's budget: the whole seconds the run has left."""
    return max(0, int(_remaining()))


def load(path):
    try:
        with open(path, "rb") as fh:
            return json.loads(fh.read().decode("utf-8", "replace").lstrip("\ufeff"))
    except (OSError, ValueError):
        return None


def status(work, name):
    try:
        with open(os.path.join(work, "http", name + ".status")) as fh:
            return fh.read().strip()
    except OSError:
        return "error not-fetched"


def iso(ts):
    return datetime.fromtimestamp(ts, timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ") if ts is not None else None


def parse_iso(s):
    if not isinstance(s, str):
        return None
    m = re.match(r"^(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.\d+)?(Z|[+-]\d\d:?\d\d)?$", s.strip())
    if not m:
        return None
    base = datetime.strptime(m.group(1), "%Y-%m-%dT%H:%M:%S").replace(tzinfo=timezone.utc).timestamp()
    tz = m.group(2)
    if tz and tz != "Z":
        sign = 1 if tz[0] == "+" else -1
        t = tz[1:].replace(":", "")
        base -= sign * (int(t[:2]) * 3600 + int(t[2:]) * 60)
    return base


def cmd_ports(work):
    """Print the runner ports to probe (one per line) and the supervisor state."""
    st = status(work, "sup_runners")
    ports, listed = [], []
    if st.startswith("http 2"):
        doc = load(os.path.join(work, "http", "sup_runners.body"))
        if isinstance(doc, list):
            for r in doc:
                if isinstance(r, dict) and r.get("running") and isinstance(r.get("port"), int):
                    listed.append(r["port"])
    ports = sorted(set(listed) | {9876})
    print(" ".join(str(p) for p in ports))


def cmd_device_id(home):
    v = (os.environ.get("QONTINUI_MACHINE_ID") or "").strip()
    if not v:
        doc = load(os.path.join(home, ".qontinui", "machine.json"))
        if isinstance(doc, dict):
            v = str(doc.get("device_id") or doc.get("machine_id") or "").strip()
    if re.match(r"^[0-9a-fA-F-]{36}$", v or ""):
        print(v)


def expand_env_ref_for_url(value, url):
    """`${NAME:-default}` -> this process's NAME when set and non-empty, else the
    default - reading the environment ONLY for a `url` on 127.0.0.1 at this terminal's
    hosting-runner port, QONTINUI_RUNNER_API_PORT (any other URL resolves on the
    default arm, so no environment value leaves this box or reaches another runner); a no-default reference raises ValueError (UNEXPANDED_ENV_REF). The one
    python implementation is lib/mcp_env_ref.py (plan
    2026-09-22-one-coord-mcp-nonce-per-terminal-so-the-terminal-leg-engages);
    without it a value that carries a reference is refused, never sent."""
    lib = os.environ.get("QMQC_PY_LIB") or ""
    try:
        if lib and lib not in sys.path:
            sys.path.insert(0, lib)
        from mcp_env_ref import expand_env_ref_for_url as _expand
    except ImportError:
        start = value.find("${")
        if start != -1 and value.find("}", start + 2) != -1:
            raise ValueError("UNEXPANDED_ENV_REF (helper absent): lib/mcp_env_ref.py not found - "
                             "refusing to send a ${...} reference literally (LOCAL fault)")
        return value
    return _expand(value, url)


def cmd_proxy(mcp_json, hdr_out):
    """Write the coord-mcp proxy's headers to hdr_out; print its URL base."""
    doc = load(mcp_json)
    srv = ((doc or {}).get("mcpServers") or {}).get("coord-mcp") if isinstance(doc, dict) else None
    if not isinstance(srv, dict) or not srv.get("url"):
        return
    hdrs = srv.get("headers") or {}
    lines = []
    for k, v in hdrs.items():
        if k in ("Authorization", "X-Coord-Mcp-Proxy-Key") and isinstance(v, str) and "\n" not in v:
            try:
                v = expand_env_ref_for_url(v, str(srv["url"]))
            except ValueError as e:
                # Not sent: an empty header file makes the caller fall through
                # to the bootstrap credential, and the reason is named.
                sys.stderr.write("machine-quiesce-check: coord-mcp proxy skipped: %s\n" % e)
                lines = []
                break
            lines.append("%s: %s\n" % (k, v))
    with open(hdr_out, "w") as fh:
        fh.write("".join(lines))
        # The transport-rung declaration, set EXPLICITLY (check #89): this
        # reader enumerates the whole headers block, and a runner that writes a
        # declaration INTO that block (the http arm's `native_mcp`) must never
        # have it ride along on a call this script makes over the loopback door.
        # Only beside a credential: an EMPTY file is how a refused nonce falls
        # through to the bootstrap, so a lone declaration must not fill it.
        if lines:
            fh.write("x-qontinui-transport: loopback_proxy\n")
    print(str(srv["url"]).rstrip("/"))


def cmd_cred(body, hdr_out):
    doc = load(body)
    tok = (doc or {}).get("token") if isinstance(doc, dict) else None
    if isinstance(tok, str) and tok and "\n" not in tok:
        with open(hdr_out, "w") as fh:
            fh.write("Authorization: Bearer %s\n" % tok)
        print("ok")


def cmd_next_cursor(body):
    doc = load(body)
    cur = doc.get("nextCursor") if isinstance(doc, dict) else None
    if isinstance(cur, str) and cur:
        print(quote(cur, safe=""))


# --------------------------------------------------------------------------
# PER-RESOURCE VERDICTS (--for). Plan 2026-09-29-quiet-is-measured-by-session-
# existence-and-machine-wide-so-a-24x7-box-never-gets-one, Phase 3 and its
# section-2 table. Quiet is a property of a (task, repo) pair:
#   checkout-ff      blocked by a session WORKING (census activity working, or
#                    unknown -- which is never quiet) whose touches within the
#                    touch window name R, or include a SPECIFIC unattributed
#                    one (every repo), or are unattributed only GENERICALLY
#                    while R's own ref records (HEAD's log, its branch's log,
#                    the stash log; HEAD, refs/stash and the loose ref, else
#                    packed-refs, by mtime) moved inside the window, its tree
#                    has a tracked change or an untracked file written in it,
#                    or either cannot be read (a reader serving no specific_*
#                    reads any unattributed touch as every repo);
#                    a build reading
#                    R's working tree; a git lock in R; an AI session whose cwd
#                    names R. NOT by idle / waiting / stale sessions anywhere,
#                    nor by builds of other repos.
#   checkout-return  all of the above -- except that ANY unattributed touch by
#                    a working session in the window is every repo, unchanged
#                    -- PLUS any session not `finished` that touched R at any
#                    point in its life (its next commit would land on the
#                    wrong branch), and, when its life holds a GENERIC
#                    unattributed line, each R whose CURRENT branch HEAD's
#                    log says was entered (`checkout: moving from <x> to
#                    <branch>`) at or after the session's first ledger line
#                    (R on its default branch: not blocked; a detached HEAD
#                    is parked; a default, log or ledger field that cannot be read, and a
#                    reader serving no specific_count: UNKNOWN, blocks).
#   process-restart  today's machine-wide rule, unchanged, for every repo.
# UNKNOWN activity or UNKNOWN attribution is the blocking case, never quiet
# [policy: verification-and-evidence silent-empty-is-unknown].
PER_REPO_ONLY_PROBES = {"touch_ledger", "generic_read", "lifetime_read", "repo_attribution"}
# The machine-level probes a checkout-* verdict stands on. An unknown one makes
# every repo it has not already blocked UNKNOWN. coord_sessions is not among
# them (a checkout kills no session; for checkout-return an unreadable finished
# flag is folded in as "not finished", the blocking side), nor are custody and
# transcripts (the touch ledger replaced them). repo_attribution is filed only when
# the run deadline cut the path attribution. And ANY probe whose detail starts
# with CUT_PREFIX -- an in-python stage the run deadline cut (custody, the cargo
# locks) -- folds in the same way: whatever a cut stage would have said is unread,
# so it can block a repo but never clear one.
CHECKOUT_PROBES = ("census", "runner_instances", "restart_readiness", "runner_coverage", "supervisor_builds",
                   "repo_attribution")
BLOCKING_CAP = 20
ALL = None  # "every repo"


_LINKED_WALK = 8  # levels a path is walked up looking for a linked worktree's `.git` file


def _linked_worktree_primary(path, root_native, primaries):
    """The primary (spelled as `primaries` holds it) a path inside a LINKED
    worktree belongs to, or None -- and None is "unverified", never a guess. From
    the path walk up at most _LINKED_WALK levels to the nearest directory holding
    a `.git`; it must be a regular FILE (a symlink, a directory, or a missing
    one ends the walk) whose first line is `gitdir: <admin>` (a relative <admin>
    is anchored on that directory, as git reads it). <admin> must read
    <primary>/.git/worktrees/<name>; <admin>/gitdir must point back at that very
    `.git` file (a forged pointer is refused, as adhoc-worktree-reap.py's
    gate_provenance refuses it); and <primary> must be a direct child of the
    root that `primaries` names. This is how the runner's own worktrees under
    qontinui-worktrees/<id>/<repo> (a sibling of the root by default, or inside
    it) reach their primary."""
    if not isinstance(path, str) or not path:
        return None
    by_case = {os.path.normcase(r): r for r in primaries}
    try:
        d = os.path.abspath(path.replace("\\", "/"))
        for _ in range(_LINKED_WALK + 1):
            g = os.path.join(d, ".git")
            if os.path.islink(g):
                return None
            if os.path.isfile(g):
                break
            if os.path.lexists(g):
                return None  # a directory: a primary or a clone, not a linked worktree
            parent = os.path.dirname(d)
            if parent == d:
                return None
            d = parent
        else:
            return None
        with open(g, "rb") as fh:
            first = fh.read(4096).decode("utf-8", "replace").split("\n", 1)[0].strip()
        if not first.startswith("gitdir:"):
            return None
        admin = os.path.normpath(os.path.join(d, first[len("gitdir:"):].strip()))
        wt_dir = os.path.dirname(admin)
        git_dir = os.path.dirname(wt_dir)
        primary = os.path.dirname(git_dir)
        if os.path.basename(wt_dir) != "worktrees" or os.path.basename(git_dir) != ".git":
            return None
        with open(os.path.join(admin, "gitdir"), "rb") as fh:
            back = fh.read(4096).decode("utf-8", "replace").strip()
        if os.path.realpath(os.path.join(admin, back)) != os.path.realpath(g):
            return None  # BACKPOINTER
        name = by_case.get(os.path.normcase(os.path.basename(primary)))
        if name is None:
            return None
        rt = os.path.realpath(root_native)
        if os.path.normcase(os.path.realpath(primary)) != os.path.normcase(os.path.realpath(os.path.join(rt, name))):
            return None
        return name
    except (OSError, ValueError):
        return None


def _repo_of(path, root_native, primaries):
    """(repo, worktree) a path lands in, or (None, False). A linked worktree
    agent-worktrees/<id>/<repo>/... is (<repo>, True), and so is any path in a
    VERIFIED linked worktree of a primary (_linked_worktree_primary: the `.git`
    file, its back-pointer, the primary a direct child of the root) wherever it
    sits, under qontinui-worktrees/ or not; one that does not verify is
    (None, False). The path is read as
    SPELLED first (its absolute form under the root's absolute form -- so a
    primary that is itself a symlink to a directory outside the root is still
    that primary), then RESOLVED (both sides realpath'd -- so a symlink from
    outside into a primary is that primary). Case is folded where the
    filesystem folds it, and the answer is spelled as the repo's own entry."""
    if not isinstance(path, str) or not path:
        return None, False
    p = path.replace("\\", "/")
    by_case = {os.path.normcase(r): r for r in primaries}
    for cand, rt in ((os.path.normcase(os.path.abspath(p)), os.path.normcase(os.path.abspath(root_native))),
                     (os.path.normcase(os.path.realpath(p)), os.path.normcase(os.path.realpath(root_native)))):
        if cand != rt and not cand.startswith(rt + os.sep):
            continue
        parts = os.path.relpath(cand, rt).replace("\\", "/").split("/")
        if parts[0] == os.path.normcase("agent-worktrees"):
            return (by_case.get(parts[2], parts[2]), True) if len(parts) >= 3 else (None, False)
        if by_case.get(parts[0]):
            return by_case[parts[0]], False
    linked = _linked_worktree_primary(p, root_native, primaries)
    return (linked, True) if linked else (None, False)


ATTR = [0, 0]  # path attributions [made, refused because the stage time had run out]


def _bounded(fn):
    """_repo_of() against the run's stage time: with none left a path is not
    attributed -- (None, False), which every caller already reads as "names no
    checkout" -- and the refusal is counted, so per_repo_verdicts() files a
    `repo_attribution` cut probe that makes every repo it has not blocked
    UNKNOWN (a cut never opens a path to QUIET)."""
    def run(path, root_native, primaries):
        if _remaining() <= 0:  # cut: attribution
            ATTR[1] += 1
            return None, False
        ATTR[0] += 1
        return fn(path, root_native, primaries)
    return run


_repo_of = _timed("repo_attribution", _bounded(_repo_of))


_DEP_CACHE = {}


def _dir_path_deps(base, root_native, primaries, skip=None):
    """The primaries the Cargo workspace in directory `base` path-depends on
    (each `path = "..."` resolved from the Cargo.toml that names it), direct
    only; `skip` is the repo `base` is itself, never its own dependency."""
    out = set()
    tomls = []
    for pat in ("Cargo.toml", "*/Cargo.toml", "*/*/Cargo.toml", "*/*/*/Cargo.toml"):
        tomls += [t for t in glob.glob(os.path.join(base, pat)) if "node_modules" not in t and "/target" not in t.replace("\\", "/")]
    for t in tomls:
        try:
            with open(t, encoding="utf-8", errors="replace") as fh:
                txt = fh.read()
        except OSError:
            continue
        for m in re.finditer(r'\bpath\s*=\s*"([^"]+)"', txt):
            r, wt = _repo_of(os.path.join(os.path.dirname(t), m.group(1)), root_native, primaries)
            if r and r != skip and not wt:
                out.add(r)
    return out


def path_dep_repos(repo, root_native, primaries):
    """The primaries a Cargo workspace in <root>/<repo> path-depends on (the
    runner's path dependency on its schemas sibling), transitively. A build in
    R reads those working trees too."""
    if repo in _DEP_CACHE:
        return _DEP_CACHE[repo]
    _DEP_CACHE[repo] = set()
    out = _dir_path_deps(os.path.join(root_native, repo), root_native, primaries, repo)
    for r in list(out):
        out |= path_dep_repos(r, root_native, primaries)
    out.discard(repo)
    _DEP_CACHE[repo] = out
    return out


def _git_file_above(path):
    """True when a `.git` that is a FILE (a linked worktree's or a submodule's pointer) sits at
    `path` or within 8 directories above it."""
    d = os.path.abspath(path)
    for _ in range(9):
        g = os.path.join(d, ".git")
        if os.path.isfile(g) or os.path.islink(g):
            return True
        if os.path.lexists(g) or os.path.dirname(d) == d:
            return False  # a .git directory (a clone), or the top
        d = os.path.dirname(d)
    return False


def _worktree_dep_repos(path, root_native, primaries):
    """The primaries (transitively) that the path dependencies of the linked
    worktree holding `path` land in: walk up (8 levels) to the directory with
    the worktree's `.git`, read its Cargo.toml files' relative `path = ...`
    entries as _repo_of() places them."""
    base = path if os.path.isdir(path) else os.path.dirname(path)
    deps = set()
    for _ in range(8):
        if os.path.exists(os.path.join(base, ".git")) or os.path.dirname(base) == base:
            break
        base = os.path.dirname(base)
    for d in _dir_path_deps(base, root_native, primaries):
        deps |= {d} | path_dep_repos(d, root_native, primaries)
    return deps


def build_repos(ba, root_native, primaries):
    """(repos-or-ALL, why) a build blocks. A build blocks the PRIMARY working
    trees it reads: its source checkout when that is a primary, and every
    primary its path dependencies land in. Its source is its cwd (Linux) or an
    absolute --manifest-path; a build sourced in a linked worktree reads none
    of a primary's OWN files (its target dir, which may sit inside a primary, is
    untracked and no checkout move touches it), but its path dependencies
    resolve from where the worktree sits, so the primaries they land in are
    blocked (a worktree directly under the root reaches the primary siblings). Only a build
    whose source cannot be read falls back to its target dir -- blocking the
    repo that owns it, i.e. every repo sharing that target -- and one with no
    readable target either blocks every repo."""
    if not isinstance(ba, dict):
        return ALL, "no build attribution in the census row (a census predating it)"
    cwd, man, tgt = ba.get("cwd"), ba.get("manifest_path"), ba.get("target_dir")
    src = None
    if isinstance(man, str) and man:
        src = man if os.path.isabs(man) else (os.path.join(cwd, man) if cwd else None)
    if src is None and cwd:
        src = cwd
    if src:
        r, wt = _repo_of(src, root_native, primaries)
        if wt:
            # A worktree's own files are no primary's, but its relative path dependencies resolve
            # from WHERE IT SITS: co-allocated siblings (agent-worktrees/<id>/, qontinui-worktrees/<id>/)
            # are worktrees too, while one directly under the root reaches the PRIMARY siblings
            # (a dependency ../../<sibling> of root/<repo>-wt-x/<crate> is root/<sibling>). So the primaries
            # its path deps land in are blocked, and a dependency that cannot be placed is not skipped.
            deps = _worktree_dep_repos(src, root_native, primaries)
            return deps, "sourced in a linked worktree of %s (%s): reads no primary's own files, but its path dependencies land in %s" % (r, src, ",".join(sorted(deps)) or "no primary")
        if r:
            return {r} | path_dep_repos(r, root_native, primaries), "reads %s (%s)" % (r, src)
        if _under_root(src, root_native):
            return ALL, "sourced at %s, which names no checkout" % src
        if _git_file_above(src):
            # A `.git` FILE above it that _repo_of() did not verify (a lookalike, a pruned or forged
            # admin dir): a worktree whose path dependencies may read a primary and cannot be placed.
            return ALL, "sourced outside the workspace root in a checkout whose .git file does not verify (%s)" % src
        return set(), "sourced outside the workspace root (%s)" % src
    if isinstance(tgt, str) and tgt:
        if not os.path.isabs(tgt):
            # A relative target resolves against the BUILD's cwd, which is the
            # thing that could not be read -- never against this checker's own.
            return ALL, "source unreadable and target dir %r is relative to it" % tgt
        r, wt = _repo_of(tgt, root_native, primaries)
        if wt:
            # The source could not be read, so what this build READS is unknown; a target dir
            # inside a linked worktree says where it writes, not which checkout it reads. A
            # primary-owned target blocks its owner below; a worktree's blocks every repo.
            return ALL, "source unreadable and target dir %s is inside a linked worktree of %s, which does not say what it reads" % (tgt, r)
        if r:
            return {r} | path_dep_repos(r, root_native, primaries), "source unreadable; target dir %s is %s's, so it blocks the repos sharing it" % (tgt, r)
        return ALL, "source unreadable and target dir %s names no checkout" % tgt
    return ALL, "neither its source nor its target dir could be read"


def _under_root(path, root_native):
    """Under the root as SPELLED or as RESOLVED. A path under the root that
    names no checkout -- including one whose realpath leaves the root -- is
    therefore unattributable (every repo), never "outside"."""
    for ap, rt in ((os.path.normcase(os.path.abspath(path)), os.path.normcase(os.path.abspath(root_native))),
                   (os.path.normcase(os.path.realpath(path)), os.path.normcase(os.path.realpath(root_native)))):
        if ap == rt or ap.startswith(rt + os.sep):
            return True
    return False


def _git_rc(repo_dir, *args, raw=False):
    """(returncode, stdout) of one git call, or None when git could not be run,
    timed out, or the run's deadline leaves under a second -- a call that GAVE NO
    ANSWER, which is not the same as one that answered "no" (a nonzero code).
    stdout is strictly-decoded stripped text, or the BYTES unstripped with raw=True (`status -z`
    begins with a status column that may be a space, and a path is not text).
    Every call READS a shared checkout, so it takes no optional lock
    (--no-optional-locks, and GIT_OPTIONAL_LOCKS=0 for any git it runs) and
    consults no file-system monitor (core.fsmonitor=false): a configured hook
    would answer git status from its own state, and the builtin daemon
    (core.fsmonitor=true) is STARTED by a git status that finds it not
    running."""
    env = {k: v for k, v in os.environ.items() if k not in ("GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_INDEX_FILE")}
    env["GIT_OPTIONAL_LOCKS"] = "0"
    rem = _remaining()
    if rem < 1:
        return None  # under a second left: a call started now cannot finish inside the deadline
    try:
        p = subprocess.run(["git", "--no-optional-locks", "-C", repo_dir, "-c", "core.fsmonitor=false"] + list(args),
                           capture_output=True, timeout=min(30, rem), env=env)
    except (OSError, subprocess.SubprocessError):
        return None
    if raw:
        return p.returncode, p.stdout
    # A strict decode (check #102): UnicodeDecodeError is NOT caught here; each caller's own arm
    # reads it UNKNOWN (_primary_verdict's per-primary backstop and parked_states' name it on
    # stderr; repo_work() reports "unknown: ..." -- work, the safe direction).
    return p.returncode, p.stdout.decode("utf-8").strip()


def _git(repo_dir, *args, raw=False, ok=(0,)):
    """git's stdout, stripped; None when git fails (an exit code outside `ok`:
    `git config --get-regexp` exits 1 for "no such key", an answer) or times
    out. raw=True gives the BYTES unstripped. See _git_rc() for the flags every
    call carries."""
    r = _git_rc(repo_dir, *args, raw=raw)
    if r is None or r[0] not in ok:
        return None
    return r[1]


# One reflog line, matched over the WHOLE line and about as strict as git's own
# reader (show_one_reflog_ent in refs/files-backend.c, as of git v2.47.0) -- it
# also takes a pair of object ids that mixes 40 and 64 hex, which git would
# refuse, and it skips a blank line: two object ids, the identity up to the
# FIRST '>' after them (a name may hold a TAB), a space, the entry's time, a
# space and a +/-HHMM zone, then an optional TAB and message (`symbolic-ref`
# without -m writes none). The time is 1-20 ASCII digits. [0-9], never \d: \d
# also takes another script's decimal digits (U+0663, U+FF13), which int()
# reads too (1, U+0663, 3 reads as 133), so a line git refuses would be read as
# a time; and never str.isdigit(), which takes a superscript digit (U+00B2)
# that int() refuses -- a crash. At most 20, because int() also refuses a
# string past sys.get_int_max_str_digits().
_REFLOG_LINE = re.compile(r"\A(?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64}) (?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64}) "
                          r"[^>]*> ([0-9]{1,20}) [+-][0-9]{4}(?:\t.*)?\Z", re.S)
_OBJECT_ID = re.compile(r"\A(?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64})\Z")
# A symref target refuses control characters, a space and DEL, as git's own
# ref-name check does: a NUL would otherwise reach subprocess as an argument.
_HEAD_SYMREF = re.compile(r"\Aref:\s*(refs/[^\x00-\x20\x7f]+)\Z")


def _reflog_newest(path, missing_ok):
    """The newest time one reflog FILE vouches for: the later of its newest
    entry's time and the file's mtime. 0 for a missing file when `missing_ok`
    (the stash log: no stash was ever made, or the last was dropped). None --
    UNKNOWN -- for a missing HEAD or branch log, a file that cannot be read, a
    torn last line, and any line git's own reader would refuse (_REFLOG_LINE,
    or a time of 0).

    A PRESENT log holding no entry at all (`git reflog expire --expire=now
    --all`, which the suite runs, leaves one 0 bytes long; whether gc's own
    expiry does is not measured here) is decided by its own mtime: max(0, mtime), the value a log whose
    entries are all older already returns. An expiry rewrites the file, so its
    mtime is the expiry time: one inside the window reads the primary as moved,
    and one before it hid only moves older than the window too; a later move
    appends an entry or touches the file (git appends to an existing reflog
    even under core.logAllRefUpdates=false). Residual, stated: an emptied log
    whose mtime was set backwards is not seen.

    The FILE, never `git log -g`: when HEAD's own log is missing or empty, git's
    reflog walk falls back to the BRANCH's log (the review-arm corroborator's
    `_head_log()` reads the file for the same reason). An entry's time is the
    committer date git stamped it with -- now, unless an exported
    GIT_COMMITTER_DATE says otherwise, which is why the mtime is read beside it
    -- and never the commit's own date: a `reset --hard` to an old commit is a
    recent entry."""
    try:
        with open(path, "rb") as fh:
            mtime = os.fstat(fh.fileno()).st_mtime
            text = fh.read().decode("utf-8", "replace")
    except FileNotFoundError:
        return 0 if missing_ok else None
    except OSError:
        return None
    lines = text.split("\n")
    if lines[-1].strip():
        return None  # a torn last line: git appends whole lines, so a missing newline is a cut-short write
    epochs = []
    for ln in lines[:-1]:
        if not ln.strip():
            continue
        m = _REFLOG_LINE.match(ln)
        if m is None or int(m.group(1)) == 0:
            return None  # a line git's own reader would refuse is UNKNOWN, never skipped
        epochs.append(int(m.group(1)))
    # A present log with no entry (emptied by an expiry) has newest 0: its mtime alone decides.
    newest = max(epochs) if epochs else 0
    return max(newest, mtime)


def _mtime(path):
    """A file's mtime; 0 when there is no such file (a branch whose ref is
    packed has no loose one); None -- UNKNOWN -- when it cannot be read."""
    try:
        return os.stat(path).st_mtime
    except FileNotFoundError:
        return 0
    except OSError:
        return None


def _latest(*times):
    """The latest of several times; None -- UNKNOWN -- when any is None."""
    return None if None in times else max(times)


def _dir_above(path, stop):
    """The mtime of the nearest existing directory above `path`, no higher than
    `stop`: unlinking an entry rewrites it, so a loose ref deleted over an older
    packed value still leaves a trace. None when that cannot be read."""
    p = os.path.dirname(path)
    while True:
        try:
            return os.stat(p).st_mtime
        except FileNotFoundError:
            if os.path.normcase(os.path.abspath(p)) == os.path.normcase(os.path.abspath(stop)):
                return None
            p = os.path.dirname(p)
        except OSError:
            return None


def _changed(st):
    """When a WORKING-TREE file last changed: the later of its mtime and its
    ctime. A write that keeps or backdates the mtime -- cp -p, rsync -a, tar x,
    touch -d, an mv of an older file over it, a chmod -- still moves the ctime,
    which nothing in user space can set. That is POSIX's ctime: on Windows
    st_ctime is the CREATION time, which none of those writes moves, so nothing
    here could date them -- _tree_changes_written() dates no change there
    (any change blocks) and never reaches this. Not used for the .git
    internals: a fixture -- or anything -- that ages their mtime cannot age a
    ctime, and their entries already carry their own times."""
    return max(st.st_mtime, st.st_ctime)


def _wt_changed(path):
    """_changed() of one file by path; 0 when there is no such file; None --
    UNKNOWN -- when it cannot be read."""
    try:
        return _changed(os.stat(path))
    except FileNotFoundError:
        return 0
    except OSError:
        return None


def _named_git_dir(g):
    """The git dir as an explicit argument, for every git call that reads a
    primary's records: NAMED, never discovered -- from a primary whose .git is
    corrupt, discovery walks up into an enclosing repository (a workspace root
    may be one) and answers with that repository's records and tree."""
    return "--git-dir=" + g


def _primary_records(d):
    """The times one primary's ref records vouch for (primary_generic_blockers()),
    each None when that record cannot be read; None outright when HEAD names
    neither a branch nor an object id, or rev-parse cannot resolve the paths."""
    g = os.path.join(d, ".git")
    try:
        with open(os.path.join(g, "HEAD"), "rb") as fh:
            head_mtime = os.fstat(fh.fileno()).st_mtime
            head = fh.read().decode("utf-8", "replace").strip()
    except OSError:
        return None
    sym = _HEAD_SYMREF.match(head)
    if sym and ".." not in sym.group(1):
        ref = sym.group(1)
    elif _OBJECT_ID.match(head):
        ref = None  # a detached HEAD names no branch, so it has no branch log to read
    else:
        return None
    q = [_named_git_dir(g), "rev-parse", "--path-format=absolute", "--git-path", "logs/HEAD",
         "--git-path", "logs/refs/stash"]
    if ref:
        q += ["--git-path", "logs/" + ref, "--git-path", ref, "--git-path", "packed-refs"]
    q += ["--git-path", "refs/stash"]  # last, so every path above keeps its place
    out = _git(d, *q)
    if out is None:  # one retry: a transient failure on a loaded box is not blindness
        out = _git(d, *q)
    paths = (out or "").splitlines()
    if len(paths) != (6 if ref else 3):
        return None
    times = [head_mtime,  # HEAD itself: a tool that rewrites HEAD without logging leaves only this
             _reflog_newest(paths[0], False),  # logs/HEAD
             _reflog_newest(paths[1], True)]  # logs/refs/stash
    # The loose refs/stash: `git update-ref refs/stash` logs nothing when refs/stash has no log yet,
    # unless --create-reflog (or core.logAllRefUpdates=always), so only this file's mtime records it.
    times.append(_mtime(paths[-1]))  # the loose refs/stash
    if ref:
        times.append(_reflog_newest(paths[2], False))  # the branch's own log: a move made from another worktree skips logs/HEAD
        loose = _mtime(paths[3])  # the branch's loose ref, when one exists: a ref file written with no log entry
        if loose == 0:  # no loose ref: packed-refs (a packed ref rewritten in place), and the directory a loose ref was unlinked from
            loose = _latest(_mtime(paths[4]), _dir_above(paths[3], g))
        times.append(loose)
    return times


# One `git checkout`/`git switch` entry's message, as git's checkout writes it
# (builtin/checkout.c update_refs_for_switch: "checkout: moving from <old> to
# <new>"). Ref names hold no space, so both operands are one token.
_CHECKOUT_MOVE = re.compile(r"\Acheckout: moving from (\S+) to (\S+)\Z")
# The KINDS of HEAD-log entry that move a branch's tip or add to it and leave
# HEAD pointing where it pointed (commit, commit (amend|merge|initial), reset,
# cherry-pick, revert, merge <x>, pull ...). Every other kind -- a symbolic-ref
# (an EMPTY message), a clone, a branch -f, one this table has never heard of --
# may have re-pointed HEAD, and counts as a move. A rebase is such a kind where
# HEAD is DETACHED (a stopped rebase leaves it so, its `rebase (start)` entry
# the move), and still where HEAD names a branch (start..finish returns to it).
_STILL_KIND = re.compile(r"\A(?:commit|reset|cherry-pick|revert|merge|pull)\b")


def _entry_kind(msg, detached):
    """"still" for an entry that leaves HEAD's target alone, else "other"."""
    kind = msg.split(":", 1)[0].strip()
    if "rebase" in kind:
        return "other" if detached else "still"
    return "still" if _STILL_KIND.match(kind) else "other"


def _reflog_head_moves(path, branch):
    """(entered, other, mtime) for one HEAD log FILE, `branch` being the branch
    HEAD names (None: HEAD is detached). `entered` is the newest time of a
    `checkout: moving from <x> to <y>` entry that put HEAD on <y> == `branch`
    (for a detached HEAD, on any <y>); `other` the newest time of an entry whose
    message is neither a checkout move nor one of the _STILL_KIND kinds -- an
    entry that may have re-pointed HEAD without a checkout (`git symbolic-ref
    HEAD refs/heads/p` appends one with an empty message: Q16v); either is None
    when no entry is one. `mtime` is the file's own. None -- UNKNOWN -- for a
    missing or unreadable file, a torn last line, and any line git's own reader
    would refuse: the grammar and the discipline are _reflog_newest()'s
    (_REFLOG_LINE, the FILE and never `git log -g`), and the time is the
    ENTRY's, the committer date git stamped it with, never a commit's own. The
    newest by TIME, not by position: an exported GIT_COMMITTER_DATE writes
    entries out of order, and the later reading is the blocking one. The
    message is what follows the first TAB after the zone -- the identity
    before it may hold a TAB itself."""
    try:
        with open(path, "rb") as fh:
            mtime = os.fstat(fh.fileno()).st_mtime
            text = fh.read().decode("utf-8", "replace")
    except OSError:
        return None
    lines = text.split("\n")
    if lines[-1].strip():
        return None  # a torn last line: git appends whole lines
    entered = other = None
    for ln in lines[:-1]:
        if not ln.strip():
            continue
        m = _REFLOG_LINE.match(ln)
        if m is None or int(m.group(1)) == 0:
            return None  # a line git's own reader would refuse is UNKNOWN, never skipped
        t = int(m.group(1))
        parts = ln[m.end(1):].split("\t", 1)
        msg = parts[1] if len(parts) == 2 else ""
        mv = _CHECKOUT_MOVE.match(msg)
        if mv:
            if branch is None or mv.group(2) == branch:
                entered = max(entered or 0, t)
        elif _entry_kind(msg, branch is None) == "other":
            other = max(other or 0, t)  # (a `checkout:` entry the pattern above cannot parse lands here too)
    return entered, other, mtime


def _parked_state(d):
    """What checkout-return's lifetime rule needs of one primary: ("none", why)
    when this arm has nothing to say (HEAD on the default branch: a return would
    move nothing), ("unknown", why) when that cannot be read, or ("parked",
    branch, entered, other, log_mtime) for a primary the sweep would RETURN --
    HEAD on a branch other than the default, or DETACHED (return-to-main-sweep.sh
    reads `BRANCH != DEFAULT || DETACHED` as parked and switches it to the
    default; the plan's own premise that a detached HEAD has "nothing a return
    would move" was false in code, Q16p). `branch` is None for a detached HEAD;
    `entered`, `other` and `log_mtime` are _reflog_head_moves()'s reading of
    HEAD's own log. UNKNOWN, never "not parked": a HEAD that names neither a
    branch under refs/heads nor an object id, a default branch that cannot be
    resolved (_default_branch), a git dir whose log path rev-parse cannot give,
    a HEAD log that is missing, unreadable, torn or holds a refused line. The
    git dir is NAMED (_named_git_dir), as _primary_records() names it. Cost:
    one read of HEAD for every primary, and for one parked off its default
    branch (or detached) a git call or two and one log read, plus the default
    branch's resolution for one on a branch."""
    g = os.path.join(d, ".git")
    try:
        with open(os.path.join(g, "HEAD"), "rb") as fh:
            head = fh.read().decode("utf-8", "replace").strip()
    except OSError:
        return "unknown", "HEAD cannot be read"
    sym = _HEAD_SYMREF.match(head)
    if sym and ".." not in sym.group(1) and sym.group(1).startswith("refs/heads/"):
        branch = sym.group(1)[len("refs/heads/"):]
    elif _OBJECT_ID.match(head):
        branch = None  # detached: always parked, whatever the default is
    else:
        return "unknown", "HEAD names neither a branch under refs/heads nor an object id"
    if branch is not None:
        default = _default_branch(d, _named_git_dir(g))
        if not default:
            return "unknown", "no origin default branch could be read, so whether %s is parked is unknown" % branch
        if branch == default:
            return "none", "on %s" % default
    q = [_named_git_dir(g), "rev-parse", "--path-format=absolute", "--git-path", "logs/HEAD"]
    out = _git(d, *q)
    if out is None:  # one retry: a transient failure on a loaded box is not blindness
        out = _git(d, *q)
    paths = (out or "").splitlines()
    if len(paths) != 1:
        return "unknown", "rev-parse cannot resolve HEAD's log path"
    res = _reflog_head_moves(paths[0], branch)
    if res is None:
        return "unknown", "HEAD's log is missing, unreadable, torn or holds a line git would refuse"
    return ("parked", branch) + res


def parked_states(primaries, root_native):
    """{primary: _parked_state()}: one primary's unanticipated input is that
    primary's UNKNOWN, named on stderr, never the whole probe's crash (as
    primary_generic_blockers() does)."""
    states, todo = {}, sorted(primaries)
    for i, r in enumerate(todo):
        if _remaining() < 1:
            states[r] = ("unknown", "the run's deadline was reached before it was read")
            if i == 0 or states[todo[i - 1]][1] != states[r][1]:
                DEADLINE_NOTES.append(("lifetime_read", "deadline reached after %d of %d primaries' HEAD logs" % (i, len(todo))))
                sys.stderr.write("machine-quiesce-check: run deadline reached after %d of %d primaries' HEAD logs -- the other %d read as UNKNOWN\n"
                                 % (i, len(todo), len(todo) - i))
            continue
        try:
            states[r] = _parked_state(os.path.join(root_native, r))
        except Exception as e:
            sys.stderr.write("machine-quiesce-check: reading %s's HEAD log raised %s (%s) -- read as UNKNOWN\n"
                             % (r, type(e).__name__, e))
            states[r] = ("unknown", "reading it raised %s" % type(e).__name__)
    return states


def lifetime_parked_blockers(states, first_epoch):
    """{primary: why} -- the primaries a not-finished session whose life holds a
    GENERIC unattributed line blocks under checkout-return: every one the sweep
    would return (HEAD on a branch other than the default, or detached) whose
    HEAD git's own record says was moved at or after the session's first ledger
    line (>=: the hook files its line before the call runs, so a switch the
    session made cannot predate it) -- a checkout into the current branch (for a
    detached HEAD, any checkout), or a log entry of a kind that may have
    re-pointed HEAD (_reflog_head_moves) -- or whose state is UNKNOWN. With no
    entry that enters the current branch (expired, or an emptied log) the HEAD
    log's mtime stands in for it, at or after `first_epoch` blocking. A primary
    on its default branch is not in the result."""
    blocked = {}
    for r, st in states.items():
        if st[0] == "none":
            continue
        if st[0] == "unknown":
            blocked[r] = "UNKNOWN (%s)" % st[1]
            continue
        _, branch, entered, other, mtime = st
        label = "branch %s" % branch if branch is not None else "detached HEAD"
        if entered is not None and entered >= first_epoch:
            blocked[r] = "%s entered at %d" % (label, entered)
        elif other is not None and other >= first_epoch:
            blocked[r] = "%s: a HEAD log entry that may have re-pointed it at %d" % (label, other)
        elif entered is None and mtime >= first_epoch:
            blocked[r] = "no log entry enters %s and HEAD's log was written at %d" % (label, mtime)
    return blocked


def _path_written(path, root):
    """When one dirty path was last changed (_changed: mtime or ctime): its own
    (lstat: a tracked symlink is itself the change); for a path that is gone,
    its nearest existing parent directory's (removing an entry rewrites its
    parent); None -- UNKNOWN -- when that cannot be read, or the checkout root
    itself is gone."""
    p = path
    while True:
        try:
            return _changed(os.lstat(p))
        except FileNotFoundError:
            if os.path.normcase(os.path.abspath(p)) == os.path.normcase(os.path.abspath(root)):
                return None
            p = os.path.dirname(p)  # a path that is gone: its nearest existing parent records the removal
        except OSError:
            return None


_CLEAN_FILTER_WHY = "a clean filter is configured; the probe will not run it"
UNREAD_REASONS = {}  # primary directory -> why the probe would not read it (read into probes[])


def _attr_file_names(path, must_exist=False):
    """The filter names an attributes FILE references (`filter=<name>`, on any
    line that is not a comment -- a macro definition included), or None when it
    exists and cannot be read. A missing file references nothing -- unless
    `must_exist` (a path the index lists: git falls back to its blob, which this
    does not read, so a listed file that is gone is unreadable)."""
    try:
        with open(path, "rb") as fh:
            text = fh.read().decode("utf-8", "replace")
    except FileNotFoundError:
        return None if must_exist else set()
    except OSError:
        return None
    names = set()
    for ln in text.splitlines():
        if ln.lstrip().startswith("#"):
            continue
        for tok in ln.split():
            if tok.startswith("filter=") and len(tok) > 7:
                names.add(tok[7:])
    return names


try:
    _SUBMODULE_DEPTH = max(0, int(os.environ.get("QMQC_SUBMODULE_DEPTH") or 3))
except ValueError:
    _SUBMODULE_DEPTH = 3  # nested submodule levels a status is followed into before it is refused (QMQC_SUBMODULE_DEPTH)


def _clean_filter_refusal(d, top=True, depth=0):
    """None when the probe's git status may run in checkout `d`; else the reason
    it must not. A status compares a stat-dirty tracked file's CONTENT, which runs
    the clean (or long-running process) filter configured for that path -- git-lfs
    among them -- a process this read would start and which may write its own
    store (.git/lfs/objects). So, before any status, the checkout's configured
    `filter.<name>.clean|process` keys are read (git config --show-origin
    --get-regexp, system, global and local scope, with the same _git flags and the
    run deadline). None configured: the status runs, unchanged. Some configured:
    the status is refused only when one of those names is referenced as
    `filter=<name>` by an attributes source the status reads -- the
    `.gitattributes` of EVERY directory that holds a tracked file (and the root),
    present on disk whether or not git ignores it (an ignored .gitattributes is
    still read), a tracked one that is gone from disk (git reads its blob, which
    is not read here: unreadable), `.git/info/attributes`, the global attributes
    file and the system one (git var GIT_ATTR_GLOBAL, GIT_ATTR_SYSTEM). A
    configured filter no attributes line names never runs, so a box whose git-lfs
    install defines filter.lfs.* for every repository is not read UNKNOWN
    wholesale. A status also runs a CHILD status in each initialized submodule
    (a tracked gitlink whose directory holds a `.git`), under that submodule's
    OWN config and attributes, so each is checked the same way, nested to
    _SUBMODULE_DEPTH levels and no further (deeper: refused). An attributes
    source that cannot be read -- or listed, or located -- counts as referencing
    it, and so does a config read that fails: UNKNOWN, never "no filter".
    `top` is True for a primary (its git dir NAMED, its work tree named), False
    for a submodule (discovered from its own directory: its `.git` is a file)."""
    g = os.path.join(d, ".git")
    pre = (_named_git_dir(g),) if top else ()
    q = pre + ("config", "-z", "--show-origin", "--get-regexp", r"^(filter\..*\.(clean|process)|attr\.tree)$")
    out = _git(d, *q, raw=True, ok=(0, 1))
    if out is None:
        out = _git(d, *q, raw=True, ok=(0, 1))
    if out is None:
        return "the configured filters could not be read, so whether a clean filter is configured is unknown; the probe will not run one"
    cfg = out.split(b"\0")
    names, attr_tree = set(), False
    for i in range(1, len(cfg), 2):  # origin NUL key NL value NUL
        key = cfg[i].split(b"\n", 1)[0].decode("utf-8", "replace")
        if key == "attr.tree":
            attr_tree = True
        for suffix in (".clean", ".process"):
            if key.startswith("filter.") and key.endswith(suffix) and len(key) > 7 + len(suffix):
                names.add(key[7:-len(suffix)])
    # Submodules are checked whatever this checkout's own config holds: theirs is separate.
    listed = _git(d, *pre, *(("--work-tree=" + d,) if top else ()), "ls-files", "-z", "--stage", raw=True)
    if listed is None:
        return "%s (its tracked files could not be listed)" % _CLEAN_FILTER_WHY
    dirs, tracked_attrs, gitlinks = {""}, [], []
    for ent in listed.split(b"\0"):
        meta, _, p = ent.partition(b"\t")
        if not p:
            continue
        rel = os.fsdecode(p)
        if os.name == "nt":
            rel = rel.replace("\\", "/")  # git prints "/" everywhere; on POSIX a backslash is an ordinary name character
        if meta.startswith(b"160000"):
            gitlinks.append(rel)
            continue
        parts = rel.split("/")
        for k in range(1, len(parts)):
            dirs.add("/".join(parts[:k]))
        if parts[-1] == ".gitattributes":
            tracked_attrs.append(rel)
    for rel in gitlinks:
        sub = os.path.join(d, rel)
        if not os.path.lexists(os.path.join(sub, ".git")):
            continue  # not initialized: a status looks no further
        if depth >= _SUBMODULE_DEPTH:
            return "%s (submodule %s is nested deeper than %d levels)" % (_CLEAN_FILTER_WHY, rel, _SUBMODULE_DEPTH)
        why = _clean_filter_refusal(sub, False, depth + 1)
        if why:
            return "%s [in submodule %s]" % (why, rel)
    if not names:
        return None
    # attr.tree (config) and GIT_ATTR_SOURCE (environment) put attributes in a TREE, which a status
    # reads for filters (measured on git 2.47.3, Q20cg: a stat-dirty file's filter ran with the
    # attributes only in a tree). The tree's contents are not read here, so a configured filter
    # is treated as referenced.
    if attr_tree or os.environ.get("GIT_ATTR_SOURCE"):
        return "%s (%s is set, so attributes come from a tree this read does not parse)" % (
            _CLEAN_FILTER_WHY, "attr.tree" if attr_tree else "GIT_ATTR_SOURCE")
    found = {os.path.join(d, rel, ".gitattributes"): False for rel in sorted(dirs)}  # on disk, ignored or not
    for rel in tracked_attrs:
        found[os.path.join(d, rel)] = True  # tracked: a copy gone from disk is unreadable, not absent
    srcs = list(found.items())
    info = os.path.join(g, "info", "attributes")
    if not top:  # a submodule's .git is a FILE: its real git dir (under the superproject's .git/modules) is asked for
        info = _git(d, "rev-parse", "--path-format=absolute", "--git-path", "info/attributes")
        if not info:
            return "%s (a submodule's info/attributes could not be located)" % _CLEAN_FILTER_WHY
    srcs.append((info, False))
    for var in ("GIT_ATTR_GLOBAL", "GIT_ATTR_SYSTEM"):
        p = _git(d, *pre, "var", var)
        if p is None:
            return "%s (%s could not be read)" % (_CLEAN_FILTER_WHY, var)
        if p:
            srcs.append((p, False))
    for path, must_exist in srcs:
        got = _attr_file_names(path, must_exist)
        if got is None:
            return "%s (the attributes source %s cannot be read)" % (_CLEAN_FILTER_WHY, path)
        hit = sorted(got & names)
        if hit:
            return "%s (filter %s, named by %s)" % (_CLEAN_FILTER_WHY, hit[0], path)
    return None


def _tree_changes_written(d, since):
    """Whether a primary's working tree carries a change written inside the
    window: a TRACKED change, or an UNTRACKED file -- git status
    --untracked-files=all lists every one, and never an ignored file, which no
    residue restore touches. False when the tree is clean, or (POSIX) every
    change in it is older -- an old dirty tree stays QUIET, untracked files
    included, so a stale residue can still be restored or removed. None --
    UNKNOWN -- when git status fails or times out, or a dirty path cannot be
    read. A change is dated by the latest of the index's change time (staging
    writes it), each dirty path's own (both paths of a rename or copy; an
    untracked file's exactly as a tracked one's) and, for a path that is gone,
    its nearest existing parent's -- each by mtime or ctime (_changed). That
    dating is POSIX's: on Windows (os.name nt) st_ctime is the CREATION time,
    so cp -p or an mv of an older file over a tracked path, or an mv of one
    into an untracked path, leaves nothing that could date the write, and ANY
    change there -- an untracked file included -- reads as written inside the
    window: a change that cannot be dated is never read as old. Why it counts:
    checkout-ff QUIET also gates --restore-residue, which reverts tracked files
    to a classed upstream state AND unlinks each untracked file byte-identical
    to the upstream tip, even in a tree with no tracked change -- so a change a
    live session wrote -- `GIT_DIR=$R/.git git checkout <old> -- p`,
    `sed -i ... $C/x.md`, `cp $W/x $R/x` of the tip's x,
    `git --git-dir=$R/.git show origin/main:x > $R/x` -- would be reverted or
    unlinked under it. Every untracked file counts, not only one at a path the
    last-fetched origin/<default> has: the sweep fetches before it restores,
    so that tip cannot bound which ones a restore unlinks. _git() runs this
    status with --no-optional-locks (and GIT_OPTIONAL_LOCKS=0), so it never
    takes index.lock in a shared checkout -- a live session's commit would
    fail on it -- nor rewrites the index whose time it then reads, and with
    core.fsmonitor=false, so it scans the tree itself rather than trusting a
    monitor's own state."""
    g = os.path.join(d, ".git")
    refusal = _clean_filter_refusal(d)
    if refusal:
        UNREAD_REASONS[os.path.basename(d)] = refusal
        sys.stderr.write("machine-quiesce-check: %s: %s -- read as UNKNOWN\n" % (os.path.basename(d), refusal))
        return None
    q = (_named_git_dir(g), "--work-tree=" + d, "status", "--porcelain=v1", "-z", "--untracked-files=all")
    out = _git(d, *q, raw=True)
    if out is None:  # one retry: a transient failure on a loaded box is not blindness
        out = _git(d, *q, raw=True)
    if out is None:
        return None  # a status that failed or timed out cannot say the tree is clean
    fields, paths, i = out.split(b"\0"), [], 0
    while i < len(fields):
        entry, i = fields[i], i + 1
        if not entry:
            continue
        if len(entry) < 4:
            return None  # a status entry out of shape
        paths.append(entry[3:])  # `XY path`, a tracked change; `?? path`, an untracked file -- dated alike below
        if (b"R" in entry[:2] or b"C" in entry[:2]) and i < len(fields):
            paths.append(fields[i])  # a rename or copy names its source in the next field
            i += 1
    if not paths:
        return False
    if os.name == "nt":
        return True  # st_ctime is the CREATION time here, so no time can date a write that kept its mtime: any change blocks, an untracked file included
    times = [_wt_changed(os.path.join(g, "index"))]  # staging (git add, rm --cached, checkout -- p) rewrites the index
    times += [_path_written(os.path.join(d, os.fsdecode(p)), d) for p in paths]
    if None in times:
        return None
    return max(times) >= since


DEADLINE_NOTES = []  # what a run that hit its deadline says about it (read into probes[])


def primary_generic_blockers(primaries, root_native, since):
    """(moved, dirty, unread) over the primaries: what a working session whose
    in-window unattributed touches are all GENERIC blocks under checkout-ff.

    MOVED: a record git keeps of a ref write is newer than `since` -- the
    primary's own logs/HEAD, the log of the branch HEAD names, logs/refs/stash
    (each by its newest entry's time or the file's mtime, whichever is later),
    or the mtime of HEAD itself, of the loose refs/stash, of that branch's loose
    ref, or, with no loose ref, of packed-refs and of the directory a loose ref
    was unlinked from (HEAD rewritten by a tool that does not log, a ref file
    written directly -- a stash made by `update-ref refs/stash` among them -- a
    packed ref rewritten in place, a loose ref deleted over an older packed
    value). Residual, stated: these .git internals are read by mtime and
    entries only, so one rewritten with a preserved or backdated mtime and no
    log entry is not seen.

    DIRTY: the working tree carries a change written inside the window -- a
    tracked change or an untracked file, never an ignored one
    (_tree_changes_written) -- by mtime or ctime; on Windows, where st_ctime
    is the creation time, any change, an untracked file included.

    UNREAD -- UNKNOWN, never "no move" [policy: verification-and-evidence
    unknown-must-not-render-as-a-default]: HEAD names neither a branch nor an
    object id, rev-parse cannot resolve the records' paths, a record cannot be
    read (_reflog_newest(); a branch log is required on a branch, and a
    detached HEAD has none), git status fails, or reading the primary raised at
    all -- an input no reader here anticipated is that primary's UNKNOWN, named
    on stderr, never the whole probe's crash. The git dir is NAMED rather than
    discovered (_named_git_dir).

    Cost, per primary: one read of HEAD and one rev-parse, and a git status only
    when those leave it undecided (not moved, not unreadable) -- each retried
    once, so one to four git calls -- at _git()'s 30 s timeout, plus a few
    small file reads and one lstat per dirty path, untracked files included
    (that status walks every directory that is not ignored). The whole run is
    bounded by the run deadline (_run_deadline, QMQC_RUN_DEADLINE_S, default
    100 s, under the scheduler's 120 s PROBE_TIMEOUT_SECONDS): _git() takes
    min(30, remaining) and refuses to start under a second from it, and the
    primaries not yet read when it passes are UNREAD, with one stderr line and a
    DEADLINE_NOTES entry that becomes a probes[] row."""
    moved, dirty, unread = set(), set(), set()
    todo = sorted(primaries)
    for i, r in enumerate(todo):
        if _remaining() < 1:
            undone = todo[i:]
            unread.update(undone)  # UNKNOWN blocks: a primary not read is not a primary found quiet
            DEADLINE_NOTES.append(("generic_read", "deadline reached after %d of %d primaries" % (i, len(todo))))
            sys.stderr.write("machine-quiesce-check: run deadline reached after %d of %d primaries -- the other %d read as UNKNOWN\n"
                             % (i, len(todo), len(undone)))
            break
        try:
            verdict = _primary_verdict(os.path.join(root_native, r), since)
        except Exception as e:  # one primary's unanticipated input is its own UNKNOWN, never the whole probe's crash
            sys.stderr.write("machine-quiesce-check: reading %s's ref records raised %s (%s) -- read as UNKNOWN\n"
                             % (r, type(e).__name__, e))
            verdict = None
        if verdict is None:
            unread.add(r)
        elif verdict == "moved":
            moved.add(r)
        elif verdict == "dirty":
            dirty.add(r)
    return moved, dirty, unread


def _primary_verdict(d, since):
    """One primary's verdict -- moved, dirty, still, or None (UNKNOWN): its ref
    records first, then its git status only when they leave it undecided -- a
    status costs a git call per primary, and a moved or unreadable primary
    blocks whatever its tree holds."""
    times = _primary_records(d)
    if times is None or None in times:
        return None
    if max(times) >= since:
        return "moved"
    written = _tree_changes_written(d, since)
    if written is None:
        return None
    return "dirty" if written else "still"


def _names(repos, cap=6):
    """A repo set spelled for a one-line `why`: the names, or a count and the
    first few when the set is long."""
    s = sorted(repos)
    if not s:
        return "none"
    return ",".join(s) if len(s) <= cap else "%d: %s,..." % (len(s), ",".join(s[:cap]))


def _default_branch(repo_dir, *pre):
    """R's default branch as last fetched (NO fetch), resolved EXACTLY as the
    sweep's own classifier resolves its upstream (classify-branch-state.sh
    _resolve_upstream, whose upstream_ref is what return-to-main-sweep.sh takes
    its DEFAULT_BRANCH from): origin/HEAD's target, but only when that target
    resolves to a COMMIT -- a dangling origin/HEAD (a default branch renamed
    upstream) is skipped, never taken -- else origin/main, else origin/master,
    each by `rev-parse --verify --quiet <ref>^{commit}`. None when none
    resolves, when origin/HEAD resolves to something outside origin/ (the sweep
    reads that as no default at all and parks everything), and when ANY of the
    calls GAVE NO ANSWER (a timeout, a failed run, an exit code other than the
    "no such ref" 1): a failed call is UNKNOWN, never "no origin/HEAD" -- read
    as that it would fall through to origin/main and call a branch the default
    that the sweep, whose call succeeded, does not. `pre` are git options placed
    before the subcommand (repo_work() passes none; the lifetime rule passes the
    NAMED git dir, _named_git_dir()). One resolution for both callers, so what
    repo_work() calls the default and what the return rule calls the default
    cannot drift apart (Q16x feeds the sweep's classifier and this the same
    fixtures)."""
    def commit(ref):
        r = _git_rc(repo_dir, *pre, "rev-parse", "--verify", "--quiet", ref + "^{commit}")
        if r is None or r[0] not in (0, 1):
            return None  # no answer
        return r[0] == 0 and bool(r[1])
    r = _git_rc(repo_dir, *pre, "symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD")
    if r is None or r[0] not in (0, 1):
        return None  # exit 1 is "not a symbolic ref / not there"; anything else is no answer
    cand = r[1] if r[0] == 0 else ""
    if cand:
        ok = commit(cand)
        if ok is None:
            return None
        if ok:
            return cand[len("origin/"):] if cand.startswith("origin/") and len(cand) > 7 else None
    for ref in ("origin/main", "origin/master"):
        ok = commit(ref)
        if ok is None:
            return None
        if ok:
            return ref[len("origin/"):]
    return None


def repo_work(for_class, repo_dir):
    """(has_work, why) for one QUIET primary; see _repo_work. A git answer that is
    not UTF-8 is that repo's UNKNOWN, reported as work like every other unread."""
    try:
        return _repo_work(for_class, repo_dir)
    except UnicodeDecodeError as exc:
        return True, "unknown: a git answer is not UTF-8 (%s at byte %d)" % (exc.reason, exc.start)


def _repo_work(for_class, repo_dir):
    """Whether R has something the sweep would do under this task class, read
    cheaply from what is already on disk (NO fetch: origin/<default> as last
    fetched -- the sweep fetches before it acts). checkout-ff: on its default
    branch and behind origin/<default>, or modified TRACKED files (residue
    candidates). An untracked file alone is not, although a residue restore
    does unlink one: only one byte-identical to the upstream tip's file at its
    own path (dirty-provenance.sh untracked_on_upstream). On the default
    branch level with origin/<default> that path is one HEAD tracks, so an
    untracked file there means the index dropped it -- a staged deletion,
    which this --untracked-files=no status lists -- and behind origin the
    behind-count is work already; counting every untracked file would fire
    the job for files no restore can touch. The residual, stated: a parked or
    ahead checkout whose only dirt is such a file reads "nothing to do" and
    fires nothing by itself -- a delay, never a move: the sweep still visits
    it on a run another repo fires. Whether a restore may run at all is
    per_repo_verdicts()'s question, not this one, and its GENERIC arm reads
    untracked files (_tree_changes_written).
    checkout-return: HEAD on another branch or detached. A read that fails is
    reported as work (`unknown`): an unproven "nothing to do" must not keep
    the job from firing."""
    default = _default_branch(repo_dir)
    if not default:
        return True, "unknown: no origin default branch could be read"
    head = _git(repo_dir, "symbolic-ref", "--quiet", "--short", "HEAD")
    if for_class == "checkout-return":
        if head == default:
            return False, "on %s" % default
        return True, "parked on %s, default %s" % (head or "<detached HEAD>", default)
    if head == default:
        n = _git(repo_dir, "rev-list", "--count", "HEAD..refs/remotes/origin/" + default)
        if n is None or not n.isdigit():
            return True, "unknown: behind-count on %s unreadable" % default
        if int(n) > 0:
            return True, "%s commit(s) behind origin/%s (as last fetched)" % (n, default)
    refusal = _clean_filter_refusal(repo_dir)
    if refusal:
        return True, "unknown: " + refusal
    st = _git(repo_dir, "status", "--porcelain", "--untracked-files=no")
    if st is None:
        return True, "unknown: git status failed"
    if st:
        return True, "%d modified tracked file(s) (residue candidates)" % len(st.splitlines())
    return False, ("level with origin/%s, clean" % default) if head == default else ("parked on %s (a checkout-return matter), clean" % (head or "<detached>"))


def per_repo_verdicts(for_class, machine_verdict, per_repo, census, blocking, probes, rd_items, finished_sids, coord_ok,
                      root_native, touch_window_s, exit_quiet, ledger_path, ledger_rc, probe):
    primaries = set(per_repo)
    targets = []  # (repos-or-ALL, entry)

    if for_class == "process-restart":
        # Today's machine-wide rule, unchanged: every hosted non-finished
        # session, every build, every active coord row blocks every repo, and
        # the machine verdict (overridable-only BUSY included) is every repo's.
        for e in blocking:
            targets.append((ALL, dict(e)))
    else:
        # ---- the touch ledger ---------------------------------------------
        led, led_state = None, "ok"
        if ledger_rc == "3":
            led_state = "no ledger directory on this machine (the touch-ledger hook has never recorded here)"
        elif ledger_rc == "":
            led_state = "the ledger reader (touch-ledger-read.sh) was not found"
        elif ledger_rc == "124":
            led_state = "the ledger read was cut by the run deadline (stage ledger)"
        elif ledger_rc != "0":
            led_state = "the ledger reader exited %s" % ledger_rc
        else:
            led = load(ledger_path)
            if not isinstance(led, dict) or not isinstance(led.get("sessions"), dict):
                led, led_state = None, "the ledger reader's output is unparseable"
        if led is None:
            probe("touch_ledger", "unknown", "%s -- every session is UNATTRIBUTED, so a working one blocks every repo" % led_state)
        else:
            probe("touch_ledger", "ok", "%d ledger file(s), %d session(s) recorded, %d live session(s) with no ledger (read as unattributed), %d truncated" % (
                led.get("ledgers") or 0, len(led["sessions"]), len(led.get("no_ledger") or []), len(led.get("truncated") or [])))
        no_ledger = set(led.get("no_ledger") or []) if led else set()
        by_case = {os.path.normcase(r): r for r in primaries}

        def canon(r):
            # A ledger written on a case-insensitive root may spell a repo
            # differently from its directory entry; compare as the OS does.
            return by_case.get(os.path.normcase(r), r)
        since = NOW - touch_window_s
        generic_read = []  # primary_generic_blockers()'s one answer for this run

        def flush_deadline_notes():
            while DEADLINE_NOTES:
                name, note = DEADLINE_NOTES.pop(0)
                probe(name, "unknown", note)

        def generic_blockers():
            """(moved, dirty, unread) -- read only when some working session's
            in-window unattributed lines are all GENERIC, and at most once per run."""
            if not generic_read:
                generic_read.append(_timed("generic_read", primary_generic_blockers, _deadline_budget)(primaries, root_native, since))
                flush_deadline_notes()
                for repo, why in sorted(UNREAD_REASONS.items()):
                    probe("generic_read", "unknown", "%s: %s" % (repo, why))
            return generic_read[0]

        parked_read = []  # parked_states()'s one answer for this run

        def parked():
            """{primary: _parked_state()} -- read only when a not-finished
            session's life holds a GENERIC unattributed line, and once per run."""
            if not parked_read:
                parked_read.append(_timed("lifetime_read", parked_states, _deadline_budget)(primaries, root_native))
                flush_deadline_notes()
            return parked_read[0]

        def attribution(sid, lifetime):
            """(repos-or-ALL, why). Window touches for a working session;
            whole-life PRIMARY touches for checkout-return's non-finished rule."""
            if led is None:
                return ALL, "attribution UNKNOWN: " + led_state
            if not sid:
                return ALL, "attribution UNKNOWN: no session id for this process"
            if sid in no_ledger or sid not in led["sessions"]:
                return ALL, "attribution UNKNOWN: this session has no touch ledger (started before the hook, or no mutating call yet)"
            L = led["sessions"][sid]
            u = L.get("unattributed") or {}
            repos = set()
            if lifetime:
                if L.get("truncated"):
                    return ALL, "whole-life attribution UNKNOWN: the ledger was truncated at its rotation cap"
                # Absent is UNKNOWN, not 0: a reader that serves no specific_count
                # (a stub, an older one) cannot tell GENERIC from SPECIFIC.
                if "specific_count" not in u:
                    return ALL, ("whole-life attribution UNKNOWN: the ledger reader serves no specific_count, so "
                                 "GENERIC and SPECIFIC unattributed calls cannot be told apart")
                if (u.get("specific_count") or 0) > 0:
                    return ALL, ("changed directory to somewhere the ledger cannot name at some point (an unresolvable "
                                 "cd / -C / --manifest-path / --prefix / --directory / --cwd target)")
                for r, v in (L.get("repos") or {}).items():
                    if (v.get("count") or 0) > 0:  # primary touches only: a worktree commit never lands on R's branch
                        repos.add(canon(r))
                why = "touched %s in its life" % (",".join(sorted(repos)) or "no primary")
                n, n_spec, first = u.get("count"), u.get("specific_count"), L.get("first_epoch")
                # (specific_count > 0 returned above, so here n_spec <= 0: n < n_spec is a negative count, and a
                # negative specific_count would make n - n_spec a GENERIC count nobody wrote.)
                if not all(isinstance(x, int) and not isinstance(x, bool) for x in (n, n_spec, first)) or n < n_spec or n_spec < 0:
                    return ALL, ("whole-life attribution UNKNOWN: the ledger reader serves no usable count / "
                                 "first_epoch, so the session's GENERIC calls cannot be dated")
                if n - n_spec <= 0:
                    return repos, why
                # GENERIC lines in its life (the no-path marker, a "generic":true `$` argument). One can hide
                # a branch switch (GIT_DIR=, --git-dir=, -c core.worktree=, xargs {}, a script), and a return
                # would move the branch under this session, so git's own record decides: every primary the
                # sweep would return whose HEAD was moved at or after the session's first ledger line.
                blocked = lifetime_parked_blockers(parked(), first)
                repos.update(blocked)
                named = "; ".join("%s: %s" % (r, blocked[r]) for r in sorted(blocked)[:6])
                if len(blocked) > 6:
                    named += "; ..."
                return repos, ("%s; %d GENERIC unattributed call(s) in its life, so also every primary the sweep would "
                               "return (a branch other than the default, or a detached HEAD) whose HEAD was moved at or "
                               "after its first ledger line (%d) or cannot be read: %s"
                               % (why, n - n_spec, first, named or "none"))
            for r, v in (L.get("repos") or {}).items():
                if max(v.get("last_epoch") or 0, v.get("worktree_last_epoch") or 0) >= since:
                    repos.add(canon(r))
            why = "touched %s within %ds" % (",".join(sorted(repos)) or "no repo", touch_window_s)
            if (u.get("last_epoch") or 0) < since:
                return repos, why
            # An unattributed mutating call inside the window. Every class but
            # checkout-ff keeps reading it as every repo (a return switches
            # branches, and a GENERIC call can hide the switch -- the lifetime
            # rule above confines GENERIC by git's own record of a branch
            # entry, but the window rule has no such record to lean on), and so
            # does a reader that serves no specific_*: it cannot tell GENERIC
            # from SPECIFIC, and absent is not null.
            if for_class != "checkout-ff" or "specific_last_epoch" not in u:
                return ALL, "an unattributed mutating call within %ds" % touch_window_s
            if (u.get("specific_last_epoch") or 0) >= since:
                return ALL, ("a SPECIFIC unattributed mutating call within %ds: it names somewhere the ledger cannot "
                             "(an unresolvable cd / -C / --manifest-path / --prefix / --directory / --cwd target, an "
                             "Edit/Write path it cannot resolve, an unreadable envelope or an unresolved workspace "
                             "root)" % touch_window_s)
            # GENERIC lines only (the no-path marker, a "generic":true `$`
            # argument). One can still hide a ref move -- GIT_DIR=, --git-dir=,
            # -c core.worktree=, xargs {}, a script -- or a write into the
            # tree, tracked or untracked, so each repo's own records decide
            # (primary_generic_blockers): HEAD's log, the named branch's log
            # and the stash log, the mtimes of those files, of HEAD, of
            # refs/stash and of the branch's loose ref (else packed-refs), and
            # the tree's changes written in the window, untracked files
            # included.
            moved, dirty, unread = generic_blockers()
            repos.update(moved, dirty, unread)
            return repos, ("%s; GENERIC unattributed calls within %ds, so also every repo whose HEAD, branch or stash "
                           "records moved in it (%s), has a tracked change or an untracked file written in it (%s), "
                           "or cannot be read (%s)"
                           % (why, touch_window_s, _names(moved), _names(dirty), _names(unread)))

        census_pids = set()
        # A wrapper_of row is skipped only when the child it names is itself a
        # census row: a malformed pair must block, never drop a session.
        census_claude_pids = {q.get("pid") for q in (census or {}).get("processes") or []
                              if q.get("kind") == "claude"}
        for p in (census or {}).get("processes") or []:
            kind, origin = p.get("kind"), p.get("origin")
            if origin == "self":
                continue
            if kind in ("codex", "pi"):
                census_pids.add(p.get("pid"))
                targets.append((ALL, {"class": "external_agent_no_idle_signal", "source": "census", "pid": p.get("pid"), "kind": kind,
                                      "why": "no activity or attribution reader for this agent family"}))
                continue
            if kind != "claude":
                if kind == "build" and p.get("ide_check") is not True:
                    repos, why = build_repos(p.get("build_attribution"), root_native, primaries)
                    targets.append((repos, {"class": "build_process", "source": "census", "pid": p.get("pid"), "name": p.get("name"),
                                            "why": why}))
                continue
            census_pids.add(p.get("pid"))
            if p.get("wrapper_of") is not None and p.get("wrapper_of") in census_claude_pids:
                # An identity-shim wrapper (session-census.sh `wrapper_of`): its
                # one child claude is judged by its own activity and ledger, so
                # the pair is ONE session and the wrapper adds no ALL-repos
                # target of its own. Its pid stays in census_pids so the
                # runner-plane loop below does not re-add it as unjudged.
                continue
            cls = "runner_session" if origin == "runner" else "external_session"
            sid, act = p.get("session_id"), p.get("activity") or "unknown"
            cwd_r, cwd_wt = _repo_of(p.get("cwd"), root_native, primaries)
            if cwd_r not in primaries:
                cwd_r = None
            base = {"class": cls, "source": "census", "pid": p.get("pid"), "session_id": sid, "activity": act}
            if act in ("working", "unknown"):
                repos, why = attribution(sid, False)
                if repos is not ALL and cwd_r:
                    repos = repos | {cwd_r}
                targets.append((repos, dict(base, rule="working", why="activity %s; %s" % (act, why))))
            if for_class == "checkout-return" and not (sid and sid in finished_sids):
                repos, why = attribution(sid, True)
                if repos is not ALL and cwd_r and not cwd_wt:
                    repos = repos | {cwd_r}
                targets.append((repos, dict(base, rule="lifetime", why="not finished%s; %s" % (
                    "" if coord_ok else " (coord unread, so finished is unknown)", why))))

        # ---- the runner's planes ------------------------------------------
        for kind, key, ent in rd_items:
            if kind == "pid":
                if key in census_pids:
                    continue  # judged above, by its own activity and ledger
                targets.append((ALL, dict(ent, why="listed by the runner but absent from the census, so its activity is unknown")))
            elif kind == "ai":
                # Plan section 2: an AI session blocks the repo its worktree or
                # cwd names (a worktree of R names R), else every repo.
                r, _wt = _repo_of(key, root_native, primaries)
                r = r if r in primaries else None
                targets.append(({r} if r else ALL, dict(ent, why=("its cwd names %s" % r) if r else "its cwd names no checkout")))
            else:
                targets.append((ALL, dict(ent, why="not itemised, so not attributable")))

        # ---- cargo-guard locks and supervisor slots -------------------------
        build_anc = set()
        for p in (census or {}).get("processes") or []:
            if p.get("kind") == "build" and p.get("origin") != "self":
                build_anc.add(p.get("pid"))
                for a in p.get("ancestry") or []:
                    m = re.search(r"\((\d+)\)$", a)
                    if m:
                        build_anc.add(int(m.group(1)))
        for e in blocking:
            if e.get("class") == "build_lock":
                lock_base = os.path.dirname(os.path.dirname(os.path.dirname(e["lockdir"])))
                r, wt = _repo_of(lock_base, root_native, primaries)
                hp = e.get("holder_pid")
                hp = int(hp) if isinstance(hp, str) and hp.isdigit() else None
                if hp is not None and hp in build_anc:
                    continue  # its build processes are in the census and attributed there
                if wt:
                    # Its own target dir touches no primary, but the build that holds it reads its path
                    # dependencies, which a worktree directly under the root resolves to PRIMARY siblings
                    # (the holder is not in the census, so this is all that is known): block those, and
                    # every repo when it sits directly under the root and so could reach any sibling.
                    direct = os.path.normcase(os.path.dirname(os.path.abspath(lock_base))) == os.path.normcase(os.path.abspath(root_native))
                    targets.append((ALL if direct else _worktree_dep_repos(lock_base, root_native, primaries),
                                    dict(e, why="lock of a linked worktree's own target; %s" % (
                                        "it sits directly under the root, so its path dependencies may reach any primary" if direct
                                        else "its path dependencies land in the primaries blocked"))))
                elif r is None or r not in primaries:
                    targets.append((ALL, dict(e, why="lockdir names no checkout")))
                else:
                    targets.append(({r} | path_dep_repos(r, root_native, primaries),
                                    dict(e, why="guards %s's shared target and its holder's build is not in the census" % r)))
            elif e.get("class") == "build_slot":
                r = "qontinui-runner"
                targets.append((({r} | path_dep_repos(r, root_native, primaries)) if r in primaries else ALL,
                                dict(e, why="the supervisor builds the runner")))

        # ---- git locks: a checkout move would fail or race here ------------
        for r in sorted(primaries):
            gd = os.path.join(root_native, r, ".git")
            for lk in ("index.lock", "HEAD.lock"):
                if os.path.exists(os.path.join(gd, lk)):
                    targets.append(({r}, {"class": "git_lock", "source": "filesystem", "lock": "%s/.git/%s" % (r, lk),
                                          "why": "a git process is mid-write in this checkout"}))
        if ATTR[1]:
            DEADLINE_NOTES.append(("repo_attribution", "%s after %d of %d path attribution(s)" % (
                CUT_PREFIX, ATTR[0], ATTR[0] + ATTR[1])))
        flush_deadline_notes()

    # ---- fold into per-repo verdicts ------------------------------------------
    unk = [p for p in probes if p["status"] == "unknown"
           and (p["name"].split(":")[0] in CHECKOUT_PROBES or p["detail"].startswith(CUT_PREFIX))]
    counts = {"QUIET": 0, "BUSY": 0, "UNKNOWN": 0}
    for r in sorted(per_repo):
        hits = [e for repos, e in targets if repos is ALL or r in repos]
        v = per_repo[r]
        v["blocking_count"] = len(hits)
        v["blocking"] = hits[:BLOCKING_CAP]
        if len(hits) > BLOCKING_CAP:
            v["blocking_truncated"] = True
        if for_class == "process-restart":
            v["verdict"] = machine_verdict
        elif hits:
            v["verdict"] = "BUSY"
        elif unk:
            v["verdict"] = "UNKNOWN"
            v["unknown_because"] = "; ".join("%s: %s" % (p["name"], p["detail"][:120]) for p in unk[:3])
        else:
            v["verdict"] = "QUIET"
        counts[v["verdict"]] += 1

    rc = None
    if exit_quiet:
        quiet = [r for r in sorted(per_repo) if per_repo[r]["verdict"] == "QUIET"]
        rc = 5 if quiet else (1 if counts["BUSY"] else 3)
        for r in quiet:
            has, why = repo_work(for_class, os.path.join(root_native, r))
            per_repo[r]["work"] = {"has_work": has, "reason": why}
            if has:
                rc = 0
                break
    return {"counts": counts, "act_eligible": sorted(r for r in per_repo if per_repo[r]["verdict"] == "QUIET"),
            "touch_window_s": touch_window_s}, rc


# --------------------------------------------------------------------------
def run_stages(work, stages_py, for_class, probes):
    """stages[] in run order: the shell's rows ($WORK/stages.tsv: python_resolve,
    census, supervisor, readiness, coord_fleet, ledger), then this python's
    (cargo_locks, custody, transcripts, repo_attribution, generic_read,
    lifetime_read), then `final`, timed by this python up to emission (the stderr
    summary carries the shell's whole-stage time for it). This python's rows but
    `final` are appended to the file too, so the shell's one stderr summary line
    names every stage. budget_s is the stage's own timeout cap, null where any
    part of it is unbounded."""
    rows = []
    try:
        with open(os.path.join(work, "stages.tsv"), encoding="utf-8", errors="replace") as fh:
            for line in fh:
                f = line.rstrip("\r\n").split("\t")
                if len(f) < 5 or not f[0]:
                    continue
                try:
                    el = int(f[2])
                except ValueError:
                    el = 0
                try:
                    budget = None if f[3] in ("", "-") else (int(f[3]) if f[3].isdigit() else float(f[3]))
                except ValueError:
                    budget = None
                rows.append({"name": f[0], "status": f[1], "elapsed_ms": el, "budget_s": budget, "detail": "\t".join(f[4:])})
    except OSError:
        pass
    checkout = for_class in ("checkout-ff", "checkout-return")
    timed = []
    for name, cut_note, unused in (
            ("repo_attribution", None, "no --for checkout-*"),
            ("generic_read", "generic_read",
             "not needed: no working session's in-window unattributed calls are all GENERIC" if for_class == "checkout-ff"
             else "only --for checkout-ff reads it"),
            ("lifetime_read", "lifetime_read",
             "not needed: no not-finished session's life holds a GENERIC unattributed call" if for_class == "checkout-return"
             else "only --for checkout-return reads it")):
        rec = STAGE_T.get(name)
        if name == "repo_attribution" and checkout and rec is None:
            rec = [0.0, 0, None]  # it ran and attributed no path (nothing needed attributing)
        if rec is None or (name == "repo_attribution" and not checkout):
            timed.append({"name": name, "status": "skipped", "elapsed_ms": int(rec[0] * 1000) if rec else 0,
                          "budget_s": None, "detail": unused})
            continue
        cut = (name == "repo_attribution" and ATTR[1] > 0) or (
            cut_note is not None and any(p["name"] == cut_note and p["detail"].startswith("deadline reached") for p in probes))
        timed.append({"name": name, "status": "cut" if cut else "completed", "elapsed_ms": int(rec[0] * 1000),
                      "budget_s": rec[2], "detail": "%d call(s)" % rec[1]})
    own = stages_py + timed
    try:
        run_start = float(os.environ.get("QMQC_RUN_START") or time.time())
    except ValueError:
        run_start = time.time()
    for x in own:
        if x["status"] == "cut":
            sys.stderr.write("machine-quiesce-check: stage %s cut at %d s by the run deadline\n"
                             % (x["name"], int(max(0.0, time.time() - run_start))))
    try:
        with open(os.path.join(work, "stages.tsv"), "a", encoding="utf-8") as fh:
            for x in own:
                fh.write("%s\t%s\t%d\t%s\t%s\n" % (x["name"], x["status"], x["elapsed_ms"],
                                                    "-" if x["budget_s"] is None else x["budget_s"],
                                                    re.sub(r"[\t\r\n]", " ", x["detail"])))
    except OSError:
        pass
    final = {"name": "final", "status": "completed", "elapsed_ms": max(0, int((time.monotonic() - PY_T0) * 1000)),
             "budget_s": None, "detail": "to emission, on this python's clock"}
    return rows + own + [final]


def run_summary(stages):
    """run{}: the deadline and the emit reserve in force, the run's real-clock
    time so far, and the stages cut."""
    try:
        start_ms = int(os.environ.get("QMQC_RUN_START_MS") or "")
    except ValueError:
        try:
            start_ms = int(float(os.environ.get("QMQC_RUN_START") or time.time()) * 1000)
        except ValueError:
            start_ms = int(time.time() * 1000)
    limit_ms, reserve_ms = RUN_LIMIT if RUN_LIMIT else (100000, 8000)
    return {"deadline_s": _secs(limit_ms), "emit_reserve_s": _secs(reserve_ms),
            "elapsed_ms": max(0, int(time.time() * 1000) - start_ms),
            "cut": [x["name"] for x in stages if x["status"] == "cut"]}


def cmd_final(work, census_path, census_rc, root, root_native, self_sid, device_id, script_dir, mode,
              for_class="", touch_window_s="21600", exit_quiet="0", ledger_path="", ledger_rc=""):
    if BAD_DEADLINE:
        sys.stderr.write("machine-quiesce-check: QMQC_RUN_DEADLINE_S=%r is not a finite number of seconds above 0 -- using the default 100\n" % BAD_DEADLINE[0])
    if BAD_RESERVE:
        sys.stderr.write("machine-quiesce-check: QMQC_EMIT_RESERVE_S=%r is not a number of seconds above 0 and below the %s s deadline -- using %s\n"
                         % (BAD_RESERVE[0], _secs(RUN_LIMIT[0]), _secs(RUN_LIMIT[1])))
    probes, blocking, overridable, ide_ignored = [], [], [], []
    rd_items = []  # (repos-or-ALL, entry): readiness planes, itemised for --for checkout-*

    def probe(name, st, detail):
        probes.append({"name": name, "status": st, "detail": detail})

    stages_py = STAGES_PY  # this python's own stage rows, in run order (the backstop reads them too)
    FOR_CLASS[0] = for_class

    def stage(name, st, t0, budget, detail):
        stages_py.append({"name": name, "status": st, "elapsed_ms": max(0, int((time.monotonic() - t0) * 1000)),
                          "budget_s": budget, "detail": detail})

    # ---- census -----------------------------------------------------------
    census = load(census_path)
    self_pids, self_agents, self_resolved = set(), set(), False
    census_runners = 0
    unreadable = census.get("unreadable_nodes") if isinstance(census, dict) else None
    if census_rc == "124":
        probe("census", "unknown", "session-census.sh cut at %s s by the run deadline (stage census)" % _cut_at(work, "census"))
    elif census_rc not in ("0", "1", "3") or not isinstance(census, dict) or not isinstance(census.get("processes"), list):
        probe("census", "unknown", "session-census.sh exit %s, output %s" % (
            census_rc, "unparseable" if census is None else "missing processes[]"))
    elif not isinstance(unreadable, dict) or not isinstance(unreadable.get("count"), int):
        probe("census", "unknown", "session-census.sh output has no unreadable_nodes count -- an absent report is not zero")
    else:
        s = census.get("self") or {}
        self_pids = set(s.get("pids") or [])
        self_agents = set(s.get("agent_pids") or [])
        self_resolved = bool(s.get("resolved"))
        n_ext = n_run = n_build = n_noidle = 0
        for p in census["processes"]:
            kind, origin = p.get("kind"), p.get("origin")
            if origin == "self":
                continue
            ent = {"pid": p.get("pid"), "kind": kind, "name": p.get("name"), "age_s": p.get("age_s"),
                   "ancestry": (p.get("ancestry") or [])[:4], "source": "census"}
            if kind in ("claude", "codex", "pi"):
                if origin == "runner":
                    ent["class"] = "runner_session"; blocking.append(ent); n_run += 1
                elif kind == "claude":
                    ent["class"] = "external_session"; overridable.append(ent); n_ext += 1
                else:
                    # Both idle signals the override reads are Claude Code's
                    # own, so this family would read idle while working.
                    ent["class"] = "external_agent_no_idle_signal"
                    ent["reason"] = "no idle signal exists for this agent family"
                    blocking.append(ent); n_noidle += 1
            elif kind == "build" and p.get("ide_check") is True:
                # rust-analyzer's own flycheck (plan D2): the sweep runs no
                # cargo, and a real build still blocks through its own row, the
                # cargo-guard lock and the supervisor slot. Reported, not dropped.
                ide_ignored.append(ent)
            elif kind == "build":
                ent["class"] = "build_process"; ent["launched_by"] = p.get("launched_by")
                blocking.append(ent); n_build += 1
            elif kind == "runner" and not any(a.startswith("qontinui-runner") for a in (p.get("ancestry") or [])):
                census_runners += 1
        detail = "%s: %d runner-hosted, %d external Claude Code, %d external other-family, %d build process(es), %d runner instance(s); self %s" % (
            census.get("source"), n_run, n_ext, n_noidle, n_build, census_runners,
            ("agent pid(s) " + ",".join(str(x) for x in sorted(self_agents))) if self_agents else
            ("resolved, no agent on the chain" if self_resolved else "UNRESOLVED"))
        if ide_ignored:
            detail += "; %d rust-analyzer check process(es) ignored (pids %s)" % (
                len(ide_ignored), ",".join(str(e["pid"]) for e in ide_ignored[:12]))
        # Transparency only: a census predating the field reports every
        # unreadable node in unreadable_nodes, so its absence hides nothing.
        svc = census.get("service_nodes_ignored")
        if isinstance(svc, dict) and isinstance(svc.get("count"), int) and svc["count"] > 0:
            detail += "; %d unreadable node(s) in Windows session 0 (services) ignored (pids %s)" % (
                svc["count"], ",".join(str(x) for x in (svc.get("pids") or [])[:12]))
        if census.get("complete") is not True:
            # A census its own --deadline-s stopped (plan D4): the rows it read
            # still blocked above -- a live session found is a fact -- but what
            # it did not read is UNKNOWN, never quiet. An ABSENT field is the
            # same UNKNOWN: no compatibility arm for a census predating it.
            probe("census", "unknown", "%s; %s" % (
                ("census cut: %s" % census.get("cut")) if census.get("complete") is False else
                "census document carries no complete field" if "complete" not in census else
                "census complete field is %r, not true" % (census.get("complete"),), detail))
        elif unreadable["count"] > 0:
            # Say WHY a session-0 node was not excused, so a nightly UNKNOWN on
            # a box running a node service names what to change.
            refused = [u for u in (unreadable.get("processes") or []) if isinstance(u, dict) and u.get("not_a_service")]
            why = ("; session-0 node(s) not proven Windows services: %s" % "; ".join(
                "%s: %s" % (u.get("pid"), u["not_a_service"]) for u in refused[:3])) if refused else ""
            probe("census", "unknown", "%d node process(es) with an unreadable command line (pids %s) -- cannot rule out an agent; %s%s" % (
                unreadable["count"], ",".join(str(x) for x in (unreadable.get("pids") or [])[:12]), detail, why))
        else:
            probe("census", "ok", detail)

    # ---- runner instances ---------------------------------------------------
    st = status(work, "sup_runners")
    sup_ports = set()
    if st == "refused":
        probe("runner_instances", "not_applicable", "no supervisor on 127.0.0.1:9875 (connection refused); probing 127.0.0.1:9876 only")
    elif st.startswith("http 2"):
        doc = load(os.path.join(work, "http", "sup_runners.body"))
        if isinstance(doc, list):
            sup_ports = {r["port"] for r in doc if isinstance(r, dict) and r.get("running") and isinstance(r.get("port"), int)}
            probe("runner_instances", "ok", "supervisor lists %d running runner(s): %s" % (
                len(sup_ports), ",".join(str(x) for x in sorted(sup_ports)) or "none"))
        else:
            probe("runner_instances", "unknown", "supervisor /runners body unparseable")
    else:
        probe("runner_instances", "unknown", "supervisor /runners: %s" % st)

    # ---- restart-readiness per instance ----------------------------------
    answered = 0
    for f in sorted(glob.glob(os.path.join(work, "http", "readiness_*.status"))):
        port = int(re.search(r"readiness_(\d+)\.status$", f.replace("\\", "/")).group(1))
        name = "restart_readiness:%d" % port
        st = status(work, "readiness_%d" % port)
        if st == "refused":
            if port in sup_ports:
                probe(name, "unknown", "the supervisor lists this runner as running but :%d refused" % port)
            else:
                probe(name, "not_applicable", "nothing listening on 127.0.0.1:%d" % port)
            continue
        if not st.startswith("http 2"):
            probe(name, "unknown", "/restart-readiness: %s%s" % (st, " (cut by the run deadline, stage readiness)"
                                                                  if os.path.exists(os.path.join(work, "http", "readiness_%d.cut" % port)) else ""))
            continue
        doc = load(os.path.join(work, "http", "readiness_%d.body" % port))
        if not isinstance(doc, dict) or not isinstance(doc.get("safe_to_restart"), bool):
            probe(name, "unknown", "/restart-readiness body unparseable or has no boolean safe_to_restart")
            continue
        answered += 1
        if doc["safe_to_restart"] is True:
            probe(name, "ok", "safe_to_restart: true")
            continue
        reason = str(doc.get("reason") or "")
        # The runner's fail-closed arm answers false with "UNKNOWN, so treated
        # as unsafe: ..." while every count can read 0 -- not attributable.
        fail_closed = reason.lstrip().upper().startswith("UNKNOWN")
        ts, ai = doc.get("terminal_sessions"), doc.get("ai_sessions")
        if not isinstance(ts, dict) or not isinstance(ai, dict):
            probe(name, "unknown", "safe_to_restart false with a null plane (fail-closed): %s" % reason[:200])
            continue
        lc = doc.get("live_claude")
        if isinstance(lc, dict) and isinstance(lc.get("blocking"), int):
            listed = {}
            hl = doc.get("headless_sessions") or {}
            for plane, arr in (("terminal", ts.get("processes")), ("unclassified", ts.get("unclassified_processes")),
                               ("headless", hl.get("processes") if isinstance(hl, dict) else None)):
                for p in arr or []:
                    if isinstance(p, dict) and isinstance(p.get("pid"), int) and p.get("blocks_restart", True) is not False:
                        listed.setdefault(p["pid"], (plane, p))
            residual = max(0, lc["blocking"] - len(listed))
            mine = sorted(pid for pid in listed if pid in self_pids)
            ai_procs = [p for p in (ai.get("processes") or []) if isinstance(p, dict)]
            ai_self = [p for p in ai_procs if p.get("pid") in self_pids]
            ai_left = max(0, int(ai.get("count") or 0) - len(ai_self))
            others = [(pid, v) for pid, v in sorted(listed.items()) if pid not in self_pids]
            for pid, (plane, p) in others:
                blocking.append({"class": "runner_session", "source": "restart-readiness", "port": port, "pid": pid,
                                 "plane": plane, "session_id": p.get("session_id"), "age_s": p.get("age_s")})
                rd_items.append(("pid", pid, blocking[-1]))
            if residual:
                blocking.append({"class": "runner_session", "source": "restart-readiness", "port": port,
                                 "count": residual, "detail": "blocking processes the endpoint did not itemise"})
                rd_items.append(("all", None, blocking[-1]))
            if ai_left:
                blocking.append({"class": "ai_session", "source": "restart-readiness", "port": port, "count": ai_left})
                ai_other = [q for q in ai_procs if q.get("pid") not in self_pids]
                for q in ai_other[:ai_left]:
                    rd_items.append(("ai", q.get("cwd"), {"class": "ai_session", "source": "restart-readiness", "port": port,
                                                          "pid": q.get("pid"), "cwd": q.get("cwd")}))
                if ai_left > len(ai_other):
                    rd_items.append(("all", None, {"class": "ai_session", "source": "restart-readiness", "port": port,
                                                   "count": ai_left - len(ai_other),
                                                   "detail": "AI sessions the endpoint did not itemise"}))
            left = len(others) + residual + ai_left
            discounted = sorted(set(mine) | {p.get("pid") for p in ai_self})
            if fail_closed:
                probe(name, "unknown", "safe_to_restart false and the runner could not decide (fail-closed): %s" % reason[:200])
            elif left == 0 and not discounted:
                probe(name, "unknown", "safe_to_restart false with nothing to attribute it to (none itemised, none discounted as self): %s" % reason[:200])
            elif left == 0:
                probe(name, "ok", "safe_to_restart false only because of this job's own process(es) %s -- discounted" % discounted)
            else:
                probe(name, "ok", "%d blocking after discounting self %s" % (left, discounted or "[]"))
        else:
            tc, ac = int(ts.get("count") or 0), int(ai.get("count") or 0)
            if tc + ac == 0 or fail_closed:
                probe(name, "unknown", "safe_to_restart false with both planes empty or fail-closed: %s" % reason[:200])
            elif tc + ac <= len(self_agents):
                probe(name, "unknown", "this runner build predates per-process detail, and its %d counted session(s) could be this job's own %d" % (tc + ac, len(self_agents)))
            else:
                if tc:
                    blocking.append({"class": "runner_session", "source": "restart-readiness", "port": port, "count": tc,
                                     "detail": "runner build predates per-process detail; self cannot be discounted"})
                    rd_items.append(("all", None, blocking[-1]))
                if ac:
                    blocking.append({"class": "ai_session", "source": "restart-readiness", "port": port, "count": ac})
                    rd_items.append(("all", None, blocking[-1]))
                probe(name, "ok", "%d terminal + %d AI session(s) counted (no per-process detail on this build)" % (tc, ac))
    if census_runners > answered:
        probe("runner_coverage", "unknown", "%d qontinui-runner process(es) in the census, %d instance(s) answered /restart-readiness" % (census_runners, answered))
    else:
        probe("runner_coverage", "ok", "%d runner process(es), %d answered" % (census_runners, answered))

    # ---- supervisor builds --------------------------------------------------
    st = status(work, "sup_builds")
    if st == "refused":
        probe("supervisor_builds", "not_applicable", "no supervisor on 127.0.0.1:9875 (connection refused)")
    elif st.startswith("http 2"):
        doc = load(os.path.join(work, "http", "sup_builds.body"))
        if isinstance(doc, dict) and isinstance(doc.get("slots"), list):
            b = [s for s in doc["slots"] if isinstance(s, dict) and s.get("state") == "building"]
            for s in b:
                blocking.append({"class": "build_slot", "source": "supervisor", "slot": s.get("id"),
                                 "build_source": s.get("source"), "elapsed_secs": s.get("elapsed_secs"),
                                 "requester_id": s.get("requester_id")})
            probe("supervisor_builds", "ok", "%d slot(s), %d building" % (len(doc["slots"]), len(b)))
        else:
            probe("supervisor_builds", "unknown", "supervisor /builds body unparseable or has no slots[]")
    else:
        probe("supervisor_builds", "unknown", "supervisor /builds: %s" % st)

    # ---- cargo-guard lock ---------------------------------------------------
    # Read the knobs by cargo-guard.sh's own rules (its LOCK_HEARTBEAT_INTERVAL
    # case and acquire_build_lock's lock-config-invalid check): a heartbeat that
    # is not 1-9999 falls back to 30; a STALE_AFTER that is not digits, has a
    # leading zero, runs past 9 digits, or is not above the heartbeat is one
    # cargo-guard refuses -- read here it would count a LIVE lock as stale
    # (negative, or between two heartbeats) and discount it into quiet.
    t_stage, CURRENT[0], b_stage = time.monotonic(), "cargo_locks", _deadline_budget()
    hb = os.environ.get("CARGO_GUARD_LOCK_HEARTBEAT_INTERVAL") or "30"
    hb = int(hb) if re.fullmatch(r"[1-9][0-9]{0,3}", hb) else 30
    stale_raw = os.environ.get("CARGO_GUARD_LOCK_STALE_AFTER") or "120"
    stale_ok = re.fullmatch(r"[1-9][0-9]{0,8}", stale_raw) is not None and int(stale_raw) > hb
    stale_after = int(stale_raw) if stale_ok else 0
    # Each glob, and each lockdir's stat, checks the stage time first; a cut
    # leaves a live lock unruled-out, so it is UNKNOWN (machine-wide, and every
    # repo it does not block, through CUT_PREFIX).
    lock_globs = [os.path.join(root_native, "*", ".build-state", "locks", "cargo.lockdir"),
                  os.path.join(root_native, "agent-worktrees", "*", "*", ".build-state", "locks", "cargo.lockdir"),
                  os.path.join(root_native, "qontinui-worktrees", "*", "*", ".build-state", "locks", "cargo.lockdir")]
    found, lock_cut = [], None
    for gi, pat in enumerate(lock_globs):
        if _remaining() <= 0:  # cut: lock globs
            lock_cut = "%s after %d of %d lock globs" % (CUT_PREFIX, gi, len(lock_globs))
            break
        found += glob.glob(pat)
    locks = sorted(set(found))
    if lock_cut:
        probe("cargo_guard_lock", "unknown", lock_cut + " -- a live cargo-guard lock cannot be ruled out")
    elif not locks:
        probe("cargo_guard_lock", "not_applicable", "no cargo.lockdir under any checkout")
    elif not stale_ok:
        probe("cargo_guard_lock", "unknown",
              "CARGO_GUARD_LOCK_STALE_AFTER=%r is not a whole number of seconds above the %ds heartbeat "
              "(cargo-guard.sh refuses it: lock-config-invalid), so no lockdir's freshness can be read"
              % (stale_raw, hb))
    else:
        fresh = 0
        for li, lk in enumerate(locks):
            if _remaining() <= 0:  # cut: lockdirs
                lock_cut = "%s after %d of %d lockdirs" % (CUT_PREFIX, li, len(locks))
                break
            try:
                age = int(NOW - os.stat(lk).st_mtime)
            except OSError:
                continue
            if age <= stale_after:
                fresh += 1
                try:
                    with open(os.path.join(lk, "pid")) as fh:
                        holder = fh.read().strip()
                except OSError:
                    holder = None
                blocking.append({"class": "build_lock", "source": "cargo-guard", "lockdir": lk.replace("\\", "/"),
                                 "age_s": age, "holder_pid": holder})
        if lock_cut:
            probe("cargo_guard_lock", "unknown", lock_cut + " -- a live cargo-guard lock cannot be ruled out")
        else:
            probe("cargo_guard_lock", "ok", "%d lockdir(s), %d fresh (heartbeat within %ds)" % (len(locks), fresh, stale_after))
    stage("cargo_locks", "cut" if lock_cut else "completed", t_stage, b_stage, lock_cut or "%d lockdir(s)" % len(locks))

    # ---- coord session rows ---------------------------------------------------
    finished_sids, coord_ok = set(), False
    if for_class == "checkout-ff":
        probe("coord_sessions", "not_applicable", "--for checkout-ff does not read coord rows: a fast-forward kills no session, "
              "so neither an active row nor its finished flag bears on it")
    elif not device_id:
        probe("coord_sessions", "unknown", "no device_id ($QONTINUI_MACHINE_ID or ~/.qontinui/machine.json)")
    else:
        rungs, pages, door = [], None, None
        for rung, prefix in (("proxy", "coord_proxy_fleet_"), ("bootstrap", "coord_fleet_")):
            files = sorted(glob.glob(os.path.join(work, "http", prefix + "*.status")),
                           key=lambda f: int(re.search(r"_(\d+)\.status$", f).group(1)))
            if not files:
                continue
            docs, bad = [], None
            for f in files:
                nm = os.path.basename(f)[:-len(".status")]
                st = status(work, nm)
                if not st.startswith("http 2"):
                    bad = st; break
                d = load(os.path.join(work, "http", nm + ".body"))
                if not isinstance(d, dict) or not isinstance(d.get("sessions"), list):
                    bad = "unparseable body"; break
                docs.append(d)
            if bad is None and docs:
                if docs[-1].get("nextCursor"):
                    bad = "more pages than the page cap"
                else:
                    pages, door = docs, rung
                    break
            rungs.append("%s: %s" % (rung, bad))
        cred = status(work, "coord_credential")
        if cred != "error not-fetched" and not cred.startswith("http 2"):
            rungs.append("bootstrap credential: %s" % cred)
        if pages is None:
            probe("coord_sessions", "unknown", "no coord door answered (%s)" % ("; ".join(rungs) or "none attempted"))  # unstamped-floor-ok: a per-run probe detail -- THIS run's own probe is the measurement, it only makes this run's verdict UNKNOWN, and the report carries its own per-run as_of; decided 2026-09-13
        else:
            rows = [r for d in pages for r in d["sessions"] if isinstance(r, dict)]
            bridge = all(d.get("sessionBridgeColumnPresent", True) for d in pages)
            active = mine = finished = 0
            coord_ok = True
            for r in rows:
                if r.get("deviceId") and r.get("deviceId") != device_id:
                    continue
                if r.get("state") != "active":
                    continue
                active += 1
                if r.get("sessionStatus") == "finished":
                    finished += 1
                    if r.get("claudeCodeSessionId"):
                        finished_sids.add(r["claudeCodeSessionId"])
                    continue
                if self_sid and r.get("claudeCodeSessionId") == self_sid:
                    mine += 1
                    continue
                blocking.append({"class": "coord_session", "source": "coord", "claude_code_session_id": r.get("claudeCodeSessionId"),
                                 "session_kind": r.get("sessionKind"), "repo": r.get("repo"), "branch": r.get("branch"),
                                 "last_heartbeat_at": r.get("lastHeartbeatAt")})
            probe("coord_sessions", "ok", "via %s: %d row(s), %d active (%d this job's own, %d finished-discounted)%s%s" % (
                door, len(rows), active, mine, finished,
                "" if bridge else "; session-id column absent, so self cannot be matched",
                ("; fell through " + "; ".join(rungs)) if rungs else ""))

    # ---- primaries: custody -------------------------------------------------
    # Every primary is listed; its custody records are read only while the
    # stage time lasts, and the ones left unread are custody_status unknown.
    t_stage, CURRENT[0], b_stage = time.monotonic(), "custody", _deadline_budget()
    per_repo, custody_bad, custody_cut = {}, [], None
    prim = [d for d in sorted(os.listdir(root_native)) if os.path.isdir(os.path.join(root_native, d, ".git"))]
    for pi, d in enumerate(prim):
        gd = os.path.join(root_native, d, ".git")
        if custody_cut is None and _remaining() <= 0:
            custody_cut = "%s after %d of %d primaries' custody records" % (CUT_PREFIX, pi, len(prim))
        if custody_cut:
            per_repo[d] = {"last_custody_seen": None, "last_custody_age_s": None, "custody_status": "unknown",
                           "newest_transcript_write": None, "newest_transcript_age_s": None}
            continue
        files = glob.glob(os.path.join(gd, "qontinui-custody.d", "*.json"))
        legacy = os.path.join(gd, "qontinui-custody.json")
        if os.path.isfile(legacy):
            files.append(legacy)
        newest, cstat = None, "none"
        for f in files:
            rec = load(f)
            if not isinstance(rec, dict):
                cstat = "unknown"; custody_bad.append("%s/%s" % (d, os.path.basename(f))); continue
            if self_sid and rec.get("session_id") == self_sid:
                continue
            ts = rec.get("last_seen_epoch")
            ts = float(ts) if isinstance(ts, (int, float)) else parse_iso(rec.get("last_seen"))
            if ts is None:
                cstat = "unknown"; custody_bad.append("%s/%s (no last_seen)" % (d, os.path.basename(f))); continue
            if newest is None or ts > newest:
                newest = ts
            if cstat == "none":
                cstat = "ok"
        per_repo[d] = {"last_custody_seen": iso(newest), "last_custody_age_s": int(NOW - newest) if newest is not None else None,
                       "custody_status": cstat, "newest_transcript_write": None, "newest_transcript_age_s": None}
    probe("custody", "unknown" if custody_bad or custody_cut else "ok",
          custody_cut or ("unreadable record(s): " + ", ".join(custody_bad[:6])) if custody_bad or custody_cut else
          "%d primar%s, %d with a custody record" % (len(per_repo), "y" if len(per_repo) == 1 else "ies",
                                                       sum(1 for v in per_repo.values() if v["custody_status"] == "ok")))
    stage("custody", "cut" if custody_cut else "completed", t_stage, b_stage,
          custody_cut or "%d primar%s" % (len(per_repo), "y" if len(per_repo) == 1 else "ies"))

    # ---- transcripts ----------------------------------------------------------
    # Under --for the walk is not run at all: its per-repo results were dropped
    # there (the touch ledger replaced them), and what it fed -- the top-level
    # newest_transcript_write and the machine-wide transcripts probe -- bears on
    # no per-repo verdict. Without --for the walk checks the stage time between
    # files, and a cut walk is UNKNOWN.
    # QMQC_HOME: a native Windows python ignores $HOME, so a test needs its own
    # handle on "~" or it would read the operator's real transcripts.
    t_stage, CURRENT[0], b_stage = time.monotonic(), "transcripts", _deadline_budget()
    newest_by_proj, newest_all, walk_cut = {}, None, None
    if for_class:
        for v in per_repo.values():
            for k in ("newest_transcript_write", "newest_transcript_age_s"):
                v.pop(k, None)
        probe("transcripts", "not_applicable", "replaced by the touch ledger under --for")
        stage("transcripts", "skipped", t_stage, None, "replaced by the touch ledger under --for")
    else:
        home = os.environ.get("QMQC_HOME") or os.path.expanduser("~")
        acct_root = os.environ.get("QONTINUI_CLAUDE_ACCOUNTS_ROOT") or ("C:/claude" if os.name == "nt" else home)
        cands = set(glob.glob(os.path.join(acct_root, ".claude-*")))
        # script_dir is this skill directory (<config-repo>/.claude/skills/return-to-main)
        # or a runner-provisioned copy of it; the config repo's accounts.json is three
        # levels up from the former and absent for the latter (the root rung covers it).
        for aj in (os.path.join(root_native, "qontinui-claude-config", "accounts.json"),
                   os.path.join(script_dir, "..", "..", "..", "accounts.json")):
            doc = load(aj)
            for a in ((doc or {}).get("accounts") or []) if isinstance(doc, dict) else []:
                if isinstance(a, dict) and a.get("id"):
                    cands.add(os.path.join(acct_root, ".claude-%s" % a["id"]))
        if os.environ.get("CLAUDE_CONFIG_DIR"):
            cands.add(os.environ["CLAUDE_CONFIG_DIR"])
        cands.add(os.path.join(home, ".claude"))
        proj_dirs = sorted({os.path.normcase(os.path.abspath(os.path.join(c, "projects"))) for c in cands
                            if os.path.isdir(os.path.join(c, "projects"))})
        enc = lambda p: re.sub(r"[^A-Za-z0-9]", "-", p.rstrip("/\\"))
        enc_root = enc(root_native)
        n_files, n_dirs = 0, 0
        for pd in proj_dirs:
            for dp, dn, fn in os.walk(pd):
                if self_sid and self_sid in dn:
                    dn.remove(self_sid)  # this job's own subagent transcripts
                for f in fn:
                    if _remaining() <= 0:  # cut: walk
                        walk_cut = "%s after %d of %d projects dir(s) (%d file(s) read)" % (
                            CUT_PREFIX, n_dirs, len(proj_dirs), n_files)
                        break
                    if not f.endswith(".jsonl") or (self_sid and f == self_sid + ".jsonl"):
                        continue
                    n_files += 1
                    try:
                        m = os.stat(os.path.join(dp, f)).st_mtime
                    except OSError:
                        continue
                    proj = os.path.relpath(dp, pd).replace("\\", "/").split("/")[0]
                    if m > newest_by_proj.get(proj, (0, None))[0]:
                        newest_by_proj[proj] = (m, pd)
                    if newest_all is None or m > newest_all[0]:
                        newest_all = (m, proj)
                if walk_cut:
                    break
            if walk_cut:
                break
            n_dirs += 1
        for repo, v in per_repo.items():
            er = enc(os.path.join(root_native, repo))
            best = None
            for proj, (m, _pd) in newest_by_proj.items():
                # The project-dir name is the session's cwd with every
                # non-alphanumeric turned into '-', so it is lossy: a prefix match
                # over-attributes (`repo-foo` counts for `repo`), which only ever
                # ADDS recent activity. A session at the workspace root, or above
                # it, can touch any repo, so it counts for every one.
                if proj == er or proj.startswith(er + "-") or proj == enc_root or enc_root.startswith(proj + "-"):
                    if best is None or m > best:
                        best = m
            v["newest_transcript_write"] = iso(best)
            v["newest_transcript_age_s"] = int(NOW - best) if best is not None else None
        if walk_cut:
            probe("transcripts", "unknown", walk_cut)
        elif not proj_dirs:
            probe("transcripts", "unknown", "no Claude account projects/ directory found (accounts root %s)" % acct_root)
        else:
            probe("transcripts", "ok", "%d projects dir(s); newest write %s%s" % (
                len(proj_dirs), iso(newest_all[0]) if newest_all else "none",
                " (this job's own transcript excluded)" if self_sid else " (no --self-session-id: own transcript NOT excluded)"))
        stage("transcripts", "cut" if walk_cut else "completed", t_stage, b_stage,
              walk_cut or "%d projects dir(s)" % len(proj_dirs))
    CURRENT[0] = "final"

    # ---- verdict --------------------------------------------------------------
    unknown = any(p["status"] == "unknown" for p in probes if p["name"] not in PER_REPO_ONLY_PROBES)
    if blocking:
        verdict = "BUSY"
    elif unknown:
        verdict = "UNKNOWN"
    elif overridable:
        verdict = "BUSY"
    else:
        verdict = "QUIET"

    # ---- per-resource verdicts (--for) ------------------------------------------
    per_summary, exit_quiet_rc = None, None
    if for_class:
        CURRENT[0] = "repo_attribution"
        per_summary, exit_quiet_rc = per_repo_verdicts(
            for_class, verdict, per_repo, census if isinstance(census, dict) else None, blocking, probes,
            rd_items, finished_sids, coord_ok, root_native, int(touch_window_s), exit_quiet == "1",
            ledger_path, ledger_rc, probe)
    doc = {
        "verdict": verdict,
        "override_eligible": verdict == "BUSY" and not blocking,
        "blocking": blocking,
        "overridable": overridable,
        "ide_checks_ignored": ide_ignored,
        "per_repo": per_repo,
        "newest_transcript_write": ({"at": iso(newest_all[0]), "age_s": int(NOW - newest_all[0]), "project": newest_all[1]}
                                    if newest_all else None),  # dropped under --for, below
        "self": {"pids": sorted(self_pids), "agent_pids": sorted(self_agents), "resolved": self_resolved,
                 "session_id": self_sid or None},
        "probes": probes,
        "as_of": iso(NOW),
        "root": root,
    }
    if for_class:
        doc["for"] = for_class
        doc["per_repo_summary"] = per_summary
        del doc["newest_transcript_write"]  # the walk that would set it is not run under --for
    CURRENT[0] = "final"
    stages = run_stages(work, stages_py, for_class, probes)
    doc["stages"] = stages
    doc["run"] = run_summary(stages)
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        if mode == "json":
            print(json.dumps(doc))
        else:
            print("MACHINE QUIESCE CHECK  %s  root=%s" % (doc["as_of"], root))
            print("  verdict: %s%s" % (verdict, "  (overridable only -- D3's per-repo override may apply)" if doc["override_eligible"] else ""))
            for title, arr in (("blocking", blocking), ("overridable", overridable),
                               ("ignored rust-analyzer checks", ide_ignored)):
                print("  %s: %d" % (title, len(arr)))
                for e in arr:
                    print("    - " + ", ".join("%s=%s" % (k, e[k]) for k in e if e[k] not in (None, [], "")))
            print("  probes:")
            for p in probes:
                print("    %-24s %-15s %s" % (p["name"], p["status"], p["detail"]))
            print("  stages: " + " ".join("%s=%s/%d" % (x["name"], x["status"], x["elapsed_ms"]) for x in stages))
            if for_class:
                print("  per repo, --for %s (%s):" % (for_class, ", ".join("%s %d" % kv for kv in sorted(per_summary["counts"].items()))))
                for r, v in per_repo.items():
                    why = ("%d blocking, first %s: %s" % (v["blocking_count"], v["blocking"][0]["class"], v["blocking"][0].get("why", ""))
                           if v["blocking"] else (v.get("unknown_because") or ""))
                    rwork = v.get("work")
                    print("    %-36s %-8s %s%s" % (r, v["verdict"], why[:180], ("  work: " + rwork["reason"]) if rwork else ""))
            else:
                print("  per repo (custody age / transcript age):")
                for r, v in per_repo.items():
                    fmt = lambda s: "-" if s is None else ("%dh%02dm" % (s // 3600, (s % 3600) // 60))
                    print("    %-36s %-9s %s" % (r, fmt(v["last_custody_age_s"]), fmt(v["newest_transcript_age_s"])))
    if not _emit(work, buf.getvalue()):
        return 3  # another printer (the shell's fallback or its watchdog) already printed the document
    if exit_quiet_rc is not None:
        return exit_quiet_rc
    return {"QUIET": 0, "BUSY": 1, "UNKNOWN": 3}[verdict]


if __name__ == "__main__":
    sub = sys.argv[1]
    if sub == "ports":
        cmd_ports(sys.argv[2])
    elif sub == "device-id":
        cmd_device_id(sys.argv[2])
    elif sub == "proxy":
        cmd_proxy(sys.argv[2], sys.argv[3])
    elif sub == "cred":
        cmd_cred(sys.argv[2], sys.argv[3])
    elif sub == "next-cursor":
        cmd_next_cursor(sys.argv[2])
    elif sub == "census-sids":
        c = load(sys.argv[2])
        print(",".join(sorted({p["session_id"] for p in ((c or {}).get("processes") or []) if isinstance(p, dict)
                               and isinstance(p.get("session_id"), str) and re.match(r"^[A-Za-z0-9_-]+$", p["session_id"])
                               and p.get("origin") != "self"})) if isinstance(c, dict) else "")
    elif sub == "final":
        try:
            if not _arm_backstop(sys.argv[2]):
                raise _Backstop()  # this python started after its backstop instant
            rc = cmd_final(*sys.argv[2:16])
        except _Backstop:
            _emit(sys.argv[2], _backstop_doc(sys.argv[2]))
            rc = 3
        except Exception as exc:  # noqa: BLE001 -- a crash must still emit the one document
            # A crash would otherwise exit 1 -- the BUSY code -- with nothing on
            # stdout. Emit the minimal UNKNOWN document naming the failure (a
            # no-op when a document already went out) and exit 3.
            _disarm_backstop()
            try:
                doc = _crash_doc(sys.argv[2], exc)
            except BaseException:  # noqa: BLE001 -- the crash came from the state the doc is built from
                doc = json.dumps({"verdict": "UNKNOWN", "override_eligible": False, "blocking": [], "overridable": [],
                                  "per_repo": {}, "self": {"pids": []}, "stages": [],
                                  "run": {"deadline_s": None, "emit_reserve_s": None, "elapsed_ms": 0, "cut": []},
                                  "probes": [{"name": "final_crash", "status": "unknown",
                                              "detail": "the final python raised %s and its crash document could not be built"
                                                        % type(exc).__name__}]}) + "\n"
            _emit(sys.argv[2], doc)
            rc = 3
        _disarm_backstop()
        # Windows: a timer thread that won emit.lock may still be writing THE
        # document; a daemon thread dies at interpreter shutdown, so wait for it.
        for t in _BACKSTOP_TIMERS:
            if t is not threading.current_thread() and t.is_alive():
                t.join(5)
        sys.exit(rc)
    else:
        sys.exit(4)
PYEOF
QPY="$(native "$WORK/qmqc.py")"
qpy() { "${PY[@]}" "$QPY" "$@"; }
# qpy_b <cap_s> <args...>: one qpy helper under run_bounded, inside the current
# stage: min(cap, what the stage has left) (D7: 10 s each).
qpy_b() { local cap="$1"; shift; stage_left "$cap"; run_bounded "$_SN" "$_B" "${PY[@]}" "$QPY" "$@"; }

# ---- 1. census -------------------------------------------------------------
# The census resolves its own interpreter with the unbounded loop this script
# used to run, so hand it the one proven above. Only a PATH crosses a process
# boundary, never the shim's python3 function. `$PYTHON` carries one word, so a
# launcher that needs its `-3` gets a one-line wrapper that supplies it.
CENSUS_PY="$HOOK_PY3_EXE"
if [ -n "${HOOK_PY3_ARG:-}" ]; then
  CENSUS_PY="$WORK/census-python"
  printf '#!/bin/sh\nexec %s %s "$@"\n' "$(printf '%q' "$HOOK_PY3_EXE")" "$(printf '%q' "$HOOK_PY3_ARG")" > "$CENSUS_PY"
  chmod +x "$CENSUS_PY"
fi
# Each stage's budget is carved from what the run has left before its emit
# reserve (D1, D7): the census at most 45 s and half of what is left.
# The census also bounds ITSELF (plan D4): --deadline-s 3 s inside the stage's
# budget, so it stops and emits the rows it has (`complete: false`, a named
# `cut`) before run_bounded would have to kill it mid-write. A budget under 6 s
# gives it half instead, never less than 1 ms; run_bounded stays the backstop.
_qmqc_budget 45 2; stage_begin census
_CDMS=$(( _BMS - 3000 )); [ "$_CDMS" -ge $(( _BMS / 2 )) ] || _CDMS=$(( _BMS / 2 )); [ "$_CDMS" -ge 1 ] || _CDMS=1
_qmqc_s "$_CDMS"; _CDS="$_S"
run_bounded census "$_SB" env PYTHON="$CENSUS_PY" bash "$CENSUS" --json --deadline-s "$_CDS" >"$WORK/census.json" 2>"$WORK/census.err"; CENSUS_RC=$?
case "$CENSUS_RC" in 0|1|3) _SS=completed ;; *) _SS=failed ;; esac
# A census that stopped at its own --deadline-s is a cut stage like any other:
# the ledger row, run.cut and the one stderr line all say so.
_SD="exit $CENSUS_RC"
if [ "$_SS" = completed ] && grep -q '"complete": false' "$WORK/census.json" 2>/dev/null; then
  rb_mark_cut census; _SD="$_SD; stopped at its own --deadline-s $_CDS s"
fi
stage_end "$_SS" "$_SD"

# ---- 2. runner instances + readiness ----------------------------------------
SUP="${QMQC_SUPERVISOR_BASE:-http://127.0.0.1:9875}"; SUP="${SUP%/}"
_qmqc_budget 20; stage_begin supervisor
stage_left 10; http_fetch sup_runners GET "$SUP/runners" "" "" "$_B"
stage_left 10; http_fetch sup_builds GET "$SUP/builds" "" "" "$_B"
stage_end completed "runners $(cat "$WORK/http/sup_runners.status" 2>/dev/null); builds $(cat "$WORK/http/sup_builds.status" 2>/dev/null)"
# One readiness stage for every port, each port's outcome and time in its
# detail. READINESS_TIMEOUT caps the ports TOGETHER (D7): each port gets what
# the stage has left; a port the run deadline curtailed or never reached reads
# `timeout`, marked as cut.
_qmqc_budget "$READINESS_TIMEOUT" 2; stage_begin readiness; _SD=""
if [ -n "${QMQC_RUNNER_PORTS:-}" ]; then
  PORTS="$QMQC_RUNNER_PORTS"
else
  PORTS="$(qpy_b 10 ports "$(native "$WORK")")"
  [ -n "$PORTS" ] || PORTS=9876  # the port every run probes, when the list itself was cut
fi
for port in $PORTS; do
  _qmqc_ms; _SP="$_MS"
  stage_left "$READINESS_TIMEOUT"
  http_fetch "readiness_$port" GET "http://127.0.0.1:$port/restart-readiness" "" "" "$_B"
  _qmqc_ms
  # A deadline cut only when the port's budget was curtailed below
  # READINESS_TIMEOUT AND the port actually ran out that budget; an earlier
  # `timeout` (curl's own connect timeout) is the port's, not the deadline's.
  if [ -z "${QMQC_FIXTURE_DIR:-}" ] && [ "$_BMS" -lt $(( READINESS_TIMEOUT * 1000 )) ] && { [ "$_BMS" -le 5000 ] || ! grep -q 'Connection timed out' "$WORK/http/readiness_$port.err" 2>/dev/null; } && [ "$(cat "$WORK/http/readiness_$port.status" 2>/dev/null)" = timeout ]; then
    : >"$WORK/http/readiness_$port.cut"; rb_mark_cut readiness
  fi
  _qmqc_ms; _SD="$_SD${_SD:+; }$port: $(cat "$WORK/http/readiness_$port.status" 2>/dev/null), $(( _MS - _SP )) ms"
done
if [ -n "$_SD" ]; then stage_end completed "$_SD"; else stage_end failed "no runner port resolved"; fi

# ---- 3. coord session rows ----------------------------------------------------
# The coord_fleet stage's time includes this device-id read, which runs in every
# mode (the final python names the device with it).
_qmqc_budget 30 2; stage_begin coord_fleet
DEVICE_ID="$(qpy_b 10 device-id "$(native "$HOME")")"
MAX_PAGES=10
fetch_fleet_pages() { # <prefix> <base> <header-file>
  local prefix="$1" base="$2" hdr="$3" page=1 cursor="" q
  while [ "$page" -le "$MAX_PAGES" ]; do
    q="device_id=$DEVICE_ID&limit=200"; [ -n "$cursor" ] && q="$q&cursor=$cursor"
    stage_left "$HTTP_TIMEOUT"
    http_fetch "${prefix}$page" GET "$base/coord/sessions/fleet?$q" "$hdr" "" "$_B"
    case "$(http_code "${prefix}$page")" in 2*) ;; *) return 1 ;; esac
    cursor="$(qpy_b 10 next-cursor "$(native "$WORK/http/${prefix}$page.body")")"
    [ -n "$cursor" ] || return 0
    page=$((page + 1))
  done
  return 0
}
# A fast-forward kills no session, so --for checkout-ff reads no coord row (and
# mints no credential every time the scheduler polls it).
if [ -n "$DEVICE_ID" ] && [ "$FOR" != checkout-ff ]; then
  PROXY_OK=0
  if [ -f "$ROOT/.mcp.json" ]; then
    stage_left 10
    PROXY_BASE="$(run_bounded coord_fleet "$_B" env QMQC_PY_LIB="$(native "$LIB_DIR")" "${PY[@]}" "$QPY" proxy "$(native "$ROOT/.mcp.json")" "$(native "$WORK/proxy.hdr")")"
    if [ -n "$PROXY_BASE" ] && [ -s "$WORK/proxy.hdr" ]; then
      fetch_fleet_pages coord_proxy_fleet_ "$PROXY_BASE" "$WORK/proxy.hdr" && PROXY_OK=1
    fi
    rm -f "$WORK/proxy.hdr"
  fi
  if [ "$PROXY_OK" = 0 ]; then
    stage_left "$HTTP_TIMEOUT"
    http_fetch coord_credential POST "$COORD/agents/credential" "" "{\"device_id\":\"$DEVICE_ID\"}" "$_B"
    if [ "$(qpy_b 10 cred "$(native "$WORK/http/coord_credential.body")" "$(native "$WORK/bearer.hdr")")" = ok ]; then
      rm -f "$WORK/http/coord_credential.body"
      fetch_fleet_pages coord_fleet_ "$COORD" "$WORK/bearer.hdr"
    fi
    rm -f "$WORK/bearer.hdr" "$WORK/http/coord_credential.body"
  fi
  if [ "$PROXY_OK" = 1 ]; then _SD="via the loopback proxy"
  else _SD="via the bootstrap credential ($(cat "$WORK/http/coord_credential.status" 2>/dev/null))"; fi
  stage_end completed "$_SD"
elif [ "$FOR" = checkout-ff ]; then
  stage_end skipped "--for checkout-ff reads no coord row"
else
  stage_end skipped "no device_id"
fi

# ---- 4. the touch ledger (--for checkout-*) ------------------------------------
# One whole-history read, keyed by session, naming every census session so a
# live session with NO ledger is reported rather than read as touching nothing.
# A cut read is LEDGER_RC=124: the final python's unreadable-ledger arm (every
# session unattributed), naming the cut.
LEDGER_RC=""
_qmqc_budget 20 2; stage_begin ledger
if [ "$FOR" = checkout-ff ] || [ "$FOR" = checkout-return ]; then
  LEDGER_READ="${QMQC_TOUCH_LEDGER_READ:-}"
  if [ -z "$LEDGER_READ" ]; then
    for c in "$SCRIPT_DIR/touch-ledger-read.sh" "$ROOT/qontinui-claude-config/scripts/touch-ledger-read.sh" \
             "$SCRIPT_DIR/../../../scripts/touch-ledger-read.sh"; do
      [ -f "$c" ] && { LEDGER_READ="$c"; break; }
    done
  fi
  if [ -n "$LEDGER_READ" ]; then
    SIDS="$(qpy_b 10 census-sids "$(native "$WORK/census.json")")"
    if rb_was_cut ledger; then
      LEDGER_RC=124  # the sessions to name were never read: no reader run can stand for them
    else
      stage_left 20
      run_bounded ledger "$_B" bash "$LEDGER_READ" --by-session --sessions "$SIDS" >"$WORK/ledger.json" 2>"$WORK/ledger.err"; LEDGER_RC=$?
    fi
    case "$LEDGER_RC" in 0|3) _SS=completed ;; *) _SS=failed ;; esac
    stage_end "$_SS" "exit $LEDGER_RC"
  else
    stage_end failed "touch-ledger-read.sh not found"
  fi
else
  stage_end skipped "no --for checkout-*"
fi

# ---- 5. aggregate --------------------------------------------------------------
# The final python runs to the DEADLINE itself (no reserve: it is what the
# reserve is for). It takes $WORK/emit.lock before it prints; a final that is
# cut or killed prints nothing, so this shell prints the minimal UNKNOWN
# document instead -- unless the watchdog already won the lock -- and exits 3.
MODE=text; [ "$JSON" = 1 ] && MODE=json
_qmqc_ms; _ST="$_MS"; _SN=final
printf 'final\t%s\n' "$_MS" >"$WORK/stage.current"
_qmqc_s $(( QMQC_DEADLINE_MS - (_MS - QMQC_RUN_START_MS) )); _FB="$_S"
run_bounded final "$_FB" "${PY[@]}" "$QPY" final "$(native "$WORK")" "$(native "$WORK/census.json")" "$CENSUS_RC" "$ROOT" "$(native "$ROOT")" \
  "$SELF_SID" "$DEVICE_ID" "$(native "$SCRIPT_DIR")" "$MODE" \
  "$FOR" "$TOUCH_WINDOW_S" "$EXIT_QUIET" "$(native "$WORK/ledger.json")" "$LEDGER_RC"
FINAL_RC=$?
# A final python that never took emit.lock printed nothing, whatever its exit
# code (an import error or SyntaxError exits 1, the BUSY code; an interpreter
# that will not start exits 127): the lock, not the code, says no document exists.
_FINAL_NODOC=0; [ -d "$WORK/emit.lock" ] || _FINAL_NODOC=1
case "$FINAL_RC" in
  124|137|143) _FINAL_CUT=1 ;;
  *) _FINAL_CUT=0 ;;
esac
if [ "$_FINAL_CUT" = 1 ] || [ "$_FINAL_NODOC" = 1 ]; then
  # Once this shell contends for the lock it must not be cut mid-print.
  trap '' TERM
  if mkdir "$WORK/emit.lock" 2>/dev/null; then
    if [ "$_FINAL_CUT" = 1 ]; then
      rb_minimal_doc "the final python was cut by the run deadline before it printed a verdict"
    else
      rb_minimal_doc "the final python exited $FINAL_RC without printing a verdict"
    fi
  fi
  _SS=cut; [ "$_FINAL_CUT" = 1 ] || _SS=failed
  grep -q "^final	" "$STAGE_FILE" 2>/dev/null || stage_record final "$_SS" "$_ST" "$_FB" "exit $FINAL_RC"
  exit 3
fi
case "$FINAL_RC" in 0|1|3|5) _SS=completed ;; *) _SS=failed ;; esac
stage_record final "$_SS" "$_ST" "$_FB" "exit $FINAL_RC"
exit "$FINAL_RC"
