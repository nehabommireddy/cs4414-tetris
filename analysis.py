#!/usr/bin/env python3
"""Turns benchmark results into tables and graphs for the final report.

Input layout (written by benchmark.py):
    results/<mode>/N<n>/ticks/*.txt        server tick stats (k i_k l_k)
    results/<mode>/N<n>/resources.csv      memory/CPU samples
    results/<mode>/N<n>/matches.csv        server match log (if the mode writes it)
    results/<mode>/N<n>/loadgen/games-*.csv, status-*.csv   client side

Output (in --out, default results/report/):
    summary.csv, summary.md          one row per (mode, N): the table view
    tick_interval_p99.png            QoS: tick jitter vs N
    tick_lateness_p99.png            QoS: accumulated drift vs N
    late_ticks.png                   QoS: share of ticks more than 1 ms late
    memory_pss.png                   memory vs N
    cpu.png                          CPU vs N
    queue_time_p95.png               matchmaking queue time vs N
    fun.png                          match fairness vs N
    interval_cdf_N<max>.png          tick-interval distribution at the largest N

Usage:  ./analysis.py [--results results] [--warmup 60] [--max-tick-files 3000]
"""

import argparse
import csv
import glob
import math
import random
from collections import defaultdict
from pathlib import Path

import numpy as np

T_US = 1_000_000 / 60

# Colors: the validated default palette (light mode), assigned in fixed order.
# Each mode also has its own marker and a direct label, so identity never
# depends on color alone.
MODES = ["async", "threads", "multi-process"]
STYLE = {
    "async": dict(color="#257de0", marker="o"),
    "threads": dict(color="#f47230", marker="s"),
    "multi-process": dict(color="#00b894", marker="^"),
}
TEXT = "#333333"
MUTED = "#8a8a8a"
GRID = "#e6e6e6"


# --------------------------------------------------------------------------
# Loading
# --------------------------------------------------------------------------

def pct(a, q):
    return float(np.percentile(a, q)) if len(a) else math.nan


def load_ticks(run_dir, max_files, rng):
    files = sorted(glob.glob(str(run_dir / "ticks" / "*.txt")))
    sampled = len(files) > max_files
    if sampled:
        files = rng.sample(files, max_files)
    intervals, lateness = [], []
    for path in files:
        data = np.fromstring(Path(path).read_text(), sep=" ")
        if data.size < 3:
            continue
        data = data.reshape(-1, 3)
        intervals.append(data[:, 1])
        lateness.append(data[:, 2])
    if not intervals:
        return None
    return np.concatenate(intervals), np.concatenate(lateness), len(files), sampled


def read_csv(path):
    with open(path, newline="") as f:
        return list(csv.DictReader(f))


def num(rows, key):
    return np.array([float(r[key]) for r in rows if r.get(key) not in (None, "")])


