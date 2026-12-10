#!/usr/bin/env python3
"""Benchmark driver for part 5. Run it on the *server* VM.

For each (mode, N) it:
  1. starts `tetris-server --mode <mode>` with a fresh leaderboard and with
     --tick-stats / --match-stats under results/<mode>/N<n>/,
  2. optionally starts load-generator on the client VMs over ssh (or locally,
     for localhost testing),
  3. samples the whole server process tree once per second:
       * memory: PSS (and RSS) summed over the server PID and all descendants.
         PSS splits shared pages between the processes that map them, so
         summing it across the multi-process server's children does not count
         the shared binary text N times (summing RSS would). Read from
         /proc/<pid>/smaps_rollup.
       * CPU: utime+stime deltas from /proc/<pid>/stat for live processes,
         plus the parent's cutime+cstime (children it has already reaped), so
         short-lived game processes are not missed. 100% = one core.
       * process count, thread count, and context switches (voluntary /
         involuntary) for the profiling discussion.
     If `pidstat` (sysstat) is installed, it also records
     `pidstat -C tetris-server -u -r -w -h 1` alongside for cross-checking.
  4. stops the server with SIGTERM and collects the client CSVs.

Examples
--------
  # localhost smoke test (load generator on the same machine)
  ./benchmark.py run --mode async -n 50 --duration 60 --local-loadgen

  # real experiment: 2 client VMs, each running half of the bots
  ./benchmark.py sweep --modes threads,async,multi-process \\
      --ns 10,100,500,1000,2000,5000 --duration 1800 \\
      --server-addr 10.128.0.2 --loadgen-hosts client1,client2 \\
      --remote-repo ~/cs4414-tetris
"""

import argparse
import csv
import os
import shlex
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent
SERVER_BIN = REPO / "target" / "release" / "tetris-server"
LOADGEN_BIN = REPO / "target" / "release" / "load-generator"
HAVE_PROC = Path("/proc/self/stat").exists()
CLK_TCK = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100


# --------------------------------------------------------------------------
# /proc sampling (Linux)
# --------------------------------------------------------------------------

def read_stat(pid):
    """Returns (ppid, utime, stime, cutime, cstime) in clock ticks, or None."""
    try:
        data = Path(f"/proc/{pid}/stat").read_text()
    except OSError:
        return None
    # comm may contain spaces; fields after the closing paren are fixed.
    fields = data[data.rindex(")") + 2:].split()
    return (int(fields[1]), int(fields[11]), int(fields[12]),
            int(fields[13]), int(fields[14]))


def descendants(root):
    """Root PID plus every process descended from it."""
    children = {}
    for entry in os.listdir("/proc"):
        if entry.isdigit():
            stat = read_stat(entry)
            if stat:
                children.setdefault(stat[0], []).append(int(entry))
    tree, stack = [], [root]
    while stack:
        pid = stack.pop()
        tree.append(pid)
        stack.extend(children.get(pid, []))
    return tree


def read_kb(path, keys):
    out = dict.fromkeys(keys, 0)
    try:
        with open(path) as f:
            for line in f:
                name, _, rest = line.partition(":")
                if name in out:
                    out[name] = int(rest.split()[0])
    except (OSError, ValueError, IndexError):
        pass
    return out


class ProcSampler:
    def __init__(self, root):
        self.root = root
        self.prev_cpu = None  # (time, total_ticks)

    def sample(self):
        pids = descendants(self.root)
        cpu_ticks = pss = rss = threads = vol = invol = 0
        alive = 0
        for pid in pids:
            stat = read_stat(pid)
            if not stat:
                continue
            alive += 1
            cpu_ticks += stat[1] + stat[2]
            if pid == self.root:
                cpu_ticks += stat[3] + stat[4]  # reaped children
            pss += read_kb(f"/proc/{pid}/smaps_rollup", ["Pss"])["Pss"]
            status = read_kb(f"/proc/{pid}/status",
                             ["VmRSS", "Threads", "voluntary_ctxt_switches",
                              "nonvoluntary_ctxt_switches"])
            rss += status["VmRSS"]
            threads += status["Threads"]
            vol += status["voluntary_ctxt_switches"]
            invol += status["nonvoluntary_ctxt_switches"]

        now = time.monotonic()
        cpu_pct = ""
        if self.prev_cpu is not None:
            dt = now - self.prev_cpu[0]
            # Clamp: a reaped child's time moves from "live" to cutime at
            # once, which can make a single delta jump. Never report < 0.
            dticks = max(0, cpu_ticks - self.prev_cpu[1])
            cpu_pct = round(100.0 * dticks / CLK_TCK / dt, 1) if dt > 0 else ""
        self.prev_cpu = (now, cpu_ticks)
        return dict(processes=alive, threads=threads, pss_kb=pss, rss_kb=rss,
                    cpu_pct=cpu_pct, ctx_voluntary=vol, ctx_involuntary=invol)


