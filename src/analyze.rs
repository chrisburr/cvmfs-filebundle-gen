//! Static import analysis of one Python installation, and the bundles
//! derived from it.
//!
//! Every module is parsed once into an import graph resolved along the
//! installation's real search path (stdlib, lib-dynload, site-packages,
//! including namespace packages). A bundle for a module is the set of files
//! importing it reads, in the order they are needed:
//!
//! - module-level imports are followed transitively, across packages, since
//!   they all execute at import time (imports under `if TYPE_CHECKING:` never
//!   execute and are ignored);
//! - imports inside function bodies are followed only within the trigger's
//!   own package, after everything eager: they are the likely-soon set;
//! - PEP 810 `lazy import` targets are excluded: they load at first use,
//!   when opening them fires their own trigger.
//!
//! Every module is a candidate trigger. Python imports parent packages
//! first, so whatever an ancestor package's bundle already prefetches is
//! removed from its descendants' bundles; eagerly imported submodules end up
//! empty and get no spec, lazily loaded ones (scipy.optimize, LbEnv.Bootstrap)
//! keep their own.
//!
//! Frozen modules (os, site, codecs, ...) are never read from disk and are
//! left out. What every startup reads (shared libraries, .pth files,
//! encodings, modules imported by .pth hooks) goes into one bundle on the
//! interpreter itself and into no other: it is fetched by the time any other
//! trigger fires. Both sets are found by running the installation's own
//! interpreter ([`Startup::probe`]).
//!
//! Environments reach tens of thousands of modules with closures of
//! thousands each, so planning works on integer ids, not paths.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{Expr, Stmt};
use walkdir::WalkDir;

use crate::discover::Layout;
use crate::elf;
use crate::pyc::CacheState;
use crate::spec;

pub struct Bundle {
    /// The file whose open() fires the bundle.
    pub trigger: PathBuf,
    /// Files to prefetch, most urgent first.
    pub deps: Vec<PathBuf>,
}

pub struct Options {
    pub follow_cross_package: bool,
    /// Plain (non-package) standard-library modules get specs too.
    pub stdlib_module_triggers: bool,
    pub min_files: usize,
    pub max_files: usize,
    /// Write a bundle on the interpreter for what every startup reads.
    pub startup_bundle: bool,
    /// Hand-written and trace specs get replaced.
    pub force: bool,
}

/// What the interpreter reads, or skips reading, before running any code.
#[derive(Default)]
pub struct Startup {
    /// Sources of frozen modules: compiled into the interpreter, never read.
    pub frozen: HashSet<PathBuf>,
    /// Sources and extensions of the modules every startup loads, in order.
    pub loaded: Vec<PathBuf>,
}

const STARTUP_PROBE: &str = r#"
import sys, _imp
from importlib.machinery import FrozenImporter
for name in getattr(_imp, "_frozen_module_names", lambda: ())():
    spec = FrozenImporter.find_spec(name)
    path = getattr(getattr(spec, "loader_state", None), "filename", None)
    if path:
        print("frozen", path, sep="\t")
for module in list(sys.modules.values()):
    spec = getattr(module, "__spec__", None)
    path = getattr(module, "__file__", None)
    if path and spec is not None and spec.has_location:
        print("loaded", path, sep="\t")
"#;

/// Limit on the rounds of spec planning in [`bundles`].
const MAX_PASSES: usize = 10;

impl Startup {
    /// Ask `python` (the installation's own interpreter, run isolated as
    /// LbEnv runs it) which modules are frozen and which every startup loads.
    pub fn probe(python: &Path) -> Result<Startup> {
        let out = std::process::Command::new(python)
            .args(["-I", "-B", "-c", STARTUP_PROBE])
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("running {}", python.display()))?;
        if !out.status.success() {
            bail!(
                "{} failed: {}",
                python.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let mut startup = Startup::default();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Some((kind, path)) = line.split_once('\t') else {
                continue;
            };
            let Ok(path) = Path::new(path).canonicalize() else {
                continue;
            };
            if kind == "frozen" {
                startup.frozen.insert(path);
            } else if !startup.loaded.contains(&path) {
                startup.loaded.push(path);
            }
        }
        // A frozen module is never read, whether or not startup imports it.
        startup.loaded.retain(|p| !startup.frozen.contains(p));
        Ok(startup)
    }
}

