#!/usr/bin/env pwsh
# component-capture-probe.ps1
#
# The verdict half of contract-smoke's Probe 6 (component captures, component
# baselines, `matches_isolated_render`, the SDK capture relay, and the origin
# guard on all of them), plus the stub SDK app the relay cases dispatch to.
# Plan `2026-11-13-ui-bridge-matches-isolated-render-assertion`, Phase 3.
#
# The decisions are pure functions over (status, body) for the reason
# lib/effect-probe.ps1 gives: the live half needs a booted runner, so a verdict
# written inline would never be watched going red.
# scripts/tests/test-component-capture-probe.ps1 drives each one through the
# failures it exists to report, with no runner.
#
# Every Get-*Problems function returns [string[]], one line per problem, empty
# when the probe passes, behind the unary comma -- so do NOT wrap a call in @().

# The notes an `unknown` live self-comparison may carry by design: a node whose
# owning component has no readable name; a capture caveat, which vision-core
# lists among the report's `unknownChecks` but which never decides an outcome;
# and, from an SDK before the `caveats` split, the heuristic-owner note on every
# component capture. Any other note (no owning component resolved, portals,
# truncation, geometry) still fails the probe.
$NameNotePatterns = @(
    '*capture: componentName: unreadable*',
    '*child_identity: componentName unreadable*',
    '* capture caveat: *',
    '*capture: componentName/props: the component fiber is resolved heuristically*'
)

function ConvertFrom-ProbeBody {
    param([string]$Body)
    if ([string]::IsNullOrWhiteSpace($Body)) { return $null }
    try { return ($Body | ConvertFrom-Json) } catch { return $null }
}

function Test-ProbeHasKey {
    param($Object, [string]$Key)
    return (($null -ne $Object) -and (@($Object.PSObject.Properties.Name) -contains $Key))
}

function Get-ProbeBodyExcerpt {
    param([string]$Body)
    if ($null -eq $Body) { return "" }
    if ($Body.Length -gt 200) { return $Body.Substring(0, 200) + "..." }
    return $Body
}

<#
.SYNOPSIS
    A capture route's 200: a schemaVersion-1 ComponentCapture of the asked-for
    target under `data`, with a rendered root and a root node. A 0x0 root is a
    mounted component on a hidden page: every geometry check on it is vacuous.
#>
function Get-CaptureProblems {
    param([int]$Status, [string]$Body, [string]$Kind, [string]$Id)
    if ($Status -ne 200) { return , ([string[]]@("$Status (expected 200): $(Get-ProbeBodyExcerpt $Body)")) }
    $obj = ConvertFrom-ProbeBody $Body
    $problems = @()
    $cap = if ($obj) { $obj.data } else { $null }
    if (-not $cap) { return , ([string[]]@("200 with no capture under data")) }
    if ($cap.schemaVersion -ne 1) { $problems += "schemaVersion='$($cap.schemaVersion)', expected 1" }
    if ("$($cap.target.kind)" -ne $Kind) { $problems += "target.kind='$($cap.target.kind)', expected '$Kind'" }
    if ("$($cap.target.id)" -ne $Id) { $problems += "target.id='$($cap.target.id)', expected '$Id'" }
    if (-not (Test-ProbeHasKey $cap.root.bbox 'width')) { $problems += "no root.bbox.width" }
    elseif ($cap.root.bbox.width -le 0 -or $cap.root.bbox.height -le 0) {
        $problems += "not rendered: root is $($cap.root.bbox.width)x$($cap.root.bbox.height)"
    }
    $nodes = @($cap.nodes)
    if ($nodes.Count -eq 0 -or $null -eq $nodes[0] -or "$($nodes[0].path)" -ne "") {
        $problems += "no root node (nodes[0].path must be the empty string)"
    }
    return , ([string[]]$problems)
}

<#
.SYNOPSIS
    A `vision/assert` answer for ONE matches_isolated_render assertion.
