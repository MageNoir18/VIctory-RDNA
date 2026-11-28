#!/usr/bin/env python3
"""
Analyze and compare Copperframe / VIctory-RDNA gameplay logs.

Usage:
    python .\VIctory-RDNA\scripts\analyze-logs.py .\victory-rdna-t10.log .\victory-rdna-t13.log .\victory-rdna-t14.log
    python .\VIctory-RDNA\scripts\analyze-logs.py --glob ".\victory-rdna-t*.log" --html .\victory-report.html --warm-min 2
"""

import argparse
import glob
import json
import os
import re
import statistics
import sys
from datetime import datetime


TS_RE = re.compile(r"^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d+Z)")
FPS_RE = re.compile(
    r"(\d+\.\d+) fps,\s+(\d+\.\d+) ms/frame \((\d+\.\d+) preparing: copies (\d+\.\d+) ms (\d+\.\d+) MB, textures (\d+\.\d+) ms (\d+\.\d+) MB;.*?(\d+) draws/frame"
)
THIN_RE = re.compile(
    r"\(VICTORY_THIN\): (\d+) in (\d+\.\d+) ms \(all threads\), (\d+\.\d+) lists"
)
CARD_RE = re.compile(
    r"nothing of ours queued (\d+\.\d+) ms \(the card about (\d+)% busy by this count\), (\d+\.\d+) ms of that while the submitting thread was working"
)
SUBMIT_RE = re.compile(
    r"submitting phases per frame: pre (\d+\.\d+) ms, ask_once (\d+\.\d+), stale (\d+\.\d+), refresh_front (\d+\.\d+), run_deferred (\d+\.\d+), prelude (\d+\.\d+), flush (\d+\.\d+), snapshots (\d+\.\d+), card_before (\d+\.\d+), heaps\+waiting (\d+\.\d+), send (\d+\.\d+) \(sum (\d+\.\d+) ms\)"
)
TEX_REF_RE = re.compile(
    r"texture refreshes per frame, all threads: (\d+\.\d+) ms, .*?(\d+\.\d+) ms asking the write watch"
)
TEX_Q_RE = re.compile(
    r"textures picked by index, the queue: (\d+) slots, (\d+) of them due \(the oldest written (\d+) frames ago\)"
)
EXIT_RE = re.compile(r"exited with code (-?\d+)")


def parse_ts(line: str):
    m = TS_RE.match(line)
    if not m:
        return None
    try:
        return datetime.fromisoformat(m.group(1).replace("Z", "+00:00"))
    except ValueError:
        return None


def stats(vals):
    if not vals:
        return {"n": 0, "med": None, "avg": None, "p95": None, "max": None, "min": None}
    s = sorted(vals)
    p95_idx = min(len(s) - 1, int(len(s) * 0.95))
    return {
        "n": len(s),
        "med": round(statistics.median(s), 2),
        "avg": round(sum(s) / len(s), 2),
        "p95": round(s[p95_idx], 2),
        "max": round(s[-1], 2),
        "min": round(s[0], 2),
    }


