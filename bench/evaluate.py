#!/usr/bin/env python3
"""Replay a trace of opened files against bundle specs.

Walks the trace in open order: opening a file that is a trigger queues its
dependencies; an opened file counts as covered if a trigger fired earlier
queued it. This is the static upper bound of what bundles can do; whether a
prefetch lands in time is what the timing benchmark measures.

  evaluate.py --repo-root /cvmfs/test.cern.ch TRACE SPEC_JSON [SPEC_JSON...]

SPEC_JSON is a `scan --report` file, or a bundle spec itself (for a trace
bundle; its trigger is given with --trigger).
"""
import argparse
import json
import os


def load(path, trigger, repo_root):
    with open(path) as f:
        text = f.read()
    while text.startswith("#"):
        text = text.split("\n", 1)[1]
    data = json.loads(text)
    if isinstance(data, list):
        return {e["trigger"]: e["dependencies"] for e in data}
    if not trigger:
        raise SystemExit(f"{path} is a single spec: pass --trigger")
    return {"/" + os.path.relpath(os.path.realpath(trigger), repo_root): data["dependencies"]}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("trace")
    ap.add_argument("specs", nargs="+")
    ap.add_argument("--repo-root", required=True)
    ap.add_argument("--trigger", help="trigger of a single-spec SPEC_JSON")
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args()

    root = os.path.realpath(args.repo_root)
    bundles = {}
    for s in args.specs:
        bundles.update(load(s, args.trigger, root))

    opened = []
    seen = set()
    with open(args.trace) as f:
        for line in f:
            p = line.strip()
            if not p:
                continue
            p = os.path.realpath(p)
            if not p.startswith(root + "/") or not os.path.isfile(p):
                continue
            rel = p[len(root):]
            if rel not in seen:
                seen.add(rel)
                opened.append(rel)

    def spec_of(trigger):
        d, _, name = trigger.rpartition("/")
        return f"{d}/.cvmfsbundle-{name}.cvmfsbundle"

    adding = 0
    enqueued = 0
    queued = set()
    fired = []
    covered = 0
    uncovered = []
    spec_hits = 0
    for rel in opened:
        if rel in queued:
            covered += 1
        else:
            uncovered.append(rel)
        if rel in bundles:
            fired.append(rel)
            spec_hits += spec_of(rel) in queued
            later = set(opened[opened.index(rel) + 1:])
            adding += any(d not in queued and d in later for d in bundles[rel])
            enqueued += len(bundles[rel])
            queued.update(bundles[rel])
    specs_queued = {q for q in queued if os.path.basename(q).startswith(".cvmfsbundle-")}
    queued -= specs_queued
    result = {
        "opened": len(opened),
        "triggers_fired": len(fired),
        "covered": covered,
        "coverage": round(covered / len(opened), 3) if opened else 0,
        "prefetched": len(queued),
        # What the client's queue sees, duplicates included: it holds ~600
        # entries in flight and drops the rest.
        "entries_enqueued": enqueued,
        "prefetched_unused": len(queued - seen),
        "specs_prefetched": len(specs_queued),
        "spec_loads_cached": spec_hits,
        "triggers_adding_files": adding,
        "first_trigger_index": opened.index(fired[0]) if fired else None,
    }
    if args.json:
        print(json.dumps(result))
    else:
        for k, v in result.items():
            print(f"{k:20} {v}")
        print("fired:", *fired[:15], sep="\n  ")
        print("uncovered:", *uncovered[:40], sep="\n  ")


if __name__ == "__main__":
    main()
