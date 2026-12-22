#!/usr/bin/env python3
"""Estimate what a command costs on a CVMFS client, from one trace of it.

Record the command anywhere its files are readable, with caches warm:

  strace -f -ttt -T -s 0 -e trace=%file -o cmd.strace COMMAND
  estimate.py cmd.strace --env /cvmfs/REPO/path/to/env

and compare with another copy of the environment (other specs, catalogs),
without recording again:

  estimate.py cmd.strace --env ENV --as OTHER_ENV [--as ...]

It replays the file accesses against a simulation of the CernVM-FS 2.14.2
client: catalogs load one after the other on first use, open() waits for the
file's download, opening a trigger queues its spec on one dispatcher thread,
which feeds a bounded queue read by --pool fetcher threads. Specs and catalog
markers are read from the environment's directory, which need not be
published. Files outside the repository count as cached.

A trace of an environment with stale bytecode caches can be used for one with
valid caches (sources, and the time spent compiling them, are left out), but
not the other way round.
"""
import argparse
import functools
import heapq
import json
import os
import re
import struct
import zlib
from collections import deque

# Fitted to the LbEnv benchmark (see README.md); seconds and bytes.
CONSTANTS = {
    "request": 0.0012,  # per request, on top of the added latency
    "bandwidth": 73e6,  # of the client's download thread, compressed
    "catalog": 12e-9,  # loading a catalog, per compressed byte
}
TCP_WINDOW = 14600  # initial congestion window: 10 segments
CATALOG_BYTES = 88  # compressed, per entry
CHUNKED = 4 << 20  # larger files are stored in chunks
CHUNK = 5.1e6  # their average size
PIPE = 65536  # the client's queues are pipes
PIPE_HEADER = 12
STRACE_SPEED = 0.4  # of a command run without strace, in time

CALL = re.compile(r"^(?:(\d+)\s+)?(\d+\.\d+) (\w+)\((.*)$")
RESUMED = re.compile(r"^(?:\d+\s+)?\d+\.\d+ <\.\.\. ")
PATH = re.compile(r'"(/[^"]*)"')
OPENS = {"open", "openat", "execve"}


class Tree:
    """What the client would see of the files under a repository root."""

    def __init__(self, root):
        self.root = os.path.realpath(root)
        self.exists = functools.lru_cache(None)(os.path.lexists)
        self.real = functools.lru_cache(None)(os.path.realpath)
        self.isfile = functools.lru_cache(None)(os.path.isfile)
        self.file = functools.lru_cache(None)(self._file)
        self.spec = functools.lru_cache(None)(self._spec)
        self.catalog_size = functools.lru_cache(None)(self._catalog_size)
        self.cache_of = functools.lru_cache(None)(self._cache_of)
        self.catalogs = functools.lru_cache(None)(self._catalogs)

    def inside(self, path):
        return path.startswith(self.root + "/")

    def _file(self, path):
        """(compressed size, size)"""
        packer, size, packed = zlib.compressobj(), 0, 0
        with open(path, "rb") as f:
            while block := f.read(1 << 20):
                size += len(block)
                packed += len(packer.compress(block))
        return packed + len(packer.flush()), size

    def _cache_of(self, source):
        """The bytecode cache Python would load instead of source, if any.
        (Checked-hash caches do not count: they read the source as well.)"""
        directory, name = os.path.split(source)
        try:
            caches = os.listdir(f"{directory}/__pycache__")
        except OSError:
            return None
        for cache in caches:
            if re.fullmatch(re.escape(name[:-3]) + r"\.cpython-\d+\.pyc", cache):
                cache = f"{directory}/__pycache__/{cache}"
                with open(cache, "rb") as f:
                    flags, mtime, size = struct.unpack("<4x3I", f.read(16))
                st = os.stat(source)
                if flags == 1 or (
                    flags == 0
                    and mtime == int(st.st_mtime) & 0xFFFFFFFF
                    and size == st.st_size & 0xFFFFFFFF
                ):
                    return cache
        return None

    def _spec(self, trigger):
        """(spec file, dependencies) or None"""
        directory, name = os.path.split(trigger)
        for spec in (f"{directory}/.cvmfsbundle-{name}.cvmfsbundle",
                     f"{directory}/.cvmfsbundle-{name}"):
            if self.exists(spec):
                with open(spec) as f:
                    text = "".join(line for line in f if not line.startswith("#"))
                return spec, [
                    self.root + d if d.startswith("/") else os.path.normpath(f"{directory}/{d}")
                    for d in json.loads(text)["dependencies"]
                ]
        return None

    def _catalogs(self, directory):
        """Nested catalogs to load before entries of directory are known."""
        if not self.inside(directory):
            return ()
        above = self.catalogs(os.path.dirname(directory))
        return above + (directory,) if self.exists(f"{directory}/.cvmfscatalog") else above

    def _catalog_size(self, mountpoint):
        entries, todo = 0, [mountpoint]
        while todo:
            with os.scandir(todo.pop()) as it:
                for e in it:
                    entries += 1
                    if e.is_dir(follow_symlinks=False) and not self.exists(
                        f"{e.path}/.cvmfscatalog"
                    ):
                        todo.append(e.path)
        return entries * CATALOG_BYTES


