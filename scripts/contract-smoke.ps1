#!/usr/bin/env pwsh
# contract-smoke.ps1
# Phase 2b -- UI Bridge <-> runner behavior contract smoke.
#
# Spawns a temp runner via the supervisor, walks every route in the SDK's
# UI_BRIDGE_ROUTES (parsed from ui-bridge/packages/ui-bridge/src/server/types.ts)
# and confirms each route is reachable from the runner. Then runs four
# targeted shape probes covering the friction-table cases the offline
# manifest diff (Phase 2a) cannot see:
#   1.  revealsAny= filter actually filters
#   2.  scope field round-trips through /control/component/:id
#   2b. per-action `effect` round-trips on /control/components AND
#       /control/component/:id -- mounts its own `settings-panel` fixture via
#       activate-tab and FAILS (never SKIPs) when the annotation is absent
#   3.  /control/element/:id/expect returns 422 on timeout
#   5.  /control/batch-execute runs a `componentAction` step instead of
#       answering "Unknown step type", and refuses one that carries a `tabId`
#       of its own (read from the step's own answer: the route answers 200 for
#       a batch that ran, so its status cannot say)
#   6.  component captures, the durable component baselines and
#       `matches_isolated_render` in /vision/assert, over a component mounted
#       on this runner; every one of those doors refuses a foreign browser
#       origin; and the SDK capture relay answers 502, never 200, for a stub
#       app whose 2xx is not a capture
#
# Two launch modes:
#
#   1. Supervisor mode (DEFAULT, dev). Spawns a temp runner via the supervisor
#      on http://localhost:9875. Prerequisite: supervisor running.
#        Check with: Invoke-WebRequest http://localhost:9875/health -UseBasicParsing
#      This script does NOT start the supervisor itself -- the supervisor lives
#      as a long-running service the user manages outside the smoke harness.
#
#   2. -DirectExe <path> mode (CI / supervisor-free). Boots the given
#      qontinui-runner.exe directly via Start-Process with an isolated
#      secondary-instance env (config / secure-storage / WebView2 dirs all in
#      fresh temp dirs, keychain disabled, CLAUDECODE removed), on a free port
#      >= 9877 the script chooses. No supervisor required. The runner is
#      Stop-Process'd in a finally. This is what the CI dev leg uses.
#
#   3. -UseInstalledExe mode (published-build parity leg). Same launch path as
#      mode 2, but the exe is LOCATED rather than named: the published artifact
#      is installed under a directory this repo does not pin, and it does NOT
#      carry the dev binary's filename. See Find-InstalledRunnerExe, in
#      scripts/lib/installed-runner.ps1.
#      Optional -InstallRoot <dir> short-circuits the probe.
#
# -SdkTypesPath and why the default is not good enough for modes 2/3
# ------------------------------------------------------------------
# The $SdkTypesPath default is derived from $PSScriptRoot -- from where THIS
# SCRIPT sits, not from where the exe under test came from. Inside a checkout
# that is right: scripts/ and ../../ui-bridge belong to the same tree the exe
# was built from. For an INSTALLED artifact it is meaningless. The published exe
# under %LOCALAPPDATA%\Qontinui Runner has no relationship to this checkout's
# ui-bridge, so the default silently pairs an installed binary with whatever SDK
# types happen to sit next to the script. Today that is the same answer -- but
# by accident, not by construction: copy this script anywhere else, or run it
# from a checkout other than the one the artifact was built from, and the parity
# leg starts diffing against the wrong contract without saying a word.
#
# So whenever the exe under test resolves OUTSIDE this checkout (always true for
# -UseInstalledExe), -SdkTypesPath is REQUIRED and the script refuses to guess.
# The dev leg already passes it explicitly (.github/workflows/ci.yml).
#
# Usage:
#   powershell -File scripts/contract-smoke.ps1            # fast run, supervisor, no rebuild
#   powershell -File scripts/contract-smoke.ps1 -Rebuild   # force fresh build (supervisor)
#   powershell -File scripts/contract-smoke.ps1 -DryRun    # parse routes & exit
#   powershell -File scripts/contract-smoke.ps1 -DirectExe path\to\qontinui-runner.exe
#   # dev leg (CI):
#   powershell -File scripts/contract-smoke.ps1 -DirectExe target/debug/qontinui-runner.exe -Profile ci -SdkTypesPath ../ui-bridge/packages/ui-bridge/src/server/types.ts
#   # published leg (CI) -- -SdkTypesPath is mandatory here, not optional:
#   powershell -File scripts/contract-smoke.ps1 -UseInstalledExe -Profile ci -SdkTypesPath ../ui-bridge/packages/ui-bridge/src/server/types.ts
#
# -Profile ci: skips the two model-loading routes (POST /vision/extract,
#   POST /vision/describe) that need llama-swap (absent in CI).
#
# Exit code: 0 on all-pass, 1 on any FAIL (or on a bad invocation -- a bad
#   -SdkTypesPath / an unlocatable installed exe both exit 1 before any probe).

param(
    [switch]$Rebuild,
    [switch]$DryRun,
    [int]$WaitTimeoutSecs = 180,
    # Derived, not hardcoded: $QONTINUI_ROOT if set, else the grandparent of this
    # script (<root>/qontinui-runner/scripts). An explicit -SdkTypesPath still wins.
    [string]$SdkTypesPath = (Join-Path $(if ($env:QONTINUI_ROOT) { $env:QONTINUI_ROOT } else { (Get-Item $PSScriptRoot).Parent.Parent.FullName }) 'ui-bridge/packages/ui-bridge/src/server/types.ts'),
    [string]$SupervisorBase = "http://localhost:9875",
    [string]$DirectExe = $null,
    # Published-build parity leg: locate the INSTALLED runner exe instead of
    # being handed a path. Mutually exclusive with -DirectExe.
    [switch]$UseInstalledExe,
    # Optional short-circuit for -UseInstalledExe: the directory the installer
    # wrote the exe into (or the exe itself). When absent the standard NSIS
    # locations are probed in order.
    [string]$InstallRoot = $null,
    [ValidateSet("dev", "ci")]
    [string]$Profile = "dev"
)

$ErrorActionPreference = "Stop"

# ---------------------------------------------------------------------------
# Summary accounting + reporting invariants (Get-SmokeSummary / Write-SmokeSummary).
# Dot-sourced rather than inlined so the tally can be unit-tested without booting
# a runner -- see scripts/tests/test-smoke-summary.ps1. $PSScriptRoot, not a
# relative path: CI invokes this as `powershell -File scripts/contract-smoke.ps1`
# from the repo root, dev runs it from elsewhere.
$SmokeSummaryLib = Join-Path $PSScriptRoot "lib/smoke-summary.ps1"
if (-not (Test-Path $SmokeSummaryLib)) {
    Write-Host "ERROR: missing $SmokeSummaryLib -- contract-smoke cannot report its own results." -ForegroundColor Red
    exit 1
}
. $SmokeSummaryLib

# Connection-retry policy for probes (Invoke-Probe / Reset-ProbeRetryBudget).
# Dot-sourced for the same reason as the summary lib: so the retry decisions can
# be unit-tested without booting a runner or opening a socket -- see
# scripts/tests/test-probe-retry.ps1.
$ProbeRetryLib = Join-Path $PSScriptRoot "lib/probe-retry.ps1"
if (-not (Test-Path $ProbeRetryLib)) {
    Write-Host "ERROR: missing $ProbeRetryLib -- contract-smoke cannot probe reliably." -ForegroundColor Red
    exit 1
}
. $ProbeRetryLib
Reset-ProbeRetryBudget

# Probe 2b's verdict logic (per-action `effect` round-trip). Same split, and the
# same reason, as the summary lib above: everything that touches a live runner
# can only run on a supervisor box under the Windows-gated CI lane, so the
# DECISION lives in a pure function that scripts/tests/test-effect-probe.ps1
# drives through every red it is supposed to produce.
$EffectProbeLib = Join-Path $PSScriptRoot "lib/effect-probe.ps1"
if (-not (Test-Path $EffectProbeLib)) {
    Write-Host "ERROR: missing $EffectProbeLib -- contract-smoke cannot evaluate the effect probe." -ForegroundColor Red
    exit 1
}
. $EffectProbeLib

# Probe 6's verdicts (component captures, component baselines,
# `matches_isolated_render`, the capture relay, their origin guard) and the stub
# SDK app its relay cases dispatch to. Mutation-tested by
# scripts/tests/test-component-capture-probe.ps1.
$ComponentCaptureProbeLib = Join-Path $PSScriptRoot "lib/component-capture-probe.ps1"
if (-not (Test-Path $ComponentCaptureProbeLib)) {
    Write-Host "ERROR: missing $ComponentCaptureProbeLib -- contract-smoke cannot evaluate the component-capture probe." -ForegroundColor Red
    exit 1
}
. $ComponentCaptureProbeLib

# ---------------------------------------------------------------------------
# Installed-exe locator (published-build parity leg).
#
# Extracted to scripts/lib/installed-runner.ps1 so the Phase 5 manifest
# comparator (scripts/published-parity.ps1) locates the published artifact by
# EXACTLY the same rules -- including the "never fall back to the dev binary"
# property, which is only a guarantee if every parity leg shares one
# implementation of it. Read that file for the full reasoning.
$InstalledRunnerLib = Join-Path $PSScriptRoot "lib/installed-runner.ps1"
if (-not (Test-Path $InstalledRunnerLib)) {
    Write-Host "ERROR: missing $InstalledRunnerLib -- contract-smoke cannot locate an installed exe." -ForegroundColor Red
    exit 1
}
. $InstalledRunnerLib

# ConvertFrom-ParityProcStat: the /proc/<pid>/stat parser Stop-ProcessTree uses
# on Linux, shared with published-parity.ps1 so both harnesses read the process
# table the same way.
$ParityDiffLib = Join-Path $PSScriptRoot "lib/parity-diff.ps1"
if (-not (Test-Path $ParityDiffLib)) {
    Write-Host "ERROR: missing $ParityDiffLib -- contract-smoke cannot walk the Linux process table." -ForegroundColor Red
    exit 1
}
. $ParityDiffLib

# ---------------------------------------------------------------------------
# Resolve the exe under test, BEFORE anything boots.
#   -UseInstalledExe : locate the published install (never a fallback).
#   -DirectExe       : an explicit path (the dev leg passes target/debug/...).
#   neither          : supervisor mode.
# ---------------------------------------------------------------------------
if ($UseInstalledExe) {
    if ($DirectExe) {
        Write-Host "ERROR: -UseInstalledExe and -DirectExe are mutually exclusive." -ForegroundColor Red
        Write-Host "       -UseInstalledExe LOCATES the published artifact; -DirectExe names an exe." -ForegroundColor Red
        exit 1
    }
    try {
        $DirectExe = Find-InstalledRunnerExe -InstallRoot $InstallRoot
        # On Linux an unpacked AppImage is LAUNCHED through its AppRun, the way
        # a user's launch is; the located binary is still the one the guard
        # checked (lib/installed-runner.ps1 Get-PublishedLinuxLaunchPath).
        if ($IsLinux) { $DirectExe = Get-PublishedLinuxLaunchPath -BinaryPath $DirectExe }
    } catch {
        Write-Host "ERROR: $($_.Exception.Message)" -ForegroundColor Red
        exit 1
    }
    Write-Host "Installed runner exe located: $DirectExe"
} elseif ($InstallRoot) {
    Write-Host "ERROR: -InstallRoot applies only with -UseInstalledExe." -ForegroundColor Red
    exit 1
}

# ---------------------------------------------------------------------------
# Resolve + validate $SdkTypesPath BEFORE anything boots.
#
# Two failures used to surface late and badly:
#
#   1. A missing file blew up inside Parse-UiBridgeRoutes with whatever
#      Get-Content raised. A harness whose OWN configuration is wrong has to say
#      so in its own voice, not hand back a parser stack trace.
#   2. The $PSScriptRoot-derived default silently applied to an exe that has
#      nothing to do with this checkout (see the header). For any exe resolving
#      OUTSIDE this checkout -- always the case for -UseInstalledExe --
#      -SdkTypesPath is now REQUIRED rather than guessed.
#
# Neither check can newly fail an existing green path: supervisor mode runs from
# a checkout, and the dev leg's exe (target/debug/...) is inside it.
# ---------------------------------------------------------------------------
$RepoRoot = (Get-Item $PSScriptRoot).Parent.FullName

