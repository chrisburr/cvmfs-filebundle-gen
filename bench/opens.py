#!/usr/bin/env python3
"""Where did each login wait? Reads `run.sh -t` traces (strace -f -tt -T)
and sums the time open() blocked on files of the test repository: in CVMFS
a (non-chunked) file is downloaded inside open(), so a long open is a file
whose prefetch had not landed yet.

  opens.py [--repo test.cern.ch] [--threshold-ms 2] straces/*.strace
  opens.py --detail straces/50-cold-C-1.strace

Trace names are LATENCY-SCENARIO-VARIANT-ITERATION.strace. An open counts as
blocked when it took longer than the threshold (default: 2 ms, or half the
added latency if that is larger; 0.5 ms without added latency).

With the scan reports next to it (--reports DIR, default logs/, holding
VARIANT-report.json) the last columns count the blocked opens of files that
an earlier trigger had already listed: prefetches that came too late or were
dropped, which is what a better client could fix. For D and E the trace
spec is not in the reports.
"""
import argparse
import json
import os
import re
import statistics
from collections import defaultdict

CALL = re.compile(r'^(\d+)\s+\S+\s+(open|openat)\((?:[^,]+, )?"([^"]+)"(.*)$')
RESUMED = re.compile(r"^(\d+)\s+\S+\s+<\.\.\. (open|openat) resumed>(.*)$")
RESULT = re.compile(r"= (-?\d+)[^<]*<([\d.]+)>\s*$")


def opens(path, repo_prefix):
    """(file, seconds) for each successful open under repo_prefix."""
    pending = {}
    for line in open(path, errors="replace"):
        m = CALL.match(line)
        if m:
            pid, _, file, rest = m.groups()
            if rest.rstrip().endswith("<unfinished ...>"):
                pending[pid] = file
                continue
        else:
            m = RESUMED.match(line)
            if not m:
                continue
            pid, _, rest = m.groups()
            file = pending.pop(pid, None)
            if file is None:
                continue
        r = RESULT.search(rest)
        if r and int(r.group(1)) >= 0 and file.startswith(repo_prefix):
            yield file, float(r.group(2))


def threshold(latency_ms, override):
    if override is not None:
        return override / 1000
    return max(0.002, latency_ms / 2000) if latency_ms else 0.0005


def late(times, limit, bundles, root):
    """Blocked opens of files a trigger opened earlier had listed."""
    listed, out = set(), []
    for file, seconds in times:
        rel = os.path.normpath(file)[len(root):]
        if seconds > limit and rel in listed:
            out.append(seconds)
        listed.update(bundles.get(rel, ()))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("traces", nargs="+")
    ap.add_argument("--repo", help="repository name (default: from config.env)")
    ap.add_argument("--threshold-ms", type=float)
    ap.add_argument("--detail", action="store_true", help="list blocked files per trace")
    ap.add_argument("--reports", default=os.path.join(
        os.path.dirname(os.path.abspath(__file__)), "logs"))
    args = ap.parse_args()
    repo = args.repo
    if not repo:
        conf = os.path.join(os.path.dirname(os.path.abspath(__file__)), "config.env")
        for line in open(conf):
            if line.startswith("REPO="):
                repo = line.split("=", 1)[1].split("#")[0].strip().strip("'\"")
    prefix = f"/cvmfs/{repo}/"

    groups = defaultdict(list)
    reports = {}
    for t in args.traces:
        name = os.path.basename(t).removesuffix(".strace")
        lat, scenario, variant, _ = name.split("-", 3)
        limit = threshold(int(lat), args.threshold_ms)
        times = list(opens(t, prefix))
        blocked = [(f, s) for f, s in times if s > limit]
        if variant not in reports:
            report = os.path.join(args.reports, f"{variant}-report.json")
            reports[variant] = {}
            if os.path.exists(report):
                with open(report) as f:
                    reports[variant] = {e["trigger"]: e["dependencies"] for e in json.load(f)}
        missed = late(times, limit, reports[variant], prefix[:-1])
        groups[(int(lat), scenario, variant)].append(
            (len(times), len(blocked), sum(s for _, s in blocked),
             len(missed), sum(missed))
        )
        if args.detail:
            print(f"\n{name}: {len(blocked)} of {len(times)} opens blocked, "
                  f"{sum(s for _, s in blocked):.2f} s")
            for f, s in sorted(blocked, key=lambda x: -x[1])[:25]:
                kind = "dir " if os.path.isdir(f) else "    "
                print(f"  {s * 1000:8.1f} ms  {kind}{f[len(prefix):]}")

    print("\n| latency ms | scenario | variant | logins | opens | blocked opens | blocked s "
          "| of those already listed | s |")
    print("|---|---|---|---|---|---|---|---|---|")
    for (lat, sc, v), rows in sorted(groups.items()):
        med = lambda i: statistics.median(r[i] for r in rows)
        print(f"| {lat} | {sc} | {v} | {len(rows)} | {med(0):.0f} | {med(1):.0f} | {med(2):.2f} "
              f"| {med(3):.0f} | {med(4):.2f} |")


if __name__ == "__main__":
    main()