#[derive(Default)]
pub struct Summary {
    pub modules: usize,
    pub too_small: usize,
    pub truncated: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Package,
    Extension,
    Source,
    Namespace,
}

/// Every importable name in the installation, keyed by (directory, name).
struct Index {
    search: Vec<PathBuf>,
    entries: HashMap<(PathBuf, String), (Kind, PathBuf)>,
    /// All importable .py files.
    sources: Vec<PathBuf>,
}

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
}

/// `name.cpython-312-x86_64-linux-gnu.so` -> (name, rank); lower rank wins
/// as CPython tries the specific suffix before abi3 and the bare one.
fn extension_name<'a>(file: &'a str, tag: &str) -> Option<(&'a str, u8)> {
    let base = file.strip_suffix(".so")?;
    if let Some((name, rest)) = base.split_once('.') {
        if rest == tag || rest.starts_with(&format!("{tag}-")) {
            return Some((name, 0));
        }
        if rest == "abi3" {
            return Some((name, 1));
        }
        return None;
    }
    Some((base, 2))
}

impl Index {
    fn build(layout: &Layout) -> Index {
        let search = layout.search_path();
        let tag = layout.target.cache_tag();
        let mut entries: HashMap<(PathBuf, String), (Kind, PathBuf)> = HashMap::new();
        let mut extensions: HashMap<(PathBuf, String), (u8, PathBuf)> = HashMap::new();
        let mut sources = Vec::new();
        let mut insert = |key: (PathBuf, String), kind: Kind, path: PathBuf| {
            let rank = |k: Kind| match k {
                Kind::Package => 0,
                Kind::Extension => 1,
                Kind::Source => 2,
                Kind::Namespace => 3,
            };
            match entries.get(&key) {
                Some((existing, _)) if rank(*existing) <= rank(kind) => {}
                _ => {
                    entries.insert(key, (kind, path));
                }
            }
        };
        for root in &search {
            let walker = WalkDir::new(root).into_iter().filter_entry(|e| {
                e.depth() == 0
                    || !e.file_type().is_dir()
                    || e.file_name().to_str().is_some_and(is_identifier)
            });
            for entry in walker.filter_map(|e| e.ok()) {
                if entry.depth() == 0 {
                    continue;
                }
                let path = entry.path();
                let dir = path.parent().unwrap().to_path_buf();
                let Some(name) = entry.file_name().to_str() else {
                    continue;
                };
                if entry.file_type().is_dir() {
                    let init = path.join("__init__.py");
                    if init.is_file() {
                        insert((dir, name.to_string()), Kind::Package, init);
                    } else {
                        insert((dir, name.to_string()), Kind::Namespace, path.to_path_buf());
                    }
                } else if let Some(stem) = name.strip_suffix(".py") {
                    // Symlinks are not indexed: the publisher refuses to
                    // mark one as a trigger, and the client does not follow
                    // them when prefetching.
                    if is_identifier(stem) && entry.file_type().is_file() {
                        sources.push(path.to_path_buf());
                        if stem != "__init__" {
                            insert((dir, stem.to_string()), Kind::Source, path.to_path_buf());
                        }
                    }
                } else if let Some((stem, rank)) = extension_name(name, &tag) {
                    let key = (dir, stem.to_string());
                    if extensions.get(&key).is_none_or(|(r, _)| rank < *r) {
                        extensions.insert(key, (rank, path.to_path_buf()));
                    }
                }
            }
        }
        for (key, (_, path)) in extensions {
            insert(key, Kind::Extension, path);
        }
        sources.sort();
        Index {
            search,
            entries,
            sources,
        }
    }

    /// Resolve a dotted module path the way the import system does, returning
    /// the file executed for each prefix that resolves (a.b.c imports a, then
    /// a.b, then a.b.c); namespace packages execute no file (None).
    fn resolve(&self, parts: &[String]) -> Vec<Option<PathBuf>> {
        let mut files = Vec::new();
        let mut locations: Vec<PathBuf> = self.search.clone();
        for part in parts {
            let mut namespaces = Vec::new();
            let mut found = None;
            for loc in &locations {
                match self.entries.get(&(loc.clone(), part.clone())) {
                    Some((Kind::Namespace, dir)) => namespaces.push(dir.clone()),
                    Some((kind, file)) => {
                        found = Some((*kind, file.clone()));
                        break;
                    }
                    None => {}
                }
            }
            match found {
                Some((Kind::Package, init)) => {
                    locations = vec![init.parent().unwrap().to_path_buf()];
                    files.push(Some(init));
                }
                Some((_, file)) => {
                    files.push(Some(file));
                    locations = Vec::new();
                }
                None if !namespaces.is_empty() => {
                    files.push(None);
                    locations = namespaces;
                }
                None => break,
            }
        }
        files
    }