if ($DirectExe -and -not $PSBoundParameters.ContainsKey('SdkTypesPath')) {
    $exeFull = $null
    try { $exeFull = (Resolve-Path -LiteralPath $DirectExe -ErrorAction Stop).Path } catch { $exeFull = $null }
    # An exe path that does not resolve at all is NOT this check's business --
    # defer to the "-DirectExe path not found" error further down, which names
    # the real problem.
    if ($exeFull) {
        $rootPrefix = $RepoRoot.TrimEnd('\', '/') + [System.IO.Path]::DirectorySeparatorChar
        if (-not $exeFull.StartsWith($rootPrefix, [System.StringComparison]::OrdinalIgnoreCase)) {
            Write-Host "ERROR: -SdkTypesPath is required when the exe under test lives outside this checkout." -ForegroundColor Red
            Write-Host "       exe:      $exeFull" -ForegroundColor Red
            Write-Host "       checkout: $RepoRoot" -ForegroundColor Red
            Write-Host "" -ForegroundColor Red
            Write-Host "       The default is derived from this SCRIPT's location, not from the exe's," -ForegroundColor Red
            Write-Host "       so relying on it here would pair an out-of-tree binary with whatever SDK" -ForegroundColor Red
            Write-Host "       types happen to sit beside the script -- right only by accident." -ForegroundColor Red
            Write-Host "       Pass it explicitly, e.g." -ForegroundColor Red
            Write-Host "         -SdkTypesPath ../ui-bridge/packages/ui-bridge/src/server/types.ts" -ForegroundColor Red
            exit 1
        }
    }
}

$sdkResolved = $null
try { $sdkResolved = (Resolve-Path -LiteralPath $SdkTypesPath -ErrorAction Stop).Path } catch { $sdkResolved = $null }
if (-not $sdkResolved) {
    # Best-effort absolute rendering so the message names a path the operator can
    # actually go look at, not the relative fragment they typed.
    $shown = $SdkTypesPath
    try {
        if (-not [System.IO.Path]::IsPathRooted($SdkTypesPath)) {
            $shown = [System.IO.Path]::GetFullPath((Join-Path (Get-Location).Path $SdkTypesPath))
        }
    } catch { $shown = $SdkTypesPath }

    $origin = if ($PSBoundParameters.ContainsKey('SdkTypesPath')) {
        "the -SdkTypesPath argument"
    } elseif ($env:QONTINUI_ROOT) {
        "the default, derived from `$env:QONTINUI_ROOT = $($env:QONTINUI_ROOT)"
    } else {
        "the default, derived from this script's location ($PSScriptRoot)"
    }

    Write-Host "ERROR: SDK types file not found -- contract-smoke cannot parse UI_BRIDGE_ROUTES." -ForegroundColor Red
    Write-Host "       looked for: $shown" -ForegroundColor Red
    Write-Host "       as given:   $SdkTypesPath" -ForegroundColor Red
    Write-Host "       source:     $origin" -ForegroundColor Red
    Write-Host "       cwd:        $((Get-Location).Path)" -ForegroundColor Red
    Write-Host "" -ForegroundColor Red
    Write-Host "       Fix by pointing -SdkTypesPath at the ui-bridge SDK's types.ts, e.g." -ForegroundColor Red
    Write-Host "         -SdkTypesPath ../ui-bridge/packages/ui-bridge/src/server/types.ts" -ForegroundColor Red
    Write-Host "       or by setting `$env:QONTINUI_ROOT to the workspace root holding ui-bridge/." -ForegroundColor Red
    exit 1
}
$SdkTypesPath = $sdkResolved

# ---------------------------------------------------------------------------
# Routes that need a real WS-transport setup, live UI state, or otherwise
# can't be smoke-tested with placeholder fixtures. SKIP_ROUTES is keyed by
# "<METHOD> <PATH>" exactly as it appears in UI_BRIDGE_ROUTES.
# ---------------------------------------------------------------------------
$SKIP_ROUTES = @{
    # Headless spawn requires the optional @qontinui/ui-bridge-headless peer
    # dep + ENABLE_HEADLESS_SPAWN=1; expected 503 on a stock runner.
    "POST /control/sdk/spawn-headless"       = "headless spawn gated behind feature flag (503 expected)"
    # Heartbeat is push-only from a paired SDK; a bare POST has no semantics
    # to assert against.
    "POST /heartbeat"                        = "push-only from SDK; no assertable response"
    # snapshot capture writes a file to user-data dir; not safe to spam in CI.
    "POST /render-log/snapshot"              = "writes to user-data dir; not idempotent"
    # Workflows by id need a real workflow registered first.
    "POST /control/workflow/:id/run"         = "needs a registered workflow id"
    "GET /control/workflow/:runId/status"    = "needs a real run id from a prior /run call"
    # vision/raw is intentionally invisible without QONTINUI_VISION_RAW=1
    # (Phase 2 of the UI Bridge vision-pipeline plan): it 404s by design so a
    # caller can't tell whether the route exists. Treating 404 as a route-not-
    # registered failure would be a false positive.
    "POST /vision/raw"                       = "gated behind QONTINUI_VISION_RAW=1 env var; 404 is intentional"
}

# ---------------------------------------------------------------------------
# Routes the PINNED SDK declares whose runner handlers are on an open PR, not
# on main -- the SDK is ahead of the runner. Keyed by "<METHOD> <PATH>" exactly
# as it appears in UI_BRIDGE_ROUTES. Unlike $SKIP_ROUTES, an entry here EXPIRES
# on its own: only the router fallback's answer for one of these routes is a
# SKIP carrying its reason, and ANY other answer is a FAIL. The fallback is
# recognised by its own signature, never by the bare fact of a 404:
# `not_found_handler` in src-tauri/src/mcp_api/serve.rs answers every unmatched route
# with a JSON 404 whose error starts with "No route for <METHOD> <path>"
# (`not_found_message`), so a 404 carrying that error for the request the probe
# sent is a SKIP. A 404 a landed handler answers itself is a FAIL: the entry is
# stale -- delete it. A 404 with no readable body, or with a body that is not a
# JSON envelope with a string error, is a FAIL too, because it is never the
# fallback's: `envelope_rewrite_middleware` in src-tauri/src/mcp/envelope.rs
# gives every 4xx/5xx with an empty, missing or text/plain Content-Type a JSON
# envelope, and the fallback always answers JSON. Such a body means either the
# probe lost it or a handler sent it, and an unknown verdict must not keep an
# entry alive. This is the twin of
# `sdk_only_baseline` in src-tauri/src/mcp/ui_bridge/mod.rs, which fails the
# same way when its entry goes stale. An entry that could never
# expire -- one also in $SKIP_ROUTES (checked first), or one the pinned SDK no
# longer declares -- is refused before any probe, -DryRun included.
# ---------------------------------------------------------------------------
$SDK_AHEAD_ROUTES = @{}

# ---------------------------------------------------------------------------
# Routes whose handler can legitimately exceed the default 10s probe timeout.
# vision/extract (PaddleOCR) and vision/describe (VLM) load a cold model via
# llama-swap on first request -- and llama-swap UNLOADS one model to load the
# other, so describe can pay a full swap+load even right after extract ran;
# 300s covers the worst observed cold swap. /control/specs is a disk scan
# that can exceed 10s on a cold FS cache (fresh exe dir + Defender pass).
# Keyed by "<METHOD> <PATH>" exactly as it appears in UI_BRIDGE_ROUTES.
# ---------------------------------------------------------------------------
$SLOW_ROUTES = @{
    "POST /vision/extract"  = 300
    "POST /vision/describe" = 300
    "GET /control/specs"    = 60
}

# ---------------------------------------------------------------------------
# Accepted status codes. The smoke asserts "the route is registered AND its
# handler ran", so a 2xx passes and so does a 4xx that is the handler's own
# validation rejecting our placeholder fixture (400/405/409/415/422).
# EVERYTHING ELSE IS A FAIL -- notably every 5xx (the handler is registered but
# broken) and 401/403 (registered but gated). The rule this replaces was
# "anything that is not 404 passes", which recorded 500 / 401 / 503 as PASS and
# made the gate structurally incapable of seeing a broken-but-registered route.
# 404 is deliberately NOT listed here: it keeps its own body-aware classifier
# in the route loop (route-matched-but-resource-missing vs unregistered).
# ---------------------------------------------------------------------------
$DEFAULT_OK_STATUS = @(200, 201, 202, 204, 400, 405, 409, 415, 422)

# Per-route overrides for routes whose CORRECT smoke response falls outside the
# default set. Keyed by "<METHOD> <PATH>" exactly as it appears in
# UI_BRIDGE_ROUTES; the value REPLACES the default set for that route (it does
# not extend it). Add an entry here -- with a reason -- rather than widening
# $DEFAULT_OK_STATUS, so one route's quirk can never silently green-light every
# other route. A route that cannot be probed at all belongs in $SKIP_ROUTES.
$EXPECTED_STATUS = @{
}

# ---------------------------------------------------------------------------
# -Profile ci skip set. EXACTLY the two model-loading routes: extract loads
# PaddleOCR and describe loads a VLM, both via llama-swap -- which does not run
# in CI. Their shape contracts are covered by the non-model probes; the model
# paths stay in the dev profile. Skipped loudly (no silent caps).
# ---------------------------------------------------------------------------
$CI_PROFILE_SKIP = @{
    "POST /vision/extract"  = "model routes - no llama-swap in CI"
    "POST /vision/describe" = "model routes - no llama-swap in CI"
}
if ($Profile -eq "ci") {
    foreach ($k in $CI_PROFILE_SKIP.Keys) {
        $SKIP_ROUTES[$k] = $CI_PROFILE_SKIP[$k]
    }
}

# ---------------------------------------------------------------------------
# Per-route fixture bodies. For routes with bodyRequired: true we send a
# minimal valid-shape body where one is needed to exercise the parser; for
# the rest, an empty {} is fine -- we only assert "route is registered and its
# handler ran", i.e. the status lands in $DEFAULT_OK_STATUS (validation 4xx
# counts as PASS; 5xx / auth statuses do not).
# ---------------------------------------------------------------------------
$BODY_FIXTURES = @{
    "POST /control/element/:id/action"        = '{"action":"click"}'
    "POST /control/element/:id/expect"        = '{"state":"visible","timeoutMs":200,"pollMs":50}'
    "POST /control/elements/rank"             = '{"ids":[]}'
    "POST /control/component/:id/action/:actionId" = '{}'
    "POST /control/find"                      = '{"query":"smoke"}'
    "POST /control/discover"                  = '{"query":"smoke"}'
    "POST /ai/search"                         = '{"query":"smoke"}'
    "POST /ai/find"                           = '{"query":"smoke"}'
    "POST /ai/execute"                        = '{"intent":"smoke"}'
    "POST /ai/assert"                         = '{"assertion":"smoke"}'
    "POST /ai/assert/batch"                   = '{"assertions":[]}'
    "POST /ai/assert-batch"                   = '{"assertions":[]}'
    "POST /ai/semantic-search"                = '{"query":"smoke"}'
    "POST /ai/execute-with-diff"              = '{"intent":"smoke"}'
    "POST /ai/wait-for-change"                = '{"timeoutMs":100}'
    "POST /ai/scoped-diff"                    = '{"scope":"page"}'
    "POST /ai/summarize-diff"                 = '{"diff":{}}'
    "POST /ai/intents/execute"                = '{"intent":"smoke"}'
    "POST /ai/intents/find"                   = '{"query":"smoke"}'
    "POST /ai/intents/register"               = '{"name":"smoke","steps":[]}'
    "POST /ai/intents/execute-from-query"     = '{"query":"smoke"}'
    "POST /ai/recovery/attempt"               = '{"context":{}}'
    "POST /ai/analyze/cross-app-compare"      = '{"sources":[]}'
    "POST /control/page/navigate"             = '{"url":"about:blank"}'
    "POST /control/page/evaluate"             = '{"expression":"1+1"}'
    "POST /control/page/scroll"               = '{"x":0,"y":0}'
    "POST /control/clipboard/write"           = '{"text":"smoke"}'
    "POST /annotations/import"                = '{"annotations":[]}'
    "PUT /annotations/:id"                    = '{"value":"smoke"}'
    "POST /control/annotation/:id"            = '{"value":"smoke"}'
    "PUT /control/annotation/:id"             = '{"value":"smoke"}'
    "POST /control/annotations/import"        = '{"annotations":[]}'
    "POST /control/error-baselines/capture"   = '{"name":"smoke"}'
    "POST /control/error-baselines/compare"   = '{"name":"smoke"}'
    "POST /design/element/:id/state-styles"   = '{"states":[]}'
    # `{}` takes the default viewports. An empty `viewports` list is refused by
    # ui-bridge's shared design runtime with INVALID_REQUEST (HTTP 400), so it
    # would probe only the refusal.
    "POST /design/responsive"                 = '{}'
    "POST /control/viewport-constraints"      = '{"width":1024,"height":768}'
    "POST /design/style-guide/load"           = '{"guide":{}}'
    "POST /design/style-guide/infer"          = '{}'
    "POST /design/tokens/drift"               = '{"customProperties":{"--smoke":"1px"}}'
    "POST /design/compare"                    = '{"reference":{"snapshot":[]},"target":{"live":{}}}'
    "POST /design/style-fingerprint"          = '{"side":{"live":{}}}'
    "POST /control/fill"                      = '{"fields":{}}'
    "POST /control/forms/diff"                = '{}'
    "POST /control/clipboard"                 = '{"text":"smoke"}'
    "POST /control/network-requests/wait"     = '{"timeoutMs":100}'
    "POST /control/wait-for-targets"          = '{"targets":[]}'
    "POST /ai/bookmarks"                      = '{"name":"smoke"}'
    "POST /ai/wait-for-element-condition"     = '{"id":"dummy-id","condition":"visible","timeoutMs":100}'
    "POST /ai/wait-for-element"               = '{"id":"dummy-id","timeoutMs":100}'
    # The handler reads `actions`, not `steps`. Probed with `{"steps":[]}` this
    # route matched no key at all and -- because the array was read with
    # `unwrap_or_default()` -- returned 200 having executed NOTHING, so the
    # probe exercised no code past the request decode while the endpoint was
    # outright broken (every "action" step failed on an `id`/`elementId`
    # mismatch until #1160). An EMPTY array is equally vacuous, so the fix is
    # not just the key: a one-step body drives the real per-step dispatch loop,
    # which is what turns a 5xx in that loop (a FAIL under $DEFAULT_OK_STATUS)
    # into something this probe can see at all. The step itself fails --
    # `dummy-id` is not registered -- and the handler still answers 200, which
    # is the pass condition here.
    #
    # A `componentAction` step rides in the same body, after the element step,
    # which is why `stop_on_error` is false: the dummy element's failure must not
    # end the loop before the second step runs. The twin answered that step
    # `Unknown step type: componentAction` INSIDE a 200, so this status-only walk
    # could not tell a recognised step from an unrecognised one; Probe 5 below
    # reads the step's own answer.
    "POST /control/batch-execute"             = '{"actions":[{"type":"action","elementId":"dummy-id","action":"click"},{"type":"componentAction","componentId":"dummy-component","actionId":"dummy-action"}],"stop_on_error":false}'
    "POST /control/page/click-by-text"        = '{"text":"smoke"}'
    "POST /control/page/click-by-selector"    = '{"selector":"#smoke"}'
    "POST /control/page/type-into"            = '{"selector":"#smoke","text":"x"}'
    "POST /control/page/read-value"           = '{"selector":"#smoke"}'
    "POST /control/page/find-by-text"         = '{"text":"smoke"}'
    "POST /control/page/navigate-to"          = '{"route":"/"}'
    # F13 is inside the grammar's F1-F24 range, so this exercises the combo
    # parser AND the live dispatch -- but the runner binds no F13 shortcut, so
    # unlike "Escape" it cannot close a panel out from under another probe.
    # Without a fixture this route was probed with {} and passed on the
    # validation 400, proving only that it was registered.
    "POST /control/page/send-keys"            = '{"keys":"F13"}'
    "POST /control/states/find-path"          = '{"to":"smoke"}'
    "POST /control/states/navigate"           = '{"to":"smoke"}'
}

# ---------------------------------------------------------------------------
# Route parser -- UI_BRIDGE_ROUTES is a TS literal. Regex over the file is
# the same trick the runner's manifest_drift_tests uses for the .route()
# scrape. Captures method + path; ignores handler/params/bodyRequired since
# we re-derive bodyRequired from BODY_FIXTURES presence.
# ---------------------------------------------------------------------------
function Parse-UiBridgeRoutes {
    param([string]$Path)

    if (-not (Test-Path $Path)) {
        throw "SDK types file not found: $Path"
    }

    $text = Get-Content -Raw -Path $Path
    $startMarker = "UI_BRIDGE_ROUTES: RouteDefinition[] = ["
    $start = $text.IndexOf($startMarker)
    if ($start -lt 0) { throw "Could not find UI_BRIDGE_ROUTES literal in $Path" }
    $tail = $text.Substring($start)
    $end = $tail.IndexOf("];")
    if ($end -lt 0) { throw "Could not find UI_BRIDGE_ROUTES terminator" }
    $body = $tail.Substring(0, $end)

    $routes = @()
    $rx = [regex]"method:\s*'([^']+)',\s*path:\s*'([^']+)'(?:[^{}]*?bodyRequired:\s*(true|false))?"
    foreach ($m in $rx.Matches($body)) {
        $method = $m.Groups[1].Value
        $path = $m.Groups[2].Value
        $bodyRequired = ($m.Groups[3].Value -eq "true")
        $routes += [PSCustomObject]@{
            Method       = $method
            Path         = $path
            BodyRequired = $bodyRequired
            Key          = "$method $path"
        }
    }
    return ,$routes
}

# ---------------------------------------------------------------------------
# Substitute :param placeholders with dummy values so every URL is
# well-formed. The smoke pass only confirms the route is registered;
# 404-on-resource is fine for params, 404-on-route is the bug we're hunting.
# ---------------------------------------------------------------------------
function Substitute-Params {
    param([string]$Path)
    return ($Path -replace ":[A-Za-z]+", "dummy-id")
}

# ---------------------------------------------------------------------------
# HTTP helper -- returns ($status:int, $bodyText:string). Never throws on
# 4xx/5xx; only catches connection-level errors.
#
# This is ONE attempt, and nothing calls it directly. Callers use Invoke-Probe
# from lib/probe-retry.ps1, which wraps this with the retry that stops a dropped
# keep-alive from failing the whole job; its default -Prober lands back here.
#
# THIRD TUPLE ELEMENT: the failure KIND, and why it has to exist.
# Status 0 is an overloaded sentinel -- it means "no HTTP response", which covers
# BOTH a connection that broke before delivery AND a request the server received
# and was simply too slow to answer. Verified on 5.1.26100 against a listener
# that accepts a POST and never replies: WebException.Status = Timeout with a
# NULL Response, i.e. byte-identical to a dropped keep-alive at this layer.
#
# Retrying the second kind would launder a real failure into a pass: a handler
# that is slow cold and fast warm would FAIL then PASS. That is the precise bug
# class this suite exists to catch, and SLOW_ROUTES plus the warm-up block below
# exist because cold-vs-warm variance on these routes is observed, not theoretical.
#
# So classify at the source, where the exception is still in hand:
#   ""          a real HTTP response (any status) -- never retried
#   "timeout"   delivered, answered too slowly    -- never retried
#   "transport" the connection broke              -- retryable
#
# Read the .Status ENUM, never the message: this box renders it as
# "Timeout fuer Vorgang ueberschritten", so text matching is locale-dependent
# and would silently stop discriminating on a non-English runner.
# Callers that only index [0]/[1] are unaffected.
# ---------------------------------------------------------------------------
function Invoke-ProbeOnce {
    param(
        [string]$Method,
        [string]$Url,
        [string]$Body = $null,
        [int]$TimeoutSec = 10,
        [hashtable]$Headers = $null
    )
    try {
        $params = @{
            Uri             = $Url
            Method          = $Method
            UseBasicParsing = $true
            TimeoutSec      = $TimeoutSec
            ErrorAction     = "Stop"
        }
        if ($Headers) { $params.Headers = $Headers }
        if ($Body) {
            $params.ContentType = "application/json"
            $params.Body        = $Body
        } elseif ($Method -in @("POST", "PUT", "PATCH")) {
            $params.ContentType = "application/json"
            $params.Body        = "{}"
        }
        $resp = Invoke-WebRequest @params
        return @($resp.StatusCode, $resp.Content, "")
    } catch [System.Net.WebException] {
        # Pull HTTP status + body off non-success responses. PS 5.1 gotcha:
        # Invoke-WebRequest has already consumed the error response stream,
        # so GetResponseStream() reads back "" (position at END). The body
        # lives in ErrorDetails.Message; rewinding the seekable stream is
        # the fallback.
        $r = $_.Exception.Response
        if ($r) {
            $status = [int]$r.StatusCode
            $body = $_.ErrorDetails.Message
            if (-not $body) {
                $stream = $r.GetResponseStream()
                if ($stream -and $stream.CanSeek) {
                    $stream.Position = 0
                    $reader = New-Object System.IO.StreamReader($stream)
                    $body = $reader.ReadToEnd()
                }
            }
            if (-not $body) { $body = "" }
            return @($status, $body, "")
        }
        # No Response: connection-level. Timeout and RequestCanceled mean the
        # request WAS delivered, so they are not retryable.
        $kind = "transport"
        if ($_.Exception.Status -eq [System.Net.WebExceptionStatus]::Timeout -or
            $_.Exception.Status -eq [System.Net.WebExceptionStatus]::RequestCanceled) {
            $kind = "timeout"
        }
        return @(0, $_.Exception.Message, $kind)
    } catch {
        # PS 7+ throws Microsoft.PowerShell.Commands.HttpResponseException
        $r = $_.Exception.Response
        if ($r) {
            $status = [int]$r.StatusCode
            try {
                $body = $_.ErrorDetails.Message
            } catch {
                $body = ""
            }
            return @($status, $body, "")
        }
        # PS 7 surfaces a timeout as TaskCanceled/OperationCanceled rather than a
        # WebException, so walk the inner chain instead of reading .Status.
        $kind = "transport"
        $e = $_.Exception
        while ($e) {
            $n = $e.GetType().Name
            if ($n -eq "TaskCanceledException" -or $n -eq "OperationCanceledException" -or $n -eq "TimeoutException") {
                $kind = "timeout"
                break
            }
            $e = $e.InnerException
        }
        return @(0, $_.Exception.Message, $kind)
    }
}

# ---------------------------------------------------------------------------
# Pretty result emitters. Tab-aligned columns: STATUS METHOD PATH DETAIL.
# ---------------------------------------------------------------------------
$results = New-Object System.Collections.Generic.List[Object]
function Record {
    param([string]$Status, [string]$Method, [string]$Path, [string]$Detail)
    $results.Add([PSCustomObject]@{
        Status = $Status; Method = $Method; Path = $Path; Detail = $Detail
    })
    $methodPad = $Method.PadRight(6)
    $pathPad = $Path
    if ($pathPad.Length -lt 50) { $pathPad = $pathPad.PadRight(50) }
    Write-Host ("{0}  {1}  {2}  {3}" -f $Status.PadRight(4), $methodPad, $pathPad, $Detail)
}

# ---------------------------------------------------------------------------
# -DirectExe helpers: free-port picker + isolated secondary-instance launch.
# Env surface mirrors instance_manager.rs:351-357 + the supervisor's exe-mode
# spawn (process/manager.rs:1459-1546): QONTINUI_PORT, QONTINUI_INSTANCE_NAME,
# QONTINUI_PRIMARY_PORT, isolated config/secure-storage/WebView2 temp dirs,
# keychain disabled, CLAUDECODE removed.
# ---------------------------------------------------------------------------
function Get-FreePort {
    param([int]$Start = 9877)
    for ($p = $Start; $p -lt ($Start + 200); $p++) {
        $inUse = $false
        try {
            $listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Loopback, $p)
            $listener.Start()
            $listener.Stop()
        } catch {
            $inUse = $true
        }
        if (-not $inUse) { return $p }
    }
    throw "Could not find a free port in [$Start, $($Start + 200))"
}

