<#
.SYNOPSIS
    Analyze and compare Copperframe / VIctory-RDNA gameplay logs and generate an HTML dashboard.
.EXAMPLE
    .\VIctory-RDNA\scripts\analyze-logs.ps1 -Logs .\victory-rdna-t10.log,.\victory-rdna-t13.log,.\victory-rdna-t14.log -Html .\victory-report.html
    .\VIctory-RDNA\scripts\analyze-logs.ps1 -Glob .\victory-rdna-t*.log -WarmMin 2 -Html .\victory-report.html
#>
param(
    [string[]]$Logs = @(),
    [string]$Glob = "",
    [double]$WarmMin = 2.0,
    [string]$Html = ""
)

$paths = [System.Collections.Generic.List[string]]::new()
foreach ($l in $Logs) { if (Test-Path $l) { $paths.Add((Resolve-Path $l).Path) } }
if ($Glob) {
    foreach ($f in (Get-ChildItem -Path $Glob -ErrorAction SilentlyContinue | Sort-Object LastWriteTime)) {
        if (-not $paths.Contains($f.FullName)) { $paths.Add($f.FullName) }
    }
}
if ($paths.Count -eq 0) {
    Write-Error "Provide -Logs or -Glob matching existing log files."
    exit 1
}

function Get-Stats([double[]]$vals) {
    if (-not $vals -or $vals.Count -eq 0) {
        return @{ n = 0; med = $null; avg = $null; p95 = $null; max = $null; min = $null }
    }
    $s = $vals | Sort-Object
    $n = $s.Count
    $med = if ($n % 2 -eq 1) { $s[[int]($n / 2)] } else { ($s[$n/2 - 1] + $s[$n/2]) / 2.0 }
    $avg = ($s | Measure-Object -Average).Average
    $p95 = $s[[Math]::Min($n - 1, [int]($n * 0.95))]
    return @{
        n   = $n
        med = [Math]::Round($med, 2)
        avg = [Math]::Round($avg, 2)
        p95 = [Math]::Round($p95, 2)
        max = [Math]::Round($s[$n - 1], 2)
        min = [Math]::Round($s[0], 2)
    }
}

$tsRx     = [regex]'(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+Z)'
$fpsRx    = [regex]'(\d+\.\d+) fps,\s+(\d+\.\d+) ms/frame \((\d+\.\d+) preparing: copies (\d+\.\d+) ms (\d+\.\d+) MB, textures (\d+\.\d+) ms (\d+\.\d+) MB;.*?(\d+) draws/frame'
$thinRx   = [regex]'\(VICTORY_THIN\): (\d+) in (\d+\.\d+) ms \(all threads\), (\d+\.\d+) lists'
$cardRx   = [regex]'nothing of ours queued (\d+\.\d+) ms \(the card about (\d+)% busy by this count\), (\d+\.\d+) ms of that while the submitting thread was working'
$submitRx = [regex]'submitting phases per frame: pre (\d+\.\d+) ms, ask_once (\d+\.\d+), stale (\d+\.\d+), refresh_front (\d+\.\d+), run_deferred (\d+\.\d+), prelude (\d+\.\d+), flush (\d+\.\d+), snapshots (\d+\.\d+), card_before (\d+\.\d+), heaps\+waiting (\d+\.\d+), send (\d+\.\d+) \(sum (\d+\.\d+) ms\)'
$texRefRx = [regex]'texture refreshes per frame, all threads: (\d+\.\d+) ms, .*?(\d+\.\d+) ms asking the write watch'
$texQRx   = [regex]'textures picked by index, the queue: (\d+) slots, (\d+) of them due \(the oldest written (\d+) frames ago\)'
$port1bRx = [regex]'renderer port 1B:.*'
$topBufRx = [regex]'top copied buffers per frame \(>=64KiB\): (.*)'
$exitRx   = [regex]'exited with code (-?\d+)'

$results = @()

