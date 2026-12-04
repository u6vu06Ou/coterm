<#
.SYNOPSIS
  Measure Windows Agent-API terminal create to the first interactive pwsh prompt.

.DESCRIPTION
  Run against a real, already-running Coterm on Windows 11 (pwsh 7 recommended;
  Windows PowerShell 5.1 also supports this benchmark). Coterm's default shell
  must be "pwsh". Each run starts immediately before POST /api/v1/agent/terminals
  and stops when the real wait endpoint reports the canonical "done" prompt—the
  same prompt signal used by the Linux U5 bench. It then closes only the new
  Agent-owned tile. No agent profile or external provider is launched.

  ProjectId is required and must name an existing Coterm project. You can copy
  one from an existing terminal's projectId in GET /api/v1/agent/sessions.
  Token resolution: -Token > COTERM_AGENT_TOKEN >
  %APPDATA%\Coterm\agent-api-token.txt. The token is never printed.

.EXAMPLE
  pwsh -NoProfile -File scripts/bench-terminal-launch.ps1 `
    -ProjectId 11111111-2222-3333-4444-555555555555 -Runs 10

.EXAMPLE
  pwsh -NoProfile -File scripts/bench-terminal-launch.ps1 `
    -ProjectId $id -BaseUrl http://127.0.0.1:43128 `
    -OutputPath .\launch-results.json -MedianBudgetMs 500

.NOTES
  Output includes per-run create/first-prompt milliseconds, median, maximum, and
  (median < budget) pass/fail. Two rate-limited mutations are used per run, so
  Runs is capped at 15 within Coterm's default 30-terminal-mutations/minute
  bucket. This script is Windows-only; scripts/bench-terminal-launch.py remains
  the Linux real-sidebar benchmark and is unchanged.
#>
[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)]
  [string]$ProjectId,

  [ValidateRange(1, 15)]
  [int]$Runs = 10,

  [ValidateRange(1, 300)]
  [int]$TimeoutSec = 30,

  [ValidateRange(0.001, 600000)]
  [double]$MedianBudgetMs = 500,

  [string]$Token,

  [string]$BaseUrl = 'http://127.0.0.1:43127',

  [string]$OutputPath = (Join-Path $PSScriptRoot '..\target\windows-terminal-launch-benchmark.json')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') {
  [Console]::Error.WriteLine('bench-terminal-launch: this Agent-API/pwsh benchmark must run on Windows.')
  exit 2
}
if ([string]::IsNullOrWhiteSpace($ProjectId)) {
  [Console]::Error.WriteLine('bench-terminal-launch: -ProjectId must be a non-empty existing project id.')
  exit 2
}
if (-not $Token) { $Token = $env:COTERM_AGENT_TOKEN }
if (-not $Token -and $env:APPDATA) {
  $tokenPath = Join-Path $env:APPDATA 'Coterm\agent-api-token.txt'
  if (Test-Path -LiteralPath $tokenPath -PathType Leaf) {
    $Token = (Get-Content -Raw -LiteralPath $tokenPath).Trim()
  }
}
if (-not $Token) {
  [Console]::Error.WriteLine('bench-terminal-launch: pass -Token, set COTERM_AGENT_TOKEN, or enable Settings -> Agent API.')
  exit 2
}

$Headers = @{ Authorization = "Bearer $($Token.Trim())" }
$AgentBase = "$($BaseUrl.TrimEnd('/'))/api/v1/agent"
$Health = Invoke-RestMethod -Method Get -Uri "$AgentBase/health" -TimeoutSec 10
if (-not $Health.ok -or -not $Health.enabled) {
  throw 'Coterm Agent API is not enabled.'
}

$Samples = [System.Collections.Generic.List[object]]::new()
for ($run = 1; $run -le $Runs; $run++) {
  $terminalId = $null
  $clock = [System.Diagnostics.Stopwatch]::StartNew()
  try {
    $createBody = @{ projectId = $ProjectId } | ConvertTo-Json -Compress
    $created = Invoke-RestMethod -Method Post -Uri "$AgentBase/terminals" `
      -Headers $Headers -ContentType 'application/json' -Body $createBody -TimeoutSec $TimeoutSec
    $createMs = $clock.Elapsed.TotalMilliseconds
    if (-not $created.ok -or -not $created.terminal.id) {
      throw 'Terminal create returned no terminal id.'
    }
    $terminalId = [string]$created.terminal.id
    if ($created.terminal.profile -ne 'pwsh') {
      throw "Coterm default shell is '$($created.terminal.profile)', not 'pwsh'."
    }

    $waitQuery = 'state=done&stopOn=error,blocked,approval_required&timeout=' + $TimeoutSec
    $waited = Invoke-RestMethod -Method Get `
      -Uri "$AgentBase/session/$([uri]::EscapeDataString($terminalId))/wait?$waitQuery" `
      -Headers $Headers -TimeoutSec ($TimeoutSec + 5)
    $firstPromptMs = $clock.Elapsed.TotalMilliseconds
    if (-not $waited.ok -or $waited.result.outcome -ne 'matched' -or $waited.result.state -ne 'done') {
      throw "First-prompt wait did not match done: $($waited.result | ConvertTo-Json -Compress -Depth 5)"
    }

    $Samples.Add([pscustomobject]@{
      run = $run
      createMs = [math]::Round($createMs, 2)
      firstPromptMs = [math]::Round($firstPromptMs, 2)
    })
    Write-Host ("Run {0}: create {1:N0} ms; create -> first pwsh prompt {2:N0} ms" -f $run, $createMs, $firstPromptMs)
  }
  finally {
    $clock.Stop()
    if ($terminalId) {
      try {
        Invoke-RestMethod -Method Post -Uri "$AgentBase/session/$([uri]::EscapeDataString($terminalId))/close" `
          -Headers $Headers -ContentType 'application/json' -Body '{}' -TimeoutSec 10 | Out-Null
      }
      catch {
        Write-Warning "Could not close benchmark terminal $terminalId`: $($_.Exception.Message)"
      }
    }
  }
}

$ordered = @($Samples | ForEach-Object { [double]$_.firstPromptMs } | Sort-Object)
$median = if ($ordered.Count % 2 -eq 1) {
  $ordered[[int]($ordered.Count / 2)]
} else {
  ($ordered[$ordered.Count / 2 - 1] + $ordered[$ordered.Count / 2]) / 2
}
$maximum = ($ordered | Measure-Object -Maximum).Maximum
$passed = $median -lt $MedianBudgetMs
$fullOutputPath = [IO.Path]::GetFullPath($OutputPath)
$outputDirectory = Split-Path -Parent $fullOutputPath
New-Item -ItemType Directory -Force -Path $outputDirectory | Out-Null
$report = [pscustomobject]@{
  ok = $passed
  shell = 'pwsh'
  measurement = 'Agent API create -> first canonical done prompt'
  runs = $Samples.ToArray()
  medianFirstPromptMs = [math]::Round($median, 2)
  maxFirstPromptMs = [math]::Round($maximum, 2)
  medianBudgetMs = $MedianBudgetMs
  measuredAtUtc = [DateTime]::UtcNow.ToString('o')
}
$report | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $fullOutputPath -Encoding UTF8
Write-Host "Report: $fullOutputPath"
$summary = "{0}: {1} pwsh launches; median {2:N1} ms; max {3:N1} ms; budget < {4:N1} ms" -f `
  $(if ($passed) { 'PASS' } else { 'FAIL' }), $Runs, $median, $maximum, $MedianBudgetMs
if ($passed) {
  Write-Host $summary
  exit 0
}
[Console]::Error.WriteLine($summary)
exit 1
