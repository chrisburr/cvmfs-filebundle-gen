# cvmfs-filebundle-gen

⚠️ This is an LLM generated proof-of-concept and will likely change once it has been tested against some real CVMFS repos ⚠️

Generate [CVMFS file-bundle](https://github.com/cvmfs/cvmfs) spec files so
that opening a trigger file on a client prefetches, in parallel and in the
background, the files that will be needed next, instead of paying one
network round trip per file.

The first heuristic targets Python environments. It needs a client and
publisher with CernVM-FS 2.14.2 or later (asynchronous prefetching and the
suffixed spec name).

## What a client actually reads

Importing `pkg.mod` only `stat()`s `pkg/mod.py` (catalog metadata, no
download) and opens `pkg/__pycache__/mod.cpython-3XY.pyc`. So bundles list
the bytecode caches and are triggered by them, and the caches must be valid:

| cache state | files read on every import |
|---|---|
| valid timestamp or unchecked-hash | `.pyc` |
| stale timestamp (mtime/size changed after compiling), wrong magic | `.pyc` and `.py`, then recompiled in memory: CVMFS is read-only, so this happens on every client, every time |
| checked-hash (what `py_compile` writes when `SOURCE_DATE_EPOCH` is set) | `.pyc` and `.py` |
| missing | `.py`, compiled in memory |

`scan` therefore first makes every cache valid. Caches that are already
valid in the requested `--invalidation-mode` are left untouched; the rest are compiled with
[Serc](https://github.com/astral-experiments/serc), Astral's experimental
CPython bytecode compiler (3.12–3.15), as timestamp caches by default. While
Serc is experimental every cache to be written is also compiled by the
environment's own interpreter and compared (header and unmarshalled code
objects); CPython's output is what gets written.

## Bundles

Every module is parsed once into an import graph resolved along the
environment's real search path (stdlib, `lib-dynload`, `site-packages`,
namespace packages included). The bundle for a module lists the files its
import reads, most urgent first:

- **module-level imports**, followed transitively across packages, since they
  all execute at import time; `if TYPE_CHECKING:` blocks never execute and are
  ignored;