def summarize_run(mode, n, run_dir, args, rng):
    row = dict(mode=mode, N=n)

    ticks = load_ticks(run_dir, args.max_tick_files, rng)
    if ticks:
        iv, lt, nfiles, sampled = ticks
        row.update(
            games_with_ticks=nfiles,
            ticks_sampled=sampled,
            interval_mean_us=iv.mean(),
            interval_p50_us=pct(iv, 50),
            interval_p99_us=pct(iv, 99),
            interval_p999_us=pct(iv, 99.9),
            interval_max_us=iv.max(),
            jitter_mean_abs_us=np.abs(iv - T_US).mean(),
            lateness_p50_us=pct(lt, 50),
            lateness_p99_us=pct(lt, 99),
            lateness_max_us=lt.max(),
            late_ticks_pct=100.0 * (lt > 1000).mean(),
        )
        row["_iv"] = iv

    res_path = run_dir / "resources.csv"
    if res_path.exists():
        res = [r for r in read_csv(res_path) if float(r["elapsed_s"]) >= args.warmup]
        pss, rss, cpu = num(res, "pss_kb"), num(res, "rss_kb"), num(res, "cpu_pct")
        procs, threads = num(res, "processes"), num(res, "threads")
        mem = pss if len(pss) and pss.max() > 0 else rss
        row.update(
            mem_metric="PSS" if mem is pss else "RSS",
            mem_mean_mb=mem.mean() / 1024 if len(mem) else math.nan,
            mem_peak_mb=mem.max() / 1024 if len(mem) else math.nan,
            cpu_mean_pct=cpu.mean() if len(cpu) else math.nan,
            cpu_p95_pct=pct(cpu, 95),
            processes_peak=procs.max() if len(procs) else math.nan,
            threads_peak=threads.max() if len(threads) else math.nan,
        )
        vol, invol, t = num(res, "ctx_voluntary"), num(res, "ctx_involuntary"), num(res, "elapsed_s")
        if len(vol) > 1 and t[-1] > t[0]:
            # Totals summed over live processes can drop when a process exits,
            # so take the steady-state rate from positive deltas only.
            span = t[-1] - t[0]
            row["ctx_switches_per_s"] = (np.clip(np.diff(vol), 0, None).sum()
                                         + np.clip(np.diff(invol), 0, None).sum()) / span

    games = [r for p in glob.glob(str(run_dir / "loadgen" / "games-*.csv")) for r in read_csv(p)]
    if games:
        ok = [g for g in games if not g["error"]]
        q = num(ok, "queue_ms")
        row.update(
            games_ok=len(ok),
            games_failed=len(games) - len(ok),
            queue_p50_ms=pct(q, 50),
            queue_p95_ms=pct(q, 95),
            queue_p99_ms=pct(q, 99),
        )
        # Client-side check of the tick rate: frames received per second of game.
        rates = [float(g["ticks"]) / (float(g["game_ms"]) / 1000)
                 for g in ok if float(g["game_ms"] or 0) > 1000]
        if rates:
            row["client_tick_rate_hz"] = float(np.median(rates))
        # Fun (paradigm independent): how close each bot's win rate is to 50%.
        # fun = 1 - 2 * mean_b |winrate_b - 0.5| over bots with >= 3 games.
        # Draws count as half a win. 1 = every bot wins exactly half its games.
        per_bot = defaultdict(list)
        for g in ok:
            per_bot[g["bot"]].append({"win": 1.0, "draw": 0.5, "loss": 0.0}[g["result"]])
        dev = [abs(np.mean(v) - 0.5) for v in per_bot.values() if len(v) >= 3]
        if dev:
            row["fun_winrate"] = 1 - 2 * float(np.mean(dev))
        # Win rate per skill tier, for the "do stronger bots always win" discussion.
        tiers = defaultdict(list)
        for g in ok:
            tiers[g["tier"]].append({"win": 1.0, "draw": 0.5, "loss": 0.0}[g["result"]])
        for tier, v in tiers.items():
            row[f"winrate_{tier}"] = float(np.mean(v))

    status = [r for p in glob.glob(str(run_dir / "loadgen" / "status-*.csv")) for r in read_csv(p)]
    steady = [r for r in status if args.warmup <= float(r["elapsed_s"]) <= args.duration_cut]
    if steady:
        row["active_frac"] = float(np.mean([float(r["active_frac"]) for r in steady]))

    m_path = run_dir / "matches.csv"
    if m_path.exists():
        matches = read_csv(m_path)
        if matches:
            row["fun_elo_fairness"] = float(num(matches, "fairness").mean())
            row["elo_gap_median"] = float(np.median(np.abs(num(matches, "elo0") - num(matches, "elo1"))))
    return row


# --------------------------------------------------------------------------
# Plotting
# --------------------------------------------------------------------------

def setup_matplotlib():
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt
    plt.rcParams.update({
        "font.size": 10, "axes.edgecolor": MUTED, "axes.labelcolor": TEXT,
        "xtick.color": MUTED, "ytick.color": MUTED, "text.color": TEXT,
        "axes.spines.top": False, "axes.spines.right": False,
        "axes.grid": True, "grid.color": GRID, "grid.linewidth": 0.8,
        "legend.frameon": False, "figure.dpi": 100, "savefig.dpi": 200,
    })
    return plt


def line_vs_n(plt, rows, key, title, ylabel, out, reference=None, ylog=False):
    fig, ax = plt.subplots(figsize=(6.4, 4.0))
    plotted = False
    for mode in MODES:
        pts = sorted((r["N"], r[key]) for r in rows
                     if r["mode"] == mode and key in r and not math.isnan(r[key]))
        if not pts:
            continue
        xs, ys = zip(*pts)
        st = STYLE[mode]
        ax.plot(xs, ys, color=st["color"], marker=st["marker"], markersize=6,
                linewidth=2, label=mode)
        # Direct label at the last point, in the text color.
        ax.annotate(mode, (xs[-1], ys[-1]), xytext=(6, 0), textcoords="offset points",
                    va="center", fontsize=9, color=TEXT)
        plotted = True
    if not plotted:
        plt.close(fig)
        return
    if reference is not None:
        ax.axhline(reference[0], color=MUTED, linestyle="--", linewidth=1)
        ax.annotate(reference[1], (0.01, reference[0]), xycoords=("axes fraction", "data"),
                    xytext=(0, 4), textcoords="offset points", fontsize=8, color=MUTED)
    ax.set_xscale("log")
    if ylog:
        ax.set_yscale("log")
    ax.set_xlabel("concurrent bots (N)")
    ax.set_ylabel(ylabel)
    ax.set_title(title, loc="left", fontsize=11)
    ax.legend(loc="upper left")
    ax.margins(x=0.12)
    fig.tight_layout()
    fig.savefig(out)
    plt.close(fig)
    print("wrote", out)


