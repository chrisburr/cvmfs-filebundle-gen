# cvmfs-filebundle-gen

⚠️ This is an LLM generated proof-of-concept and will likely change once it has been tested against some real CVMFS repos ⚠️

Generate [CVMFS file-bundle](https://github.com/cvmfs/cvmfs) spec files by
statically analysing repository content, so that opening a trigger file on a
client prefetches everything it will need in parallel instead of paying one
network round trip per file.

The first (and currently only) heuristic targets Python: for every package
**and subpackage** in a `site-packages` directory, the transitive closure of
imports within its own subtree is computed from its `__init__.py` and
written as a `.cvmfsbundle-__init__.py` spec next to it. Importing the
package on a cold-cache client then warms every module it will read in one
parallel sweep.

Only the first `__init__.py` past a lazy boundary gets a trigger:

- **Eagerly imported** subpackages are inlined into their parent's bundle —
  Python always opens the parent first, so a nested trigger would only add
  a redundant spec fetch to the open path, and none is written.
- **Lazily loaded** subpackages (the scipy/`lazy_loader` pattern) get their
  own trigger: `import scipy` touches only scipy's small eager core, while
  `import scipy.optimize` opens `scipy/optimize/__init__.py` and fires the
  optimize bundle on demand.
- **PEP 810 `lazy import` statements** (Python 3.15+) are explicit lazy
  boundaries: their targets are excluded from the eager bundle, and a
  lazily-imported *plain module* gets a trigger spec of its own
  (`.cvmfsbundle-tool.py` next to `tool.py`) — reification opens that file
  first, so its bundle fires exactly at first use. Note that lazy imports
  defer execution while bundles remove fetch latency: the two compose, they
  do not compete.
- Imports that cross into *another* package's subtree are listed but not
  inlined — opening that package's `__init__.py` fires its own trigger, so
  prefetching chains and bundles stay small and non-overlapping.

Against scipy 1.16 this yields 26 specs; on `import scipy.optimize` the 11
fired triggers cover ~97 % of the 319 files the import actually loads, at
under 10 % over-fetch.

## Usage

```console
# Analyse a tree (repository checkout, environment prefix, or a
# site-packages directory) and write spec files in place:
cvmfs-filebundle-gen scan /cvmfs/example.cern.ch/software/env

# See what would be written first:
cvmfs-filebundle-gen scan --dry-run <path>

# Remove all specs previously written by this tool:
cvmfs-filebundle-gen clean <path>
```

Dependency paths inside a spec are absolute from the repository root. When
the scanned path is inside `/cvmfs/<repo>` the root is detected
automatically; otherwise pass `--repo-root` (it defaults to the scanned path).

Other flags:

- `--separator dash|dot` — the default is the `.cvmfsbundle-` form used by
  the publisher and presented at CHEP 2026; `dot` writes the
  `.cvmfsbundle.` form that older client code loads.
- `--force` — overwrite spec files not written by this tool. Without it,
  hand-written specs are always preserved (generated specs carry a
  `generated_by` marker and are always safe to regenerate).
- `--max-files N` — skip packages whose bundle would exceed N files.
- `--min-files N` (default 4) — skip packages whose bundle would contain
  fewer than N files. The client fetches the spec file serially before the
  trigger open completes, so a bundle only pays for itself from roughly
  three or four files upward; tiny bundles add latency and repository
  objects for nothing.

## How it works

1. **Discovery** — find `site-packages` directories under the given path.
2. **Analysis** — parse every reachable module with
   [ruff](https://github.com/astral-sh/ruff)'s Python parser and collect
   `import` / `from … import` statements at any nesting depth, plus
   `importlib.import_module("…")` and `__import__("…")` calls with literal
   arguments. Imports are resolved against the package itself (including
   relative imports and compiled extension modules); standard-library and
   cross-package imports resolve to nothing by design.
3. **Emission** — write one JSON spec per package in the format understood by
   the cvmfs client (`cvmfs/file_bundle.h`), skipping bundles below the
   `--min-files` threshold.

Imports inside function bodies are included even though they execute lazily:
for prefetching, over-approximation within a package is the right trade-off.
Against numpy 2.x this yields 98.8 % coverage of the files an actual
`import numpy` touches, at ~1.8× over-fetch by file count.

## Known limitations

- Fully dynamic imports (computed module names, plugin registries) are
  invisible to static analysis — e.g. PIL's image plugins. A future trace
  mode (importing the package under `sys.addaudithook` in the target
  interpreter) will cover these.
- Data files opened at import time (`certifi`'s PEM bundle, version files)
  are not detected.
- Namespace packages have no `__init__.py` to act as trigger and are skipped.
- The standard library is not yet bundled (planned: a bundle attached to the
  interpreter binary covering the startup set).
- Shared-library dependency closures (`DT_NEEDED`) of extension modules are
  not yet followed — the main source of remaining misses (e.g. scipy's
  `cython_blas`/`cython_lapack` `.so`s, loaded by other extension modules
  rather than by Python source).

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

Ruff's parser crates are consumed as git dependencies pinned to a release
tag (they are not published on crates.io); `compact_str`/`get-size2` are
pinned in `Cargo.lock` to the versions from ruff's own lockfile.