    /// The dotted package a file's relative imports resolve against.
    fn package_of(&self, file: &Path) -> Option<Vec<String>> {
        let root = self
            .search
            .iter()
            .filter(|r| file.starts_with(r))
            .max_by_key(|r| r.components().count())?;
        let rel = file.strip_prefix(root).ok()?;
        let mut parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        parts.pop()?;
        Some(parts)
    }

    fn root_of(&self, file: &Path) -> Option<&Path> {
        self.search
            .iter()
            .filter(|r| file.starts_with(r))
            .max_by_key(|r| r.components().count())
            .map(PathBuf::as_path)
    }
}

/// An import found in a source file. PEP 810 `lazy import` is left out.
struct FoundImport {
    target: PathBuf,
    /// Executed at import time (module level, including class bodies).
    eager: bool,
}

/// Position in [`Graph::nodes`].
type Node = u32;

/// The import graph. Nodes (sources, extension modules, shared libraries)
/// are sorted by path, so a directory's contents are a contiguous range.
struct Graph {
    nodes: Vec<PathBuf>,
    /// Imports of each node, with whether they run at import time.
    edges: Vec<Vec<(Node, bool)>>,
    /// Shared libraries an extension module pulls in.
    libraries: Vec<Vec<Node>>,
}

impl Graph {
    fn build(index: &Index, layout: &Layout, repo_root: &Path) -> Graph {
        let imports: Vec<(&PathBuf, Vec<FoundImport>)> = index
            .sources
            .par_iter()
            .map(|file| (file, file_edges(index, file)))
            .collect();
        let extensions: HashSet<&PathBuf> = imports
            .iter()
            .flat_map(|(_, edges)| edges)
            .map(|e| &e.target)
            .filter(|t| t.extension().is_some_and(|x| x == "so"))
            .collect();
        let closures: Vec<(&PathBuf, Vec<PathBuf>)> = extensions
            .into_par_iter()
            .map(|so| {
                let libs = elf::needed_closure(so, layout.libdir.as_deref(), repo_root);
                (so, libs)
            })
            .collect();

        let mut nodes: Vec<PathBuf> = index
            .sources
            .iter()
            .chain(imports.iter().flat_map(|(_, e)| e).map(|e| &e.target))
            .chain(closures.iter().flat_map(|(_, libs)| libs))
            .cloned()
            .collect();
        nodes.par_sort();
        nodes.dedup();
        let ids: HashMap<&Path, Node> = nodes
            .iter()
            .enumerate()
            .map(|(i, p)| (p.as_path(), i as Node))
            .collect();
        let mut edges = vec![Vec::new(); nodes.len()];
        for (file, found) in &imports {
            let mut seen = HashSet::new();
            edges[ids[file.as_path()] as usize] = found
                .iter()
                .map(|e| (ids[e.target.as_path()], e.eager))
                .filter(|e| seen.insert(*e))
                .collect();
        }
        let mut libraries = vec![Vec::new(); nodes.len()];
        for (so, libs) in &closures {
            libraries[ids[so.as_path()] as usize] = libs.iter().map(|l| ids[l.as_path()]).collect();
        }
        drop(ids);
        Graph {
            nodes,
            edges,
            libraries,
        }
    }

    fn find(&self, path: &Path) -> Option<Node> {
        self.nodes
            .binary_search_by(|p| p.as_path().cmp(path))
            .ok()
            .map(|i| i as Node)
    }

    /// The nodes under directory `dir`.
    fn under(&self, dir: &Path) -> std::ops::Range<Node> {
        let start = self.nodes.partition_point(|p| p.as_path() < dir);
        let len = self.nodes[start..].partition_point(|p| p.starts_with(dir));
        start as Node..(start + len) as Node
    }
}