def analyze_log(path: str, warm_min: float):
    first_ts = None
    fps_rows = []
    thin_ms, thin_us, thin_calls = [], [], []
    gpu_idle, gpu_busy, gpu_idle_sub = [], [], []
    submit_sum, ask_once, refresh_front, run_deferred, heaps_wait = [], [], [], [], []
    tex_ref, tex_ww, tex_due, tex_age = [], [], [], []
    exit_code = None

    with open(path, "r", encoding="utf-8", errors="replace") as f:
        for line in f:
            ts = parse_ts(line)
            if ts and first_ts is None:
                first_ts = ts
            elapsed_min = ((ts - first_ts).total_seconds() / 60.0) if (ts and first_ts) else 0.0

            m = EXIT_RE.search(line)
            if m:
                exit_code = int(m.group(1))

            if elapsed_min < warm_min:
                continue

            m = FPS_RE.search(line)
            if m:
                fps_rows.append(
                    {
                        "t": round(elapsed_min, 2),
                        "fps": float(m.group(1)),
                        "ms": float(m.group(2)),
                        "prep": float(m.group(3)),
                        "copy_ms": float(m.group(4)),
                        "copy_mb": float(m.group(5)),
                        "tex_ms": float(m.group(6)),
                        "tex_mb": float(m.group(7)),
                        "draws": int(m.group(8)),
                    }
                )
                continue

            m = THIN_RE.search(line)
            if m:
                calls = int(m.group(1))
                ms = float(m.group(2))
                if calls > 0 and ms < 2500.0:  # ignore window-close stalls
                    thin_calls.append(calls)
                    thin_ms.append(ms)
                    thin_us.append((ms * 1000.0) / calls)
                continue

            m = CARD_RE.search(line)
            if m:
                idle = float(m.group(1))
                if idle < 250.0:
                    gpu_idle.append(idle)
                    gpu_busy.append(float(m.group(2)))
                    gpu_idle_sub.append(float(m.group(3)))
                continue

            m = SUBMIT_RE.search(line)
            if m:
                ask_once.append(float(m.group(2)))
                refresh_front.append(float(m.group(4)))
                run_deferred.append(float(m.group(5)))
                heaps_wait.append(float(m.group(10)))
                submit_sum.append(float(m.group(12)))
                continue

            m = TEX_REF_RE.search(line)
            if m:
                tex_ref.append(float(m.group(1)))
                tex_ww.append(float(m.group(2)))
                continue

            m = TEX_Q_RE.search(line)
            if m:
                tex_due.append(int(m.group(2)))
                tex_age.append(int(m.group(3)))
                continue

    return {
        "name": os.path.basename(path),
        "path": path,
        "exit_code": exit_code,
        "fps": stats([r["fps"] for r in fps_rows]),
        "frame_ms": stats([r["ms"] for r in fps_rows]),
        "draws": stats([r["draws"] for r in fps_rows]),
        "copy_mb": stats([r["copy_mb"] for r in fps_rows]),
        "gpu_busy_pct": stats(gpu_busy),
        "gpu_idle_ms": stats(gpu_idle),
        "gpu_idle_sub_ms": stats(gpu_idle_sub),
        "submit_ms": stats(submit_sum),
        "refresh_front_ms": stats(refresh_front),
        "ask_once_ms": stats(ask_once),
        "run_deferred_ms": stats(run_deferred),
        "heaps_wait_ms": stats(heaps_wait),
        "thin_ms": stats(thin_ms),
        "thin_us_call": stats(thin_us),
        "thin_calls": stats(thin_calls),
        "tex_ref_ms": stats(tex_ref),
        "tex_ww_ms": stats(tex_ww),
        "tex_due": stats(tex_due),
        "tex_age_frames": stats(tex_age),
        "timeline": fps_rows,
    }


def fmt(val, suffix=""):
    return "-" if val is None else f"{val}{suffix}"


def print_table(results):
    headers = [
        "Log",
        "Exit",
        "FPS med/max",
        "Draws med",
        "GPU busy%",
        "GPU idle",
        "Submit ms",
        "Refresh",
        "AskOnce",
        "Thin us/c",
        "TexAge",
    ]
    rows = []
    for r in results:
        fps_str = f"{fmt(r['fps']['med'])}/{fmt(r['fps']['max'])}"
        rows.append(
            [
                r["name"],
                str(r["exit_code"]) if r["exit_code"] is not None else "?",
                fps_str,
                fmt(r["draws"]["med"]),
                fmt(r["gpu_busy_pct"]["med"], "%"),
                fmt(r["gpu_idle_ms"]["med"], "ms"),
                fmt(r["submit_ms"]["med"], "ms"),
                fmt(r["refresh_front_ms"]["med"], "ms"),
                fmt(r["ask_once_ms"]["med"], "ms"),
                fmt(r["thin_us_call"]["med"]),
                fmt(r["tex_age_frames"]["med"], "f"),
            ]
        )
    widths = [max(len(h), *(len(row[i]) for row in rows)) for i, h in enumerate(headers)]
    sep = "+-" + "-+-".join("-" * w for w in widths) + "-+"
    print(sep)
    print("| " + " | ".join(h.ljust(widths[i]) for i, h in enumerate(headers)) + " |")
    print(sep)
    for row in rows:
        print("| " + " | ".join(row[i].ljust(widths[i]) for i, _ in enumerate(headers)) + " |")
    print(sep)


def write_html(results, out_path: str):
    data_json = json.dumps(results)
    html = f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<title>VIctory-RDNA Benchmark Progression</title>
