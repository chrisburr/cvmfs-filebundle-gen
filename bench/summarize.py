#!/usr/bin/env python3
"""Summarise run.sh results: median login time (IQR) per latency, scenario
and variant, relative to variant A, with median requests and MB fetched
during the login and after the prefetch settled, and (debug-log runs)
the prefetch entries the client dropped.

Logins during which lhcb.cern.ch changed revision are left out and
counted; so are latency runs whose packets were never delayed (the
filters missed the traffic), which are reported as an error.

  summarize.py results-*.csv
"""
import csv
import statistics
import sys
from collections import defaultdict


def quartiles(xs):
    if len(xs) < 2:
        return xs[0], xs[0], xs[0]
    q = statistics.quantiles(xs, n=4)
    return q[0], statistics.median(xs), q[2]


rows = []
for path in sys.argv[1:]:
    with open(path) as f:
        rows.extend(csv.DictReader(f))
failed = [r for r in rows if r["ok"] != "1"]
reloaded = [r for r in rows if r.get("lhcb_revision_changed") == "1"]
undelayed = [
    r for r in rows
    if int(r["latency_ms"]) > 0 and r.get("delayed_packets", "1") in ("0", "")
    # A warm login may legitimately send nothing.
    and (r["scenario"] != "warm" or float(r["requests_settled"]) > 0)
]
groups = defaultdict(list)
for r in rows:
    if r["ok"] == "1" and r not in reloaded and r not in undelayed:
        scenario = r["scenario"] + (" (strace)" if r.get("traced") == "1" else "")
        scenario += " (debuglog)" if r.get("debuglog") == "1" else ""
        groups[(int(r["latency_ms"]), scenario, r["variant"])].append(r)

scenarios = [
    s + t
    for t in ("", " (strace)", " (debuglog)", " (strace) (debuglog)")
    for s in ("cold", "warmcat", "warm")
]
for lat in sorted({k[0] for k in groups}):
    for sc in [s for s in scenarios if any(k[:2] == (lat, s) for k in groups)]:
        print(f"\n### +{lat} ms, {sc}\n")
        debug = "debuglog" in sc
        print("| variant | n | median s (IQR) | vs A | requests | MB | requests settled | MB settled |"
              + (" dropped |" if debug else ""))
        print("|---|---|---|---|---|---|---|---|" + ("---|" if debug else ""))
        base = None
        for v in sorted({k[2] for k in groups if k[:2] == (lat, sc)}):
            g = groups[(lat, sc, v)]
            q1, med, q3 = quartiles([float(r["seconds"]) for r in g])
            if v == "A":
                base = med
            rel = f"{med / base:.2f}x" if base else "-"
            m = lambda key: statistics.median(float(r[key]) for r in g)
            print(
                f"| {v} | {len(g)} | {med:.2f} ({q1:.2f}-{q3:.2f}) | {rel} | {m('requests'):.0f} "
                f"| {m('bytes') / 1e6:.1f} | {m('requests_settled'):.0f} | {m('bytes_settled') / 1e6:.1f} |"
                + (f" {m('dropped'):.0f} |" if debug else "")
            )
if reloaded:
    print(f"\n{len(reloaded)} logins left out: lhcb.cern.ch changed revision during them")
if undelayed:
    print(f"\nERROR: {len(undelayed)} logins with added latency delayed no packets: "
          "latency.sh did not match this host's CVMFS traffic; those rows are left out")
if failed:
    print(f"\n{len(failed)} failed logins:", *{(r['variant'], r['scenario']) for r in failed})
