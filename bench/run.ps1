#requires -Version 5.1
<#
.SYNOPSIS
    Measure LeanRecall's runtime footprint (RSS, disk writes, VRAM) over time.

.DESCRIPTION
    Samples the running daemon (and, if present, the optional nvidia-smi GPU
    memory for the same PIDs) every few seconds and writes a CSV with columns:

        t,rss_mb,io_write_mb,vram_mb

    t            seconds since the first sample
    rss_mb       summed working set of leanrecalld.exe (MB)
    io_write_mb  cumulative bytes written by the process, in MB
    vram_mb      summed nvidia-smi compute-app memory for those PIDs (MB),
                 empty when nvidia-smi / a GPU is not available

    When the run finishes a summary is printed: median ("idle") RSS, peak RSS,
    peak VRAM, total written MB and the average write rate in GB/hour.

    Start leanrecalld first (with caption disabled for the baseline), then:

        .\bench\run.ps1 -Minutes 30
        .\bench\run.ps1 -Minutes 10 -IntervalSeconds 2 -OutFile .\idle.csv

    Compare runs with [caption] enabled / auto_spawn = true against the
    baseline to confirm the daemon footprint is unchanged while idle.

.PARAMETER ProcName
    Process name of the daemon. Default: leanrecalld (".exe" optional).

.PARAMETER Minutes
    How long to sample. Default: 30.

.PARAMETER IntervalSeconds
    Seconds between samples. Default: 5.

.PARAMETER OutFile
    CSV output path. Default: bench\footprint_<timestamp>.csv next to this script.