class PsSampler:
    """Fallback for macOS (local testing only): RSS and %CPU from `ps`."""

    def __init__(self, root):
        self.root = root

    def sample(self):
        out = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,rss=,%cpu="],
                             capture_output=True, text=True).stdout
        rows = [line.split() for line in out.splitlines() if line.strip()]
        kids = {}
        info = {}
        for pid, ppid, rss, cpu in rows:
            kids.setdefault(int(ppid), []).append(int(pid))
            info[int(pid)] = (int(rss), float(cpu))
        tree, stack = [], [self.root]
        while stack:
            p = stack.pop()
            if p in info:
                tree.append(p)
            stack.extend(kids.get(p, []))
        rss = sum(info[p][0] for p in tree)
        cpu = sum(info[p][1] for p in tree)
        return dict(processes=len(tree), threads="", pss_kb="", rss_kb=rss,
                    cpu_pct=round(cpu, 1), ctx_voluntary="", ctx_involuntary="")


FIELDS = ["elapsed_s", "processes", "threads", "pss_kb", "rss_kb", "cpu_pct",
          "ctx_voluntary", "ctx_involuntary", "sys_load1"]


# --------------------------------------------------------------------------
# One run
# --------------------------------------------------------------------------

def start_remote_loadgens(args, n, label):
    hosts = [h for h in args.loadgen_hosts.split(",") if h]
    procs = []
    per_host = [n // len(hosts) + (1 if i < n % len(hosts) else 0)
                for i in range(len(hosts))]
    for i, (host, bots) in enumerate(zip(hosts, per_host)):
        if bots == 0:
            continue
        for j in range(args.loadgens_per_host):
            share = bots // args.loadgens_per_host + (1 if j < bots % args.loadgens_per_host else 0)
            if share == 0:
                continue
            prefix = f"{label}-h{i}-{j}"
            cmd = (f"cd {args.remote_repo} && ./target/release/load-generator "
                   f"--server {args.server_addr}:{args.port} --resources resources "
                   f"-n {share} --duration-secs {args.duration} --prefix {prefix} "
                   f"--ramp-secs {args.ramp} --out /tmp/lg-{label} {args.loadgen_args}")
            log = open(args._run_dir / "loadgen" / f"{prefix}.log", "w")
            procs.append((host, label, subprocess.Popen(
                ["ssh", "-o", "BatchMode=yes", host, cmd], stdout=log, stderr=log)))
    return procs


def collect_remote(procs, run_dir):
    for host, label, proc in procs:
        proc.wait()
    for host in {h for h, _, _ in procs}:
        label = procs[0][1]
        subprocess.run(["scp", "-q", "-o", "BatchMode=yes",
                        f"{host}:/tmp/lg-{label}/*.csv", str(run_dir / "loadgen")])