def interval_cdf(plt, rows, out_dir):
    with_iv = [r for r in rows if "_iv" in r]
    if not with_iv:
        return
    n_max = max(r["N"] for r in with_iv)
    fig, ax = plt.subplots(figsize=(6.4, 4.0))
    for mode in MODES:
        r = next((r for r in with_iv if r["mode"] == mode and r["N"] == n_max), None)
        if r is None:
            continue
        iv = np.sort(r["_iv"]) / 1000
        y = np.arange(1, len(iv) + 1) / len(iv)
        st = STYLE[mode]
        ax.plot(iv, y, color=st["color"], linewidth=2, label=mode)
    ax.axvline(T_US / 1000, color=MUTED, linestyle="--", linewidth=1)
    ax.annotate("T = 16.67 ms", (T_US / 1000, 0.02), xytext=(4, 0),
                textcoords="offset points", fontsize=8, color=MUTED)
    ax.set_xscale("log")
    ax.set_xlabel("tick interval (ms, log scale)")
    ax.set_ylabel("fraction of ticks ≤ x")
    ax.set_title(f"Tick interval distribution at N = {n_max}", loc="left", fontsize=11)
    ax.legend(loc="lower right")
    fig.tight_layout()
    path = out_dir / f"interval_cdf_N{n_max}.png"
    fig.savefig(path)
    plt.close(fig)
    print("wrote", path)


# --------------------------------------------------------------------------

SUMMARY_COLS = [
    "mode", "N", "active_frac", "games_ok", "games_failed",
    "interval_p50_us", "interval_p99_us", "interval_p999_us", "jitter_mean_abs_us",
    "lateness_p99_us", "lateness_max_us", "late_ticks_pct", "client_tick_rate_hz",
    "mem_metric", "mem_mean_mb", "mem_peak_mb", "cpu_mean_pct", "cpu_p95_pct",
    "processes_peak", "threads_peak", "ctx_switches_per_s",
    "queue_p50_ms", "queue_p95_ms", "queue_p99_ms",
    "fun_winrate", "fun_elo_fairness", "elo_gap_median",
]


def fmt(v):
    if isinstance(v, float):
        if math.isnan(v):
            return ""
        return f"{v:.3f}" if abs(v) < 10 else f"{v:.0f}"
    return str(v)


def main():
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--results", default="results")
    ap.add_argument("--out", default=None)
    ap.add_argument("--warmup", type=float, default=60,
                    help="ignore the first seconds of each run (ramp-up)")
    ap.add_argument("--duration-cut", type=float, default=1e9,
                    help="ignore status samples after this many seconds (wind-down)")
    ap.add_argument("--max-tick-files", type=int, default=3000,
                    help="randomly sample at most this many games' tick files per run")
    ap.add_argument("--seed", type=int, default=0)
    args = ap.parse_args()

    results = Path(args.results)
    out_dir = Path(args.out) if args.out else results / "report"
    out_dir.mkdir(parents=True, exist_ok=True)
    rng = random.Random(args.seed)

    rows = []
    for mode in MODES:
        for run_dir in sorted((results / mode).glob("N*")):
            try:
                n = int(run_dir.name[1:])
            except ValueError:
                continue
            print(f"loading {mode} N={n}")
            rows.append(summarize_run(mode, n, run_dir, args, rng))
    if not rows:
        raise SystemExit(f"no runs under {results}/<mode>/N<n>/")
    rows.sort(key=lambda r: (r["N"], MODES.index(r["mode"])))

    extra = sorted({k for r in rows for k in r if k.startswith("winrate_")})
    cols = SUMMARY_COLS + extra
    with open(out_dir / "summary.csv", "w", newline="") as f:
        w = csv.writer(f)
        w.writerow(cols)
        for r in rows:
            w.writerow([fmt(r.get(c, math.nan)) for c in cols])
    with open(out_dir / "summary.md", "w") as f:
        f.write("| " + " | ".join(cols) + " |\n|" + "---|" * len(cols) + "\n")
        for r in rows:
            f.write("| " + " | ".join(fmt(r.get(c, math.nan)) for c in cols) + " |\n")
    print("wrote", out_dir / "summary.csv")

    plt = setup_matplotlib()
    line_vs_n(plt, rows, "interval_p99_us", "Tick interval, 99th percentile",
              "µs", out_dir / "tick_interval_p99.png",
              reference=(T_US, "ideal 16 667 µs"))
    line_vs_n(plt, rows, "lateness_p99_us", "Tick lateness (drift from schedule), 99th percentile",
              "µs", out_dir / "tick_lateness_p99.png", ylog=True)
    line_vs_n(plt, rows, "late_ticks_pct", "Ticks more than 1 ms behind schedule",
              "% of ticks", out_dir / "late_ticks.png")
    line_vs_n(plt, rows, "mem_mean_mb", "Server memory (PSS, summed over all server processes)",
              "MB", out_dir / "memory_pss.png", ylog=True)
    line_vs_n(plt, rows, "cpu_mean_pct", "Server CPU utilization (100% = one core)",
              "% CPU", out_dir / "cpu.png")
    line_vs_n(plt, rows, "queue_p95_ms", "Matchmaking queue time, 95th percentile",
              "ms", out_dir / "queue_time_p95.png", ylog=True)
    line_vs_n(plt, rows, "fun_winrate", "Fun: 1 − 2·mean |win rate − 50%| over bots",
              "fun (1 = every bot at 50%)", out_dir / "fun.png")
    interval_cdf(plt, rows, out_dir)


if __name__ == "__main__":
    main()