<script src="https://cdn.jsdelivr.net/npm/chart.js@4.4.1/dist/chart.umd.min.js"></script>
<style>
  body {{ font-family: system-ui, sans-serif; background: #0d1117; color: #e6edf3; margin: 24px; }}
  h1, h2 {{ color: #58a6ff; }}
  .grid {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(460px, 1fr)); gap: 20px; margin-bottom: 24px; }}
  .card {{ background: #161b22; border: 1px solid #30363d; border-radius: 10px; padding: 16px; }}
  table {{ width: 100%; border-collapse: collapse; font-size: 13px; }}
  th, td {{ border-bottom: 1px solid #30363d; padding: 8px 10px; text-align: right; }}
  th:first-child, td:first-child {{ text-align: left; }}
  th {{ color: #8b949e; }}
</style>
</head>
<body>
<h1>VIctory-RDNA Benchmark Progression</h1>
<div class="card" style="margin-bottom:24px; overflow-x:auto;">
  <h2>Summary (Warm Medians)</h2>
  <table id="tbl"></table>
</div>
<div class="grid">
  <div class="card"><h2>Median &amp; Peak FPS</h2><canvas id="cFps"></canvas></div>
  <div class="card"><h2>Submitting Thread Breakdown (ms)</h2><canvas id="cSub"></canvas></div>
  <div class="card"><h2>GPU Busy % vs GPU Idle (ms)</h2><canvas id="cGpu"></canvas></div>
  <div class="card"><h2>VICTORY_THIN (&mu;s/call) &amp; Texture Age (frames)</h2><canvas id="cThin"></canvas></div>
</div>
<script>
const R = {data_json};
const labels = R.map(r => r.name.replace(/^victory-rdna-/, '').replace(/\\.log$/, ''));

const tbl = document.getElementById('tbl');
tbl.innerHTML = '<tr><th>Log</th><th>Exit</th><th>FPS med</th><th>FPS max</th><th>Draws med</th><th>GPU busy%</th><th>GPU idle ms</th><th>Submit ms</th><th>refresh_front</th><th>ask_once</th><th>Thin us/call</th><th>Tex age (f)</th></tr>' +
  R.map(r => `<tr><td>${{r.name}}</td><td>${{r.exit_code ?? '?'}}</td><td>${{r.fps.med ?? '-'}}</td><td>${{r.fps.max ?? '-'}}</td><td>${{r.draws.med ?? '-'}}</td><td>${{r.gpu_busy_pct.med ?? '-'}}%</td><td>${{r.gpu_idle_ms.med ?? '-'}}</td><td>${{r.submit_ms.med ?? '-'}}</td><td>${{r.refresh_front_ms.med ?? '-'}}</td><td>${{r.ask_once_ms.med ?? '-'}}</td><td>${{r.thin_us_call.med ?? '-'}}</td><td>${{r.tex_age_frames.med ?? '-'}}</td></tr>`).join('');

new Chart(cFps, {{
  type: 'bar',
  data: {{ labels, datasets: [
    {{ label: 'Median FPS', data: R.map(r => r.fps.med), backgroundColor: '#58a6ff' }},
    {{ label: 'Peak FPS', data: R.map(r => r.fps.max), backgroundColor: '#3fb950' }}
  ]}}
}});
new Chart(cSub, {{
  type: 'bar',
  data: {{ labels, datasets: [
    {{ label: 'refresh_front', data: R.map(r => r.refresh_front_ms.med), backgroundColor: '#f85149' }},
    {{ label: 'ask_once', data: R.map(r => r.ask_once_ms.med), backgroundColor: '#d29922' }},
    {{ label: 'run_deferred', data: R.map(r => r.run_deferred_ms.med), backgroundColor: '#a371f7' }},
    {{ label: 'heaps+waiting', data: R.map(r => r.heaps_wait_ms.med), backgroundColor: '#79c0ff' }}
  ]}},
  options: {{ scales: {{ x: {{ stacked: true }}, y: {{ stacked: true }} }} }}
}});
new Chart(cGpu, {{
  type: 'line',
  data: {{ labels, datasets: [
    {{ label: 'GPU Busy %', data: R.map(r => r.gpu_busy_pct.med), borderColor: '#3fb950', tension: 0.2 }},
    {{ label: 'GPU Idle ms', data: R.map(r => r.gpu_idle_ms.med), borderColor: '#f85149', tension: 0.2 }}
  ]}}
}});
new Chart(cThin, {{
  type: 'line',
  data: {{ labels, datasets: [
    {{ label: 'Thin us/call', data: R.map(r => r.thin_us_call.med), borderColor: '#d29922', tension: 0.2 }},
    {{ label: 'Tex queue age (frames)', data: R.map(r => r.tex_age_frames.med), borderColor: '#a371f7', tension: 0.2 }}
  ]}}
}});
</script>
</body>
</html>
"""
    with open(out_path, "w", encoding="utf-8") as f:
        f.write(html)
    print(f"Wrote HTML report: {out_path}")


def main():
    ap = argparse.ArgumentParser(description="Analyze VIctory-RDNA logs.")
    ap.add_argument("logs", nargs="*", help="Log file paths")
    ap.add_argument("--glob", dest="glob_pat", help="Glob pattern for log files")
    ap.add_argument("--warm-min", type=float, default=2.0, help="Skip first N minutes (default: 2.0)")
    ap.add_argument("--html", help="Optional path to write HTML report with charts")
    args = ap.parse_args()

    paths = list(args.logs)
    if args.glob_pat:
        paths.extend(sorted(glob.glob(args.glob_pat)))
    if not paths:
        ap.error("Provide log files or --glob")

    results = [analyze_log(p, args.warm_min) for p in paths if os.path.isfile(p)]
    print_table(results)
    if args.html:
        write_html(results, args.html)


if __name__ == "__main__":
    main()