fn file_edges(index: &Index, file: &Path) -> Vec<FoundImport> {
    let Ok(source) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    // Unparseable files (Python 2 leftovers, templates) import nothing.
    let Ok(imports) = collect_imports(&source) else {
        return Vec::new();
    };
    let mut edges = Vec::new();
    for import in imports.into_iter().filter(|i| !i.deferred) {
        let (module, names) = match import.kind {
            ImportKind::Absolute { module, names } => (module, names),
            ImportKind::Relative {
                level,
                module,
                names,
            } => {
                let Some(mut base) = index.package_of(file) else {
                    continue;
                };
                if level as usize > base.len() {
                    continue;
                }
                base.truncate(base.len() + 1 - level as usize);
                base.extend(module);
                (base, names)
            }
        };
        if module.is_empty() {
            continue;
        }
        let resolved = index.resolve(&module);
        let complete = resolved.len() == module.len();
        let mut targets: Vec<PathBuf> = resolved.into_iter().flatten().collect();
        // In `from a.b import x`, x may be a submodule a/b/x.py rather than
        // an attribute; include it when it resolves to a file.
        if complete {
            for name in &names {
                let mut candidate = module.clone();
                candidate.push(name.clone());
                let mut sub = index.resolve(&candidate);
                if sub.len() == candidate.len() {
                    if let Some(Some(file)) = sub.pop() {
                        targets.push(file);
                    }
                }
            }
        }
        for target in targets {
            edges.push(FoundImport {
                target,
                eager: import.eager,
            });
        }
    }
    edges
}

/// Position in [`Files::paths`].
type FileId = u32;

/// Every file a bundle may list or be triggered by.
#[derive(Default)]
struct Files {
    paths: Vec<PathBuf>,
    ids: HashMap<PathBuf, FileId>,
}

impl Files {
    fn id(&mut self, path: PathBuf) -> FileId {
        *self.ids.entry(path).or_insert_with_key(|path| {
            self.paths.push(path.clone());
            (self.paths.len() - 1) as FileId
        })
    }
}

/// A set of [`FileId`]s.
#[derive(Clone)]
struct FileSet(Vec<u64>);

impl FileSet {
    fn new(files: &Files) -> FileSet {
        FileSet(vec![0; files.paths.len().div_ceil(64)])
    }
    fn contains(&self, f: FileId) -> bool {
        self.0[f as usize / 64] & (1 << (f % 64)) != 0
    }
    /// Whether `f` was new.
    fn insert(&mut self, f: FileId) -> bool {
        let new = !self.contains(f);
        self.0[f as usize / 64] |= 1 << (f % 64);
        new
    }
    fn union(&mut self, other: &FileSet) {
        for (a, b) in self.0.iter_mut().zip(&other.0) {
            *a |= b;
        }
    }
}

/// One entry of a planned bundle: a file, or the spec triggered by it.
#[derive(Clone, Copy)]
enum Entry {
    File(FileId),
    SpecOf(FileId),
}

struct Planned {
    trigger: FileId,
    entries: Vec<Entry>,
}

/// `files` with each file's own spec right after it, cut to `limit` entries;
/// the flag says whether anything was cut (see [`spec::with_specs`]).
fn entries_of(
    files: &[FileId],
    has_spec: impl Fn(FileId) -> bool,
    limit: usize,
) -> (Vec<Entry>, bool) {
    let mut out = Vec::with_capacity(files.len().min(limit));
    for &file in files {
        let spec = has_spec(file).then_some(Entry::SpecOf(file));
        for entry in std::iter::once(Entry::File(file)).chain(spec) {
            if out.len() >= limit {
                return (out, true);
            }
            out.push(entry);
        }
    }
    (out, false)
}

/// The interpreter and what it reads at every startup, in order.
fn startup_files(
    layout: &Layout,
    repo_root: &Path,
    startup: &Startup,
    files_of: impl Fn(&Path) -> Vec<PathBuf>,
) -> Option<(PathBuf, Vec<PathBuf>)> {
    // A virtual environment's interpreter is a symlink to somebody else's.
    let python = layout.python.as_ref()?.canonicalize().ok()?;
    let prefix = layout.libdir.as_ref()?.parent()?.canonicalize().ok()?;
    if startup.loaded.is_empty() || !python.starts_with(prefix) {
        return None;
    }
    let mut files = elf::needed_closure(&python, layout.libdir.as_deref(), repo_root);
    let mut hooks: Vec<PathBuf> = std::fs::read_dir(&layout.site_packages)
        .into_iter()
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "pth") && p.is_file() && !p.is_symlink())
        .collect();
    hooks.sort();
    files.extend(hooks);
    files.extend(startup.loaded.iter().flat_map(|py| files_of(py)));
    files.retain(|f| f.starts_with(repo_root));
    Some((python, files))
}

