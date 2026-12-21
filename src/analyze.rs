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
//! What the interpreter does before any import is left out: frozen modules
//! (os, site, codecs, ...) are never read from disk, and modules loaded at
//! every startup (encodings, .pth hooks) are already fetched by the time any
//! other trigger fires. Both are found by running the installation's own
//! interpreter ([`Startup::probe`]).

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
    /// Hand-written and trace specs get replaced.
    pub force: bool,
}

/// What the interpreter reads, or skips reading, before running any code.
#[derive(Default)]
pub struct Startup {
    /// Sources of frozen modules: compiled into the interpreter, never read.
    pub frozen: HashSet<PathBuf>,
    /// Sources and extensions of the modules every startup loads.
    pub loaded: HashSet<PathBuf>,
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
            match kind {
                "frozen" => startup.frozen.insert(path),
                _ => startup.loaded.insert(path),
            };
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

struct Edge {
    target: PathBuf,
    /// Executed at import time (module level, including class bodies).
    eager: bool,
    /// PEP 810 `lazy import`.
    deferred: bool,
}

struct Graph {
    edges: HashMap<PathBuf, Vec<Edge>>,
    libraries: HashMap<PathBuf, Vec<PathBuf>>,
}

impl Graph {
    fn build(index: &Index, layout: &Layout, repo_root: &Path) -> Graph {
        let edges: HashMap<PathBuf, Vec<Edge>> = index
            .sources
            .par_iter()
            .map(|file| (file.clone(), file_edges(index, file)))
            .collect();
        let extensions: HashSet<&PathBuf> = edges
            .values()
            .flatten()
            .map(|e| &e.target)
            .filter(|t| t.extension().is_some_and(|x| x == "so"))
            .collect();
        let libraries = extensions
            .into_par_iter()
            .map(|so| {
                let libs = elf::needed_closure(so, layout.libdir.as_deref(), repo_root);
                (so.clone(), libs)
            })
            .collect();
        Graph { edges, libraries }
    }
}

fn file_edges(index: &Index, file: &Path) -> Vec<Edge> {
    let Ok(source) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    // Unparseable files (Python 2 leftovers, templates) import nothing.
    let Ok(imports) = collect_imports(&source) else {
        return Vec::new();
    };
    let mut edges = Vec::new();
    for import in imports {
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
            edges.push(Edge {
                target,
                eager: import.eager,
                deferred: import.deferred,
            });
        }
    }
    edges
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
    let files_of = |py: &Path| -> Vec<PathBuf> {
        if py.extension().is_some_and(|x| x == "py") {
            let state = states.get(py).copied().unwrap_or(CacheState::Missing);
            state.files(py, &target.pyc_path(py))
        } else {
            vec![py.to_path_buf()]
        }
    };
    let trigger_of = |py: &Path| -> PathBuf {
        let state = states.get(py).copied().unwrap_or(CacheState::Missing);
        state.trigger(py, &target.pyc_path(py))
    };

    let mut triggers: Vec<&PathBuf> = index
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
        .collect();
    // Ancestors before descendants, so their emitted bundles are known.
    triggers.sort_by_key(|p| {
        (
            p.components().count(),
            p.file_name() != Some("__init__.py".as_ref()),
            (*p).clone(),
        )
    });

    let closures: Vec<Vec<PathBuf>> = triggers
        .par_iter()
        .map(|t| closure(&graph, t, opts.follow_cross_package))
        .collect();

    // Specs that stay whatever this scan writes.
    let kept: HashMap<PathBuf, PathBuf> = index
        .sources
        .par_iter()
        .filter_map(|py| {
            let trigger = trigger_of(py);
            spec::kept_by_scan(&trigger).map(|spec| (trigger, spec))
        })
        .collect();
    let spec_of = |planned: &HashSet<PathBuf>, dep: &Path| -> Option<PathBuf> {
        match kept.get(dep) {
            Some(spec) if !(opts.force && planned.contains(dep)) => Some(spec.clone()),
            _ => planned.contains(dep).then(|| spec::spec_path_for(dep)),
        }
    };

