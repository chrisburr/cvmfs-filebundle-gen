# LbEnv login benchmark

Measures what bundle specs (and valid bytecode caches) do for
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

1. `cp config.env.example config.env` and edit (both machines).
2. Stratum 0: `./publish-variants.sh base` (A, B, C, F). A failure while
   copying or generating aborts the transaction; a failed publish is left
   open to inspect (`cvmfs_server abort -f REPO` discards it).
3. Any client: `./record-trace.sh > trace-B.txt`.
4. Stratum 0: `./publish-variants.sh traced trace-B.txt` (D, E).
5. Benchmark client, as root, inside tmux or screen: `./client-setup.sh`,
   then `./run.sh` (see `run.sh` for options; `latency.sh` adds delay to
   CVMFS traffic only).
6. `./summarize.py results-*.csv`; `evaluate.py` replays a trace against a
   `scan --report` file or spec for static coverage numbers (rewrite the
   trace's `/B/` paths to the variant's first).
7. Diagnostics:
   - `./run.sh -n 2 -t straces/ -o traced.csv`, then
     `./opens.py straces/*.strace` shows how long each login blocked in
     open() and on which files.
   - Set `BENCH_DEBUGLOG` in `config.env`, re-run `./client-setup.sh`, then
     `./run.sh -n 2 -s cold -o debuglog.csv`: the `dropped` column counts
     prefetch entries the client dropped because its queue was full. Clear
     `BENCH_DEBUGLOG` and re-run `./client-setup.sh` afterwards.
   - `BENCH_POOL_SIZE` (prefetch threads) works the same way.
8. `./teardown.sh` when done: latency off, the test repository's `.local`
   restored, its benchmark cache removed.

## What the client side touches

- `/etc/cvmfs/config.d/REPO.local`: the benchmark's settings are appended
  to a backup of the original, which `teardown.sh` puts back.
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