/// Build bundles for every module in a layout. `states` says which files a
/// client reads for each source (cache, source, or both).
pub fn bundles(
    layout: &Layout,
    repo_root: &Path,
    states: &HashMap<PathBuf, CacheState>,
    startup: &Startup,
    opts: &Options,
) -> (Vec<Bundle>, Summary) {
    let index = Index::build(layout);
    let graph = Graph::build(&index, layout, repo_root);
    let target = &layout.target;
    let paths_of = |py: &Path| -> Vec<PathBuf> {
        if py.extension().is_some_and(|x| x == "py") {
            let state = states.get(py).copied().unwrap_or(CacheState::Missing);
            state.files(py, &target.pyc_path(py))
        } else {
            vec![py.to_path_buf()]
        }
    };
    let trigger_path = |py: &Path| -> PathBuf {
        let state = states.get(py).copied().unwrap_or(CacheState::Missing);
        state.trigger(py, &target.pyc_path(py))
    };

    // Everything needed below, by node.
    let mut files = Files::default();
    let files_of: Vec<Vec<FileId>> = graph
        .nodes
        .iter()
        .map(|p| paths_of(p).into_iter().map(|f| files.id(f)).collect())
        .collect();
    let trigger_of: Vec<FileId> = graph
        .nodes
        .iter()
        .map(|p| files.id(trigger_path(p)))
        .collect();
    let node_set = |paths: &mut dyn Iterator<Item = &PathBuf>| -> Vec<bool> {
        let mut set = vec![false; graph.nodes.len()];
        for node in paths.filter_map(|p| graph.find(p)) {
            set[node as usize] = true;
        }
        set
    };
    let frozen = node_set(&mut startup.frozen.iter());
    let at_startup = node_set(&mut startup.loaded.iter());
    let interpreter = opts
        .startup_bundle
        .then(|| startup_files(layout, repo_root, startup, paths_of))
        .flatten()
        .map(|(python, reads)| {
            let mut seen = HashSet::new();
            let reads: Vec<FileId> = reads
                .into_iter()
                .map(|f| files.id(f))
                .filter(|f| seen.insert(*f))
                .collect();
            (files.id(python), reads)
        })
        .filter(|(_, reads)| reads.len() >= opts.min_files);
    let files = files;

    let mut triggers: Vec<Node> = index
        .sources
        .iter()
        .filter(|py| {
            let rel = index
                .root_of(py)
                .and_then(|r| py.strip_prefix(r).ok())
                .unwrap_or(py);
            let is_package_entry = py
                .file_name()
                .is_some_and(|n| n == "__init__.py" || n == "__main__.py");
            let in_stdlib =
                layout.stdlib.is_some() && index.root_of(py) == layout.stdlib.as_deref();
            !startup.frozen.contains(*py)
                && !rel.components().any(|c| {
                    let c = c.as_os_str();
                    c == "test" || c == "tests"
                })
                && (opts.stdlib_module_triggers || is_package_entry || !in_stdlib)
        })
        .filter_map(|py| graph.find(py))
        .collect();
    // Ancestors before descendants, so their emitted bundles are known.
    triggers.sort_by_cached_key(|n| {
        let p = &graph.nodes[*n as usize];
        (
            p.components().count(),
            p.file_name() != Some("__init__.py".as_ref()),
            *n,
        )
    });
    let ancestors: Vec<Vec<Node>> = triggers
        .par_iter()
        .map(|n| {
            ancestor_inits(&index, &graph.nodes[*n as usize])
                .iter()
                .filter_map(|init| graph.find(init))
                .collect()
        })
        .collect();

    let closures: Vec<Vec<Node>> = triggers
        .par_iter()
        .map_init(
            || vec![0u8; graph.nodes.len()],
            |visited, t| closure(&graph, *t, opts.follow_cross_package, visited),
        )
        .collect();

    // Specs that stay whatever this scan writes.
    let mut kept_candidates = trigger_of.clone();
    kept_candidates.extend(interpreter.iter().map(|(python, _)| *python));
    let kept: HashMap<FileId, PathBuf> = kept_candidates
        .par_iter()
        .filter_map(|f| Some((*f, spec::kept_by_scan(&files.paths[*f as usize])?)))
        .collect();

    // Which triggers get a spec depends on what their ancestors' bundles
    // cover, hence on where --max-files cuts those, hence on which specs are
    // listed in them. Repeat until the set of triggers settles.
    let pass = |planned: &HashSet<FileId>| -> (Vec<Planned>, Summary) {
        let mut summary = Summary {
            modules: triggers.len(),
            ..Default::default()
        };
        let has_spec = |f: FileId| kept.contains_key(&f) || planned.contains(&f);
        let mut out = Vec::new();
        // Fetched before any module can be a trigger.
        let mut base = FileSet::new(&files);
        if let Some((python, reads)) = &interpreter {
            let (entries, cut) = entries_of(reads, has_spec, opts.max_files);
            for entry in &entries {
                if let Entry::File(f) = entry {
                    base.insert(*f);
                }
            }
            summary.truncated += usize::from(cut);
            out.push(Planned {
                trigger: *python,
                entries,
            });
        }
        // Files already prefetched (or opened) once a package's __init__
        // ran: keyed by the package's __init__.py.
        let mut covered_by: HashMap<Node, FileSet> = HashMap::new();
        for ((&py, sources), ancestors) in triggers.iter().zip(&closures).zip(&ancestors) {
            let trigger = trigger_of[py as usize];
            let mut covered = base.clone();
            for ancestor in ancestors {
                match covered_by.get(ancestor) {
                    Some(set) => covered.union(set),
                    None => {
                        for f in &files_of[*ancestor as usize] {
                            covered.insert(*f);
                        }
                    }
                }
            }
            let mut seen = covered.clone();
            seen.insert(trigger);
            // Startup modules are only worth listing in startup modules'
            // bundles.
            let py_at_startup = at_startup[py as usize];
            // The trigger's own source is read too if its cache is unusable.
            let reads: Vec<FileId> = std::iter::once(&py)
                .chain(sources)
                .map(|n| *n as usize)
                .filter(|n| !frozen[*n] && (py_at_startup || !at_startup[*n]))
                .flat_map(|n| &files_of[n])
                .copied()
                .filter(|f| seen.insert(*f))
                .collect();
            let emitted = reads.len() >= opts.min_files;
            // The cap counts the specs too: it is what the client queues.
            let (entries, cut) = entries_of(&reads, has_spec, opts.max_files);
            if graph.nodes[py as usize]
                .file_name()
                .is_some_and(|n| n == "__init__.py")
            {
                for f in &files_of[py as usize] {
                    covered.insert(*f);
                }
                if emitted {
                    for entry in &entries {
                        if let Entry::File(f) = entry {
                            covered.insert(*f);
                        }
                    }
                }
                covered_by.insert(py, covered);
            }
            if emitted {
                summary.truncated += usize::from(cut);
                out.push(Planned { trigger, entries });
            } else {
                summary.too_small += 1;
            }
        }
        (out, summary)
    };
    let mut planned: HashSet<FileId> = HashSet::new();
    let mut result = pass(&planned);
    let mut emitted: HashSet<FileId> = result.0.iter().map(|b| b.trigger).collect();
    for _ in 0..MAX_PASSES {
        if emitted == planned {
            break;
        }
        planned = emitted;
        result = pass(&planned);
        emitted = result.0.iter().map(|b| b.trigger).collect();
    }
    let (plan, summary) = result;
    let path = |f: FileId| files.paths[f as usize].clone();
    let mut out: Vec<Bundle> = plan
        .iter()
        .map(|b| Bundle {
            trigger: path(b.trigger),
            deps: b
                .entries
                .iter()
                .filter_map(|entry| match *entry {
                    Entry::File(f) => Some(path(f)),
                    Entry::SpecOf(f) => match kept.get(&f) {
                        Some(spec) if !(opts.force && emitted.contains(&f)) => Some(spec.clone()),
                        // Should planning not have settled: never list a
                        // spec that won't exist.
                        _ => emitted
                            .contains(&f)
                            .then(|| spec::spec_path_for(&files.paths[f as usize])),
                    },
                })
                .collect(),
        })
        .collect();
    out.sort_by(|a, b| a.trigger.cmp(&b.trigger));
    (out, summary)
}

