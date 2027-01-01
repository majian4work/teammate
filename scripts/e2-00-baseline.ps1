<#
.SYNOPSIS
  E2-00 Windows runtime/size baseline (docs/design/EPOCH2.md §7, §11). Sandbox-only.

.DESCRIPTION
  Builds the release binaries and harness examples, starts an isolated `--sandbox` tmated in a
  throwaway data dir (never the user's live daemon), then records:
    - cold start to first L1 status reply
    - idle CPU / RSS of tmated with 0 panes and of tmated + tmate-runner with 1 Login Shell pane
    - small control RPC p50/p99 and 4 KiB PTY burst round trip p50/p99
    - peak working set, release binary sizes, JSON codec cost (e2_00_codec_cost)
  Results are written as JSON to -OutFile.

  Memory fields (Windows process counters, summed over the sampled processes):
    - working_set_mib_at_end:          WorkingSet64, instantaneous, read at the end of the window
    - private_bytes_mib_at_end:        PrivateMemorySize64 (committed private bytes), same instant
    - peak_working_set_mib_since_start: PeakWorkingSet64, the process-lifetime maximum (not the window's)

  Every cargo build is checked individually; binary sizes are recorded only for packages built
  by this run (never for leftovers from an earlier build). With -SkipBuild nothing is built and
  sizes are not recorded.

.EXAMPLE
  pwsh scripts/e2-00-baseline.ps1 -IdleSeconds 60 -OutFile e2-00-windows.json
#>
param(
    [int]$IdleSeconds = 60,
    [string]$OutFile = "e2-00-windows.json",
    [switch]$SkipBuild,
    [switch]$SkipDesktop
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }
$rel = Join-Path $target 'release'

$products = @('tmated', 'tmate-runner', 'tmate')
if (-not $SkipDesktop) { $products += 'tmate-desktop' }
$built = @()
function Invoke-Cargo([string[]]$CargoArgs) {
    & cargo @CargoArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo $($CargoArgs -join ' ') failed" }
}
if (-not $SkipBuild) {
    Push-Location $repo
    try {
        Invoke-Cargo (@('build', '--release', '-q') + ($products | ForEach-Object { '-p', $_ }))
        $built = $products
        Invoke-Cargo @('build', '--release', '-q', '-p', 'tmate-protocol', '--example', 'e2_00_codec_cost')
        Invoke-Cargo @('build', '--release', '-q', '-p', 'tmate-client', '--example', 'e2_00_runtime_cost')
    }
    finally { Pop-Location }
}

$driver = Join-Path $rel 'examples\e2_00_runtime_cost.exe'
$daemon = Join-Path $rel 'tmated.exe'
$dataDir = Join-Path ([IO.Path]::GetTempPath()) ("tmate-e2-00-" + [guid]::NewGuid().ToString('N').Substring(0, 8))
New-Item -ItemType Directory -Path $dataDir | Out-Null

function Invoke-Driver([string]$Mode, [string[]]$Extra = @()) {
    $out = & $driver --daemon $daemon --data-dir $dataDir --mode $Mode @Extra
    if ($LASTEXITCODE -ne 0) { throw "driver --mode $Mode failed" }
    return ($out | Select-Object -Last 1 | ConvertFrom-Json)
}

function Get-SandboxProcs {
    # Only processes whose command line references the throwaway sandbox data dir.
    $all = Get-CimInstance Win32_Process
    $own = @($all | Where-Object { $_.CommandLine -and $_.CommandLine.Contains($dataDir) })
    $runners = @($own | Where-Object { $_.Name -eq 'tmate-runner.exe' })
    $shells = @($all | Where-Object { $runners.ProcessId -contains $_.ParentProcessId })
    [pscustomobject]@{
        Daemon  = @($own | Where-Object { $_.Name -eq 'tmated.exe' })
        Runners = $runners
        Shells  = $shells
    }
}

function Measure-Idle([int[]]$Pids, [int]$Seconds) {
    $procs = $Pids | ForEach-Object { Get-Process -Id $_ }
    $cpu0 = ($procs | ForEach-Object { $_.TotalProcessorTime.TotalMilliseconds } | Measure-Object -Sum).Sum
    $sw = [Diagnostics.Stopwatch]::StartNew()
    Start-Sleep -Seconds $Seconds
    $procs = $Pids | ForEach-Object { Get-Process -Id $_ }
    $cpu1 = ($procs | ForEach-Object { $_.TotalProcessorTime.TotalMilliseconds } | Measure-Object -Sum).Sum
    $wall = $sw.Elapsed.TotalMilliseconds
    [ordered]@{
        seconds            = $Seconds
        cpu_ms             = [math]::Round($cpu1 - $cpu0, 1)
        cpu_pct_of_one_core = [math]::Round(100 * ($cpu1 - $cpu0) / $wall, 3)
        working_set_mib_at_end          = [math]::Round((($procs | Measure-Object WorkingSet64 -Sum).Sum) / 1MB, 1)
        private_bytes_mib_at_end        = [math]::Round((($procs | Measure-Object PrivateMemorySize64 -Sum).Sum) / 1MB, 1)
        peak_working_set_mib_since_start = [math]::Round((($procs | Measure-Object PeakWorkingSet64 -Sum).Sum) / 1MB, 1)
    }
}

$result = [ordered]@{}
try {
    $cpu = Get-CimInstance Win32_Processor | Select-Object -First 1
    $os = Get-CimInstance Win32_OperatingSystem
    $result.environment = [ordered]@{
        commit  = (git -C $repo rev-parse --short HEAD)
        rustc   = (rustc --version)
        os      = "$($os.Caption) $($os.Version)"
        cpu     = $cpu.Name.Trim()
        logical_cpus = [Environment]::ProcessorCount
        ram_gib = [math]::Round($os.TotalVisibleMemorySize / 1MB, 1)
    }
    $result.binary_sizes_bytes = [ordered]@{}
    foreach ($b in $built) {
        $result.binary_sizes_bytes[$b] = (Get-Item (Join-Path $rel "$b.exe")).Length
    }

    $result.ready = Invoke-Driver ready
    Start-Sleep -Seconds 5
    $p = Get-SandboxProcs
    if ($p.Daemon.Count -ne 1) { throw "expected exactly one sandbox tmated, found $($p.Daemon.Count)" }
    $daemonPid = $p.Daemon[0].ProcessId
    $result.idle_0_panes = [ordered]@{ tmated = Measure-Idle @($daemonPid) $IdleSeconds }

    $result.pane = Invoke-Driver pane
    Start-Sleep -Seconds 10
    $p = Get-SandboxProcs
    $runnerPids = @($p.Runners.ProcessId)
    $shellPids = @($p.Shells.ProcessId)
    $result.idle_1_pane = [ordered]@{
        tmated       = Measure-Idle @($daemonPid) $IdleSeconds
        tmate_runner = Measure-Idle $runnerPids 10
        login_shell  = Measure-Idle $shellPids 10
    }

    $result.rpc = Invoke-Driver rpc
    $result.after_load = [ordered]@{
        tmated       = Measure-Idle @($daemonPid) 1
        tmate_runner = Measure-Idle $runnerPids 1
    }

    $codec = & (Join-Path $rel 'examples\e2_00_codec_cost.exe') --json
    if ($LASTEXITCODE -ne 0) { throw 'e2_00_codec_cost failed' }
    $result.codec = ($codec -join "`n" | ConvertFrom-Json)
}
finally {
    try { $result.shutdown = Invoke-Driver shutdown } catch { }
    Start-Sleep -Seconds 3
    $left = Get-SandboxProcs
    foreach ($proc in @($left.Daemon) + @($left.Runners)) {
        if ($proc) { Stop-Process -Id $proc.ProcessId -Force -ErrorAction SilentlyContinue }
    }
    Start-Sleep -Seconds 1
    Remove-Item -Recurse -Force $dataDir -ErrorAction SilentlyContinue
}

$result | ConvertTo-Json -Depth 8 | Set-Content -Encoding utf8 $OutFile
Write-Host "wrote $OutFile"
