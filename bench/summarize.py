#!/usr/bin/env python3
"""Summarise run.sh results: median login time (IQR) per case and variant,
the time saved against B, and median requests and MB fetched during the login
and after the prefetch settled.

"saved vs B" is the median over iterations of B minus the variant in the same
iteration, with a bootstrap 95% interval: positive is faster than B, and an
interval containing 0 means no measured difference.

Runs that differ in workload, client settings or diagnostics are kept
apart. Logins during which lhcb.cern.ch changed revision are left out and
counted; so are latency runs whose packets were never delayed (the filters
missed the traffic), which are reported as an error.

  summarize.py results-*.csv
"""
import csv
import random
import statistics
import sys
from collections import defaultdict


def quartiles(xs):
    if len(xs) < 2:
        return xs[0], xs[0], xs[0]
    q = statistics.quantiles(xs, n=4)
    return q[0], statistics.median(xs), q[2]


def bootstrap(diffs, n=2000):
    rng = random.Random(0)
    meds = sorted(statistics.median(rng.choices(diffs, k=len(diffs))) for _ in range(n))
    return meds[int(0.025 * n)], meds[int(0.975 * n)]


def case(r):
    """What must be equal for two logins to be comparable."""
    labels = []
    if r.get("workload", "login") != "login":
        labels.append(r["workload"])
    if r.get("prefetch", "on") != "on":
        labels.append("prefetch off")
    if r.get("pool", "8") != "8":
        labels.append(f"pool {r['pool']}")
    if r.get("traced") == "1":
        labels.append("strace")
    if r.get("debuglog") == "1":
        labels.append("debuglog")
    order = ["cold", "warmcat", "warm"].index(r["scenario"])
    return ", ".join(labels), int(r["latency_ms"]), order, r["scenario"]


rows = []
for path in sys.argv[1:]:
    with open(path) as f:
        rows.extend(dict(r, file=path) for r in csv.DictReader(f))
failed = [r for r in rows if r["ok"] != "1"]
reloaded = [r for r in rows if r.get("lhcb_revision_changed") == "1"]
undelayed = [
    r for r in rows
    if int(r["latency_ms"]) > 0 and r.get("delayed_packets", "1") in ("0", "")
    # A warm login may legitimately send nothing.
    and (r["scenario"] != "warm" or float(r["requests_settled"]) > 0)
]
bad = {id(r) for r in failed + reloaded + undelayed}
groups = defaultdict(lambda: defaultdict(list))
for r in rows:
    if id(r) not in bad:
        groups[case(r)][r["variant"]].append(r)

for key in sorted(groups):
    labels, lat, _, scenario = key
    variants = groups[key]
    debug = any(r.get("debuglog") == "1" for g in variants.values() for r in g)
    print(f"\n### +{lat} ms, {scenario}" + (f" ({labels})" if labels else "") + "\n")
    print("| variant | n | median s (IQR) | saved vs B, s (95%) | requests | MB | requests settled "
          "| MB settled |" + (" dropped |" if debug else ""))
    print("|---|---|---|---|---|---|---|---|" + ("---|" if debug else ""))
    base = {(r["file"], r["iteration"]): float(r["seconds"]) for r in variants.get("B", [])}
    for v in sorted(variants):
        g = variants[v]
        q1, med, q3 = quartiles([float(r["seconds"]) for r in g])
        diffs = [
            base[k] - float(r["seconds"])
            for r in g if (k := (r["file"], r["iteration"])) in base
        ]
        saved = "-"
        if v != "B" and diffs:
            low, high = bootstrap(diffs)
            saved = f"{statistics.median(diffs):+.2f} ({low:+.2f} to {high:+.2f})"

        def m(name):
            return statistics.median(float(r[name]) for r in g)

        print(
            f"| {v} | {len(g)} | {med:.2f} ({q1:.2f}-{q3:.2f}) | {saved} | {m('requests'):.0f} "
            f"| {m('bytes') / 1e6:.1f} | {m('requests_settled'):.0f} | {m('bytes_settled') / 1e6:.1f} |"
            + (f" {m('dropped'):.0f} |" if debug else "")
        )
if reloaded:
    print(f"\n{len(reloaded)} logins left out: lhcb.cern.ch changed revision during them")
if undelayed:
    print(f"\nERROR: {len(undelayed)} logins with added latency delayed no packets: "
          "latency.sh did not match this host's CVMFS traffic; those rows are left out")
if failed:
    print(f"\n{len(failed)} failed logins:", *sorted({(r["variant"], r["scenario"]) for r in failed}))