def accesses(trace, env, target):
    """(seconds since the previous one, path, opened, listed) per access, in
    order, with env's paths moved to target."""
    env, target = env.rstrip("/"), target.rstrip("/")
    out, previous = [], None
    with open(trace, errors="replace") as f:
        for line in f:
            m = CALL.match(line)
            if not m or RESUMED.match(line):
                continue
            time, call, args = float(m[2]), m[3], m[4]
            gap = 0.0 if previous is None else max(0.0, time - previous)
            previous = time
            found = PATH.search(args)
            path = found[1] if found else ""
            if path == env or path.startswith(env + "/"):
                path = target + path[len(env):]
            opened = call in OPENS and " = -1 " not in args
            out.append((gap, path, opened, "O_DIRECTORY" in args))
    return out


def replayable(tree, steps):
    """Resolve accesses into [cpu, catalogs, file to open or None]."""
    out, cpu = [], 0.0

    def add(path, opened, listed):
        nonlocal cpu
        needed = []
        real = tree.real(path)
        for p in dict.fromkeys((os.path.normpath(path), real)):
            if tree.inside(p):
                needed += tree.catalogs(p if listed else os.path.dirname(p))
        if not needed and not tree.inside(real):
            return
        file = real if opened and tree.inside(real) and tree.isfile(real) else None
        out.append((cpu, tuple(dict.fromkeys(needed)), file))
        cpu = 0.0

    compiling = False
    for gap, path, opened, listed in steps:
        cpu += 0 if compiling else gap
        compiling = False
        if not path:
            continue
        if opened and path.endswith(".py"):
            cache = tree.cache_of(tree.real(path))
            if cache:
                path, compiling = cache, True
        add(path, opened, listed)
        # The kernel opens a script's interpreter itself.
        if out and opened and out[-1][2]:
            with open(out[-1][2], "rb") as f:
                head = f.readline(512)
            if head.startswith(b"#!"):
                interpreter = head[2:].split()[0].decode(errors="replace")
                # `env python` is looked up, and traced, by env itself.
                if interpreter.startswith("/"):
                    add(interpreter, True, False)
    out.append((cpu, (), None))
    return out