.PARAMETER Outcomes
    The outcomes that pass. `unknown` is never implied: name it.
.PARAMETER BaselineStatus
    componentInputs[0].baselineStatus: loaded | not_registered | unreadable.
.PARAMETER CaptureSource
    componentInputs[0].capture: supplied | fetched | absent | not_needed.
.PARAMETER FindingKind
    A finding kind the report must carry. Omit it to require NO findings
    whenever the renders were compared.
.PARAMETER UnknownCode
    The typed code an `unknown` must carry.
.PARAMETER ToleratedUnknown
    Wildcard patterns. An `unknown` whose renders WERE compared, with no
    finding, and whose every unknownChecks entry matches one, also passes. See
    $NameNotePatterns for the one use.
#>
function Get-IsolatedRenderProblems {
    param(
        [int]$Status, [string]$Body, [string[]]$Outcomes,
        [string]$BaselineStatus, [string]$CaptureSource,
        [string]$FindingKind = "", [string]$UnknownCode = "",
        [string[]]$ToleratedUnknown = @()
    )
    if ($Status -ne 200) { return , ([string[]]@("$Status (expected 200): $(Get-ProbeBodyExcerpt $Body)")) }
    $obj = ConvertFrom-ProbeBody $Body
    $data = if ($obj) { $obj.data } else { $null }
    if (-not $data) { return , ([string[]]@("200 with no data")) }
    $problems = @()

    $results = @($data.results)
    if ($results.Count -ne 1 -or $null -eq $results[0]) {
        return , ([string[]]@("expected 1 assertion result, got $(@($results | Where-Object { $_ }).Count)"))
    }
    $r = $results[0]
    $tolerated = $false
    if ($ToleratedUnknown.Count -gt 0 -and "$($r.outcome)" -eq 'unknown') {
        $noted = ConvertFrom-ProbeBody "$($r.detail)"
        $notes = @(@($noted.unknownChecks) | Where-Object { $_ })
        $tolerated = ($notes.Count -gt 0)
        foreach ($note in $notes) {
            if (@($ToleratedUnknown | Where-Object { "$note" -like $_ }).Count -eq 0) { $tolerated = $false }
        }
    }
    if (-not $tolerated -and $Outcomes -notcontains "$($r.outcome)") {
        $problems += "outcome='$($r.outcome)' code='$($r.code)', expected $($Outcomes -join ' or '): $(Get-ProbeBodyExcerpt "$($r.detail)")"
    }
    if ($UnknownCode -and "$($r.code)" -ne $UnknownCode) {
        $problems += "code='$($r.code)', expected '$UnknownCode'"
    }

    $inputs = @($data.componentInputs)
    if ($inputs.Count -ne 1 -or $null -eq $inputs[0]) {
        $problems += "componentInputs must explain the one (component, baseline) pair"
    } else {
        $i = $inputs[0]
        if ("$($i.baselineStatus)" -ne $BaselineStatus) {
            $problems += "baselineStatus='$($i.baselineStatus)' ($($i.baselineError)), expected '$BaselineStatus'"
        }
        if ("$($i.capture)" -ne $CaptureSource) {
            $problems += "capture='$($i.capture)' ($($i.captureError)), expected '$CaptureSource'"
        }
    }

    # Once the renders were compared, `detail` is the ComponentDiffReport as
    # JSON. An uncompared `unknown` carries plain text there instead.
    $report = ConvertFrom-ProbeBody "$($r.detail)"
    $compared = Test-ProbeHasKey $report 'findings'
    if ($FindingKind) {
        $kinds = @(@($report.findings) | Where-Object { $_ } | ForEach-Object { "$($_.kind)" })
        if ($kinds -notcontains $FindingKind) {
            $problems += "no '$FindingKind' finding (got: $($kinds -join ', '))"
        }
    } elseif ($compared) {
        $found = @(@($report.findings) | Where-Object { $_ })
        if ($found.Count -gt 0) {
            $problems += "$($found.Count) finding(s) comparing a render with itself: $($found[0].message)"
        }
    } elseif (-not $UnknownCode) {
        $problems += "the renders were not compared: $(Get-ProbeBodyExcerpt "$($r.detail)")"
    }
    return , ([string[]]$problems)
}

