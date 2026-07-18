use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{Expr, Stmt};

/// One bundle: a trigger file (a package's __init__.py) and the set of files
/// statically reachable from it within the same top-level package.
pub struct Bundle {
    pub trigger: PathBuf,
    pub deps: BTreeSet<PathBuf>,
}

/// Analyse every top-level package (a directory with an __init__.py) in a
/// site-packages directory. Cross-package imports are intentionally not
/// followed: importing another package opens its __init__.py, which is its
/// own bundle trigger, so prefetching chains naturally.
pub fn analyze_site_packages(site_packages: &Path) -> Vec<Bundle> {
    let mut packages: Vec<(String, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(site_packages) else {
        return Vec::new();
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == "__pycache__"
            || name.ends_with(".dist-info")
            || name.ends_with(".egg-info")
            || name.ends_with(".libs")
        {
            continue;
        }
        // Namespace packages (no __init__.py) have no trigger file; skip.
        if path.join("__init__.py").is_file() {
            packages.push((name.to_string(), path));
        }
    }
    packages.sort();

    let mut bundles: Vec<Bundle> = packages
        .par_iter()
        .map(|(name, dir)| package_closure(site_packages, name, dir))
        .collect();
    bundles.sort_by(|a, b| a.trigger.cmp(&b.trigger));
    bundles
}

/// Breadth-first closure over package-local imports starting from __init__.py.
fn package_closure(site_packages: &Path, pkg_name: &str, pkg_dir: &Path) -> Bundle {
    let trigger = pkg_dir.join("__init__.py");
    let mut deps: BTreeSet<PathBuf> = BTreeSet::new();
    let mut parsed: BTreeSet<PathBuf> = BTreeSet::new();
    let mut queue: Vec<PathBuf> = vec![trigger.clone()];

    while let Some(file) = queue.pop() {
        if !parsed.insert(file.clone()) {
            continue;
        }
        let Ok(source) = fs::read_to_string(&file) else {
            continue;
        };
        let imports = match collect_imports(&source) {
            Ok(imports) => imports,
            Err(err) => {
                eprintln!("  warning: failed to parse {}: {err}", file.display());
                continue;
            }
        };
        for import in &imports {
            for target in resolve_import(site_packages, pkg_name, &file, import) {
                if deps.insert(target.clone()) && target.extension().is_some_and(|e| e == "py") {
                    queue.push(target);
                }
            }
        }
    }

    deps.remove(&trigger);
    Bundle { trigger, deps }
}

/// A single import statement, normalised.
enum Import {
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

struct ImportCollector {
    imports: Vec<Import>,
}

impl Visitor<'_> for ImportCollector {
    fn visit_stmt(&mut self, stmt: &Stmt) {
        match stmt {
            Stmt::Import(node) => {
                for alias in &node.names {
                    self.imports.push(Import::Absolute {
                        module: dotted(alias.name.as_str()),
                        names: Vec::new(),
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
                if node.level == 0 {
                    self.imports.push(Import::Absolute { module, names });
                } else {
                    self.imports.push(Import::Relative {
                        level: node.level,
                        module,
                        names,
                    });
                }
            }
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &Expr) {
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
                        self.imports.push(Import::Absolute {
                            module: dotted(value),
                            names: Vec::new(),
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
    let mut collector = ImportCollector {
        imports: Vec::new(),
    };
    for stmt in &parsed.syntax().body {
        collector.visit_stmt(stmt);
    }
    Ok(collector.imports)
}

/// Resolve one import statement to files inside the top-level package being
/// analysed. Imports of other packages and of the standard library resolve to
/// nothing here.
fn resolve_import(
    site_packages: &Path,
    pkg_name: &str,
    current_file: &Path,
    import: &Import,
) -> Vec<PathBuf> {
    let (module, names) = match import {
        Import::Absolute { module, names } => {
            if module.first().map(String::as_str) != Some(pkg_name) && !module.is_empty() {
                return Vec::new();
            }
            if module.is_empty() {
                // `from  import x` cannot occur with level == 0; ignore.
                return Vec::new();
            }
            (module.clone(), names)
        }
        Import::Relative {
            level,
            module,
            names,
        } => {
            // Level 1 resolves against the containing package, each further
            // level pops one more component.
            let Some(mut base) = containing_package(site_packages, current_file) else {
                return Vec::new();
            };
            for _ in 0..(level - 1) {
                if base.pop().is_none() {
                    return Vec::new();
                }
            }
            base.extend(module.iter().cloned());
            if base.first().map(String::as_str) != Some(pkg_name) {
                return Vec::new();
            }
            (base, names)
        }
    };

    let mut results = Vec::new();
    // Importing a.b.c executes a/__init__.py and a/b/__init__.py too, so
    // every prefix of the module path belongs in the bundle.
    for end in 1..=module.len() {
        if let Some(path) = resolve_module_file(site_packages, &module[..end]) {
            results.push(path);
        }
    }
    // In `from a.b import x`, x may be a submodule a/b/x.py rather than an
    // attribute; include it when it resolves to a file.
    for name in names {
        let mut candidate = module.clone();
        candidate.push(name.clone());
        if let Some(path) = resolve_module_file(site_packages, &candidate) {
            results.push(path);
        }
    }
    results
}

/// The dotted path of the package containing a file: pkg/a/b.py and
/// pkg/a/__init__.py both live in package [pkg, a].
fn containing_package(site_packages: &Path, file: &Path) -> Option<Vec<String>> {
    let rel = file.strip_prefix(site_packages).ok()?;
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.pop()?;
    Some(parts)
}

/// Resolve a dotted module path to a concrete file: a package __init__.py,
/// a plain .py module, or a compiled extension module.
fn resolve_module_file(site_packages: &Path, parts: &[String]) -> Option<PathBuf> {
    let mut path = site_packages.to_path_buf();
    for part in parts {
        path.push(part);
    }

    let init = path.join("__init__.py");
    if init.is_file() {
        return Some(init);
    }
    let py = path.with_extension("py");
    if py.is_file() {
        return Some(py);
    }
    // Extension modules: <name>.cpython-312-<platform>.so, <name>.abi3.so,
    // <name>.so, <name>.pyd — match "<name>." prefix in the parent directory.
    let parent = path.parent()?;
    let stem = parts.last()?;
    let entries = fs::read_dir(parent).ok()?;
    let mut matches: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            name.strip_prefix(stem.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
                && (name.ends_with(".so") || name.ends_with(".pyd"))
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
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

def lazy():
    import h
    importlib.import_module("i.j")
    __import__("k")
"#;
        let imports = collect_imports(source).unwrap();
        assert_eq!(imports.len(), 6);
    }
}
