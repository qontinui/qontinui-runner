#!/usr/bin/env pwsh
# test-component-capture-probe.ps1
#
# Mutation-tests the verdict half of contract-smoke Probe 6
# (scripts/lib/component-capture-probe.ps1) and drives its stub SDK app over a
# real socket. No runner, no supervisor: ~2s on any OS, on Windows PowerShell
# 5.1 and pwsh 7 alike.
#
# Usage:
#   pwsh -NoProfile -File scripts/tests/test-component-capture-probe.ps1

$ErrorActionPreference = "Stop"

. (Join-Path $PSScriptRoot "../lib/component-capture-probe.ps1")

$failures = 0
$checks = 0

function Assert-Problems {
    param([string]$Name, [int]$ExpectedCount, $Problems, [string]$MustContain = $null)
    $script:checks++
    $arr = @($Problems)
    $ok = ($arr.Count -eq $ExpectedCount)
    if ($ok -and $MustContain) {
        $ok = [bool](@($arr | Where-Object { $_ -like "*$MustContain*" }).Count -gt 0)
    }
    if ($ok) {
        Write-Host ("  PASS  {0,-60} {1} problem(s)" -f $Name, $arr.Count)
    } else {
        Write-Host ("  FAIL  {0,-60} expected {1} problem(s) '{2}', got {3}: {4}" -f `
                $Name, $ExpectedCount, $MustContain, $arr.Count, ($arr -join ' | ')) -ForegroundColor Red
        $script:failures++
    }
}

function Assert-True {
    param([string]$Name, [bool]$Ok, [string]$Got)
    $problems = [string[]]@()
    if (-not $Ok) { $problems += $Got }
    Assert-Problems $Name 0 $problems
}

Write-Host "test-component-capture-probe: Get-CaptureProblems"
$CAPTURE = '{"success":true,"data":{"schemaVersion":1,"target":{"kind":"component","id":"c"},"root":{"bbox":{"x":0,"y":0,"width":1,"height":1}},"nodes":[{"path":"","tag":"div"}]}}'
Assert-Problems "a capture" 0 (Get-CaptureProblems -Status 200 -Body $CAPTURE -Kind component -Id c)
Assert-Problems "a refusal status" 1 (Get-CaptureProblems -Status 422 -Body '{}' -Kind component -Id c) "422"
Assert-Problems "a 200 with no data" 1 (Get-CaptureProblems -Status 200 -Body '{"success":true}' -Kind component -Id c) "no capture"
Assert-Problems "the wrong target" 2 (Get-CaptureProblems -Status 200 -Body $CAPTURE -Kind element -Id e) "target.kind"
Assert-Problems "no nodes" 1 (Get-CaptureProblems -Status 200 -Body $CAPTURE.Replace('{"path":"","tag":"div"}', '') -Kind component -Id c) "no root node"
Assert-Problems "nodes without the root" 1 (Get-CaptureProblems -Status 200 -Body $CAPTURE.Replace('"path":""', '"path":"0"') -Kind component -Id c) "no root node"
Assert-Problems "a hidden component" 1 (Get-CaptureProblems -Status 200 -Body $CAPTURE.Replace('"width":1', '"width":0') -Kind component -Id c) "not rendered"
Assert-Problems "no schemaVersion" 1 (Get-CaptureProblems -Status 200 -Body $CAPTURE.Replace('"schemaVersion":1,', '') -Kind component -Id c) "schemaVersion"

Write-Host "test-component-capture-probe: Get-IsolatedRenderProblems"
function Assertion {
    param([string]$Outcome, [string]$Detail, [string]$Code = "", [string]$Baseline = "loaded", [string]$Capture = "fetched")
    $r = @{ outcome = $Outcome; detail = $Detail }
    if ($Code) { $r.code = $Code }
    return (@{ success = $true; data = @{ results = @($r); componentInputs = @(@{ baselineStatus = $Baseline; capture = $Capture }) } } | ConvertTo-Json -Depth 10)
}
$CLEAN = '{"findings":[],"unknownChecks":[]}'
$STRETCHED = '{"findings":[{"kind":"size","message":"root width"}],"unknownChecks":[]}'
$live = @{ Status = 200; Outcomes = @('passed'); BaselineStatus = 'loaded'; CaptureSource = 'fetched' }
Assert-Problems "a render that matches itself" 0 (Get-IsolatedRenderProblems @live -Body (Assertion passed $CLEAN))
Assert-Problems "unknown is not a pass" 1 (Get-IsolatedRenderProblems @live -Body (Assertion unknown $CLEAN input_missing)) "outcome='unknown'"
Assert-Problems "a finding against itself" 2 (Get-IsolatedRenderProblems @live -Body (Assertion failed $STRETCHED)) "comparing a render with itself"
Assert-Problems "a pass that compared nothing" 1 (Get-IsolatedRenderProblems @live -Body (Assertion passed "held")) "not compared"
Assert-Problems "the baseline was not loaded" 1 (Get-IsolatedRenderProblems @live -Body (Assertion passed $CLEAN "" not_registered)) "baselineStatus"
Assert-Problems "the capture was not fetched" 1 (Get-IsolatedRenderProblems @live -Body (Assertion passed $CLEAN "" loaded absent)) "capture='absent'"
Assert-Problems "a non-200" 1 (Get-IsolatedRenderProblems -Status 500 -Body "" -Outcomes @("passed") -BaselineStatus loaded -CaptureSource fetched) "500"
Assert-Problems "no results" 1 (Get-IsolatedRenderProblems @live -Body '{"data":{"results":[]}}') "got 0"
Assert-Problems "no componentInputs" 1 (Get-IsolatedRenderProblems @live -Body '{"data":{"results":[{"outcome":"passed","detail":"{\"findings\":[]}"}]}}') "componentInputs"
$OWNER = 'componentName/props: the component fiber is resolved heuristically as the deepest component'
$NOTED = '{"findings":[],"unknownChecks":["baseline capture: ' + $OWNER + '","in-situ capture: ' + $OWNER + '","child_identity: componentName unreadable (minified or redacted) on at least one side at 14 path(s)"]}'
Assert-Problems "an SDK without caveats: only name notes" 0 (Get-IsolatedRenderProblems @live -ToleratedUnknown $NameNotePatterns -Body (Assertion unknown $NOTED input_missing))
Assert-Problems "name notes beside capture caveats" 0 (Get-IsolatedRenderProblems @live -ToleratedUnknown $NameNotePatterns -Body (Assertion unknown $NOTED.Replace('"]', '","baseline capture caveat: componentName/props: the component fiber is resolved heuristically","in-situ capture caveat: props: read with a limit"]') input_missing))
Assert-Problems "name notes are not tolerated unasked" 1 (Get-IsolatedRenderProblems @live -Body (Assertion unknown $NOTED input_missing)) "outcome='unknown'"
Assert-Problems "name notes beside another unknown" 1 (Get-IsolatedRenderProblems @live -ToleratedUnknown $NameNotePatterns -Body (Assertion unknown $NOTED.Replace('"]', '","portals: unknown"]') input_missing)) "outcome='unknown'"
Assert-Problems "an owner lookup that failed" 1 (Get-IsolatedRenderProblems @live -ToleratedUnknown $NameNotePatterns -Body (Assertion unknown '{"findings":[],"unknownChecks":["in-situ capture: componentName/props: no owning component fiber resolved for the elementIds"]}' input_missing)) "outcome='unknown'"
Assert-Problems "an unknown with no notes" 1 (Get-IsolatedRenderProblems @live -ToleratedUnknown $NameNotePatterns -Body (Assertion unknown $CLEAN input_missing)) "outcome='unknown'"
Assert-Problems "an uncompared unknown" 2 (Get-IsolatedRenderProblems @live -ToleratedUnknown $NameNotePatterns -Body (Assertion unknown "no capture" input_missing)) "not compared"
$wide = @{ Status = 200; Outcomes = @('failed'); BaselineStatus = 'loaded'; CaptureSource = 'supplied'; FindingKind = 'size' }
Assert-Problems "a stretched render" 0 (Get-IsolatedRenderProblems @wide -Body (Assertion failed $STRETCHED "" loaded supplied))
Assert-Problems "a stretch that went unnoticed" 2 (Get-IsolatedRenderProblems @wide -Body (Assertion passed $CLEAN "" loaded supplied)) "no 'size' finding"
$absent = @{ Status = 200; Outcomes = @('unknown'); UnknownCode = 'input_missing'; BaselineStatus = 'not_registered'; CaptureSource = 'not_needed' }
Assert-Problems "an unregistered baseline" 0 (Get-IsolatedRenderProblems @absent -Body (Assertion unknown "is not registered" input_missing not_registered not_needed))
Assert-Problems "a vacuous pass on an unregistered baseline" 2 (Get-IsolatedRenderProblems @absent -Body (Assertion passed "" "" not_registered not_needed)) "outcome='passed'"

Write-Host "test-component-capture-probe: Get-DoorRefusalProblems"
Assert-Problems "the guard's refusal" 0 (Get-DoorRefusalProblems -Status 403 -Body '{"code":"CROSS_ORIGIN_REFUSED"}')
Assert-Problems "an admitted foreign origin" 2 (Get-DoorRefusalProblems -Status 200 -Body '{"success":true}') "200"
Assert-Problems "some other 403" 1 (Get-DoorRefusalProblems -Status 403 -Body '{"code":"HOST_NOT_LOOPBACK"}') "CROSS_ORIGIN_REFUSED"

Write-Host "test-component-capture-probe: Get-CaptureRelayProblems over the stub app's own answers"
$GATEWAY = '{"success":false,"error":"not a ComponentCapture"}'
Assert-Problems "a non-capture 2xx answered 502" 0 (Get-CaptureRelayProblems -Status 502 -Body $GATEWAY -ExpectedStatus 502 -ErrorLike '*not a ComponentCapture*')
Assert-Problems "a 502 for a failed dispatch" 1 (Get-CaptureRelayProblems -Status 502 -Body '{"success":false,"error":"connection refused"}' -ExpectedStatus 502 -ErrorLike '*not a ComponentCapture*') "connection refused"
foreach ($id in @('smoke-stray', 'smoke-flat')) {
    $a = Get-StubAppAnswer "/ui-bridge/control/component/$id/capture"
    Assert-Problems "$id relayed as it stands is caught" 3 (Get-CaptureRelayProblems -Status $a[0] -Body $a[1] -ExpectedStatus 502) "200 (expected 502)"
}
$a = Get-StubAppAnswer "/ui-bridge/control/element/smoke-capture/capture?props=true"
Assert-Problems "a relayed capture" 0 (Get-CaptureRelayProblems -Status $a[0] -Body $a[1] -ExpectedStatus 200)
$a = Get-StubAppAnswer "/ui-bridge/control/element/smoke-unmounted/capture"
Assert-Problems "a relayed refusal" 0 (Get-CaptureRelayProblems -Status $a[0] -Body $a[1] -ExpectedStatus 422 -Reason no_mounted_elements)
Assert-Problems "a refusal that lost its reason" 1 (Get-CaptureRelayProblems -Status 404 -Body $GATEWAY -ExpectedStatus 404 -Reason not_found) "reason=''"

Write-Host "test-component-capture-probe: the stub app over a socket"
$stub = Start-StubSdkApp
try {
    $health = Invoke-RestMethod -Uri "$($stub.Url)/ui-bridge/health" -TimeoutSec 10
    Assert-True "GET health" ($health.uiBridge.appId -eq 'contract-smoke-stub') "appId='$($health.uiBridge.appId)'"
    # A POST with a body, twice: the body is drained and the loop serves on.
    foreach ($n in 1, 2) {
        $code = 0
        try { $null = Invoke-RestMethod -Method POST -Uri "$($stub.Url)/ui-bridge/other" -Body ('x' * 9000) -TimeoutSec 10 } catch { $code = [int]$_.Exception.Response.StatusCode }
        Assert-True "POST with a 9000-byte body, request $n" ($code -eq 404) "status $code"
    }
} finally {
    Stop-StubSdkApp $stub
}
$reached = $true
try { $null = Invoke-RestMethod -Uri "$($stub.Url)/ui-bridge/health" -TimeoutSec 3 } catch { $reached = $false }
Assert-True "a stopped stub no longer answers" (-not $reached) "still answering"

Write-Host ""
if ($failures -gt 0) {
    Write-Host "test-component-capture-probe: $failures of $checks checks FAILED" -ForegroundColor Red
    exit 1
}
Write-Host "test-component-capture-probe: all $checks checks passed" -ForegroundColor Green
exit 0