<#
.SYNOPSIS
    An SDK relay capture answer: the expected status, the typed `reason` when
    the app refused, and never `success: true` on a non-200. A failed dispatch
    is a 502 too, so -ErrorLike names the refusal a 502 case is about.
#>
function Get-CaptureRelayProblems {
    param([int]$Status, [string]$Body, [int]$ExpectedStatus, [string]$Reason = "", [string]$ErrorLike = "")
    $problems = @()
    if ($Status -ne $ExpectedStatus) {
        $problems += "$Status (expected $ExpectedStatus): $(Get-ProbeBodyExcerpt $Body)"
    }
    $obj = ConvertFrom-ProbeBody $Body
    if ($ExpectedStatus -eq 200) {
        $cap = if (Test-ProbeHasKey $obj 'data') { $obj.data } else { $obj }
        if ($null -eq $cap -or $cap.schemaVersion -ne 1) { $problems += "no schemaVersion-1 capture in the body" }
    } else {
        if (-not (Test-ProbeHasKey $obj 'success') -or $obj.success -ne $false) {
            $problems += "body does not say success:false"
        }
        if (-not (Test-ProbeHasKey $obj 'error') -or -not "$($obj.error)") { $problems += "body carries no error" }
        if ($ErrorLike -and "$($obj.error)" -notlike $ErrorLike) {
            $problems += "error='$($obj.error)', expected like '$ErrorLike'"
        }
        if ($Reason -and "$($obj.reason)" -ne $Reason) { $problems += "reason='$($obj.reason)', expected '$Reason'" }
    }
    return , ([string[]]$problems)
}

<#
.SYNOPSIS
    A credential door's answer to a browser request from a foreign origin: the
    origin guard's own 403, not merely any 403.
#>
function Get-DoorRefusalProblems {
    param([int]$Status, [string]$Body)
    $problems = @()
    if ($Status -ne 403) { $problems += "$Status (expected 403): $(Get-ProbeBodyExcerpt $Body)" }
    $obj = ConvertFrom-ProbeBody $Body
    if ("$($obj.code)" -ne 'CROSS_ORIGIN_REFUSED') {
        $problems += "code='$($obj.code)', expected CROSS_ORIGIN_REFUSED (the origin guard's refusal)"
    }
    return , ([string[]]$problems)
}

# ---------------------------------------------------------------------------
# The stub SDK app. A real HTTP server on an ephemeral loopback port, in its own
# runspace, answering the routes the relay dispatches to. A raw TcpListener
# rather than HttpListener: the latter needs a URL ACL for a non-admin account
# on Windows. It serves one connection at a time and closes each one.
#
# Answers, by the LAST path segment before `/capture`:
#   smoke-capture  200 {success, data: <capture>}
#   smoke-stray    200 {success, data: {ok: true}}  -- a 2xx that is no capture
#   smoke-flat     200 {ok: true}                   -- the same, unenveloped
#   smoke-missing  404 component_capture_refused / not_found
#   smoke-unmounted 422 component_capture_refused / no_mounted_elements
# `/ui-bridge/health` answers the connect handshake; anything else is a 404.
# ---------------------------------------------------------------------------
function Get-StubAppAnswer {
    param([string]$Path)
    $bare = ($Path -split '\?')[0]
    $capture = '{"schemaVersion":1,"target":{"kind":"component","id":"smoke-capture"},"root":{"bbox":{"x":0,"y":0,"width":10,"height":10},"parentContentBox":null},"nodes":[],"unknownChecks":[]}'
    if ($bare -eq '/ui-bridge/health') {
        return @(200, '{"success":true,"data":{"status":"ok"},"uiBridge":{"appId":"contract-smoke-stub","appName":"contract-smoke stub","appType":"web"}}')
    }
    if ($bare -match '^/ui-bridge/control/(component|element)/([^/]+)/capture$') {
        switch ($Matches[2]) {
            'smoke-capture'   { return @(200, ('{"success":true,"data":' + $capture + '}')) }
            'smoke-stray'     { return @(200, '{"success":true,"data":{"ok":true}}') }
            'smoke-flat'      { return @(200, '{"ok":true}') }
            'smoke-missing'   { return @(404, '{"success":false,"error":"component_capture_refused","reason":"not_found","code":"UB-ELEM-NOT-FOUND","data":{"error":"component_capture_refused","reason":"not_found"}}') }
            'smoke-unmounted' { return @(422, '{"success":false,"error":"component_capture_refused","reason":"no_mounted_elements","code":"UB-OBS-INPUT-MISSING","data":{"error":"component_capture_refused","reason":"no_mounted_elements"}}') }
        }
    }
    return @(404, '{"success":false,"error":"contract-smoke stub: no such route"}')
}