/// The `__init__.py` of every package that is imported before `py`,
/// outermost first: for pkg/sub/mod.py that is pkg and pkg.sub; for
/// pkg/sub/__init__.py just pkg; pkg/__main__.py runs after pkg.
fn ancestor_inits(index: &Index, py: &Path) -> Vec<PathBuf> {
    let Some(root) = index.root_of(py) else {
        return Vec::new();
    };
    let mut dir = if py.file_name().is_some_and(|n| n == "__init__.py") {
        py.parent().and_then(Path::parent)
    } else {
        py.parent()
    };
    let mut inits = Vec::new();
    while let Some(d) = dir {
        if d == root || !d.starts_with(root) {
            break;
        }
        let init = d.join("__init__.py");
        if init.is_file() {
            inits.push(init);
        }
        dir = d.parent();
    }
    inits.reverse();
    inits
}

/// The modules (and shared libraries) importing `trigger` loads, most
/// urgent first: the eager closure in breadth-first order, then what
/// function-level imports within the trigger's own package add. `visited` is
/// scratch space, one zero per node, and is returned that way.
fn closure(
    graph: &Graph,
    trigger: Node,
    follow_cross_package: bool,
    visited: &mut [u8],
) -> Vec<Node> {
    // How thoroughly a node was (or is to be) handled.
    const SEEN: u8 = 1;
    const EAGER: u8 = 2;
    const EXPAND: u8 = 4;

    // A package trigger owns its directory; a plain module only itself.
    let path = &graph.nodes[trigger as usize];
    let own = match (path.file_name().and_then(|n| n.to_str()), path.parent()) {
        (Some("__init__.py" | "__main__.py"), Some(dir)) => graph.under(dir),
        _ => trigger..trigger + 1,
    };

    let mut order: Vec<Node> = Vec::new();
    let mut eager_q: VecDeque<(Node, u8)> = VecDeque::new();
    let mut lazy_q: VecDeque<(Node, u8)> = VecDeque::new();
    eager_q.push_back((trigger, SEEN | EAGER | EXPAND));

    while let Some((node, visit)) = eager_q.pop_front().or_else(|| lazy_q.pop_front()) {
        let prev = visited[node as usize];
        // Already handled at least as thoroughly.
        if prev & visit == visit {
            continue;
        }
        if prev == 0 {
            order.push(node);
        }
        visited[node as usize] = prev | visit;
        if visit & EXPAND == 0 {
            continue;
        }
        for &lib in &graph.libraries[node as usize] {
            if visited[lib as usize] == 0 {
                visited[lib as usize] = SEEN | EAGER | EXPAND;
                order.push(lib);
            }
        }
        for &(target, eager) in &graph.edges[node as usize] {
            let child = if eager {
                let expand = follow_cross_package || own.contains(&target);
                SEEN | (visit & EAGER) | if expand { EXPAND } else { 0 }
            } else if own.contains(&node) && own.contains(&target) {
                SEEN | EXPAND
            } else {
                continue;
            };
            if visited[target as usize] & child == child {
                continue;
            }
            if child & EAGER != 0 {
                eager_q.push_back((target, child));
            } else {
                lazy_q.push_back((target, child));
            }
        }
    }
    for node in &order {
        visited[*node as usize] = 0;
    }
    order.retain(|n| *n != trigger);
    order
}

