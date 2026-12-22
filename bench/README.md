# LbEnv login benchmark

Measures what valid bytecode caches and bundle specs do for
`source /cvmfs/lhcb.cern.ch/lib/LbEnv` by timing logins against copies of
the LbEnv environment published in a test repository.

| variant | contents |
|---|---|
| A | copy as deployed today |
| B | caches made valid (`compile`) |
| C | B + static bundle specs (`scan`) |
| D | B + one trace spec on `bin/activate` (`trace`) |
| E | C + D's trace spec |
| F | B + static specs, `--stdlib-triggers packages` |
| G | F + a spec on the interpreter for what every Python startup reads, and split catalogs: everything the tool does without a trace |

Keep this directory on a local disk on every machine: root, and the timer
that turns latency off, cannot read it from AFS.

1. On the stratum 0, the client and wherever the trace is recorded:
   `cp config.env.example config.env` and edit. `TOOL` matters on the
   stratum 0 only (build it with `pixi run cargo build --release`),
   `BENCH_USER` on the client only.
2. Stratum 0: `./publish-variants.sh base` (A, B, C, F, G; or name some). Each
   copy needs about 4 GB of scratch space. A failure while copying or
   generating aborts the transaction; a failed publish is left open to
   inspect (`cvmfs_server abort -f REPO` discards it).
3. Client: wait until `ls /cvmfs/REPO/lbenv-bench` shows the variants, then
   as a normal user `./record-trace.sh > trace-B.txt`; copy it to the
   stratum 0.
4. Stratum 0: `./publish-variants.sh traced trace-B.txt` (D, E).
5. Client, as root, inside tmux or screen: `./client-setup.sh`.
6. `./run.sh -n 2 -v "A B D" -s "cold warm" -l "0 50" -o smoke.csv` first,
   then the full `./run.sh`. One invocation per latency (`-l 50 -P`) limits
   what an interruption loses.
7. `./summarize.py FILES` prints medians and the time saved against B.
8. `./teardown.sh` on the client when done, and
   `./publish-variants.sh clean` on the stratum 0.

Further runs:

- `./run.sh -W lb-run` adds `lb-run --list DaVinci` to the login, which the
  trace behind D and E never saw.
- `./run.sh -n 2 -s cold -t straces/ -o traced.csv`, then
  `./opens.py straces/*.strace` with the stratum 0's `logs/` copied here:
  how long each login blocked in open(), and how much of that was on files
  an earlier trigger had already listed.
- Settings in `config.env` that need `./client-setup.sh` again afterwards:
  `BENCH_DEBUGLOG` (the `dropped` column counts prefetch entries the client
  dropped because its queue was full; slow, so not for timing),
  `BENCH_POOL_SIZE` and `BENCH_PREFETCH=off`.
- `evaluate.py` replays a trace against a `scan --report` file or spec for
  static coverage numbers (rewrite the trace's `/B/` paths to the variant's
  first).

## What the client side touches

- `/etc/cvmfs/config.d/REPO.local`: the benchmark's settings are appended
  to a copy of the original, which `teardown.sh` puts back. They pin the
  test repository to one proxy address, because the hosts behind a proxy
  alias have separate caches.
- `BENCH_CACHE_BASE`: a cache for the test repository alone. `run.sh`
  wipes `BENCH_CACHE_BASE/REPO` between logins only after checking that
  the running instance uses that base with an unshared cache;
  `client-setup.sh` refuses a non-empty directory it did not create, and
  every script refuses a path inside a system cache base.
- Only a repository that contains `BENCH_DIR`, i.e. the published variants,
  is ever set up. The setup is tied to that `REPO` and `BENCH_CACHE_BASE`:
  run `teardown.sh` before changing either in `config.env`.
- The test repository's mount: unmounted between logins, never by force.
  A busy mount stops the run.
- With latency on: a prio qdisc on the interface towards the proxies (only
  replacing the kernel's own default qdiscs) that delays packets to the repository's
  proxy and stratum 1 addresses and ports. Other repositories using the same
  proxy are delayed too. `run.sh` turns it off on exit or Ctrl-C, and a
  systemd timer turns it off after `BENCH_LATENCY_MAX` regardless. Check
  the timer once before relying on it:
  `BENCH_LATENCY_MAX=10s` in `config.env`, `./latency.sh on 10`, wait a
  minute or two (systemd may fire late), `./latency.sh show` prints nothing.