    // Which triggers get a spec depends on what their ancestors' bundles
    // cover, hence on where --max-files cuts those, hence on which specs are
    // listed in them. Repeat until the set of triggers settles.
    let pass = |planned: &HashSet<PathBuf>| -> (Vec<Bundle>, Summary) {
        let mut summary = Summary {
            modules: triggers.len(),
            ..Default::default()
        };
        // Files already prefetched (or opened) once a package's __init__
        // ran: keyed by the package's __init__.py.
        let mut covered_by: HashMap<PathBuf, HashSet<PathBuf>> = HashMap::new();
        let mut out = Vec::new();
        for (&py, sources) in triggers.iter().zip(&closures) {
            let trigger = trigger_of(py);
            let mut covered: HashSet<PathBuf> = HashSet::new();
            for ancestor in ancestor_inits(&index, py) {
                match covered_by.get(&ancestor) {
                    Some(set) => covered.extend(set.iter().cloned()),
                    None => covered.extend(files_of(&ancestor)),
                }
            }
            let mut seen = HashSet::new();
            // Startup modules are only worth listing in startup modules'
            // bundles.
            let at_startup = startup.loaded.contains(py);
            // The trigger's own source is read too if its cache is unusable.
            let files: Vec<PathBuf> = std::iter::once(py)
                .chain(sources.iter())
                .filter(|s| {
                    !startup.frozen.contains(*s) && (at_startup || !startup.loaded.contains(*s))
                })
                .flat_map(|s| files_of(s))
                .filter(|f| *f != trigger && !covered.contains(f) && seen.insert(f.clone()))
                .collect();
            let emitted = files.len() >= opts.min_files;
            // The cap counts the specs too: it is what the client queues.
            let (deps, cut) = spec::with_specs(&files, |dep| spec_of(planned, dep), opts.max_files);
            if py.file_name().is_some_and(|n| n == "__init__.py") {
                let mut set = covered;
                set.extend(files_of(py));
                if emitted {
                    set.extend(deps.iter().cloned());
                }
                covered_by.insert(py.clone(), set);
            }
            if emitted {
                summary.truncated += usize::from(cut);
                out.push(Bundle { trigger, deps });
            } else {
                summary.too_small += 1;
            }
        }
        (out, summary)
    };
    let mut planned: HashSet<PathBuf> = HashSet::new();
    let mut result = pass(&planned);
    for _ in 0..MAX_PASSES {
        let emitted: HashSet<PathBuf> = result.0.iter().map(|b| b.trigger.clone()).collect();
        if emitted == planned {
            break;
        }
        planned = emitted;
        result = pass(&planned);
    }
    let (mut out, summary) = result;
    // Should it not have settled: never list a spec that won't exist.
    let emitted: HashSet<PathBuf> = out.iter().map(|b| b.trigger.clone()).collect();
    let unwritten: HashSet<PathBuf> = planned
        .difference(&emitted)
        .filter(|t| !kept.contains_key(*t))
        .map(|t| spec::spec_path_for(t))
        .collect();
    if !unwritten.is_empty() {
        for bundle in &mut out {
            bundle.deps.retain(|d| !unwritten.contains(d));
        }
    }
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
/// function-level imports within the trigger's own package add.
fn closure(graph: &Graph, trigger: &Path, follow_cross_package: bool) -> Vec<PathBuf> {
    // A package trigger owns its directory; a plain module only itself.
    let boundary = match trigger.file_name().and_then(|n| n.to_str()) {
        Some("__init__.py" | "__main__.py") => trigger.parent(),
        _ => None,
    };
    let in_subtree = |p: &Path| match boundary {
        Some(b) => p.starts_with(b),
        None => p == trigger,
    };

    #[derive(Clone, Copy, PartialEq)]
    struct Visit {
        eager: bool,
        expand: bool,
    }
    let mut order: Vec<PathBuf> = Vec::new();
    let mut visited: HashMap<PathBuf, Visit> = HashMap::new();
    let mut eager_q: VecDeque<(PathBuf, Visit)> = VecDeque::new();
    let mut lazy_q: VecDeque<(PathBuf, Visit)> = VecDeque::new();
    eager_q.push_back((
        trigger.to_path_buf(),
        Visit {
            eager: true,
            expand: true,
        },
    ));

    while let Some((node, visit)) = eager_q.pop_front().or_else(|| lazy_q.pop_front()) {
        match visited.get(&node) {
            // Already handled at least as thoroughly.
            Some(prev) if (prev.eager || !visit.eager) && (prev.expand || !visit.expand) => {
                continue
            }
            Some(_) => {}
            None => order.push(node.clone()),
        }
        let merged = visited.get(&node).map_or(visit, |prev| Visit {
            eager: prev.eager || visit.eager,
            expand: prev.expand || visit.expand,
        });
        visited.insert(node.clone(), merged);
        if !visit.expand {
            continue;
        }
        if let Some(libs) = graph.libraries.get(&node) {
            for lib in libs {
                if !visited.contains_key(lib) {
                    visited.insert(
                        lib.clone(),
                        Visit {
                            eager: true,
                            expand: true,
                        },
                    );
                    order.push(lib.clone());
                }
            }
        }
        let Some(edges) = graph.edges.get(&node) else {
            continue;
        };
        for edge in edges {
            if edge.deferred {
                continue;
            }
            let child = if edge.eager {
                Visit {
                    eager: visit.eager,
                    expand: follow_cross_package || in_subtree(&edge.target),
                }
            } else if in_subtree(&node) && in_subtree(&edge.target) {
                Visit {
                    eager: false,
                    expand: true,
                }
            } else {
                continue;
            };
            if child.eager {
                eager_q.push_back((edge.target.clone(), child));
            } else {
                lazy_q.push_back((edge.target.clone(), child));
            }
        }
    }
    order.retain(|p| p != trigger);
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