/// A single import statement, normalised.
struct Import {
    /// Runs when the containing module is imported (not inside a function).
    eager: bool,
    /// PEP 810 `lazy import` / `lazy from ... import`.
    deferred: bool,
    kind: ImportKind,
}

enum ImportKind {
    /// `import a.b.c`, `from a.b import c`, `importlib.import_module("a.b")`
    Absolute {
        module: Vec<String>,
        /// Names from `from a.b import x, y` that may themselves be submodules.
        names: Vec<String>,
    },
    /// `from ..a import b` with level > 0
    Relative {
        level: u32,
        module: Vec<String>,
        names: Vec<String>,
    },
}

fn dotted(name: &str) -> Vec<String> {
    name.split('.').map(str::to_string).collect()
}

#[derive(Default)]
struct ImportCollector {
    imports: Vec<Import>,
    function_depth: usize,
}

fn is_type_checking(test: &Expr) -> bool {
    match test {
        Expr::Name(name) => name.id.as_str() == "TYPE_CHECKING",
        Expr::Attribute(attr) => attr.attr.as_str() == "TYPE_CHECKING",
        _ => false,
    }
}

impl Visitor<'_> for ImportCollector {
    fn visit_stmt(&mut self, stmt: &Stmt) {
        let eager = self.function_depth == 0;
        match stmt {
            Stmt::FunctionDef(_) => {
                self.function_depth += 1;
                visitor::walk_stmt(self, stmt);
                self.function_depth -= 1;
                return;
            }
            // `if TYPE_CHECKING:` bodies never execute; their else branches do.
            Stmt::If(node) if is_type_checking(&node.test) => {
                for clause in &node.elif_else_clauses {
                    if let Some(test) = &clause.test {
                        self.visit_expr(test);
                    }
                    self.visit_body(&clause.body);
                }
                return;
            }
            Stmt::Import(node) => {
                for alias in &node.names {
                    self.imports.push(Import {
                        eager,
                        deferred: node.is_lazy,
                        kind: ImportKind::Absolute {
                            module: dotted(alias.name.as_str()),
                            names: Vec::new(),
                        },
                    });
                }
            }
            Stmt::ImportFrom(node) => {
                let module = node
                    .module
                    .as_ref()
                    .map(|m| dotted(m.as_str()))
                    .unwrap_or_default();
                let names: Vec<String> = node
                    .names
                    .iter()
                    .map(|alias| alias.name.to_string())
                    .filter(|n| n != "*")
                    .collect();
                let kind = if node.level == 0 {
                    ImportKind::Absolute { module, names }
                } else {
                    ImportKind::Relative {
                        level: node.level,
                        module,
                        names,
                    }
                };
                self.imports.push(Import {
                    eager,
                    deferred: node.is_lazy,
                    kind,
                });
            }
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        if let Expr::Lambda(_) = expr {
            self.function_depth += 1;
            visitor::walk_expr(self, expr);
            self.function_depth -= 1;
            return;
        }
        // importlib.import_module("a.b") / __import__("a.b") with a literal
        // argument are common enough to be worth catching.
        if let Expr::Call(call) = expr {
            let is_import_call = match call.func.as_ref() {
                Expr::Attribute(attr) => attr.attr.as_str() == "import_module",
                Expr::Name(name) => name.id.as_str() == "__import__",
                _ => false,
            };
            if is_import_call {
                if let Some(Expr::StringLiteral(lit)) = call.arguments.args.first() {
                    let value = lit.value.to_str();
                    if !value.is_empty() && !value.starts_with('.') {
                        self.imports.push(Import {
                            eager: self.function_depth == 0,
                            deferred: false,
                            kind: ImportKind::Absolute {
                                module: dotted(value),
                                names: Vec::new(),
                            },
                        });
                    }
                }
            }
        }
        visitor::walk_expr(self, expr);
    }
}

