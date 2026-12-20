#!/usr/bin/env python3
"""Summarise run.sh results: median login time (IQR) per latency, scenario
and variant, relative to variant A, with median requests and MB fetched
during the login and after the prefetch settled.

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
groups = defaultdict(list)
for r in rows:
    if r["ok"] == "1":
        scenario = r["scenario"] + (" (strace)" if r.get("traced") == "1" else "")
        groups[(int(r["latency_ms"]), scenario, r["variant"])].append(r)

scenarios = [s + t for t in ("", " (strace)") for s in ("cold", "warmcat", "warm")]
for lat in sorted({k[0] for k in groups}):
    for sc in [s for s in scenarios if any(k[:2] == (lat, s) for k in groups)]:
        print(f"\n### +{lat} ms, {sc}\n")
        print("| variant | n | median s (IQR) | vs A | requests | MB | requests settled | MB settled |")
        print("|---|---|---|---|---|---|---|---|")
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
            )
if failed:
    print(f"\n{len(failed)} failed logins:", *{(r['variant'], r['scenario']) for r in failed})