foreach ($p in $paths) {
    $firstTs = $null
    $fps = [System.Collections.Generic.List[double]]::new()
    $draws = [System.Collections.Generic.List[double]]::new()
    $copyMb = [System.Collections.Generic.List[double]]::new()
    $gpuBusy = [System.Collections.Generic.List[double]]::new()
    $gpuIdle = [System.Collections.Generic.List[double]]::new()
    $subSum = [System.Collections.Generic.List[double]]::new()
    $refFront = [System.Collections.Generic.List[double]]::new()
    $askOnce = [System.Collections.Generic.List[double]]::new()
    $runDef = [System.Collections.Generic.List[double]]::new()
    $heapsW = [System.Collections.Generic.List[double]]::new()
    $thinUs = [System.Collections.Generic.List[double]]::new()
    $thinMs = [System.Collections.Generic.List[double]]::new()
    $texRef = [System.Collections.Generic.List[double]]::new()
    $texAge = [System.Collections.Generic.List[double]]::new()
    $lastPort1b = $null
    $lastTopBuf = $null
    $exitCode = $null

    foreach ($line in [System.IO.File]::ReadLines($p)) {
        $mTs = $tsRx.Match($line)
        $elapsedMin = 0.0
        if ($mTs.Success) {
            $ts = [DateTimeOffset]::Parse($mTs.Groups[1].Value)
            if ($null -eq $firstTs) { $firstTs = $ts }
            $elapsedMin = ($ts - $firstTs).TotalMinutes
        }
        $mEx = $exitRx.Match($line)
        if ($mEx.Success) { $exitCode = [int]$mEx.Groups[1].Value }
        $m1b = $port1bRx.Match($line)
        if ($m1b.Success) { $lastPort1b = $m1b.Value }
        $mTb = $topBufRx.Match($line)
        if ($mTb.Success) { $lastTopBuf = $mTb.Groups[1].Value }
        if ($elapsedMin -lt $WarmMin) { continue }

        $m = $fpsRx.Match($line)
        if ($m.Success) {
            $fps.Add([double]$m.Groups[1].Value)
            $copyMb.Add([double]$m.Groups[5].Value)
            $draws.Add([double]$m.Groups[8].Value)
            continue
        }
        $m = $thinRx.Match($line)
        if ($m.Success) {
            $calls = [double]$m.Groups[1].Value
            $ms = [double]$m.Groups[2].Value
            if ($calls -gt 0 -and $ms -lt 2500.0) {
                $thinUs.Add(($ms * 1000.0) / $calls)
                $thinMs.Add($ms)
            }
            continue
        }
        $m = $cardRx.Match($line)
        if ($m.Success) {
            $idle = [double]$m.Groups[1].Value
            if ($idle -lt 250.0) {
                $gpuIdle.Add($idle)
                $gpuBusy.Add([double]$m.Groups[2].Value)
            }
            continue
        }
        $m = $submitRx.Match($line)
        if ($m.Success) {
            $askOnce.Add([double]$m.Groups[2].Value)
            $refFront.Add([double]$m.Groups[4].Value)
            $runDef.Add([double]$m.Groups[5].Value)
            $heapsW.Add([double]$m.Groups[10].Value)
            $subSum.Add([double]$m.Groups[12].Value)
            continue
        }
        $m = $texRefRx.Match($line)
        if ($m.Success) { $texRef.Add([double]$m.Groups[1].Value); continue }
        $m = $texQRx.Match($line)
        if ($m.Success) { $texAge.Add([double]$m.Groups[3].Value); continue }
    }

    $results += [PSCustomObject]@{
        name             = [System.IO.Path]::GetFileName($p)
        exit_code        = $exitCode
        fps              = Get-Stats $fps.ToArray()
        draws            = Get-Stats $draws.ToArray()
        copy_mb          = Get-Stats $copyMb.ToArray()
        gpu_busy_pct     = Get-Stats $gpuBusy.ToArray()
        gpu_idle_ms      = Get-Stats $gpuIdle.ToArray()
        submit_ms        = Get-Stats $subSum.ToArray()
        refresh_front_ms = Get-Stats $refFront.ToArray()
        ask_once_ms      = Get-Stats $askOnce.ToArray()
        run_deferred_ms  = Get-Stats $runDef.ToArray()
        heaps_wait_ms    = Get-Stats $heapsW.ToArray()
        thin_us_call     = Get-Stats $thinUs.ToArray()
        thin_ms          = Get-Stats $thinMs.ToArray()
        tex_ref_ms       = Get-Stats $texRef.ToArray()
        tex_age_frames   = Get-Stats $texAge.ToArray()
        port_1b          = $lastPort1b
        top_copied_bufs  = $lastTopBuf
    }
}

$results | ForEach-Object {
    [PSCustomObject]@{
        Log       = $_.name
        Exit      = $_.exit_code
        'FPS med' = $_.fps.med
        'FPS max' = $_.fps.max
        Draws     = $_.draws.med
        'CopyMB'  = $_.copy_mb.med
        'GPU%'    = $_.gpu_busy_pct.med
        'Idle ms' = $_.gpu_idle_ms.med
        Submit    = $_.submit_ms.med
        Refresh   = $_.refresh_front_ms.med
        AskOnce   = $_.ask_once_ms.med
        'Thin us' = $_.thin_us_call.med
        'TexAge'  = $_.tex_age_frames.med
    }
} | Format-Table -AutoSize

foreach ($r in $results) {
    if ($r.port_1b -or $r.top_copied_bufs) {
        Write-Host "--- $($r.name) ---"
        if ($r.port_1b) { Write-Host "  $($r.port_1b)" }
        if ($r.top_copied_bufs) { Write-Host "  top copied buffers: $($r.top_copied_bufs)" }
    }
}