fn collect_imports(source: &str) -> Result<Vec<Import>, String> {
    let parsed = ruff_python_parser::parse_module(source).map_err(|e| e.to_string())?;
    let mut collector = ImportCollector::default();
    collector.visit_body(&parsed.syntax().body);
    Ok(collector.imports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_nested_and_dynamic_imports() {
        let source = r#"
import a.b
from c import d, e
from .f import g
lazy import m
lazy from n import o

def inner():
    import h
    importlib.import_module("i.j")
    __import__("k")

if TYPE_CHECKING:
    import never
else:
    import otherwise

class C:
    import in_class_body
"#;
        let imports = collect_imports(source).unwrap();
        assert_eq!(imports.len(), 10);
        assert_eq!(imports.iter().filter(|i| i.deferred).count(), 2);
        assert_eq!(imports.iter().filter(|i| !i.eager).count(), 3);
    }

    #[test]
    fn extension_suffix_ranking() {
        let tag = "cpython-312";
        assert_eq!(
            extension_name("_speed.cpython-312-x86_64-linux-gnu.so", tag),
            Some(("_speed", 0))
        );
        assert_eq!(extension_name("_speed.abi3.so", tag), Some(("_speed", 1)));
        assert_eq!(extension_name("_speed.so", tag), Some(("_speed", 2)));
        assert_eq!(
            extension_name("_speed.cpython-311-x86_64-linux-gnu.so", tag),
            None
        );
    }
}