- extension modules and their shared libraries (`DT_NEEDED`, resolved via
  `RPATH`/`RUNPATH` and the environment's `lib/`, within the repository);
- then **function-level imports within the trigger's own package**, the
  likely-soon set;
- **PEP 810 `lazy import`** targets are excluded: they load at first use,
  when opening them fires their own trigger.

Every module is a candidate trigger. Python always imports parent packages
first, so whatever an ancestor's bundle already prefetches is removed from
its descendants' bundles: eagerly imported submodules end up empty and get no
spec, while lazily loaded ones (`scipy.optimize`, the
`from pkg.sub import x` pattern) keep their own. Bundles below `--min-files`
(default 4) are skipped and those above `--max-files` (default 400, spec
entries included) are truncated, least urgent last: the client's prefetch
queue, shared by every trigger, silently drops entries beyond roughly 600 in
flight.

What the interpreter does before running any code is left out of bundles.
Frozen modules (`os`, `site`, `codecs` and others since Python 3.11) are
compiled into the interpreter and never read, so they get no spec and are
never listed. Modules every startup loads (`encodings`, `.pth` hooks) are
listed only in each other's bundles: by the time any other trigger fires
they are already fetched. Both lists come from running the installation's
own interpreter (`bin/python3.X -I`); without one, a warning says so and
they stay in.

The interpreter gets a spec too, listing what every startup reads: its shared
libraries, `.pth` files and the startup modules. `--no-startup-bundle` turns
it off.

When a bundle contains another trigger, that trigger's spec is listed right
after it. The client loads specs one at a time on a single dispatcher
thread; prefetched, a spec load is a cache hit instead of a round trip, so a
burst of triggers whose files were themselves prefetched clears quickly.

Specs are named `.cvmfsbundle-<trigger>.cvmfsbundle`, so tools that scan by
extension (Lmod for `*.lua`) ignore them. A hand-written spec (of either name
form) or one from `trace` is never overwritten by a scan without `--force`; generated specs carry a
`generated_by` marker, and specs from earlier scans that no longer qualify
are removed.

## Catalogs

A client downloads a directory's whole file catalog the first time it looks
anything up in it. An environment with a single catalog makes every command
fetch the metadata of every package. `catalogs` adds `.cvmfscatalog` markers
so that commands only load what they use:

- `bin`, `lib`, `lib/python3.X`, `site-packages`, `lib-dynload` and
  `__pycache__`, which every command goes through, are never split off;
- packages, and other children of `lib`, `lib/python3.X` and `share`, get a
  catalog of their own from `--min-entries` (default 500) entries on;
- other top-level directories (`include`, `man`, `etc`, `conda-meta`) are
  rarely read while running software and get one from a fifth of that on.

Much smaller catalogs cost more in extra requests than they save in size, as
do catalogs nested in each other, which load one after the other. Markers
from elsewhere are left alone; the tool's own are updated by later runs.
Nearly empty catalogs above the environment are reported. Run it last, since
`scan` and `compile` add files.

## Usage

```console
# Everything at once, in place, on a finished environment (inside a publish
# transaction): valid caches, specs, then split catalogs
cvmfs-filebundle-gen optimize /cvmfs/example.cern.ch/software/env

# Only make caches valid and write specs:
cvmfs-filebundle-gen scan /cvmfs/example.cern.ch/software/env

# See what would happen first, and dump every bundle for inspection:
cvmfs-filebundle-gen scan --dry-run --report bundles.json <path>

# Only make the bytecode caches valid:
cvmfs-filebundle-gen compile <path>

# Split the environment's catalogs (after scan or compile):
cvmfs-filebundle-gen catalogs /cvmfs/example.cern.ch/software/env

# One spec from a recorded list of opened files (first-open order), e.g. to
# prefetch a whole login on the first file only it opens:
cvmfs-filebundle-gen trace --trigger <env>/bin/activate opened-files.txt

# Remove every spec and catalog marker this tool wrote:
cvmfs-filebundle-gen clean <path>
```

Dependency paths are absolute from the repository root, detected from
`/cvmfs/<repo>` or given with `--repo-root`. Other options:

- `--invalidation-mode timestamp|unchecked-hash`: `timestamp` (default)
  detects a source changed later without recompiling and degrades to a slow
  but correct import; `unchecked-hash` survives copies that lose mtimes but
  would then run stale code.
- `--verify auto|always|never`: compare against the environment's
  interpreter (`auto`: when `<prefix>/bin/python3.X` exists).
- `--no-compile`: bundle what clients read today without writing caches.
- `--no-cross-package`: follow imports only within the trigger's package.
- `--stdlib-triggers packages|all`: `packages` (default) writes no specs for
  plain standard-library modules (`typing`, `re`, `shutil`), which an earlier
  bundle has nearly always prefetched already.

`optimize` takes the options of `scan` and `catalogs`. With `--dry-run` its
catalog counts leave out the files it would have written first.

`bench/estimate.py` estimates what a command costs at a given latency, before
and after optimising, from one `strace` of it: see
[bench/README.md](bench/README.md#estimating-without-a-benchmark).

## Known limitations

- Fully dynamic imports (computed module names, plugin registries) and data
  files opened at import time are invisible to static analysis; `trace`
  covers them for a specific workload.
- Optimised (`-O`/`-OO`) caches are not handled.

## Installation

Tagged releases publish static binaries (Linux x86_64/aarch64 as fully
static musl builds — suitable for EL8/EL9 publisher nodes — plus macOS
arm64) with SHA256 checksums and SLSA build provenance attestations,
verifiable with `gh attestation verify`.

## Development

Rust is provided through [pixi](https://pixi.sh):

```console
pixi install
pixi run build
pixi run test
pixi run lint
```

CI runs formatting, clippy, tests (Linux and macOS via the committed
`pixi.lock`), and `cargo-deny` (RustSec advisories, duplicate-version and
source checks). GitHub Actions are pinned to commit SHAs; Renovate keeps
dependencies, lockfiles, and action pins updated with a 7-day cooldown on
new releases.

Serc pins ruff's parser crates to an exact `0.0.x` release; this crate
pins the same version so both share one AST.