def run_one(args, mode, n):
    label = f"{mode}-N{n}"
    run_dir = Path(args.results) / mode / f"N{n}"
    if run_dir.exists():
        if not args.overwrite:
            print(f"skip {label}: {run_dir} exists (use --overwrite)")
            return
        shutil.rmtree(run_dir)
    (run_dir / "loadgen").mkdir(parents=True)
    args._run_dir = run_dir

    server_cmd = [str(SERVER_BIN), "--resources", str(REPO / "resources"),
                  "--port", str(args.port), "--mode", mode,
                  "--leaderboard-path", str(run_dir / "leaderboard.json"),
                  "--tick-stats", str(run_dir / "ticks"),
                  "--match-stats", str(run_dir / "matches.csv")]
    if args.trace:
        server_cmd += ["--trace-dir", str(run_dir / "traces")]
    (run_dir / "command.txt").write_text(shlex.join(server_cmd) + "\n")

    server_log = open(run_dir / "server.log", "w")
    server = subprocess.Popen(server_cmd, stdout=server_log, stderr=server_log,
                              start_new_session=True)
    time.sleep(1.0)
    if server.poll() is not None:
        sys.exit(f"server failed to start; see {run_dir / 'server.log'}")

    pidstat = None
    if shutil.which("pidstat"):
        pidstat = subprocess.Popen(
            ["pidstat", "-C", "tetris-server", "-u", "-r", "-w", "-h", "1"],
            stdout=open(run_dir / "pidstat.txt", "w"), stderr=subprocess.DEVNULL)

    loadgens = []
    if args.local_loadgen:
        log = open(run_dir / "loadgen" / "local.log", "w")
        loadgens.append(subprocess.Popen(
            [str(LOADGEN_BIN), "--server", f"127.0.0.1:{args.port}",
             "--resources", str(REPO / "resources"), "-n", str(n),
             "--duration-secs", str(args.duration), "--prefix", label,
             "--ramp-secs", str(args.ramp), "--out", str(run_dir / "loadgen")]
            + shlex.split(args.loadgen_args), stdout=log, stderr=log))
    remote = start_remote_loadgens(args, n, label) if args.loadgen_hosts else []
    if not loadgens and not remote:
        print(f"[{label}] server up on :{args.port}. Start the load generators "
              f"now; sampling for {args.duration}s (+{args.tail}s tail).")

    sampler = ProcSampler(server.pid) if HAVE_PROC else PsSampler(server.pid)
    started = time.monotonic()
    end = started + args.duration + args.tail
    print(f"[{label}] running...")
    with open(run_dir / "resources.csv", "w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=FIELDS)
        writer.writeheader()
        try:
            while time.monotonic() < end:
                if server.poll() is not None:
                    print(f"[{label}] server exited early! see server.log")
                    break
                row = sampler.sample()
                row["elapsed_s"] = round(time.monotonic() - started, 1)
                row["sys_load1"] = os.getloadavg()[0]
                writer.writerow(row)
                f.flush()
                if args.local_loadgen and all(p.poll() is not None for p in loadgens):
                    break
                time.sleep(max(0.0, 1.0 - (time.monotonic() - started) % 1.0))
        except KeyboardInterrupt:
            print("interrupted; stopping")

    for p in loadgens:
        p.wait()
    if remote:
        collect_remote(remote, run_dir)
    if pidstat:
        pidstat.terminate()
    os.killpg(server.pid, signal.SIGTERM)  # whole group: includes game children
    try:
        server.wait(timeout=10)
    except subprocess.TimeoutExpired:
        os.killpg(server.pid, signal.SIGKILL)
    print(f"[{label}] done -> {run_dir}")


def main():
    p = argparse.ArgumentParser(description=__doc__,
                                formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = p.add_subparsers(dest="cmd", required=True)

    def common(sp):
        sp.add_argument("--duration", type=int, default=1800, help="workload seconds")
        sp.add_argument("--tail", type=int, default=30,
                        help="extra seconds of sampling after the workload")
        sp.add_argument("--ramp", type=int, default=30)
        sp.add_argument("--port", type=int, default=7878)
        sp.add_argument("--results", default=str(REPO / "results"))
        sp.add_argument("--local-loadgen", action="store_true",
                        help="run load-generator on this machine (testing only)")
        sp.add_argument("--loadgen-hosts", default="",
                        help="comma-separated ssh hosts that run load-generator")
        sp.add_argument("--loadgens-per-host", type=int, default=1)
        sp.add_argument("--server-addr", default="",
                        help="this server's internal IP, as seen by the clients")
        sp.add_argument("--remote-repo", default="~/cs4414-tetris")
        sp.add_argument("--loadgen-args", default="",
                        help='extra load-generator flags, e.g. "--tiers pro,weak"')
        sp.add_argument("--trace", action="store_true", help="also write game traces")
        sp.add_argument("--overwrite", action="store_true")

    r = sub.add_parser("run", help="one mode, one N")
    r.add_argument("--mode", required=True, choices=["threads", "async", "multi-process"])
    r.add_argument("-n", type=int, required=True)
    common(r)

    s = sub.add_parser("sweep", help="every mode x every N")
    s.add_argument("--modes", default="threads,async,multi-process")
    s.add_argument("--ns", default="10,100,500,1000,2000,5000,7500,10000")
    s.add_argument("--cooldown", type=int, default=15,
                   help="seconds between runs (lets TIME_WAIT sockets drain)")
    common(s)

    args = p.parse_args()
    if args.loadgen_hosts and not args.server_addr:
        p.error("--loadgen-hosts needs --server-addr")
    if not SERVER_BIN.exists():
        sys.exit("build first: cargo build --release")
    if not HAVE_PROC:
        print("note: no /proc (not Linux); using ps for RSS/CPU, so PSS isn't available")

    if args.cmd == "run":
        run_one(args, args.mode, args.n)
    else:
        for n in [int(x) for x in args.ns.split(",")]:
            for mode in args.modes.split(","):
                run_one(args, mode, n)
                time.sleep(args.cooldown)


if __name__ == "__main__":
    main()
