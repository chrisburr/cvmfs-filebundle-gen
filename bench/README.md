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
2. Stratum 0: `./publish-variants.sh base` (A, B, C, F).
3. Any client: `./record-trace.sh > trace-B.txt`.
4. Stratum 0: `./publish-variants.sh traced trace-B.txt` (D, E).
5. Benchmark client, as root: `./client-setup.sh`, then `./run.sh`
   (see `run.sh` for options; `latency.sh` adds delay to CVMFS traffic only).
6. `./summarize.py results-*.csv`; `evaluate.py` replays a trace against a
   `scan --report` file or spec for static coverage numbers.
7. Diagnostics: `./run.sh -n 2 -t straces/ -o traced.csv`, then
   `./opens.py straces/*.strace` shows how long each login blocked in open()
   and on which files.
