use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use crate::pyc::Target;

/// One Python installation's import search path, as found on disk.
pub struct Layout {
    /// `<prefix>/lib/python3.X`, if it holds the standard library (a conda
    /// env or full install rather than a venv).
    pub stdlib: Option<PathBuf>,
    pub dynload: Option<PathBuf>,
    pub site_packages: PathBuf,
    pub target: Target,
    /// `<prefix>/bin/python3.X`, if present.
    pub python: Option<PathBuf>,
    /// `<prefix>/lib`, searched for shared libraries.
    pub libdir: Option<PathBuf>,
}

impl Layout {
    /// The directories modules are imported from, in sys.path order.
    pub fn search_path(&self) -> Vec<PathBuf> {
        self.stdlib
            .iter()
            .chain(self.dynload.iter())
            .chain(std::iter::once(&self.site_packages))
            .cloned()
            .collect()
    }

    /// Directories whose sources get caches: the stdlib directory contains
    /// site-packages, so it is walked alone when present.
    pub fn compile_roots(&self) -> Vec<PathBuf> {
        vec![self
            .stdlib
            .clone()
            .unwrap_or_else(|| self.site_packages.clone())]
    }

    fn from_site_packages(site_packages: &Path) -> Option<Layout> {
        let libpython = site_packages.parent()?;
        let target = Target::from_dir_name(libpython.file_name()?.to_str()?)?;
        let stdlib = libpython
            .join("os.py")
            .is_file()
            .then(|| libpython.to_path_buf());
        let dynload = Some(libpython.join("lib-dynload")).filter(|d| d.is_dir());
        let libdir = libpython.parent().map(Path::to_path_buf);
        let python = libdir
            .as_deref()
            .and_then(Path::parent)
            .map(|prefix| prefix.join(format!("bin/python3.{}", target.minor)))
            .filter(|p| p.is_file());
        Some(Layout {
            stdlib,
            dynload,
            site_packages: site_packages.to_path_buf(),
            target,
            python,
            libdir,
        })
    }
}

/// Find all Python installations under root, via their site-packages
/// directories. If root itself is a site-packages directory it is used
/// directly.
pub fn find_layouts(root: &Path) -> Vec<Layout> {
    let mut found: Vec<PathBuf> = Vec::new();
    if root.file_name().is_some_and(|n| n == "site-packages") {
        found.push(root.to_path_buf());
    } else {
        let mut it = WalkDir::new(root).follow_links(false).into_iter();
        while let Some(entry) = it.next() {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_dir() {
                continue;
            }
            if entry.file_name() == "site-packages" {
                found.push(entry.path().to_path_buf());
                // Environments do not nest; no need to descend further.
                it.skip_current_dir();
            }
        }
    }
    found.sort();
    found
        .iter()
        .filter_map(|sp| {
            let layout = Layout::from_site_packages(sp);
            if layout.is_none() {
                eprintln!(
                    "skipping {}: not inside a lib/python3.X directory",
                    sp.display()
                );
            }
            layout
        })
        .collect()
}