function Start-StubSdkApp {
    $listener = New-Object System.Net.Sockets.TcpListener ([System.Net.IPAddress]::Loopback, 0)
    $listener.Start()
    $port = $listener.LocalEndpoint.Port
    $ps = [System.Management.Automation.PowerShell]::Create()
    $null = $ps.AddScript({
            param($Listener, $AnswerSource)
            ${function:Get-StubAppAnswer} = [scriptblock]::Create($AnswerSource)
            while ($true) {
                # Stop() on the listener makes this throw, which ends the loop.
                try { $client = $Listener.AcceptTcpClient() } catch { return }
                try {
                    $client.ReceiveTimeout = 5000
                    $client.SendTimeout = 5000
                    $stream = $client.GetStream()
                    $reader = New-Object System.IO.StreamReader ($stream, [System.Text.Encoding]::ASCII)
                    $requestLine = $reader.ReadLine()
                    $length = 0
                    while ($true) {
                        $line = $reader.ReadLine()
                        if ([string]::IsNullOrEmpty($line)) { break }
                        if ($line -match '^(?i)content-length:\s*(\d+)') { $length = [int]$Matches[1] }
                    }
                    # Drain the body: closing with unread bytes resets the
                    # connection, and the client can lose the answer.
                    $buf = New-Object char[] 4096
                    while ($length -gt 0) {
                        $n = $reader.Read($buf, 0, [Math]::Min($length, $buf.Length))
                        if ($n -le 0) { break }
                        $length -= $n
                    }
                    if ($requestLine) {
                        $answer = Get-StubAppAnswer -Path ($requestLine -split ' ')[1]
                        $bytes = [System.Text.Encoding]::UTF8.GetBytes($answer[1])
                        $head = "HTTP/1.1 $($answer[0]) Stub`r`nContent-Type: application/json`r`nContent-Length: $($bytes.Length)`r`nConnection: close`r`n`r`n"
                        $headBytes = [System.Text.Encoding]::ASCII.GetBytes($head)
                        $stream.Write($headBytes, 0, $headBytes.Length)
                        $stream.Write($bytes, 0, $bytes.Length)
                        $stream.Flush()
                    }
                } catch {
                    # A dropped connection is the client's to report.
                } finally {
                    $client.Close()
                }
            }
        }).AddArgument($listener).AddArgument(${function:Get-StubAppAnswer}.ToString())
    $handle = $ps.BeginInvoke()
    return [PSCustomObject]@{ Url = "http://127.0.0.1:$port"; Listener = $listener; PowerShell = $ps; Handle = $handle }
}

function Stop-StubSdkApp {
    param($Stub)
    if (-not $Stub) { return }
    try { $Stub.Listener.Stop() } catch { }
    if (-not $Stub.Handle.AsyncWaitHandle.WaitOne(6000)) { try { $Stub.PowerShell.Stop() } catch { } }
    $Stub.PowerShell.Dispose()
}