if ($Html) {
    $json = $results | ConvertTo-Json -Depth 6 -Compress
    $htmlDoc = @"
<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>VIctory-RDNA Benchmark Progression</title>
<script src="https://cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js"></script>
<style>
  body { font-family: system-ui, sans-serif; background: #0d1117; color: #e6edf3; margin: 24px; }
  h1, h2 { color: #58a6ff; }
  .grid { display: grid; grid-template-columns: repeat(auto-fit, minmax(460px, 1fr)); gap: 20px; margin-bottom: 24px; }
  .card { background: #161b22; border: 1px solid #30363d; border-radius: 10px; padding: 16px; }
  table { width: 100%; border-collapse: collapse; font-size: 13px; }
  th, td { border-bottom: 1px solid #30363d; padding: 8px 10px; text-align: right; }
  th:first-child, td:first-child { text-align: left; }
  th { color: #8b949e; }
</style>
</head>
<body>
<h1>VIctory-RDNA Benchmark Progression (Warm &ge; $WarmMin min)</h1>
<div class="card" style="margin-bottom:24px; overflow-x:auto;">
  <h2>Summary (Medians)</h2>
  <table id="tbl"></table>
</div>
<div class="grid">
  <div class="card"><h2>Median &amp; Peak FPS</h2><canvas id="cFps"></canvas></div>
  <div class="card"><h2>Submitting Thread Breakdown (ms)</h2><canvas id="cSub"></canvas></div>
  <div class="card"><h2>GPU Busy % vs GPU Idle (ms)</h2><canvas id="cGpu"></canvas></div>
  <div class="card"><h2>VICTORY_THIN (&mu;s/call) &amp; Texture Age (frames)</h2><canvas id="cThin"></canvas></div>
</div>
<script>
const raw = $json;
const R = Array.isArray(raw) ? raw : [raw];
const labels = R.map(r => r.name.replace(/^victory-rdna-/, '').replace(/\.log$/, ''));
const v = x => (x === null || x === undefined) ? '-' : x;

document.getElementById('tbl').innerHTML =
  '<tr><th>Log</th><th>Exit</th><th>FPS med</th><th>FPS max</th><th>Draws med</th><th>GPU busy%</th><th>GPU idle ms</th><th>Submit ms</th><th>refresh_front</th><th>ask_once</th><th>Thin us/call</th><th>Tex age (f)</th></tr>' +
  R.map(r => '<tr><td>'+r.name+'</td><td>'+v(r.exit_code)+'</td><td>'+v(r.fps.med)+'</td><td>'+v(r.fps.max)+'</td><td>'+v(r.draws.med)+'</td><td>'+v(r.gpu_busy_pct.med)+'%</td><td>'+v(r.gpu_idle_ms.med)+'</td><td>'+v(r.submit_ms.med)+'</td><td>'+v(r.refresh_front_ms.med)+'</td><td>'+v(r.ask_once_ms.med)+'</td><td>'+v(r.thin_us_call.med)+'</td><td>'+v(r.tex_age_frames.med)+'</td></tr>').join('');

new Chart(cFps, { type: 'bar', data: { labels, datasets: [
  { label: 'Median FPS', data: R.map(r => r.fps.med), backgroundColor: '#58a6ff' },
  { label: 'Peak FPS', data: R.map(r => r.fps.max), backgroundColor: '#3fb950' }
]}});
new Chart(cSub, { type: 'bar', data: { labels, datasets: [
  { label: 'refresh_front', data: R.map(r => r.refresh_front_ms.med), backgroundColor: '#f85149' },
  { label: 'ask_once', data: R.map(r => r.ask_once_ms.med), backgroundColor: '#d29922' },
  { label: 'run_deferred', data: R.map(r => r.run_deferred_ms.med), backgroundColor: '#a371f7' },
  { label: 'heaps+waiting', data: R.map(r => r.heaps_wait_ms.med), backgroundColor: '#79c0ff' }
]}, options: { scales: { x: { stacked: true }, y: { stacked: true } } }});
new Chart(cGpu, { type: 'line', data: { labels, datasets: [
  { label: 'GPU Busy %', data: R.map(r => r.gpu_busy_pct.med), borderColor: '#3fb950', tension: 0.2 },
  { label: 'GPU Idle ms', data: R.map(r => r.gpu_idle_ms.med), borderColor: '#f85149', tension: 0.2 }
]}});
new Chart(cThin, { type: 'line', data: { labels, datasets: [
  { label: 'Thin us/call', data: R.map(r => r.thin_us_call.med), borderColor: '#d29922', tension: 0.2 },
  { label: 'Tex queue age (frames)', data: R.map(r => r.tex_age_frames.med), borderColor: '#a371f7', tension: 0.2 }
]}});
</script>
</body>
</html>
"@
    Set-Content -Path $Html -Value $htmlDoc -Encoding UTF8
    Write-Host "Wrote HTML dashboard: $Html"
}