function Start-DirectRunner {
    param([string]$ExePath, [int]$Port)

    # -LiteralPath, not -Path: the published exe is "qontinui-runner.exe" and
    # lives under "...\Qontinui Runner\". A space is harmless to -Path, but the
    # install dir is user-controlled and a wildcard metacharacter ([ ] ? *) in
    # it would silently make -Path glob instead of address one file.
    $resolved = (Resolve-Path -LiteralPath $ExePath -ErrorAction Stop).Path
    $instanceName = "test-$Port"

    # Fresh temp dirs so CI never touches %APPDATA% / a real WebView2 profile.
    $tmpRoot = Join-Path ([System.IO.Path]::GetTempPath()) ("contract-smoke-" + $instanceName + "-" + [System.Guid]::NewGuid().ToString("N").Substring(0, 8))
    $configDir = Join-Path $tmpRoot "config"
    $webviewDir = Join-Path $tmpRoot "webview2"
    $logDir = Join-Path $tmpRoot "logs"
    New-Item -ItemType Directory -Force -Path $configDir  | Out-Null
    New-Item -ItemType Directory -Force -Path $webviewDir | Out-Null
    New-Item -ItemType Directory -Force -Path $logDir     | Out-Null
    # Per-leg embedded-PostgreSQL root: without it the runner provisions or
    # ATTACHES to the machine-shared cluster under dirs::data_local_dir(), and a
    # second leg on the same box would read the first leg's database --
    # published-parity.ps1's Start-ParityRunner records the measured incident.
    $pgDir = Join-Path $tmpRoot "embedded-pg"
    New-Item -ItemType Directory -Force -Path $pgDir      | Out-Null

    # Capture the runner's own stdout/stderr so an early hard-exit isn't a
    # black box. Start-Process needs distinct files for each stream.
    $stdoutFile = Join-Path $tmpRoot "runner-stdout.log"
    $stderrFile = Join-Path $tmpRoot "runner-stderr.log"

    # Env table (verified against the two authoritative spawners). Set on the
    # current process env so Start-Process inherits it, snapshot+restore around
    # the launch so we don't pollute the rest of the script's env.
    $prev = @{}
    $toSet = @{
        "QONTINUI_PORT"               = "$Port"
        "QONTINUI_INSTANCE_NAME"      = $instanceName
        "QONTINUI_PRIMARY_PORT"       = "$Port"   # self -- no primary in CI
        "QONTINUI_CONFIG_DIR"         = $configDir
        "QONTINUI_SECURE_STORAGE_DIR" = $configDir
        "WEBVIEW2_USER_DATA_FOLDER"   = $webviewDir
        "QONTINUI_DISABLE_KEYCHAIN"   = "1"
        # ~/.qontinui inside our temp tree as well: the runner writes its
        # loopback key and breadcrumbs under qontinui_dir() (ambient.rs, which
        # honours QONTINUI_HOME), and on a persistent self-hosted account those
        # files would otherwise outlive this job in the real profile.
        "QONTINUI_HOME"               = (Join-Path $tmpRoot "home")
        # Pin the runner's startup-panic log into our temp tree. The runner
        # writes <QONTINUI_RUNNER_LOG_DIR>/runner-panic.log on any early-init
        # panic (startup_panic.rs); an exit code 2 is *defined* as a panic
        # caught by main()'s catch_unwind (main.rs:272-276). Without this the
        # log lands in %LOCALAPPDATA%\qontinui-runner\dev-logs -- outside the
        # temp dir we dump on failure -- so the crash cause stays invisible.
        "QONTINUI_RUNNER_LOG_DIR"     = $logDir
        "QONTINUI_EMBEDDED_PG_DIR"    = $pgDir
    }
    # WEBVIEW2_USER_DATA_FOLDER isolates nothing on Linux: WebKitGTK and every
    # dirs::data_local_dir()/cache_dir()/config_dir() path resolve under XDG, so
    # each leg gets its own data, cache and config homes there. (config_dir()
    # call sites such as claude_accounts.rs ignore QONTINUI_CONFIG_DIR.)
    if ($IsLinux) {
        $toSet["XDG_CONFIG_HOME"] = (Join-Path $tmpRoot "xdg-config")
        New-Item -ItemType Directory -Force -Path $toSet["XDG_CONFIG_HOME"] | Out-Null
        $toSet["XDG_DATA_HOME"] = (Join-Path $tmpRoot "xdg-data")
        $toSet["XDG_CACHE_HOME"] = (Join-Path $tmpRoot "xdg-cache")
        New-Item -ItemType Directory -Force -Path $toSet["XDG_DATA_HOME"]  | Out-Null
        New-Item -ItemType Directory -Force -Path $toSet["XDG_CACHE_HOME"] | Out-Null
    }
    foreach ($k in $toSet.Keys) {
        $prev[$k] = [System.Environment]::GetEnvironmentVariable($k, "Process")
        [System.Environment]::SetEnvironmentVariable($k, $toSet[$k], "Process")
    }
    # CLAUDECODE removed -- both spawners strip it so the embedded Claude CLI can start.
    $prev["CLAUDECODE"] = [System.Environment]::GetEnvironmentVariable("CLAUDECODE", "Process")
    [System.Environment]::SetEnvironmentVariable("CLAUDECODE", $null, "Process")

    Write-Host "Launching direct-exe runner '$instanceName' on port $Port"
    Write-Host "  exe:     $resolved"
    Write-Host "  config:  $configDir"
    Write-Host "  webview: $webviewDir"
    Write-Host "  logs:    $logDir"
    Write-Host "  stdout:  $stdoutFile"
    Write-Host "  stderr:  $stderrFile"
    try {
        $proc = Start-Process -FilePath $resolved -PassThru -WorkingDirectory $tmpRoot `
            -RedirectStandardOutput $stdoutFile -RedirectStandardError $stderrFile
    } finally {
        # Restore env regardless of launch outcome.
        foreach ($k in $prev.Keys) {
            [System.Environment]::SetEnvironmentVariable($k, $prev[$k], "Process")
        }
    }

    return [PSCustomObject]@{
        Process     = $proc
        Port        = $Port
        Id          = $instanceName
        TmpRoot     = $tmpRoot
        LogDir      = $logDir
        StdoutFile  = $stdoutFile
        StderrFile  = $stderrFile
    }
}

# ---------------------------------------------------------------------------
# Kill a process and every descendant of it, children first.
#
# `Stop-Process -Id <parent>` kills ONLY the parent: Windows re-parents the
# survivors to the OS rather than cascading, so the runner's WebView2 host
# processes and embedded CLI outlive the run and keep the temp WebView2 profile
# locked. We therefore walk Win32_Process.ParentProcessId ourselves.
#
# On Linux the same four fields come from /proc/<pid>/stat
# (ConvertFrom-ParityProcStat, lib/parity-diff.ps1), with the kernel's starttime
# standing in for CreationDate. WebKitGTK spawns its web and network processes
# as children of the runner, so the downward walk is needed there too.
#
# The walk is strictly DOWNWARD from $RootPid -- it can never climb to an
# ancestor, which is why this does not use a tree-kill flag (`taskkill /T`):
# on this box a mis-aimed tree kill would take out live editor/agent sessions.
# Two further guards: a visited set (PID reuse can make the parent graph
# cyclic), and a creation-time check so a recycled PID whose process predates
# the root is not adopted into the tree.
# ---------------------------------------------------------------------------
function Stop-ProcessTree {
    param([int]$RootPid)

    if ($IsLinux) {
        $all = @(Get-ChildItem -LiteralPath '/proc' -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -match '^\d+$' } |
            ForEach-Object {
                $line = Get-Content -LiteralPath (Join-Path $_.FullName 'stat') -Raw -ErrorAction SilentlyContinue
                ConvertFrom-ParityProcStat -Line $line
            } |
            Where-Object { $null -ne $_ })
        if ($all.Count -eq 0) {
            Write-Host "  WARNING: read no processes from /proc -- stopping only the root pid $RootPid; its children were NOT walked."
            try { Stop-Process -Id $RootPid -Force -ErrorAction Stop; return 1 } catch { return 0 }
        }
    } else {
        $all = @(Get-CimInstance -ClassName Win32_Process -ErrorAction Stop |
            Select-Object ProcessId, ParentProcessId, Name, CreationDate)
    }

    $root = $all | Where-Object { $_.ProcessId -eq $RootPid } | Select-Object -First 1
    if (-not $root) { return 0 }
    $rootCreated = $root.CreationDate

    $byParent = @{}
    foreach ($p in $all) {
        $ppid = [int]$p.ParentProcessId
        if (-not $byParent.ContainsKey($ppid)) { $byParent[$ppid] = @() }
        $byParent[$ppid] += $p
    }

    # Breadth-first collect of descendants. Ordered deepest-last so the reverse
    # is a safe kill order (a child dies before the parent that supervises it).
    $ordered = New-Object System.Collections.Generic.List[Object]
    $visited = @{ $RootPid = $true }
    $queue = New-Object System.Collections.Generic.Queue[int]
    $queue.Enqueue($RootPid)
    while ($queue.Count -gt 0) {
        $cur = $queue.Dequeue()
        if (-not $byParent.ContainsKey($cur)) { continue }
        foreach ($child in $byParent[$cur]) {
            $cpid = [int]$child.ProcessId
            if ($cpid -le 4) { continue }                 # System / Idle
            if ($cpid -eq $PID) { continue }              # never ourselves
            if ($visited.ContainsKey($cpid)) { continue }
            # PID reuse: a "child" that started before the root is a stale
            # parent-id pointing at a recycled PID, not our process.
            if ($rootCreated -and $child.CreationDate -and $child.CreationDate -lt $rootCreated) { continue }
            $visited[$cpid] = $true
            $ordered.Add($child)
            $queue.Enqueue($cpid)
        }
    }

    $killed = 0
    for ($i = $ordered.Count - 1; $i -ge 0; $i--) {
        $target = $ordered[$i]
        try {
            Stop-Process -Id ([int]$target.ProcessId) -Force -ErrorAction Stop
            $killed++
        } catch {
            # Already gone (it may have died with a sibling) -- not an error.
            Write-Host "  note: could not stop $($target.Name) ($($target.ProcessId)): $($_.Exception.Message)"
        }
    }
    try {
        Stop-Process -Id $RootPid -Force -ErrorAction Stop
        $killed++
    } catch {
        Write-Host "  note: could not stop root pid ${RootPid}: $($_.Exception.Message)"
    }
    return $killed
}

# ---------------------------------------------------------------------------
# Dump everything we captured from a direct-exe runner -- its redirected
# stdout/stderr plus any *.log files the runner wrote under its temp tree
# (notably runner-panic.log, written on an early-init panic / exit code 2).
# Called on early-exit AND on ready-timeout so a CI failure is diagnosable.
# PS 5.1-compatible (no ?., no ternary).
# ---------------------------------------------------------------------------
function Dump-DirectRunnerDiagnostics {
    param($DirectRunner)
    if (-not $DirectRunner) { return }

    Write-Host ""
    Write-Host ("=" * 90)
    Write-Host "DIRECT-EXE RUNNER DIAGNOSTICS"
    Write-Host ("=" * 90)

    function _dumpFile([string]$label, [string]$path) {
        Write-Host ""
        Write-Host "=== $label ($path) ==="
        if ($path -and (Test-Path $path)) {
            $content = Get-Content -Raw -Path $path -ErrorAction SilentlyContinue
            if ($null -ne $content -and $content.Trim().Length -gt 0) {
                Write-Host $content
            } else {
                Write-Host "(empty)"
            }
        } else {
            Write-Host "(file not found)"
        }
    }

    _dumpFile "runner stdout" $DirectRunner.StdoutFile
    _dumpFile "runner stderr" $DirectRunner.StderrFile
    # An EMPTY pair here is expected, not suspicious, on the published leg: a
    # release build carries `#![cfg_attr(not(debug_assertions), windows_subsystem
    # = "windows")]` (src-tauri/src/main.rs:2), so the installed exe is a Windows
    # GUI-subsystem binary with no console attached and writes nothing to the
    # redirected handles. The *.log sweep below (fed by QONTINUI_RUNNER_LOG_DIR)
    # is the diagnostic that survives on that leg. Say so rather than letting a
    # reader take "(empty)" for a runner that produced no output at all.
    Write-Host ""
    Write-Host "NOTE: a release/installed build is windows-subsystem and writes NOTHING to the"
    Write-Host "      two files above. '(empty)' there is expected on the published leg -- read"
    Write-Host "      the *.log sweep below for that build's actual output."

    # Sweep the whole temp tree for *.log files (panic log, any future logs
    # the runner drops under config/log dirs) and dump each in full.
    Write-Host ""
    Write-Host "=== *.log files under $($DirectRunner.TmpRoot) ==="
    $logFiles = @()
    if ($DirectRunner.TmpRoot -and (Test-Path $DirectRunner.TmpRoot)) {
        $logFiles = @(Get-ChildItem -Path $DirectRunner.TmpRoot -Recurse -Filter *.log -File -ErrorAction SilentlyContinue)
    }
    # Exclude the two redirect files we already dumped above.
    $already = @($DirectRunner.StdoutFile, $DirectRunner.StderrFile)
    $logFiles = @($logFiles | Where-Object { $already -notcontains $_.FullName })
    if ($logFiles.Count -eq 0) {
        Write-Host "(no additional *.log files found)"
    } else {
        foreach ($lf in $logFiles) {
            _dumpFile "log file" $lf.FullName
        }
    }
    Write-Host ""
    Write-Host ("=" * 90)
}

function Wait-DirectRunnerReady {
    param([int]$Port, [int]$TimeoutSecs = 180, $Process)
    $healthUrl = "http://localhost:$Port/health"
    # Gate on `uiBridgeIpcObserved`, NOT `frontendReady`.
    #
    # What this smoke needs before it starts walking every UI_BRIDGE_ROUTES
    # entry is proof that a full UI Bridge IPC round-trip has actually
    # completed -- otherwise the first route probes land in the 503
    # transport-failure path and CI goes intermittently red. That is exactly
    # what the one-way latch in `AppState::frontend_ready` measures, and it is
    # the only thing that does.
    #
    # It used to be published as `frontendReady`. As of 2026-08-05 `/health`
    # derives `frontendReady` from the frontend-liveness ladder instead (it now
    # goes true off the self-driving 3s pong loop, with no IPC round-trip
    # involved) and publishes the raw latch under its honest name,
    # `uiBridgeIpcObserved`. Polling `frontendReady` here would return true on
    # the first poll, skip the poke below, and start probing routes before the
    # IPC path was ever exercised.
    #
    # A passive /health poll never drives the round-trip, so once the HTTP shell
    # is responsive we actively poke a cheap UI Bridge route
    # (GET /ui-bridge/control/elements) to force it, then re-check the flag.
    # Both fields live under the `data` envelope in /health.
    $pokeUrl = "http://localhost:$Port/ui-bridge/control/elements"
    $deadline = (Get-Date).AddSeconds($TimeoutSecs)
    Write-Host "Polling $healthUrl for uiBridgeIpcObserved:true (timeout ${TimeoutSecs}s) ..."
    while ((Get-Date) -lt $deadline) {
        if ($Process -and $Process.HasExited) {
            throw "direct-exe runner exited early with code $($Process.ExitCode) before becoming ready"
        }
        $responsive = $false
        try {
            $resp = Invoke-WebRequest -Uri $healthUrl -UseBasicParsing -TimeoutSec 5 -ErrorAction Stop
            if ($resp.StatusCode -eq 200) {
                $h = $null
                try { $h = $resp.Content | ConvertFrom-Json } catch { $h = $null }
                # `uiBridgeIpcObserved` is nested under data. Fall back to the
                # legacy `frontendReady` (top level or under data) so this
                # script still gates correctly against a runner built BEFORE
                # the 2026-08-05 rename, where `frontendReady` still carried
                # the latch.
                $fr = $null
                if ($h) {
                    $respObj = if ($h.PSObject.Properties.Name -contains 'data' -and $h.data) { $h.data } else { $h }
                    if ($respObj.PSObject.Properties.Name -contains 'uiBridgeIpcObserved') {
                        $fr = $respObj.uiBridgeIpcObserved
                    } elseif ($respObj.PSObject.Properties.Name -contains 'frontendReady') {
                        $fr = $respObj.frontendReady
                    } elseif ($h.PSObject.Properties.Name -contains 'frontendReady') {
                        $fr = $h.frontendReady
                    }
                    if ($respObj.PSObject.Properties.Name -contains 'responsive') { $responsive = [bool]$respObj.responsive }
                }
                if ($fr -eq $true) {
                    Write-Host "Runner is ready (UI Bridge IPC round-trip observed)."
                    return
                }
            }
        } catch {
            # connection refused / not-yet-listening -- keep polling.
        }
        # Shell is up but no IPC round-trip has completed yet: poke the UI
        # Bridge to force the first one, which flips the latch.
        if ($responsive) {
            try {
                $null = Invoke-WebRequest -Uri $pokeUrl -UseBasicParsing -TimeoutSec 10 -ErrorAction Stop
            } catch {
                # A non-200 (or even an error envelope) still drove an IPC
                # round-trip, which is all we need; ignore.
            }
        }
        Start-Sleep -Milliseconds 1000
    }
    throw "direct-exe runner did not report uiBridgeIpcObserved:true within ${TimeoutSecs}s"
}

# ---------------------------------------------------------------------------
# Parse routes (always -- needed for both DryRun and live).
# ---------------------------------------------------------------------------
Write-Host "Parsing UI_BRIDGE_ROUTES from $SdkTypesPath ..."
$routes = Parse-UiBridgeRoutes -Path $SdkTypesPath
Write-Host ("Parsed {0} routes." -f $routes.Count)

# An SDK-ahead entry expires only by being probed, so refuse one that never
# would be: a key $SKIP_ROUTES also holds (the CI-profile keys are merged in
# above) is skipped before it is classified, and a key the pinned SDK no longer
# declares is never probed at all.
$routeKeys = @{}
foreach ($r in $routes) { $routeKeys[$r.Key] = $true }
$aheadProblems = @()
foreach ($k in $SDK_AHEAD_ROUTES.Keys) {
    if ($SKIP_ROUTES.ContainsKey($k)) {
        $aheadProblems += "'$k' is also in `$SKIP_ROUTES, which is checked first, so this entry could never expire"
    }
    if (-not $routeKeys.ContainsKey($k)) {
        $aheadProblems += "'$k' is not a route the pinned SDK declares ($SdkTypesPath), so this entry could never expire"
    }
}
if ($aheadProblems.Count -gt 0) {
    Write-Host "ERROR: `$SDK_AHEAD_ROUTES has entries that can never expire:" -ForegroundColor Red
    foreach ($m in $aheadProblems) { Write-Host "       $m" -ForegroundColor Red }
    Write-Host "       Delete the entry from `$SDK_AHEAD_ROUTES (or the key from `$SKIP_ROUTES)." -ForegroundColor Red
    exit 1
}
$aheadMatched = @($routes | Where-Object { $SDK_AHEAD_ROUTES.ContainsKey($_.Key) }).Count

if ($DryRun) {
    foreach ($r in $routes) {
        $skipNote = if ($SKIP_ROUTES.ContainsKey($r.Key)) { " [SKIP: $($SKIP_ROUTES[$r.Key])]" } else { "" }
        $aheadNote = if ($SDK_AHEAD_ROUTES.ContainsKey($r.Key)) { " [SDK-AHEAD: $($SDK_AHEAD_ROUTES[$r.Key])]" } else { "" }
        $bodyNote = if ($r.BodyRequired) { " (body)" } else { "" }
        Write-Host ("  {0,-6}  {1}{2}{3}{4}" -f $r.Method, $r.Path, $bodyNote, $skipNote, $aheadNote)
    }
    Write-Host ""
    Write-Host ("Total: {0} routes, {1} skip, {2} SDK-ahead (skip on the router fallback, fail on any other answer)" -f $routes.Count, $SKIP_ROUTES.Count, $aheadMatched)
    exit 0
}

# ---------------------------------------------------------------------------
# Bring up a runner. Two modes:
#   -DirectExe : Start-Process the exe directly (supervisor-free, CI). Set
#                either by the caller (dev leg) or by -UseInstalledExe's
#                locator above (published leg) -- both land here identically,
#                so the two legs exercise the SAME probe path against
#                different binaries, which is the whole point of the parity gate.
#   default    : spawn via the supervisor (dev).
# Both yield $runnerId / $runnerPort / $runnerBase; DirectExe also sets
# $directRunner (Stop-Process'd in the finally below).
# ---------------------------------------------------------------------------
$directRunner = $null
if ($DirectExe) {
    if (-not (Test-Path -LiteralPath $DirectExe)) {
        Write-Host "ERROR: -DirectExe path not found: $DirectExe" -ForegroundColor Red
        exit 1
    }
    $runnerPort = Get-FreePort -Start 9877
    $directRunner = Start-DirectRunner -ExePath $DirectExe -Port $runnerPort
    $runnerId = $directRunner.Id
    try {
        Wait-DirectRunnerReady -Port $runnerPort -TimeoutSecs $WaitTimeoutSecs -Process $directRunner.Process
    } catch {
        Write-Host "ERROR: $($_.Exception.Message)" -ForegroundColor Red
        # Stop the process FIRST so its redirected stdout/stderr handles are
        # released and fully flushed before we read them back.
        # The whole tree, not just the root: an orphaned WebView/WebKit child
        # would otherwise outlive this leg into the next one.
        if ($directRunner.Process -and -not $directRunner.Process.HasExited) {
            try { $null = Stop-ProcessTree -RootPid $directRunner.Process.Id } catch {
                # The table read failed: never kill LESS than the root.
                try { Stop-Process -Id $directRunner.Process.Id -Force -ErrorAction SilentlyContinue } catch { }
            }
        }
        # Dump captured output + any panic/log files so the failure (early-exit
        # OR ready-timeout) is diagnosable in CI logs instead of a bare
        # "exited early with code N".
        Dump-DirectRunnerDiagnostics -DirectRunner $directRunner
        exit 1
    }
    $runnerBase = "http://localhost:$runnerPort/ui-bridge"
    Write-Host "Direct-exe runner $runnerId on port $runnerPort. Base: $runnerBase"
    Write-Host ""
} else {
    # -----------------------------------------------------------------------
    # Verify supervisor is up.
    # -----------------------------------------------------------------------
    try {
        $h = Invoke-WebRequest "$SupervisorBase/health" -UseBasicParsing -TimeoutSec 5 -ErrorAction Stop
        if ($h.StatusCode -ne 200) {
            Write-Host "ERROR: supervisor /health returned $($h.StatusCode)" -ForegroundColor Red
            exit 1
        }
    } catch {
        Write-Host "ERROR: supervisor not reachable at $SupervisorBase. Start it before running this script." -ForegroundColor Red
        Write-Host "       $($_.Exception.Message)" -ForegroundColor Red
        exit 1
    }

    # -----------------------------------------------------------------------
    # Spawn temp runner.
    # -----------------------------------------------------------------------
    $spawnBody = @{
        requester_id      = "contract-smoke"
        wait              = $true
        wait_timeout_secs = $WaitTimeoutSecs
        rebuild           = [bool]$Rebuild
    } | ConvertTo-Json -Compress

    Write-Host "Spawning temp runner (rebuild=$([bool]$Rebuild)) ..."
    try {
        $spawnResp = Invoke-WebRequest -Uri "$SupervisorBase/runners/spawn-test" `
            -Method POST -ContentType "application/json" -Body $spawnBody `
            -UseBasicParsing -TimeoutSec ($WaitTimeoutSecs + 60) -ErrorAction Stop
    } catch {
        Write-Host "ERROR: spawn-test failed: $($_.Exception.Message)" -ForegroundColor Red
        if ($_.ErrorDetails.Message) { Write-Host $_.ErrorDetails.Message -ForegroundColor Red }
        exit 1
    }

    $spawn = $spawnResp.Content | ConvertFrom-Json
    $runnerId = $spawn.id
    $runnerPort = $spawn.port
    if (-not $runnerId -or -not $runnerPort) {
        Write-Host "ERROR: spawn-test response missing id/port: $($spawnResp.Content)" -ForegroundColor Red
        exit 1
    }
    $runnerBase = "http://localhost:$runnerPort/ui-bridge"
    Write-Host "Spawned runner $runnerId on port $runnerPort. Base: $runnerBase"
    Write-Host ""
}

# ---------------------------------------------------------------------------
# Run all probes inside try/finally so we always stop the runner.
# ---------------------------------------------------------------------------
$exitCode = 0
$stubApp = $null
try {
    # Which build answered: a smoke result is evidence about one binary, and in
    # supervisor mode without -Rebuild that binary is whatever a slot last built.
    $buildRes = Invoke-Probe -Method "GET" -Url (($runnerBase -replace '/ui-bridge$', '') + "/health")
    $buildInfo = ConvertFrom-ProbeBody $buildRes[1]
    if ($buildInfo -and $buildInfo.data) { $buildInfo = $buildInfo.data }
    Write-Host "Runner under test: gitSha=$($buildInfo.gitSha) buildId=$($buildInfo.buildId)"
    Write-Host ""

    # Warm-up: prime the cold OCR/VLM models so the first *measured* slow-route
    # request is warm. Belt-and-suspenders -- the per-route timeout bump alone
    # makes the gate deterministic; warm-up failures are non-fatal. Skipped for
    # any model route that's in SKIP_ROUTES (e.g. both under -Profile ci, where
    # there's no llama-swap to warm).
    $warmTargets = @("POST /vision/extract", "POST /vision/describe") |
        Where-Object { -not $SKIP_ROUTES.ContainsKey($_) }
    if ($warmTargets.Count -gt 0) {
        Write-Host "Warming $($warmTargets -join ' + ') (cold model load) ..."
        foreach ($warmKey in $warmTargets) {
            $warmPath = $warmKey.Split(" ")[1]
            try {
                $null = Invoke-Probe -Method "POST" -Url ($runnerBase + $warmPath) -Body "{}" -TimeoutSec 120
            } catch { }
        }
        Write-Host ""
    }

    Write-Host ("{0}  {1}  {2}  {3}" -f "STAT".PadRight(4), "METHOD".PadRight(6), "PATH".PadRight(50), "DETAIL")
    Write-Host ("-" * 90)

    foreach ($r in $routes) {
        if ($SKIP_ROUTES.ContainsKey($r.Key)) {
            Record "SKIP" $r.Method $r.Path $SKIP_ROUTES[$r.Key]
            continue
        }
        # Per-route try/catch. $ErrorActionPreference = "Stop" makes ANY error
        # in this body terminating, and an escape would unwind straight past the
        # summary block -- the script would exit 1 having recorded no FAIL row
        # and printed no totals, which reads exactly like a harness/invocation
        # problem instead of the route failure it is. Catch here so the failing
        # route gets a row and the remaining routes still run.
        try {
        $url = $runnerBase + (Substitute-Params $r.Path)
        $body = $null
        if ($r.BodyRequired) {
            if ($BODY_FIXTURES.ContainsKey($r.Key)) {
                $body = $BODY_FIXTURES[$r.Key]
            } else {
                $body = "{}"
            }
        } elseif ($BODY_FIXTURES.ContainsKey($r.Key)) {
            $body = $BODY_FIXTURES[$r.Key]
        }

        $probeTimeout = 10
        if ($SLOW_ROUTES.ContainsKey($r.Key)) { $probeTimeout = $SLOW_ROUTES[$r.Key] }
        $res = Invoke-Probe -Method $r.Method -Url $url -Body $body -TimeoutSec $probeTimeout
        $status = [int]$res[0]
        if ($status -eq 0) {
            Record "FAIL" $r.Method $r.Path "connection error: $($res[1])"
            $exitCode = 1
        } elseif ($SDK_AHEAD_ROUTES.ContainsKey($r.Key)) {
            # Decided on the router fallback's own signature (see the
            # $SDK_AHEAD_ROUTES header), never on the bare fact of a 404. The
            # fallback's error is "No route for <METHOD> <path>", and for a
            # /ui-bridge/ path it goes on with a space, a dash and a discovery
            # hint. Only that head is matched, built for THIS request: the
            # method as sent (Invoke-WebRequest sends it upper-case) and the
            # path as sent (the Uri's AbsolutePath, so the /ui-bridge prefix is
            # in it and any :param is substituted). The head is ASCII. What
            # follows it is a hint for a person, not part of the verdict, so it
            # is not matched; it also carries a non-ASCII dash, which Windows
            # PowerShell 5.1 can decode wrongly.
            $aheadRaw = [string]$res[1]
            $aheadError = $null
            if ($aheadRaw.Trim().Length -gt 0) {
                try {
                    $aheadBody = $aheadRaw | ConvertFrom-Json
                    if ($null -ne $aheadBody -and
                        ($aheadBody.PSObject.Properties.Name -contains 'error') -and
                        ($aheadBody.error -is [string])) {
                        $aheadError = [string]$aheadBody.error
                    }
                } catch {
                    $aheadError = $null
                }
            }
            $aheadHead = "No route for " + $r.Method.ToUpperInvariant() + " " + ([System.Uri]$url).AbsolutePath
            $aheadIsFallback = (($null -ne $aheadError) -and
                ([string]::Equals($aheadError, $aheadHead, [System.StringComparison]::Ordinal) -or
                 $aheadError.StartsWith($aheadHead + " ", [System.StringComparison]::Ordinal)))
            if ($status -eq 404 -and $aheadRaw.Trim().Length -eq 0) {
                Record "FAIL" $r.Method $r.Path "404 with no readable body -- cannot tell the router fallback from a handler"
                $exitCode = 1
            } elseif ($status -eq 404 -and $aheadIsFallback) {
                Record "SKIP" $r.Method $r.Path "404 (router fallback: no route), SDK ahead of runner: $($SDK_AHEAD_ROUTES[$r.Key])"
            } elseif ($status -eq 404 -and $null -ne $aheadError -and
                      $aheadError.StartsWith("No route for ", [System.StringComparison]::Ordinal)) {
                Record "FAIL" $r.Method $r.Path "404 from the router fallback, but not for this request (expected `"$aheadHead`")"
                $exitCode = 1
            } elseif ($status -eq 404 -and $null -eq $aheadError) {
                Record "FAIL" $r.Method $r.Path "404 body is not a JSON envelope with a string error -- cannot tell the router fallback from a handler"
                $exitCode = 1
            } else {
                Record "FAIL" $r.Method $r.Path "stale SDK-ahead entry: the runner answers this route ($status), not the router fallback; delete it from `$SDK_AHEAD_ROUTES"
                $exitCode = 1
            }
        } elseif ($status -eq 404) {
            # Body-aware 404 classifier: a route with a :param segment that
            # returns a structured JSON error envelope (success:false / any
            # non-empty JSON error) is route-matched-but-resource-not-found --
            # the route IS registered, so PASS. A genuinely unregistered route
            # is answered by the runner's router fallback (not_found_handler),
            # which ALSO returns a structured envelope, so the body's presence
            # proves nothing: its code == NOT_FOUND with an error starting
            # "No route for" marks it unregistered -> keep FAIL. (An empty
            # body is unregistered too.) See CONTRACT.md "404 discriminator".
            $hasParam = $r.Path -match ":[A-Za-z]+"
            $isStructuredErr = $false
            $rawBody = $res[1]
            if ($hasParam -and $rawBody -and ($rawBody.Trim().Length -gt 0)) {
                try {
                    $parsed = $rawBody | ConvertFrom-Json
                    if ($null -ne $parsed) {
                        $names = $parsed.PSObject.Properties.Name
                        $hasSuccessFalse = ($names -contains 'success') -and (-not $parsed.success)
                        $hasErrorField = ($names -contains 'error') -and ($null -ne $parsed.error)
                        $isRouteFallback = ($names -contains 'code') -and ($parsed.code -eq 'NOT_FOUND') -and
                            $hasErrorField -and ([string]$parsed.error).StartsWith("No route for ", [System.StringComparison]::Ordinal)
                        if (($hasSuccessFalse -or $hasErrorField) -and -not $isRouteFallback) { $isStructuredErr = $true }
                    }
                } catch {
                    $isStructuredErr = $false
                }
            }
            if ($isStructuredErr) {
                Record "PASS" $r.Method $r.Path "404 unknown-id (route reachable)"
            } else {
                Record "FAIL" $r.Method $r.Path "404 (route not registered)"
                $exitCode = 1
            }
        } else {
            # Accept only statuses in the route's expected set. Anything else --
            # every 5xx, 401/403, and any other unlisted code -- is a FAIL.
            $okSet = $DEFAULT_OK_STATUS
            if ($EXPECTED_STATUS.ContainsKey($r.Key)) { $okSet = @($EXPECTED_STATUS[$r.Key]) }
            if ($okSet -contains $status) {
                Record "PASS" $r.Method $r.Path "$status"
            } else {
                Record "FAIL" $r.Method $r.Path "$status (expected one of: $($okSet -join ','))"
                $exitCode = 1
            }
        }
        } catch {
            Record "FAIL" $r.Method $r.Path "probe threw: $($_.Exception.Message)"
            $exitCode = 1
        }
    }

    # ---------------------------------------------------------------------------
    # Targeted shape probes -- friction-table cases.
    # ---------------------------------------------------------------------------
    Write-Host ""
    Write-Host "--- Shape probes ---"

    # Probe 1: revealsAny= filter actually filters
    try {
        $unfilt = Invoke-Probe -Method "GET" -Url "$runnerBase/control/elements"
        $filt   = Invoke-Probe -Method "GET" -Url "$runnerBase/control/elements?revealsAny=non-existent-id-xyz"

        if ($unfilt[0] -ne 200) {
            Record "FAIL" "GET" "/control/elements (probe)" "baseline returned $($unfilt[0])"
            $exitCode = 1
        } elseif ($filt[0] -ne 200) {
            Record "FAIL" "GET" "/control/elements?revealsAny=" "filtered returned $($filt[0])"
            $exitCode = 1
        } else {
            # Response shape: { success, data: { elements: [...], count: N, timestamp } }
            # Trust the server's `count` field if present (handles empty-array
            # PSCustomObject quirk where `if ($obj.elements) { ... }` is falsy
            # for an empty array). Fall back to .Count on the array itself.
            $u = $unfilt[1] | ConvertFrom-Json
            $f = $filt[1] | ConvertFrom-Json
            function _extractCount($o) {
                if ($null -eq $o) { return -1 }
                $d = if ($o.PSObject.Properties.Name -contains 'data') { $o.data } else { $o }
                if ($null -ne $d.count) { return [int]$d.count }
                if ($d.PSObject.Properties.Name -contains 'elements') { return @($d.elements).Count }
                if ($o.PSObject.Properties.Name -contains 'elements') { return @($o.elements).Count }
                return -1
            }
            $uCount = _extractCount $u
            $fCount = _extractCount $f
            if ($uCount -lt 0 -or $fCount -lt 0) {
                Record "FAIL" "GET" "/control/elements?revealsAny=" "could not find elements array in response (u=$uCount f=$fCount)"
                $exitCode = 1
            } elseif ($fCount -ge $uCount -and $uCount -gt 0) {
                Record "FAIL" "GET" "/control/elements?revealsAny=" "filter ignored: unfilt=$uCount, filt=$fCount (expected filt < unfilt)"
                $exitCode = 1
            } else {
                Record "PASS" "GET" "/control/elements?revealsAny=" "unfilt=$uCount, filt=$fCount"
            }
        }
    } catch {
        Record "FAIL" "GET" "/control/elements?revealsAny= (probe)" "exception: $($_.Exception.Message)"
        $exitCode = 1
    }

    # Probe 2: scope field round-trips on /control/component/:id
    # The runner's /control/components handler returns Json(success(Value::Array(merged)))
    # so the wire shape is { success, data: [ {...}, ... ] }. Components may use
    # `id` (IPC path) or `componentId` (WS-transport path) as the identifier.
    try {
        $compsRes = Invoke-Probe -Method "GET" -Url "$runnerBase/control/components"
        if ($compsRes[0] -ne 200) {
            Record "SKIP" "GET" "/control/component/:id (scope probe)" "components list returned $($compsRes[0])"
        } else {
            $comps = $compsRes[1] | ConvertFrom-Json
            $compArr = $null
            if ($comps.data -is [System.Array] -or $comps.data -is [System.Collections.IList]) {
                $compArr = @($comps.data)
            } elseif ($comps.data -and $comps.data.components) {
                $compArr = @($comps.data.components)
            } elseif ($comps.components) {
                $compArr = @($comps.components)
            } elseif ($comps -is [System.Array]) {
                $compArr = @($comps)
            }
            if (-not $compArr -or $compArr.Count -eq 0) {
                Record "SKIP" "GET" "/control/component/:id (scope probe)" "no components registered on a stock temp runner"
            } else {
                $cid = $null
                foreach ($c in $compArr) {
                    foreach ($key in @('id', 'componentId', 'component_id', 'name', 'appId')) {
                        if ($c.PSObject.Properties.Name -contains $key) {
                            $v = $c.$key
                            if ($v -and ($v -is [string])) { $cid = $v; break }
                        }
                    }
                    if ($cid) { break }
                }
                if (-not $cid) {
                    $sample = ($compArr[0] | ConvertTo-Json -Compress -Depth 3)
                    if ($sample.Length -gt 120) { $sample = $sample.Substring(0, 117) + "..." }
                    Record "SKIP" "GET" "/control/component/:id (scope probe)" "no usable id key on components; sample=$sample"
                } else {
                    $cRes = Invoke-Probe -Method "GET" -Url "$runnerBase/control/component/$cid"
                    if ($cRes[0] -ne 200) {
                        Record "FAIL" "GET" "/control/component/$cid (scope probe)" "returned $($cRes[0])"
                        $exitCode = 1
                    } else {
                        # Look for "scope" key anywhere in the raw JSON text -- treats null/string/missing-by-omission as PASS-if-present.
                        if ($cRes[1] -match '"scope"\s*:') {
                            Record "PASS" "GET" "/control/component/:id" "scope key present in serialized output (id=$cid)"
                        } else {
                            Record "FAIL" "GET" "/control/component/:id" "scope field stripped -- likely missing from runner's serializeComponent allow-list (id=$cid)"
                            $exitCode = 1
                        }
                    }
                }
            }
        }
    } catch {
        Record "FAIL" "GET" "/control/component/:id (scope probe)" "exception: $($_.Exception.Message)"
        $exitCode = 1
    }

    # -----------------------------------------------------------------------
    # Probe 2b: the per-action `effect` annotation round-trips on
    # /control/components and /control/component/:id.
    #
    # Plan 2026-09-04-effect-calculus-joins-the-component-action-registry, Phase 1.
    #
    # WHY A SEPARATE PROBE, AND WHY IT NEVER SKIPS.
    # Probe 2 above is allowed to SKIP when no component is registered, because
    # it must tolerate whatever a stock temp runner happens to have mounted.
    # This probe may not: a check whose only two outcomes are PASS and SKIP
    # cannot go red, and the entire reason this probe exists is that `effect`
    # was being silently stripped by `serializeComponent`'s closed per-action
    # allow-list while every type on both sides of the boundary still compiled.
    #
    # So it brings its own fixture rather than hoping for one. `settings-panel`
    # is registered by `src/components/settings/Settings.tsx` via
    # `useUIComponent`, and the SDK unregisters a component on unmount -- so the
    # probe first drives the runner to the settings tab
    # (POST /control/activate-tab/settings), then polls for the registration.
    # Every remaining outcome is a genuine failure of the boundary under test:
    # tab activation refused, fixture never appears, or `effect` missing/wrong.
    # -----------------------------------------------------------------------
    $effectProbeName = "/control/component/:id (effect probe)"
    # The two annotations Phase 1 declares. Kept in lock-step with
    # EXPECTED_EFFECTS in scripts/capture-component-effect-fixture.cjs and with
    # crates/runner-repo-tests/tests/repo_lints/component_effect_fixture.rs.
    $expectedEffects = @{ "list-tabs" = "read"; "switch-tab" = "write" }
    try {
        $activate = Invoke-Probe -Method "POST" -Url "$runnerBase/control/activate-tab/settings"
        if ($activate[0] -ne 200) {
            Record "FAIL" "POST" "/control/activate-tab/settings" "returned $($activate[0]) -- cannot mount the 'settings-panel' effect fixture"
            $exitCode = 1
        } else {
            # The tab switch is a UI event round-trip; poll rather than sleep a
            # fixed amount so a slow box does not read as a stripped field.
            $settingsComp = $null
            for ($attempt = 1; $attempt -le 20; $attempt++) {
                Start-Sleep -Milliseconds 250
                $listRes = Invoke-Probe -Method "GET" -Url "$runnerBase/control/components"
                if ($listRes[0] -ne 200) { continue }
                $listed = $listRes[1] | ConvertFrom-Json
                $arr = $null
                if ($listed.data -and $listed.data.components) { $arr = @($listed.data.components) }
                elseif ($listed.data -is [System.Array]) { $arr = @($listed.data) }
                elseif ($listed.components) { $arr = @($listed.components) }
                if ($arr) {
                    $settingsComp = $arr | Where-Object { $_.id -eq 'settings-panel' } | Select-Object -First 1
                }
                if ($settingsComp) { break }
            }

            if (-not $settingsComp) {
                Record "FAIL" "GET" "/control/components (effect probe)" "'settings-panel' never registered after activate-tab/settings (20 polls x 250ms) -- the effect fixture cannot be observed"
                $exitCode = 1
            } else {
                # Assert on /control/component/:id too, not only the listing:
                # they are separate `serializeComponent` call sites
                # (useControlEvents.ts get_components vs get_component) and a
                # regression could hit one without the other.
                $detailRes = Invoke-Probe -Method "GET" -Url "$runnerBase/control/component/settings-panel"
                if ($detailRes[0] -ne 200) {
                    Record "FAIL" "GET" "/control/component/settings-panel (effect probe)" "returned $($detailRes[0])"
                    $exitCode = 1
                } else {
                    $detail = $detailRes[1] | ConvertFrom-Json
                    $detailComp = if ($detail.data) { $detail.data } else { $detail }
                    # NOT wrapped in @(): Get-EffectProbeProblems returns its
                    # string[] behind the unary comma, so @() would nest it as a
                    # single element -- Count 1 even with zero problems, and a
                    # joined message of 'System.String[]'.
                    $problems = Get-EffectProbeProblems -ExpectedEffects $expectedEffects -Surfaces @(
                        @{ Name = 'components-list'; Actions = @($settingsComp.actions) },
                        @{ Name = 'component-detail'; Actions = @($detailComp.actions) }
                    )
                    if ($problems.Count -gt 0) {
                        Record "FAIL" "GET" $effectProbeName ($problems -join '; ')
                        $exitCode = 1
                    } else {
                        Record "PASS" "GET" $effectProbeName "effect round-trips on both surfaces (list-tabs=read, switch-tab=write)"
                    }
                }
            }
        }
    } catch {
        Record "FAIL" "GET" $effectProbeName "exception: $($_.Exception.Message)"
        $exitCode = 1
    }

    # Probe 3: /control/element/:id/expect returns 422 on timeout
    try {
        $body = '{"state":"visible","timeoutMs":200,"pollMs":50}'
        $exp = Invoke-Probe -Method "POST" -Url "$runnerBase/control/element/non-existent-id-xyz/expect" -Body $body
        if ($exp[0] -eq 422) {
            Record "PASS" "POST" "/control/element/:id/expect (timeout)" "422 as expected"
        } elseif ($exp[0] -eq 404) {
            Record "FAIL" "POST" "/control/element/:id/expect (timeout)" "404 -- route not registered"
            $exitCode = 1
        } elseif ($exp[0] -eq 200) {
            Record "FAIL" "POST" "/control/element/:id/expect (timeout)" "200 -- status mapping regressed (timeout should be 422)"
            $exitCode = 1
        } elseif ($exp[0] -eq 500) {
            Record "FAIL" "POST" "/control/element/:id/expect (timeout)" "500 -- handler crashed"
            $exitCode = 1
        } else {
            Record "FAIL" "POST" "/control/element/:id/expect (timeout)" "$($exp[0]) -- expected 422"
            $exitCode = 1
        }
    } catch {
        Record "FAIL" "POST" "/control/element/:id/expect (timeout)" "exception: $($_.Exception.Message)"
        $exitCode = 1
    }

    # Probe 4: /vision/capture returns the envelope shape and its url serves
    # the bytes. POST {"contract":"claude"} should yield:
    #   200 + { success: true, data: { url, sha256, width, height, bytes,
    #          format: "jpeg", contract: "claude_vision_v1" } }
    # url must be /ui-bridge/vision/cache/<64 hex> (sha256 is the cache-KEY
    # hash, not a content hash), bytes must be < 5 MiB (Claude vision input
    # ceiling from the OutputContract pipeline, and the inline cap), there is
    # no `path` field, and GET <url> must return exactly `bytes` bytes.
    try {
        $body = '{"contract":"claude"}'
        $cap = Invoke-Probe -Method "POST" -Url "$runnerBase/vision/capture" -Body $body
        if ($cap[0] -eq 404) {
            Record "FAIL" "POST" "/vision/capture (shape)" "404 -- route not registered"
            $exitCode = 1
        } elseif ($cap[0] -ne 200) {
            Record "FAIL" "POST" "/vision/capture (shape)" "$($cap[0]) -- expected 200"
            $exitCode = 1
        } else {
            $obj = $cap[1] | ConvertFrom-Json
            if (-not $obj.success -or -not $obj.data) {
                Record "FAIL" "POST" "/vision/capture (shape)" "envelope missing success/data"
                $exitCode = 1
            } else {
                $d = $obj.data
                $errs = @()
                foreach ($key in @('url','sha256','width','height','bytes','format','contract')) {
                    if (-not ($d.PSObject.Properties.Name -contains $key)) {
                        $errs += "missing $key"
                    }
                }
                if ($d.format -and $d.format -ne 'jpeg') {
                    $errs += "format=$($d.format) (expected jpeg for claude contract)"
                }
                if ($d.contract -and $d.contract -ne 'claude_vision_v1') {
                    $errs += "contract=$($d.contract) (expected claude_vision_v1)"
                }
                if ($d.bytes -and [int]$d.bytes -ge (5 * 1024 * 1024)) {
                    $errs += "bytes=$($d.bytes) >= 5 MiB ceiling"
                }
                if ($d.PSObject.Properties.Name -contains 'path') {
                    $errs += "path=$($d.path) (removed: the response names its bytes by url)"
                }
                if ($d.PSObject.Properties.Name -contains 'base64') {
                    $errs += "base64 present without inline:true"
                }
                if (-not ($d.url -match '^/ui-bridge/vision/cache/[0-9a-f]{64}$')) {
                    $errs += "url=$($d.url) (expected /ui-bridge/vision/cache/<64 hex>)"
                } elseif ($d.url -ne "/ui-bridge/vision/cache/$($d.sha256)") {
                    $errs += "url=$($d.url) does not name sha256=$($d.sha256)"
                } else {
                    # GET the url against the runner origin; its body must be the
                    # capture's bytes. RawContentStream is byte-exact on PS 5.1
                    # and 7 regardless of the image content type.
                    $origin = $runnerBase -replace '/ui-bridge$', ''
                    try {
                        $img = Invoke-WebRequest -Uri "$origin$($d.url)" -Method GET -UseBasicParsing -TimeoutSec 10 -ErrorAction Stop
                        $got = $img.RawContentStream.Length
                        if ([int]$img.StatusCode -ne 200) {
                            $errs += "GET url -> $($img.StatusCode) (expected 200)"
                        } elseif ($got -ne [int64]$d.bytes) {
                            $errs += "GET url returned $got bytes, response said bytes=$($d.bytes)"
                        }
                    } catch {
                        $errs += "GET url failed: $($_.Exception.Message)"
                    }
                }
                if ($errs.Count -gt 0) {
                    Record "FAIL" "POST" "/vision/capture (shape)" ($errs -join "; ")
                    $exitCode = 1
                } else {
                    Record "PASS" "POST" "/vision/capture (shape)" "$($d.width)x$($d.height) $($d.bytes)b $($d.format) $($d.contract); GET url byte-exact"
                }
            }
        }
    } catch {
        Record "FAIL" "POST" "/vision/capture (shape)" "exception: $($_.Exception.Message)"
        $exitCode = 1
    }

    # Probe 5: /control/batch-execute understands a `componentAction` step.
    # The route answers 200 for a batch that RAN, whatever its steps said, so the
    # route walk above is green whether or not the step is understood: the twin's
    # `unknown =>` arm used to answer it `Unknown step type: componentAction`
    # inside that same 200, which contradicts ui-bridge core's `controlBatch`
    # (one body has to work on either surface). This probe reads each STEP's own
    # answer out of the body. Three steps, `stop_on_error` false so all run:
    #   [0] names a component that is not registered. It must FAIL, because there
    #       is nothing to run, but with a dispatch or component refusal, never
    #       with the grammar's "Unknown step type", and its result is the arm's
    #       own: `type: componentAction` (the `unknown =>` arm sets no `type`).
    #   [1] names no component. The twin refuses it before dispatching anything,
    #       as that step, with ui-bridge core's code `UB-VALIDATION-ERROR` and
    #       `failureDetails.errorCode` INVALID_REQUEST -- an answer that exists
    #       only if the arm itself ran.
    #   [2] carries a `tabId` of its own. A step runs in the tab its batch was
    #       sent to, so the twin refuses it the same way -- as that step, never
    #       run -- and names the key. Dropping the key instead would run the
    #       action in the batch's own tab and report success.
    $stepProbeName = "/control/batch-execute (componentAction step)"
    try {
        $body = '{"actions":[{"type":"componentAction","componentId":"smoke-no-such-component","actionId":"smoke-no-such-action"},{"type":"componentAction","actionId":"smoke-no-such-action"},{"type":"componentAction","componentId":"smoke-no-such-component","actionId":"smoke-no-such-action","tabId":"smoke-tab"}],"stop_on_error":false}'
        # 30s: the unregistered component is dispatched to the webview, and an
        # unanswered dispatch waits out the UI Bridge IPC timeout (10s by default).
        $batchRes = Invoke-Probe -Method "POST" -Url "$runnerBase/control/batch-execute" -Body $body -TimeoutSec 30
        if ($batchRes[0] -eq 404) {
            Record "FAIL" "POST" $stepProbeName "404 -- route not registered"
            $exitCode = 1
        } elseif ($batchRes[0] -ne 200) {
            Record "FAIL" "POST" $stepProbeName "$($batchRes[0]) -- expected 200 (a batch that ran)"
            $exitCode = 1
        } else {
            $obj = $batchRes[1] | ConvertFrom-Json
            $stepResults = @($obj.data.results)
            $errs = @()
            if ($stepResults.Count -ne 3) {
                $errs += "expected 3 step results, got $($stepResults.Count)"
            } else {
                foreach ($i in 0..2) {
                    if ("$($stepResults[$i].error)" -match 'Unknown step type') {
                        $errs += "step $i answered '$($stepResults[$i].error)' -- the twin does not know the step"
                    }
                }
                if ("$($stepResults[0].type)" -ne 'componentAction') {
                    $errs += "step 0 carried type '$($stepResults[0].type)', expected componentAction (the arm's own result)"
                }
                $nameless = $stepResults[1]
                if ($nameless.success -ne $false) {
                    $errs += "step 1 (no componentId) reported success=$($nameless.success), expected false"
                } elseif ("$($nameless.code)" -ne 'UB-VALIDATION-ERROR') {
                    $errs += "step 1 (no componentId) was not refused with code UB-VALIDATION-ERROR: code='$($nameless.code)' error='$($nameless.error)'"
                } elseif ("$($nameless.data.failureDetails.errorCode)" -ne 'INVALID_REQUEST') {
                    $errs += "step 1 (no componentId) answered failureDetails.errorCode '$($nameless.data.failureDetails.errorCode)', expected INVALID_REQUEST"
                } elseif ("$($nameless.error)" -notmatch '"componentId" is missing') {
                    $errs += "step 1 (no componentId) did not say which id is missing: '$($nameless.error)'"
                }
                $tabbed = $stepResults[2]
                if ($tabbed.success -ne $false) {
                    $errs += "step 2 (a tabId of its own) reported success=$($tabbed.success), expected false"
                } elseif ("$($tabbed.code)" -ne 'UB-VALIDATION-ERROR') {
                    $errs += "step 2 (a tabId of its own) was not refused with code UB-VALIDATION-ERROR: code='$($tabbed.code)' error='$($tabbed.error)'"
                } elseif ("$($tabbed.data.failureDetails.errorCode)" -ne 'INVALID_REQUEST') {
                    $errs += "step 2 (a tabId of its own) answered failureDetails.errorCode '$($tabbed.data.failureDetails.errorCode)', expected INVALID_REQUEST"
                } elseif ("$($tabbed.error)" -notmatch '"tabId" is not accepted on a componentAction step: a step runs in the tab its batch was sent to') {
                    $errs += "step 2 (a tabId of its own) did not name the key it refuses: '$($tabbed.error)'"
                }
            }
            if ($errs.Count -gt 0) {
                Record "FAIL" "POST" $stepProbeName ($errs -join "; ")
                $exitCode = 1
            } else {
                Record "PASS" "POST" $stepProbeName "step recognised: unregistered component -> '$($stepResults[0].error)'; nameless step and tabId step refused (UB-VALIDATION-ERROR)"
            }
        }
    } catch {
        Record "FAIL" "POST" $stepProbeName "exception: $($_.Exception.Message)"
        $exitCode = 1
    }

    # -----------------------------------------------------------------------
    # Probe 6: component captures, component baselines, matches_isolated_render.
    #
    # Plan 2026-11-13-ui-bridge-matches-isolated-render-assertion, Phase 3.
    # The route walk above sends the capture routes `dummy-id`, so it only ever
    # sees their refusal. Like Probe 2b, this one never SKIPs: it shows the
    # terminal page, whose `terminal-page` component owns registered elements,
    # and captures that.
    # The verdicts live in lib/component-capture-probe.ps1.
    # -----------------------------------------------------------------------
    function _recordProblems([string]$Method, [string]$Name, $Problems, [string]$Ok) {
        if ($Problems.Count -gt 0) {
            Record "FAIL" $Method $Name ($Problems -join "; ")
            $script:exitCode = 1
        } else {
            Record "PASS" $Method $Name $Ok
        }
    }
    # Windows PowerShell 5.1 sends a string body as Latin-1, which is not valid
    # UTF-8 JSON once a capture carries any other character: escape them.
    function _asciiJson($Value) {
        $json = $Value | ConvertTo-Json -Depth 100 -Compress
        return [regex]::Replace($json, '[^\x00-\x7F]', { param($m) '\u{0:x4}' -f [int][char]$m.Value })
    }
    function _isolatedRenderBody([string]$Component, [string]$Baseline, $Captures) {
        $req = @{ assertions = @(@{ type = "matches_isolated_render"; component = $Component; baseline = $Baseline }) }
        if ($Captures) { $req.componentCaptures = $Captures }
        return (_asciiJson $req)
    }

    $baselineUrl = "$runnerBase/vision/component-baseline"
    $assertUrl = "$runnerBase/vision/assert"
    $baselineRun = [System.Guid]::NewGuid().ToString("N").Substring(0, 12)
    try {
        $captureComp = $null
        $whyNot = ""
        $shownTab = Invoke-Probe -Method "POST" -Url "$runnerBase/control/activate-tab/terminal"
        for ($attempt = 1; $attempt -le 20 -and -not $captureComp; $attempt++) {
            if ($attempt -gt 1) { Start-Sleep -Milliseconds 250 }
            $listed = ConvertFrom-ProbeBody (Invoke-Probe -Method "GET" -Url "$runnerBase/control/components")[1]
            $arr = if ($listed.data.components) { @($listed.data.components) } else { @($listed.data) }
            $listedComp = $arr | Where-Object { $_.id -eq 'terminal-page' } | Select-Object -First 1
            $whyNot = "not registered"
            if (-not $listedComp) { continue }
            $whyNot = "it has no elementIds"
            if (@($listedComp.elementIds | Where-Object { $_ }).Count -eq 0) { continue }
            $shown = Invoke-Probe -Method "GET" -Url "$runnerBase/control/component/terminal-page/capture"
            $whyNot = (Get-CaptureProblems -Status $shown[0] -Body $shown[1] -Kind 'component' -Id 'terminal-page') -join '; '
            if (-not $whyNot) { $captureComp = $listedComp }
        }
        if (-not $captureComp) {
            Record "FAIL" "GET" "/control/component/:id/capture" "terminal-page could not be captured after 20 polls (activate-tab/terminal answered $($shownTab[0])): $whyNot"
            $exitCode = 1
        } else {
            $cid = [string]$captureComp.id
            # The element that is rendered: a component can own hidden ones too.
            $eid = [string]@($captureComp.elementIds)[0]
            foreach ($candidate in @($captureComp.elementIds)) {
                $shown = Invoke-Probe -Method "GET" -Url "$runnerBase/control/element/$([System.Uri]::EscapeDataString([string]$candidate))/capture"
                if ((Get-CaptureProblems -Status $shown[0] -Body $shown[1] -Kind 'element' -Id ([string]$candidate)).Count -eq 0) { $eid = [string]$candidate; break }
            }
            $captureUrl = "$runnerBase/control/component/$([System.Uri]::EscapeDataString($cid))/capture"

            $elRes = Invoke-Probe -Method "GET" -Url "$runnerBase/control/element/$([System.Uri]::EscapeDataString($eid))/capture"
            _recordProblems "GET" "/control/element/:id/capture" (Get-CaptureProblems -Status $elRes[0] -Body $elRes[1] -Kind 'element' -Id $eid) "ComponentCapture of element $eid"
            $capRes = Invoke-Probe -Method "GET" -Url $captureUrl
            $capProblems = Get-CaptureProblems -Status $capRes[0] -Body $capRes[1] -Kind 'component' -Id $cid
            _recordProblems "GET" "/control/component/:id/capture" $capProblems "ComponentCapture of component $cid"

            if ($capProblems.Count -eq 0) {
                # Unregistered baseline: a typed unknown, never a pass.
                $res = Invoke-Probe -Method "POST" -Url $assertUrl -Body (_isolatedRenderBody $cid "contract-smoke/absent@$baselineRun" $null) -TimeoutSec 30
                _recordProblems "POST" "/vision/assert (isolated: unregistered)" (Get-IsolatedRenderProblems -Status $res[0] -Body $res[1] -Outcomes @('unknown') -UnknownCode 'input_missing' -BaselineStatus 'not_registered' -CaptureSource 'not_needed') "unknown{input_missing}, baseline not_registered"

                # Store the live render, then let the runner fetch its own
                # in-situ capture and compare. The page may still be settling
                # between the two captures, so the pair is retried whole.
                $name = "contract-smoke/$cid--live@$baselineRun"
                $liveProblems = $null
                for ($attempt = 1; $attempt -le 3; $attempt++) {
                    if ($attempt -gt 1) {
                        Start-Sleep -Milliseconds 500
                        $capRes = Invoke-Probe -Method "GET" -Url $captureUrl
                    }
                    $capture = (ConvertFrom-ProbeBody $capRes[1]).data
                    $store = Invoke-Probe -Method "POST" -Url $baselineUrl -Body (_asciiJson @{ name = $name; storyId = "$cid--live"; capture = $capture })
                    $res = Invoke-Probe -Method "POST" -Url $assertUrl -Body (_isolatedRenderBody $cid $name $null) -TimeoutSec 30
                    $liveProblems = Get-IsolatedRenderProblems -Status $res[0] -Body $res[1] -Outcomes @('passed') -ToleratedUnknown $NameNotePatterns -BaselineStatus 'loaded' -CaptureSource 'fetched'
                    if ($liveProblems.Count -eq 0) { break }
                }

                $stored = (ConvertFrom-ProbeBody $store[1]).data
                $problems = [string[]]@()
                if ($store[0] -ne 200) { $problems += "$($store[0]) (expected 200): $(Get-ProbeBodyExcerpt $store[1])" }
                elseif ("$($stored.name)" -ne $name) { $problems += "stored under '$($stored.name)', expected '$name'" }
                elseif ([int]$stored.nodeCount -ne @($capture.nodes).Count) { $problems += "nodeCount=$($stored.nodeCount), sent $(@($capture.nodes).Count)" }
                _recordProblems "POST" "/vision/component-baseline" $problems "stored $($stored.nodeCount) nodes"

                $get = Invoke-Probe -Method "GET" -Url "${baselineUrl}?name=$([System.Uri]::EscapeDataString($name))"
                $got = (ConvertFrom-ProbeBody $get[1]).data
                $problems = [string[]]@()
                if ($get[0] -ne 200) { $problems += "$($get[0]) (expected 200): $(Get-ProbeBodyExcerpt $get[1])" }
                elseif ("$($got.name)" -ne $name) { $problems += "read back '$($got.name)', expected '$name'" }
                elseif (@($got.capture.nodes).Count -ne @($capture.nodes).Count) { $problems += "read back $(@($got.capture.nodes).Count) nodes, stored $(@($capture.nodes).Count)" }
                _recordProblems "GET" "/vision/component-baseline?name=" $problems "read back whole"

                $list = Invoke-Probe -Method "GET" -Url "$runnerBase/vision/component-baselines"
                $names = @((ConvertFrom-ProbeBody $list[1]).data.baselines | ForEach-Object { "$($_.name)" })
                $problems = [string[]]@()
                if ($list[0] -ne 200) { $problems += "$($list[0]) (expected 200): $(Get-ProbeBodyExcerpt $list[1])" }
                elseif ($names -notcontains $name) { $problems += "'$name' is not listed" }
                _recordProblems "GET" "/vision/component-baselines" $problems "lists the stored baseline"

                $miss = Invoke-Probe -Method "GET" -Url "${baselineUrl}?name=contract-smoke-absent-$baselineRun"
                $problems = [string[]]@()
                if ($miss[0] -ne 404 -or "$((ConvertFrom-ProbeBody $miss[1]).error)" -notmatch '^no component baseline is stored') {
                    $problems += "$($miss[0]) (expected the handler's own 404): $(Get-ProbeBodyExcerpt $miss[1])"
                }
                _recordProblems "GET" "/vision/component-baseline?name= (absent)" $problems "404 from the handler"

                $bad = Invoke-Probe -Method "POST" -Url $baselineUrl -Body (_asciiJson @{ name = "bad`nname"; capture = $capture })
                $problems = [string[]]@()
                if ($bad[0] -ne 400) { $problems += "$($bad[0]) (expected 400): $(Get-ProbeBodyExcerpt $bad[1])" }
                _recordProblems "POST" "/vision/component-baseline (bad name)" $problems "400 for a control character"

                _recordProblems "POST" "/vision/assert (isolated: fetched)" $liveProblems "outcome=$(@((ConvertFrom-ProbeBody $res[1]).data.results)[0].outcome), no findings: baseline loaded, in-situ capture fetched"

                # The same render with every note cleared on both sides: nothing
                # is undecided, so this one must reach `passed`.
                $clean = (ConvertFrom-ProbeBody $capRes[1]).data
                $clean.unknownChecks = @()
                $cleanName = "contract-smoke/$cid--clean@$baselineRun"
                $cleanStore = Invoke-Probe -Method "POST" -Url $baselineUrl -Body (_asciiJson @{ name = $cleanName; capture = $clean })
                $res = Invoke-Probe -Method "POST" -Url $assertUrl -Body (_isolatedRenderBody $cid $cleanName @{ $cid = $clean }) -TimeoutSec 30
                $problems = Get-IsolatedRenderProblems -Status $res[0] -Body $res[1] -Outcomes @('passed') -BaselineStatus 'loaded' -CaptureSource 'supplied'
                if ($cleanStore[0] -ne 200) { $problems += "storing the clean baseline answered $($cleanStore[0])" }
                _recordProblems "POST" "/vision/assert (isolated: supplied)" $problems "passed: a render with no undecided check matches itself"

                # The same render against a baseline three times as wide, with the
                # parent box unchanged: both the absolute width and the fill
                # ratio differ, which is what `size` fires on. The in-situ side
                # is supplied, so `componentCaptures` is exercised too.
                $wide = (ConvertFrom-ProbeBody $capRes[1]).data
                $wide.root.bbox.width = 3 * ([double]$wide.root.bbox.width + 1)
                $wideName = "contract-smoke/$cid--wide@$baselineRun"
                $wideStore = Invoke-Probe -Method "POST" -Url $baselineUrl -Body (_asciiJson @{ name = $wideName; capture = $wide })
                $res = Invoke-Probe -Method "POST" -Url $assertUrl -Body (_isolatedRenderBody $cid $wideName @{ $cid = $capture }) -TimeoutSec 30
                $problems = Get-IsolatedRenderProblems -Status $res[0] -Body $res[1] -Outcomes @('failed') -FindingKind 'size' -BaselineStatus 'loaded' -CaptureSource 'supplied'
                if ($wideStore[0] -ne 200) { $problems += "storing the wide baseline answered $($wideStore[0])" }
                _recordProblems "POST" "/vision/assert (isolated: stretched)" $problems "failed with a size finding"
            }

            # Origin guard: each of these returns or stores a capture (state and
            # props), so each is a credential door that no browser origin
            # reaches. The no-Origin requests above are the positive control.
            $foreign = { param($m, $u, $b, $t) Invoke-ProbeOnce -Method $m -Url $u -Body $b -TimeoutSec $t -Headers @{ Origin = "https://contract-smoke.invalid" } }
            $doors = @(
                @("POST", "/vision/assert", '{"assertions":[]}'),
                @("POST", "/vision/component-baseline", '{}'),
                @("GET", "/vision/component-baseline?name=x", $null),
                @("GET", "/control/component/smoke/capture", $null),
                @("GET", "/control/element/smoke/capture", $null),
                @("GET", "/sdk/component/smoke/capture", $null),
                @("GET", "/sdk/element/smoke/capture", $null),
                @("GET", "/sdk/control/component/smoke/capture", $null),
                @("GET", "/sdk/control/element/smoke/capture", $null)
            )
            foreach ($d in $doors) {
                $res = Invoke-Probe -Method $d[0] -Url ($runnerBase + $d[1]) -Body $d[2] -Prober $foreign
                _recordProblems $d[0] "$($d[1]) (foreign origin)" (Get-DoorRefusalProblems -Status $res[0] -Body $res[1]) "403 CROSS_ORIGIN_REFUSED"
            }
        }
    } catch {
        Record "FAIL" "-" "(component capture probe)" "exception: $($_.Exception.Message)"
        $exitCode = 1
    }

    # Probe 6b: the SDK capture relay, against a stub app this script serves.
    # Last, because it makes the stub the runner's active SDK app.
    try {
        $stubApp = Start-StubSdkApp
        $conn = Invoke-Probe -Method "POST" -Url "$runnerBase/sdk/connect" -Body (@{ url = $stubApp.Url } | ConvertTo-Json -Compress) -TimeoutSec 30
        if ($conn[0] -ne 200 -or (ConvertFrom-ProbeBody $conn[1]).success -ne $true) {
            Record "FAIL" "POST" "/sdk/connect (capture relay)" "$($conn[0]): $(Get-ProbeBodyExcerpt $conn[1])"
            $exitCode = 1
        } else {
            $relayCases = @(
                @("smoke-capture", 200, "", "a capture is relayed"),
                @("smoke-stray", 502, "", "502 for a 2xx that is not a capture"),
                @("smoke-flat", 502, "", "502 for a 2xx with no envelope and no capture"),
                @("smoke-missing", 404, "not_found", "the app's refusal keeps its status and reason"),
                @("smoke-unmounted", 422, "no_mounted_elements", "the app's refusal keeps its status and reason")
            )
            foreach ($mount in @("/sdk", "/sdk/control")) {
                foreach ($kind in @("component", "element")) {
                    foreach ($c in $relayCases) {
                        $path = "$mount/$kind/$($c[0])/capture"
                        $res = Invoke-Probe -Method "GET" -Url ($runnerBase + $path) -TimeoutSec 20
                        _recordProblems "GET" $path (Get-CaptureRelayProblems -Status $res[0] -Body $res[1] -ExpectedStatus $c[1] -Reason $c[2] -ErrorLike $(if ($c[1] -eq 502) { '*not a ComponentCapture*' } else { '' })) $c[3]
                    }
                }
            }
            $null = Invoke-Probe -Method "POST" -Url "$runnerBase/sdk/disconnect" -Body (@{ url = $stubApp.Url } | ConvertTo-Json -Compress)
        }
    } catch {
        Record "FAIL" "GET" "/sdk/**/capture (relay probe)" "exception: $($_.Exception.Message)"
        $exitCode = 1
    }
} catch {
    # Backstop for anything in the probe block that is NOT already caught (the
    # warm-up, the route loop and each shape probe have their own catch). Without
    # this the terminating error escapes past the summary and the script exits 1
    # with no FAIL row and no totals -- indistinguishable from a bad invocation.
    Record "FAIL" "-" "(smoke harness)" "unhandled: $($_.Exception.Message)"
    $exitCode = 1
} finally {
    Stop-StubSdkApp $stubApp
    # Always stop the temp runner so a probe failure doesn't leak it.
    Write-Host ""
    Write-Host "Stopping runner $runnerId ..."
    if ($directRunner) {
        # DirectExe mode: kill the launched exe AND everything it spawned. The
        # runner forks WebView2 host processes and an embedded CLI; killing the
        # parent alone orphans them (re-parented to the OS), so each CI run used
        # to leak a handful of live processes holding the temp WebView2 profile.
        try {
            $killed = Stop-ProcessTree -RootPid $directRunner.Process.Id
            Write-Host "Runner stopped ($killed process(es) in tree)."
        } catch {
            Write-Host "WARNING: Stop-ProcessTree failed: $($_.Exception.Message)" -ForegroundColor Yellow
        }
    } else {
        try {
            # Supervisor's stop_runner takes Option<Json<StopRunnerRequest>>;
            # an empty {} satisfies axum's Json extractor (no body returns 415).
            $null = Invoke-WebRequest -Uri "$SupervisorBase/runners/$runnerId/stop" `
                -Method POST -ContentType "application/json" -Body "{}" `
                -UseBasicParsing -TimeoutSec 30 -ErrorAction Stop
            Write-Host "Runner stopped."
        } catch {
            Write-Host "WARNING: stop failed: $($_.Exception.Message)" -ForegroundColor Yellow
        }
    }
}

# ---------------------------------------------------------------------------
# Summary.
#
# The tally, the four reporting invariants and the rendering all live in
# scripts/lib/smoke-summary.ps1 so they can be unit-tested without booting a
# runner (scripts/tests/test-smoke-summary.ps1, wired as a CI gate). That file
# carries the full write-up of the PS 5.1 scalar-collapse bug this guards -- the
# short version is that a run with exactly ONE failing probe used to print
# "193 pass / 193 total, 8 skip" and "fail=" while exiting 1.
#
# Get-SmokeSummary may only RAISE the exit code (0 -> 2 when the harness's own
# accounting is unsound); it can never turn a failing run green.
# ---------------------------------------------------------------------------
# Transient connection errors Invoke-Probe absorbed. Printed unconditionally so a
# run that stayed green only because of retries is visibly distinct from one that
# never needed them: a climbing count is a real signal about the runner's
# connection handling, and burying it would recreate exactly the
# reporting-disagrees-with-verdict gap smoke-summary.ps1 exists to prevent.
$retryStats = Get-ProbeRetryStats
Write-Host ("Connection retries: {0} absorbed, {1} of budget remaining" -f $retryStats.Absorbed, $retryStats.BudgetRemaining)

$summary = Get-SmokeSummary -Results $results -ExitCode $exitCode
$exitCode = Write-SmokeSummary -Summary $summary

exit $exitCode