class Client:
    """Discrete-event simulation: processes are generators yielding either
    seconds to sleep or a one-element list to wait on (see `done`)."""

    def __init__(self, tree, steps, latency, pool, prefetch, warm_catalogs, cpu_scale, constants):
        self.tree, self.steps, self.latency = tree, steps, latency
        self.pool, self.prefetch, self.c = pool, prefetch, constants
        self.cpu_scale = cpu_scale
        self.warm_catalogs = warm_catalogs
        self.now, self.sequence, self.events = 0.0, 0, []
        self.cached, self.running = set(), {}
        self.connections = []  # idle ones' congestion windows
        self.queues = {"trigger": deque(), "file": deque()}
        self.queued_bytes = {"trigger": 0, "file": 0}
        self.idle = {"trigger": deque(), "file": deque()}
        self.requests = self.bytes = self.dropped = self.waits = 0
        self.waited = {"catalogs": 0.0, "listed files": 0.0, "other files": 0.0}
        self.listed = set()
        self.busy_until = 0.0  # the client's one download thread

    def later(self, seconds, process):
        self.sequence += 1
        heapq.heappush(self.events, (self.now + seconds, self.sequence, process))

    def done(self, event):
        for process in event[0]:
            self.later(0, process)
        event[0] = None

    def run(self):
        finished = [None]

        def command():
            yield from self.command()
            finished[0] = self.now, self.requests, self.bytes

        self.later(0, command())
        if self.prefetch:
            self.later(0, self.dispatcher())
            for _ in range(self.pool):
                self.later(0, self.fetcher())
        while self.events:
            self.now, _, process = heapq.heappop(self.events)
            for what in process:
                if isinstance(what, list):
                    if what[0] is None:
                        continue
                    what[0].append(process)
                else:
                    self.later(what, process)
                break
        return finished[0]

    def transfer(self, size):
        """One request: a round trip, plus one for every time the server has
        to wait for acknowledgements, plus one to connect."""
        trips = 1
        if self.connections:
            window = self.connections.pop()
        else:
            window = TCP_WINDOW
            trips += 1
        sent = window
        while sent < size:
            trips += 1
            window *= 2
            sent += window
        self.requests += 1
        self.bytes += size
        yield trips * self.latency + self.c["request"]
        # One thread receives, decompresses and hashes for all transfers.
        start = max(self.now, self.busy_until)
        self.busy_until = start + size / self.c["bandwidth"]
        yield self.busy_until - self.now
        self.connections.append(window)

    def once(self, key, job):
        """Run job unless done; wait for it if it is running already."""
        if key in self.cached:
            return
        if key in self.running:
            yield self.running[key]
            return
        event = self.running[key] = [[]]
        yield from job
        self.cached.add(key)
        del self.running[key]
        self.done(event)

    def load_catalogs(self, needed):
        if self.warm_catalogs:
            return
        for mountpoint in needed:
            size = self.tree.catalog_size(mountpoint)

            def load(size=size):
                yield from self.transfer(size)
                yield size * self.c["catalog"]

            yield from self.once(("catalog", mountpoint), load())

    def load_file(self, path, whole):
        packed, size = self.tree.file(path)
        chunks = max(2, round(size / CHUNK)) if size > CHUNKED else 1

        def one(n):
            yield from self.once((path, n), self.transfer(packed / chunks))

        # Reading an executable or library touches some of its chunks only.
        for n in range(chunks if whole else (chunks + 1) // 2):
            yield from one(n)

    def command(self):
        for cpu, catalogs, file in self.steps:
            yield cpu * self.cpu_scale
            start = self.now
            yield from self.load_catalogs(catalogs)
            self.waited["catalogs"] += self.now - start
            if not file:
                continue
            if self.prefetch and self.tree.spec(file):
                self.put("trigger", file)
            start = self.now
            yield from self.load_file(file, False)
            if self.now > start:
                self.waits += 1
                kind = "listed files" if file in self.listed else "other files"
                self.waited[kind] += self.now - start

    def put(self, queue, path):
        cost = len(path) - len(self.tree.root) + PIPE_HEADER
        if self.queued_bytes[queue] + cost > PIPE:
            self.dropped += 1
            return
        self.queued_bytes[queue] += cost
        self.queues[queue].append(path)
        if self.idle[queue]:
            self.done(self.idle[queue].popleft())

    def get(self, queue):
        while not self.queues[queue]:
            event = [[]]
            self.idle[queue].append(event)
            yield event
        path = self.queues[queue].popleft()
        self.queued_bytes[queue] -= len(path) - len(self.tree.root) + PIPE_HEADER
        return path

    def dispatcher(self):
        while True:
            trigger = yield from self.get("trigger")
            spec, dependencies = self.tree.spec(trigger)
            yield from self.load_catalogs(self.tree.catalogs(os.path.dirname(spec)))
            yield from self.load_file(spec, True)
            self.listed.update(dependencies)
            for d in dependencies:
                self.put("file", d)

    def fetcher(self):
        while True:
            path = yield from self.get("file")
            if self.tree.isfile(path):
                yield from self.load_catalogs(self.tree.catalogs(os.path.dirname(path)))
                yield from self.load_file(path, True)


def simulate(tree, steps, latency_ms=0, pool=8, prefetch=True, warm_catalogs=False,
             cpu_scale=STRACE_SPEED, constants=CONSTANTS):
    client = Client(tree, steps, latency_ms / 1000, pool, prefetch, warm_catalogs, cpu_scale,
                    constants)
    seconds, _, _ = client.run()
    return seconds, client


def main():
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("trace")
    ap.add_argument("--env", required=True, help="environment the trace was recorded with")
    ap.add_argument("--as", dest="others", action="append", default=[], metavar="ENV",
                    help="also estimate this copy of it (repeatable)")
    ap.add_argument("--repo-root", help="default: /cvmfs/REPO, or each environment itself")
    ap.add_argument("--latency", default="0 10 50 100", help="added round-trip times in ms")
    ap.add_argument("--warm", type=float, metavar="SECONDS",
                    help="time of the recorded command with everything cached and without "
                         "strace, on the machine to estimate for (default: a rough guess)")
    ap.add_argument("--pool", type=int, default=8, help="CVMFS_BUNDLE_POOL_SIZE")
    ap.add_argument("--no-prefetch", action="store_true", help="CVMFS_PREFETCH_FILEBUNDLES=off")
    ap.add_argument("--warm-catalogs", action="store_true", help="only file contents are fetched")
    args = ap.parse_args()

    latencies = [int(x) for x in args.latency.split()]
    print("| environment | " + " | ".join(f"+{x} ms" for x in latencies)
          + " | requests | MB | dropped | waited at the highest latency for |")
    print("|---|" + "---|" * (len(latencies) + 4))
    scale = STRACE_SPEED
    for env in [args.env, *args.others]:
        env = os.path.abspath(env)
        if not os.path.isdir(env):
            ap.error(f"{env} is not a directory")
        m = re.match(r"/cvmfs/[^/]+", env)
        tree = Tree(args.repo_root or (m[0] if m else env))
        steps = replayable(tree, accesses(args.trace, os.path.abspath(args.env), env))
        if not any(file for _, _, file in steps):
            ap.error(f"the trace opens no file under {env}")
        if args.warm and env == os.path.abspath(args.env):
            scale = args.warm / (sum(cpu for cpu, _, _ in steps) or 1)
        times = []
        for latency in latencies:
            seconds, client = simulate(tree, steps, latency, args.pool, not args.no_prefetch,
                                       args.warm_catalogs, scale)
            times.append(f"{seconds:.2f} s")
        waited = ", ".join(f"{k} {v:.2f} s" for k, v in client.waited.items())
        print(f"| {env} | " + " | ".join(times) + f" | {client.requests} "
              f"| {client.bytes / 1e6:.1f} | {client.dropped} | {waited} |", flush=True)


if __name__ == "__main__":
    main()
