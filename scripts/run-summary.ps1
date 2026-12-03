<#
.SYNOPSIS
  Sums up one run's log: frame rate, the card's memory against its budget,
  and the unified memory bridge. For comparing two runs (A/B) of a change.

.EXAMPLE
  scripts\run-summary.ps1                  # the newest log
  scripts\run-summary.ps1 -Last 2          # the two newest, side by side
  scripts\run-summary.ps1 -Log C:\path\to\victory-...log
  scripts\run-summary.ps1 -SkipSeconds 180 # leave out the first 3 minutes (loading)
#>
param(
    [string]$Log,
    [int]$Last = 1,
    [int]$SkipSeconds = 120
)

$ErrorActionPreference = 'Stop'
$folder = Join-Path $env:LOCALAPPDATA 'victory\logs'

function Get-Percentile([double[]]$values, [double]$p) {
    if ($values.Count -eq 0) { return [double]::NaN }
    $sorted = $values | Sort-Object
    $i = [math]::Floor(($sorted.Count - 1) * $p)
    return $sorted[[int]$i]
}

function Read-Run([string]$path) {
    $ansi = [regex]'\x1b\[[0-9;]*m'
    $fpsLine = [regex]'^(\S+)\s+\S+\s+victory_gpu::host: ([0-9.]+) fps, ([0-9.]+) ms/frame \(([0-9.]+) preparing.*?\), (\d+) draws/frame'
    $roomLine = [regex]'^(\S+).*the texture queue''s room: (\d+) MB in use .* budget of (\d+) MB'
    $bridgeLine = [regex]'unified memory bridge: \d+ textures.*'
    $start = $null
    $fps = New-Object System.Collections.Generic.List[double]
    $prep = New-Object System.Collections.Generic.List[double]
    $draws = New-Object System.Collections.Generic.List[double]
    $over = 0; $rooms = 0; $worst = 0
    $bridge = $null; $switches = ''; $crash = $null
    foreach ($raw in [System.IO.File]::ReadLines($path)) {
        $line = $ansi.Replace($raw, '')
        if ($line.StartsWith('# console=')) { $switches = $line; continue }
        if ($line -match 'access violation|device (was )?(lost|removed)|panicked') { if (-not $crash) { $crash = $line.Substring(0, [math]::Min(220, $line.Length)) } }
        $m = $fpsLine.Match($line)
        if ($m.Success) {
            $t = [datetime]::Parse($m.Groups[1].Value)
            if (-not $start) { $start = $t }
            # Readings of menus and pauses (a few dozen draws) are not play.
            if (($t - $start).TotalSeconds -ge $SkipSeconds -and [int]$m.Groups[5].Value -ge 500) {
                $fps.Add([double]$m.Groups[2].Value)
                $prep.Add([double]$m.Groups[4].Value)
                $draws.Add([double]$m.Groups[5].Value)
            }
            continue
        }
        $m = $roomLine.Match($line)
        if ($m.Success) {
            $rooms++
            $past = [int]$m.Groups[2].Value - [int]$m.Groups[3].Value
            if ($past -gt 0) { $over++; if ($past -gt $worst) { $worst = $past } }
            continue
        }
        $m = $bridgeLine.Match($line)
        if ($m.Success) { $bridge = $m.Value }
    }
    $pick = { param($name) if ($switches -match "$name=([^\s']+)") { $Matches[1] } else { '-' } }
    [pscustomobject]@{
        Log                  = Split-Path $path -Leaf
        Bridge               = & $pick 'VICTORY_UNIFIED'
        TexturePool          = & $pick 'VICTORY_TEXTURE_POOL'
        FrameGen             = & $pick 'VICTORY_FRAMEGEN_X'
        'CPU saver (--lean)' = if ((& $pick 'VICTORY_TEXSPK_PASS_MS') -eq '4') { 'on' } else { 'off' }
        'VICTORY_TITLE_CPUS' = & $pick 'VICTORY_TITLE_CPUS'
        'Readings (play)'    = $fps.Count
        'Fps median'         = Get-Percentile $fps 0.5
        'Fps 5% low'         = Get-Percentile $fps 0.05
        'Preparing ms median'= Get-Percentile $prep 0.5
        'Draws median'       = Get-Percentile $draws 0.5
        'Readings under 10'  = ($fps | Where-Object { $_ -lt 10 }).Count
        'Card over budget'   = if ($rooms) { '{0} of {1} looks ({2:P0})' -f $over, $rooms, ($over / $rooms) } else { '-' }
        'Most over (MB)'     = $worst
        'Bridge, last line'  = if ($bridge) { $bridge } else { '-' }
        'First crash line'   = if ($crash) { $crash } else { '-' }
    }
}

$paths = if ($Log) { @($Log) } else {
    Get-ChildItem $folder -Filter *.log | Sort-Object LastWriteTime -Descending | Select-Object -First $Last | ForEach-Object FullName
}
if (-not $paths) { Write-Error "No log in $folder" }
$paths | ForEach-Object { Read-Run $_ } | Format-List