#>
param(
    [string]$ProcName = "leanrecalld",
    [double]$Minutes = 30,
    [double]$IntervalSeconds = 5,
    [string]$OutFile = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"
$inv = [System.Globalization.CultureInfo]::InvariantCulture

function Format-Num {
    param([double]$Value, [string]$Fmt = "0.0")
    return $Value.ToString($Fmt, $inv)
}

$baseName = $ProcName.Trim()
if ($baseName.EndsWith(".exe", [System.StringComparison]::OrdinalIgnoreCase)) {
    $baseName = $baseName.Substring(0, $baseName.Length - 4)
}
if ([string]::IsNullOrWhiteSpace($baseName)) {
    throw "ProcName must not be empty."
}
$wmiFilter = "Name='{0}.exe'" -f ($baseName -replace "'", "''")

if ($Minutes -le 0) { throw "Minutes must be greater than 0." }
if ($IntervalSeconds -le 0) { throw "IntervalSeconds must be greater than 0." }

if ([string]::IsNullOrWhiteSpace($OutFile)) {
    if ($PSScriptRoot) { $dir = $PSScriptRoot } else { $dir = (Get-Location).Path }
    $OutFile = Join-Path $dir ("footprint_{0}.csv" -f (Get-Date -Format "yyyyMMdd_HHmmss"))
}
$outFull = [System.IO.Path]::GetFullPath($OutFile)
$outDir = Split-Path -Parent $outFull
if ($outDir -and -not (Test-Path -LiteralPath $outDir)) {
    New-Item -ItemType Directory -Path $outDir -Force | Out-Null
}

function Get-TargetProcesses {
    # Win32_Process gives both WorkingSetSize and WriteTransferCount in one call.
    $procs = @(Get-CimInstance -ClassName Win32_Process -Filter $wmiFilter -ErrorAction SilentlyContinue)
    return $procs
}

function Get-VramByPid {
    # Returns @{ pid = MB } or $null when nvidia-smi is unavailable.
    if (-not $script:nvidiaSmi) { return $null }
    try {
        $lines = @(& $script:nvidiaSmi --query-compute-apps=pid,used_memory --format=csv,noheader,nounits 2>$null)
    } catch {
        return $null
    }
    if ($LASTEXITCODE -ne 0) { return $null }
    $map = @{}
    foreach ($line in $lines) {
        $text = [string]$line
        if ([string]::IsNullOrWhiteSpace($text)) { continue }
        $parts = $text.Split(",")
        if ($parts.Count -lt 2) { continue }
        $pidText = $parts[0].Trim()
        $memText = $parts[1].Trim()
        $pidVal = 0
        $memVal = 0.0
        if ([int]::TryParse($pidText, [ref]$pidVal) -and
            [double]::TryParse($memText, [System.Globalization.NumberStyles]::Float, $inv, [ref]$memVal)) {
            $map[$pidVal] = $memVal
        }
    }
    return $map
}

$script:nvidiaSmi = $null
$smi = Get-Command "nvidia-smi" -ErrorAction SilentlyContinue
if ($smi) { $script:nvidiaSmi = $smi.Source }

$initial = @(Get-TargetProcesses)
if ($initial.Count -eq 0) {
    Write-Error ("Process '{0}.exe' is not running. Start leanrecalld (or pass -ProcName) and try again." -f $baseName)
    exit 1
}

$gpuNote = if ($script:nvidiaSmi) { "nvidia-smi found" } else { "nvidia-smi not found (vram_mb empty)" }
Write-Host ("Sampling {0}.exe every {1}s for {2} min -> {3}" -f $baseName, (Format-Num $IntervalSeconds "0.##"), (Format-Num $Minutes "0.##"), $outFull)
Write-Host ("GPU: {0}" -f $gpuNote)

$rows = New-Object System.Collections.Generic.List[object]
$start = Get-Date
$deadline = $start.AddMinutes($Minutes)
$missing = 0
$maxSamples = [int][Math]::Ceiling(($Minutes * 60.0) / $IntervalSeconds) + 2

for ($i = 0; $i -lt $maxSamples; $i++) {
    $now = Get-Date
    $t = ($now - $start).TotalSeconds
    $procs = @(Get-TargetProcesses)
    if ($procs.Count -eq 0) {
        $missing++
        if ($missing -ge 3) {
            Write-Warning ("{0}.exe is no longer running; stopping the benchmark." -f $baseName)
            break
        }
    } else {
        $missing = 0
    }

    $rss = 0.0
    $io = 0.0
    $pids = @()
    foreach ($p in $procs) {
        $pids += [int]$p.ProcessId
        $rss += [double]$p.WorkingSetSize
        $io += [double]$p.WriteTransferCount
    }
    $rssMb = $rss / 1MB
    $ioMb = $io / 1MB

    $vramField = ""
    $vramTotal = $null
    $vramMap = Get-VramByPid
    if ($null -ne $vramMap) {
        $sum = 0.0
        foreach ($procId in $pids) {
            if ($vramMap.ContainsKey($procId)) { $sum += [double]$vramMap[$procId] }
        }
        $vramTotal = $sum
        $vramField = Format-Num $sum "0.0"
    }

    $row = [pscustomobject]@{
        T     = $t
        RssMb = $rssMb
        IoMb  = $ioMb
        Vram  = $vramTotal
    }
    $rows.Add($row)
    Write-Host ("  t={0,7}s  rss={1,7} MB  written={2,8} MB  vram={3}" -f (Format-Num $t "0.0"), (Format-Num $rssMb "0.0"), (Format-Num $ioMb "0.0"), $(if ($null -eq $vramTotal) { "n/a" } else { (Format-Num $vramTotal "0.0") + " MB" }))

    $now = Get-Date
    if ($now -ge $deadline) { break }
    $sleepMs = [int][Math]::Round(($deadline - $now).TotalMilliseconds)
    $stepMs = [int][Math]::Round($IntervalSeconds * 1000.0)
    if ($stepMs -lt 100) { $stepMs = 100 }
    if ($sleepMs -gt $stepMs) { $sleepMs = $stepMs }
    if ($sleepMs -gt 0) { Start-Sleep -Milliseconds $sleepMs }
}

# Write CSV with invariant decimal separators.
$sb = New-Object System.Text.StringBuilder
[void]$sb.AppendLine("t,rss_mb,io_write_mb,vram_mb")
foreach ($row in $rows) {
    $vram = if ($null -eq $row.Vram) { "" } else { Format-Num $row.Vram "0.0" }
    [void]$sb.AppendLine(("{0},{1},{2},{3}" -f (Format-Num $row.T "0.0"), (Format-Num $row.RssMb "0.0"), (Format-Num $row.IoMb "0.0"), $vram))
}
[System.IO.File]::WriteAllText($outFull, $sb.ToString(), (New-Object System.Text.UTF8Encoding($false)))

# ----- summary -------------------------------------------------------------
$rssValues = @($rows | ForEach-Object { $_.RssMb } | Sort-Object)
function Get-Median {
    param([double[]]$Values)
    if ($Values.Count -eq 0) { return 0.0 }
    $mid = [int][Math]::Floor($Values.Count / 2)
    if ($Values.Count % 2 -eq 1) { return $Values[$mid] }
    return ($Values[$mid - 1] + $Values[$mid]) / 2.0
}

$elapsed = if ($rows.Count -gt 0) { $rows[$rows.Count - 1].T } else { 0.0 }
$firstIo = if ($rows.Count -gt 0) { $rows[0].IoMb } else { 0.0 }
$lastIo = if ($rows.Count -gt 0) { $rows[$rows.Count - 1].IoMb } else { 0.0 }
$deltaIo = [Math]::Max(0.0, $lastIo - $firstIo)
$hours = $elapsed / 3600.0
$gbPerHour = if ($hours -gt 0) { ($deltaIo / 1024.0) / $hours } else { 0.0 }

$vramValues = @($rows | Where-Object { $null -ne $_.Vram -and $_.Vram -gt 0 } | ForEach-Object { [double]$_.Vram })
$peakVram = if ($vramValues.Count -gt 0) { ($vramValues | Measure-Object -Maximum).Maximum } else { $null }

Write-Host ""
Write-Host "===== LeanRecall footprint summary ====="
Write-Host ("CSV             : {0}" -f $outFull)
Write-Host ("Samples         : {0} over {1} s ({2} min)" -f $rows.Count, (Format-Num $elapsed "0.0"), (Format-Num ($elapsed / 60.0) "0.00"))
if ($rows.Count -gt 0) {
    $avg = ($rows | Measure-Object -Property RssMb -Average).Average
    $min = $rssValues[0]
    $max = $rssValues[$rssValues.Count - 1]
    $med = Get-Median -Values ([double[]]$rssValues)
    Write-Host ("RSS idle/median : {0} MB" -f (Format-Num $med "0.0"))
    Write-Host ("RSS avg / min / max : {0} / {1} / {2} MB" -f (Format-Num $avg "0.0"), (Format-Num $min "0.0"), (Format-Num $max "0.0"))
}
if ($null -ne $peakVram) {
    Write-Host ("Peak VRAM       : {0} MB" -f (Format-Num $peakVram "0.0"))
} else {
    Write-Host "Peak VRAM       : n/a (nvidia-smi not available or no GPU memory for this process)"
}
Write-Host ("Disk written    : {0} MB ({1} GB/hour)" -f (Format-Num $deltaIo "0.0"), (Format-Num $gbPerHour "0.000"))
